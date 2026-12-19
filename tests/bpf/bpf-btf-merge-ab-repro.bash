#!/usr/bin/env bash
# A/B reproduction for the mold BPF `-r` .BTF/.BTF.ext merge fix.
#
# Rebuilds the three mold generations from git, links the same test objects
# through each, and feeds every output to the SAME reference consumer
# (real kernel-tree libbpf's own linker + bpf_object__open_file). Prints the
# before-fails / after-passes verdict table plus the structural fingerprints
# that prove each artifact came from its claimed generation. Covers three
# categories: program+data, data-only (DATASEC), and CO-RE.
#
# This is a validation asset, not a mold feature. It needs the kernel tree
# (for libbpf.a) and the bpf_linker harness. Run:
#   bash tests/bpf-btf-merge-ab-repro.sh
#
# Paths are overridable via env (defaults below) so it can run in other trees:
#   MOLD_SRC  - mold source tree (default: this repo)
#   KLIB      - kernel-tree libbpf.a (default: sibling ../linux)
#   LH        - bpf_linker harness binary (default: /tmp/libbpf-harness/linker_harness)
#
# Expected final line: "RESULT: all A/B checks reproduced (before FAILs, HEAD passes)"
set -uo pipefail

MOLD="${MOLD_SRC:-$(cd "$(dirname "$0")/.." && pwd)}"
KLIB="${KLIB:-$MOLD/../linux/tools/lib/bpf/libbpf.a}"
LH="${LH:-/tmp/libbpf-harness/linker_harness}"
WT="/tmp/ab-repro-$$"

command -v clang >/dev/null || { echo "need clang on PATH"; exit 2; }
[ -f "$LH" ] || { echo "need linker harness at $LH (build it from linker_harness.c)"; exit 2; }
[ -f "$KLIB" ] || { echo "need $KLIB"; exit 2; }

cleanup() { cd "$MOLD" && git worktree remove --force "$WT/before" 2>/dev/null; \
  git worktree remove --force "$WT/mid" 2>/dev/null; rm -rf "$WT"; }
trap cleanup EXIT
mkdir -p "$WT"

# --- 1. build the three generations from git ---
echo "## building mold generations from git ##"
( cd "$MOLD" && \
  git worktree add --detach "$WT/before" 02046498^ >/dev/null 2>&1 && \
  git worktree add --detach "$WT/mid" 02046498 >/dev/null 2>&1 && \
  ( cd "$WT/before" && cargo build --release >/dev/null 2>&1 ) && \
  ( cd "$WT/mid"     && cargo build --release >/dev/null 2>&1 ) ) || { echo "worktree build failed"; exit 1; }
BEFORE="$WT/before/target/release/mold"
MID="$WT/mid/target/release/mold"
HEAD="$MOLD/target/release/mold"
# BEFORE and MID are fixed historical commits; HEAD is the branch tip, which
# moves. Derive the tag so the printed label stays correct as commits land.
HEAD_TAG="$(cd "$MOLD" && git rev-parse --short HEAD 2>/dev/null || echo HEAD)"

# --- 2. compile test objects (program+data, data-only) ---
D="$WT/obj"; mkdir -p "$D"
cat > "$D/fpa.c" <<'EOF'
struct xdp_md { unsigned int data; unsigned int data_end; };
__attribute__((section("xdp"), used))
int pa(struct xdp_md *c){ return c->data ? 2:1; }
EOF
cat > "$D/fpb.c" <<'EOF'
struct xdp_md { unsigned int data; unsigned int data_end; };
__attribute__((section("xdp"), used))
int pb(struct xdp_md *c){ return c->data_end ? 3:1; }
EOF
cat > "$D/da.c" <<'EOF'
struct xdp_md { unsigned int data; unsigned int data_end; };
struct cfg_a { int a; int b; };
struct cfg_a cfg1 = {1,2};
struct cfg_a cfg2 = {3,4};
EOF
cat > "$D/db.c" <<'EOF'
struct xdp_md { unsigned int data; unsigned int data_end; };
struct cfg_b { long x; };
struct cfg_b cfgb = {9};
EOF
clang -target bpf -O2 -g -c -o "$D/fpa.o" "$D/fpa.c"
clang -target bpf -O2 -g -c -o "$D/fpb.o" "$D/fpb.c"
clang -target bpf -O2 -g -c -o "$D/da.o"  "$D/da.c"
clang -target bpf -O2 -g -c -o "$D/db.o"  "$D/db.c"
# CO-RE objects: different struct layouts, field access via the pointer,
# so each input carries CO-RE relocations in .BTF.ext. (CO-RE inputs are
# not byte-reproducible from source - clang/LLVM embed build-specific data
# in the CO-RE BTF - so this section checks the verdict + magic positions,
# not byte-exact concatenation.)
cat > "$D/ca.c" <<'EOF'
struct p_a { unsigned int data; unsigned int data_end; unsigned int data_meta; }
__attribute__((preserve_access_index));
__attribute__((section("xdp"), used))
int pca(struct p_a *c){ return c->data_end ? 2:1; }
EOF
cat > "$D/cb.c" <<'EOF'
struct p_b { unsigned int data; unsigned int data_end; }
__attribute__((preserve_access_index));
__attribute__((section("xdp"), used))
int pcb(struct p_b *c){ return c->data_end ? 3:1; }
EOF
clang -target bpf -O2 -g -c -o "$D/ca.o" "$D/ca.c"
clang -target bpf -O2 -g -c -o "$D/cb.o" "$D/cb.c"

