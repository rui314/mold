#!/bin/bash
#
# This script creates dist/mold-$version-$arch-linux.tar.gz or
# dist/mold-$version-$arch-linux-musl.tar.gz.
#
# Pin the base images and Rust archives and use Cargo.lock.
# The loongarch64 and musl builds still depend on live package repositories.
# Use old distributions for compatibility with older libc versions. We
# need a dynamic libc to load the LTO plugin with dlopen().
#
# The outer Podman container runs the host image. We mount the target
# image at /target inside it using --mount type=image. Native builds
# use the same image for both.
#
# Cargo and rustc run natively in the outer container for speed. Wrappers
# run gcc and ar inside a chroot at /target, where they find the target's
# headers, libraries and linker in their usual locations.
#
# For cross builds, the Linux kernel automatically runs target executables
# under QEMU via binfmt_misc. Register qemu-user-static on the host with
# the F flag so the kernel can start QEMU even inside the chroot.

set -exo pipefail
cd "$(dirname "$0")"

# mold embeds the commit hash. A worktree's .git file points outside the
# directory mounted in the container.
if [ ! -d .git ]; then
  echo "$0: must be run in a Git clone of mold" >&2
  exit 1
fi

usage() {
  echo "Usage: $0 [ x86_64 | aarch64 | arm | riscv64 | ppc64le | s390x | loongarch64 | x86_64-musl | aarch64-musl ]"
  exit 1
}

host=$(uname -m)
case $host in
  arm64) host=aarch64 ;;
  arm*) host=arm ;;
esac

