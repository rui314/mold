#!/bin/bash
#
# Builds mold on macOS and packages it as dist/mold-$version-arm64-macos.tar.gz
# (x86_64 on an Intel Mac).

set -e -x
cd "$(dirname "$0")/../.."

cargo build --release --locked --package mold

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml)
name=mold-$version-$(uname -m)-macos

DESTDIR="$PWD/target" PREFIX="/$name" ./install-mold.sh
mkdir -p dist
tar -czf "dist/$name.tar.gz" -C target "$name"

# Unpack the tarball and link a program with it. clang finds the Mach-O
# linker by the ld64.mold symlink.
tmp=$(mktemp -d)
tar -xzf "dist/$name.tar.gz" -C "$tmp"
echo 'int main(void) { return 0; }' |
  PATH="$tmp/$name/bin:$PATH" clang -fuse-ld=mold -x c - -o "$tmp/hello"
"$tmp/hello"