# --- 3. reference-consumer verdict helper ---
verdict() { # $1=output.o
  $LH "$1.link" "$1" 2>&1 | grep -oE 'LINKER-OK|LINKER-ADD-FAIL|LINKER-FINALIZE-FAIL' | head -1
}

echo
echo "## A/B: program+data (fpa.o + fpb.o) ##"
"$BEFORE" -r "$D/fpa.o" "$D/fpb.o" -o "$D/before_pd.o"
"$MID"    -r "$D/fpa.o" "$D/fpb.o" -o "$D/mid_pd.o"
"$HEAD"   -r "$D/fpa.o" "$D/fpb.o" -o "$D/head_pd.o"
printf "  BEFORE 3bf16d8c : %s\n" "$(verdict "$D/before_pd.o")"
printf "  MID    02046498 : %s\n" "$(verdict "$D/mid_pd.o")"
printf "  HEAD   %s : %s\n" "$HEAD_TAG" "$(verdict "$D/head_pd.o")"

echo
echo "## A/B: data-only (da.o + db.o) ##"
"$BEFORE" -r "$D/da.o" "$D/db.o" -o "$D/before_do.o"
"$MID"    -r "$D/da.o" "$D/db.o" -o "$D/mid_do.o"
"$HEAD"   -r "$D/da.o" "$D/db.o" -o "$D/head_do.o"
printf "  BEFORE 3bf16d8c : %s\n" "$(verdict "$D/before_do.o")"
printf "  MID    02046498 : %s\n" "$(verdict "$D/mid_do.o")"
printf "  HEAD   %s : %s\n" "$HEAD_TAG" "$(verdict "$D/head_do.o")"

echo
echo "## A/B: CO-RE (ca.o + cb.o) ##"
"$BEFORE" -r "$D/ca.o" "$D/cb.o" -o "$D/before_core.o"
"$MID"    -r "$D/ca.o" "$D/cb.o" -o "$D/mid_core.o"
"$HEAD"   -r "$D/ca.o" "$D/cb.o" -o "$D/head_core.o"
printf "  BEFORE 3bf16d8c : %s\n" "$(verdict "$D/before_core.o")"
printf "  MID    02046498 : %s\n" "$(verdict "$D/mid_core.o")"
printf "  HEAD   %s : %s\n" "$HEAD_TAG" "$(verdict "$D/head_core.o")"

# --- 4. structural fingerprints (python) ---
echo
echo "## structural fingerprints (generation proof) ##"
python3 - "$D" <<'PY'
import os, struct, sys
d=sys.argv[1]
def sections(path):
    if not os.path.exists(path):
        return None
    x=open(path,'rb').read()
    e_shoff,=struct.unpack_from('<Q',x,40)
    es,en,eidx=struct.unpack_from('<HHH',x,58)
    secs=[]
    for i in range(en):
        o=e_shoff+i*es; f=struct.unpack_from('<IIQQQQIIQQ',x,o); secs.append((f[0],f[4],f[5]))
    so,ss=secs[eidx][1],secs[eidx][2]; sh=x[so:so+ss]
    nm=lambda o: sh[o:sh.find(b'\0',o)].decode()
    return {nm(n):x[off:off+sz] for n,off,sz in secs}
def pad4(n): return (4-n%4)%4
M=b'\x9f\xeb\x01\x00'
def magpos(b):
    p=[];i=0
    while True:
        i=b.find(M,i)
        if i<0:break
        p.append(i);i+=1
    return p
for tag,before,head in [("pd","before_pd.o","head_pd.o"),
                        ("do","before_do.o","head_do.o"),
                        ("core","before_core.o","head_core.o")]:
    for gen,fn in [("before",before),("head",head)]:
        secs=sections(f"{d}/{fn}")
        if secs is None or '.BTF' not in secs:
            # A link failed, so no artifact to fingerprint. The final check is
            # the real source of the verdict; just note the gap and move on
            # rather than crashing on a missing file.
            print(f"  {tag:4}/{gen:6} (missing {fn} - link failed)")
            continue
        btf=secs['.BTF']
        rel='yes' if '.rel.BTF' in secs else 'no'
        extra=""
        if gen=="before" and tag in ("pd","do"):
            # pd/do inputs are byte-reproducible, so the pre-fix naive
            # concatenation (in0 + pad4 + in1) can be checked byte-exactly.
            # core inputs are not reproducible, so no byte-exact check there.
            A=sections(f"{d}/"+("fpa.o" if tag=="pd" else "da.o"))['.BTF']
            B=sections(f"{d}/"+("fpb.o" if tag=="pd" else "db.o"))['.BTF']
            exact = btf == A + b'\x00'*pad4(len(A)) + B
            extra=f"  byte-exact(in0+pad4+in1)={exact}"
        print(f"  {tag:4}/{gen:6} .BTF size={len(btf):4} magic_at={magpos(btf)} .rel.BTF={rel}{extra}")
PY

# --- 5. final check ---
echo
B1=$(verdict "$D/before_pd.o"); B2=$(verdict "$D/before_do.o"); B3=$(verdict "$D/before_core.o")
H1=$(verdict "$D/head_pd.o");   H2=$(verdict "$D/head_do.o");   H3=$(verdict "$D/head_core.o")
if [[ "$B1" == *FAIL* && "$B2" == *FAIL* && "$B3" == *FAIL* \
      && "$H1" == "LINKER-OK" && "$H2" == "LINKER-OK" && "$H3" == "LINKER-OK" ]]; then
  echo "RESULT: all A/B checks reproduced (before FAILs, HEAD passes)"
else
  echo "RESULT: UNEXPECTED (before: $B1/$B2/$B3 vs head: $H1/$H2/$H3)"
  exit 1
fi