target=${1-$host}
[[ $# -le 1 && $target =~ ^[a-z0-9_-]+$ ]] || usage
arch=${target%-musl}
os=linux
if [[ $target = *-musl ]]; then
  os=linux-musl
fi

# Use the target distribution for native builds, including Alpine for musl.
# Cross builds also need an image for the machine running Cargo and rustc.
if [ "$host" = "$arch" ]; then
  host=$target
  platforms=$target
else
  platforms="$target $host"
fi

# Build one image per platform. Both need a C toolchain, but only the
# host needs the Rust compiler. The target just needs its standard library.
rust_version=1.99.0
for platform in $platforms; do
  # By default, use the snapshot.debian.org sources in the Debian image.
  apt_setup="sed -i -e '/^deb/d' -e 's/^# deb /deb /g' /etc/apt/sources.list"
  case $platform in
  x86_64)
    base_image=mirror.gcr.io/library/debian:stretch@sha256:c5c5200ff1e9c73ffbf188b4a67eb1c91531b644856b4aefe86a58d2f0cb05be
    triple=x86_64-unknown-linux-gnu
    rust_sha256=de0581ca9d732295a6474cfbd02461db27d69acd5050a8206523a8d6fa1599db
    std_sha256=1dcaa01beb6bc78fdb13815b4f15214719167c58e3d79fbdf214591f8c195ee1
    ;;
  aarch64)
    base_image=mirror.gcr.io/library/debian:bullseye-20240904@sha256:8ccc486c29a3ad02ad5af7f1156e2152dff3ba5634eec9be375269ef123457d8
    triple=aarch64-unknown-linux-gnu
    rust_sha256=42214e693ec00733e2a591e67c13af98faf02a82934108a9f37afd247b376dd0
    std_sha256=cdffa7100206633ccfd2514ea7781b4211813bf04c831a509240e1cda5308512
    ;;
  arm)
    base_image=mirror.gcr.io/library/debian:bullseye-20240904@sha256:8ccc486c29a3ad02ad5af7f1156e2152dff3ba5634eec9be375269ef123457d8
    triple=armv7-unknown-linux-gnueabihf
    rust_sha256=c3a3c5177971d6818c478b8414c8e942e08c3af6dc0cf607d71d1b613f6aa168
    std_sha256=9dd32a12d921a3112fe7953ba27df0bbb6227c11c9e5821b41ffd9828be3c7cd
    ;;
  riscv64)
    base_image=mirror.gcr.io/riscv64/debian:unstable-20240926@sha256:25654919c2926f38952cdd14b3300d83d13f2d820715f78c9f4b7a1d9399bf48
    apt_setup="sed -i -e '/^URIs/d' -e 's/^# http/URIs: http/' /etc/apt/sources.list.d/debian.sources"
    triple=riscv64gc-unknown-linux-gnu
    rust_sha256=c6d21031de5f65d1486ace8f2ab16d8a6962f0a3b58a057d288a0252adbbb2e7
    std_sha256=5384a71d5b83601dae803a4418a73ea446a44b0829d53b9568cad4ce93e2d72c
    ;;
  ppc64le)
    base_image=mirror.gcr.io/library/debian:bullseye-20240904@sha256:8ccc486c29a3ad02ad5af7f1156e2152dff3ba5634eec9be375269ef123457d8
    triple=powerpc64le-unknown-linux-gnu
    rust_sha256=2db292783506bf29b465fd73f7e4c09445d533ef2a6897c5407463f39048e22e
    std_sha256=64ce5ac843312c2b0c01545b964121e8f4ae0e76bc0864a4868e0859e89dc429
    ;;
  s390x)
    base_image=mirror.gcr.io/library/debian:bullseye-20240904@sha256:8ccc486c29a3ad02ad5af7f1156e2152dff3ba5634eec9be375269ef123457d8
    triple=s390x-unknown-linux-gnu
    rust_sha256=3d576e0ddb69b341593ae0f371e63233b427729fefeb380e9adb46762b23f1f2
    std_sha256=67a5892827bec6ace51fc1187b55918ff15547fe8d17d0a2786f8d55242dfcd8
    ;;
  loongarch64)
    base_image=mirror.gcr.io/loongarch64/debian:sid@sha256:0356df4e494bbb86bb469377a00789a5b42bbf67d5ff649a3f9721b745cbef77
    apt_setup="echo 'deb http://deb.debian.org/debian sid main' > /etc/apt/sources.list"
    triple=loongarch64-unknown-linux-gnu
    rust_sha256=26969dd72bf9eb4b277d18c7afb3d2ea89ae6b6d4e32796770127d3328e864b6
    std_sha256=8d89925e4316a1166772e934107443793554d99f2af8929c30ee5a3bdab0613f
    ;;
  x86_64-musl)
    base_image=mirror.gcr.io/library/alpine:3.21.8@sha256:ce64758a109eb420d874a118f87920e625e12d3634e03b4a5573fd9f6e5d3507
    triple=x86_64-unknown-linux-musl
    rust_sha256=c812c6f52447721fe64cf0feb516769cf758475548a0da25c5b76b65613050a9
    std_sha256=6b78195819101aaac812a093b4bf4a09bade699adb99473ce909778d581a88eb
    ;;
  aarch64-musl)
    base_image=mirror.gcr.io/library/alpine:3.21.8@sha256:ce64758a109eb420d874a118f87920e625e12d3634e03b4a5573fd9f6e5d3507
    triple=aarch64-unknown-linux-musl
    rust_sha256=2d979ae621949ef802f357369f888f17c97fd3731a8dc4dc13f713e9d3a6784f
    std_sha256=202f95c683d30d2f65cb7e3b6b2c7853a364d268bff54dd44a1dcdbb63632374
    ;;
  *) usage ;;
  esac

  if [ "$platform" = "$host" ]; then
    image=localhost/mold-builder-$platform
    host_image=$image
    archive=rust-$rust_version-$triple.tar.gz
    sha256=$rust_sha256
  else
    image=localhost/mold-tools-$platform
    archive=rust-std-$rust_version-$triple.tar.gz
    sha256=$std_sha256
  fi

  if [ "$platform" = "$target" ]; then
    target_image=$image
    rust_target=$triple
  fi

  # Share cached image layers between GitHub Actions runners.
  cache=
  if [ -n "$MOLD_IMAGE_CACHE" ]; then
    repo=$MOLD_IMAGE_CACHE-$platform
    cache="--layers --cache-from $repo --cache-to $repo"
  fi

  podman build $cache --arch "${platform%-musl}" -t "$image" - <<EOF
FROM $base_image
ENV DEBIAN_FRONTEND=noninteractive TZ=UTC
RUN if [ -f /etc/alpine-release ]; then \
    apk add --no-cache bash build-base coreutils git gzip linux-headers tar wget; \
  else \
    $apt_setup && \
    echo 'Acquire::Retries "10"; Acquire::http::timeout "10"; Acquire::Check-Valid-Until "false";' > /etc/apt/apt.conf.d/80-retries && \
    apt-get update && \
    apt-get install -y --no-install-recommends build-essential ca-certificates git wget && \
    rm -rf /var/lib/apt/lists; \
  fi
RUN mkdir /tmp/rust && \
  cd /tmp/rust && \
  wget --progress=dot:mega https://static.rust-lang.org/dist/$archive && \
  echo '$sha256 $archive' | sha256sum -c && \
  tar xf $archive && \
  ./${archive%.tar.gz}/install.sh --prefix=/usr/local --disable-ldconfig && \
  cd / && \
  rm -rf /tmp/rust
EOF
done

mkdir -p dist
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml)
dest=mold-$version-$arch-$os
timestamp=$(git log -1 --format=%ct)

# Use private user and mount namespaces so we can bind mount the
# container's /dev, /proc and build directories inside the chroot.
podman run -it --rm --userns=host --pull=never --pids-limit=-1 \
  --env SOURCE_DATE_EPOCH="$timestamp" --env DEST="$dest" --env TARGET="$rust_target" \
  -v "$PWD:/mold:ro" -v "$PWD/dist:/dist" \
  --mount "type=image,src=$target_image,destination=/target,rw=true" \
  "$host_image" unshare -Urm bash -ec "$(cat <<'BUILD'
mkdir -p /build /target/{dev,proc,mold,build}
mount --rbind /dev /target/dev
mount --rbind /proc /target/proc
mount --rbind /mold /target/mold
mount --rbind /build /target/build

# rustc and the target linker need the Rust libraries at the same path.
mkdir -p /usr/local/lib/rustlib/$TARGET
mount --bind /target/usr/local/lib/rustlib/$TARGET /usr/local/lib/rustlib/$TARGET

# cc-rs passes relative paths. Restore its working directory after chroot.
cat > /build/gcc <<'EOF'
#!/bin/sh
exec chroot /target /bin/sh -c 'cd "$1" && shift && exec "$@"' sh "$PWD" "/usr/bin/${0##*/}" "$@"
EOF
chmod +x /build/gcc
ln -s gcc /build/ar

# Cargo includes the host architecture in -C metadata for crates
# with build scripts and their dependents. Use the package name and
# version so rustc generates the same symbol names on every host.
cat > /build/rustc <<'EOF'
#!/bin/bash
exec "${@/#metadata=*/metadata=$CARGO_PKG_NAME-$CARGO_PKG_VERSION}"
EOF
chmod +x /build/rustc

export RUSTC_WRAPPER=/build/rustc
export CARGO_TARGET_DIR=/build/target
export CARGO_HOME=/build/cargo
export TMPDIR=/build/tmp

mkdir -p "$CARGO_HOME" "$TMPDIR" /build/stage1
cd /mold

triple=${TARGET//-/_}
export "CC_$triple=/build/gcc"
export "AR_$triple=/build/ar"
export "CARGO_TARGET_${triple^^}_LINKER=/build/gcc"
export "CARGO_TARGET_${triple^^}_RUNNER=chroot /target"

cargo build --release --locked --package mold --target "$TARGET"
out=$CARGO_TARGET_DIR/$TARGET

# Link mold with itself to enable ICF. rustc may pass -fuse-ld=lld and
# put its bundled ld.lld first in the gcc search path. Ask gcc for ld.bfd
# instead and supply the newly built mold under that name.
ln "$out/release/mold" /build/stage1/ld.bfd
cargo rustc --release --frozen --package mold --bin mold --target "$TARGET" \
  -- -Clink-arg=-B/build/stage1/ -Clink-arg=-fuse-ld=bfd -Clink-arg=-Wl,--icf=all

CARGO_TARGET_DIR=$out DESTDIR=/build PREFIX=/$DEST ./install-mold.sh
chroot /target strip --strip-unneeded "/build/$DEST/bin/mold"

cp "/build/$DEST/bin/mold" /build/stage1/ld.bfd
cargo test --release --frozen --target "$TARGET" --lib
cargo test --release --frozen --target "$TARGET" --test integration -- --timeout 180

chroot /target bash -eo pipefail <<'EOF'
cd /build
find "$DEST" -print | xargs touch --no-dereference --date="@$SOURCE_DATE_EPOCH"
find "$DEST" -print | sort | tar -cf - --no-recursion --files-from=- | gzip -9nc > "$DEST.tar.gz"
EOF

cd /build
sha256sum "$DEST.tar.gz"
mv "$DEST.tar.gz" /dist/
BUILD
)"
