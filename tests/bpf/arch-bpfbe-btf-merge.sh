#!/usr/bin/env bash
. $(dirname $0)/common.inc

command -v clang >/dev/null || skip "clang is required"

# Big-endian BPF objects must merge .BTF/.BTF.ext the same way little-endian
# ones do, and the merged .BTF must be serialized big-endian. This is the
# BE counterpart of arch-bpf-btf-merge.sh: it feeds `-target bpfeb` inputs
# through the same `-r` merge and checks the observable consequences at the
# ELF/BTF level. The merge must serialize in the inputs' endianness (BE
# here), not default to little-endian, so the value-level DATASEC check below
# (which reads fields in the detected byte order) would fail on a wrongly-
# endian-merged blob.

cat <<'EOF' | clang -target bpfeb -g -c -o $t/a.o -xc -
struct xdp_md { unsigned int data; unsigned int data_end; };
__attribute__((section("xdp"), used))
int entry_a(struct xdp_md *ctx) { return ctx->data ? 2 : 1; }
int g1 = 1;
EOF

cat <<'EOF' | clang -target bpfeb -g -c -o $t/b.o -xc -
struct xdp_md { unsigned int data; unsigned int data_end; };
__attribute__((section("xdp"), used))
int entry_b(struct xdp_md *ctx) { return ctx->data_end ? 3 : 1; }
enum e2 { E2_A = 1LL << 40, E2_B = 1LL << 41 };
typedef enum e2 e2_td;
struct s2_bf { unsigned u : 2; unsigned v : 6; unsigned w; };
struct s2_bf s2_arr[3];
union u2 { int i; long long l; };
union u2 u2_td2;
double s2_f = 1.5;
struct fwd2;
struct fwd2 *s2_p = 0;
long long g2 = 2;
long long *gp = &g2;
EOF

btf_size() {
  readelf -SW "$1" 2>/dev/null | awk -v name="$2" '
    { for (i = 1; i <= NF; i++) if ($i == name) { print $(i + 4); exit } }
  '
}

# The merged object is a big-endian ELF.
./mold -r $t/a.o $t/b.o -o $t/ab.o
readelf -h $t/ab.o | grep -F 'Data:                              2'"'"'s complement, big endian'
readelf -SW $t/ab.o | grep -Fw .BTF
readelf -SW $t/ab.o | grep -Fw .BTF.ext

# The merge bakes the final offsets, so .rel.BTF/.rel.BTF.ext are dropped.
readelf -SW $t/ab.o | not grep -F " .rel.BTF "
readelf -SW $t/ab.o | not grep -F " .rel.BTF.ext "

# Merged .BTF is strictly smaller than the sum of the inputs' .BTF.
a=$(btf_size $t/a.o .BTF); b=$(btf_size $t/b.o .BTF); m=$(btf_size $t/ab.o .BTF)
[ -n "$a" ] && [ -n "$b" ] && [ -n "$m" ]
[ $((16#$m)) -lt $((16#$a + 16#$b)) ]

# Both inputs' symbols are present in the merged .BTF string table.
readelf -p .BTF $t/ab.o | grep -F entry_a
readelf -p .BTF $t/ab.o | grep -F entry_b

# The .BTF magic is 0xeb9f big-endian (0x9feb little-endian); the first byte
# must be 0xeb for a correctly BE-merged blob.
readelf -x .BTF $t/ab.o | grep -E '0x00000000 +eb9f'

# Value-level check: the baked DATASEC varinfo offsets and the BE endianness
# must both be correct. The python helper reads every field in the byte order
# detected from the BTF magic, so a little-endian-serialized merge would
# yield garbage offsets and fail the assertions.
command -v python3 >/dev/null || { echo "skip value check: python3 not found"; }
if command -v python3 >/dev/null; then
  python3 - "$t/ab.o" <<'PY'
import re, subprocess, sys
K_INT=1;K_PTR=2;K_ARRAY=3;K_STRUCT=4;K_UNION=5;K_ENUM=6;K_FWD=7;K_TYPEDEF=8
K_VOLATILE=9;K_CONST=10;K_RESTRICT=11;K_FUNC=12;K_FUNC_PROTO=13;K_VAR=14
K_DATASEC=15;K_FLOAT=16;K_DECL_TAG=17;K_TYPE_TAG=18;K_ENUM64=19
def type_size(kind, vlen):
    return 12 + {K_ARRAY: 12, K_STRUCT: 12*vlen, K_UNION: 12*vlen,
                 K_ENUM: 8*vlen, K_ENUM64: 12*vlen, K_FUNC_PROTO: 8*vlen,
                 K_DATASEC: 12*vlen, K_INT: 4, K_VAR: 4, K_DECL_TAG: 4}.get(kind, 0)
def raw(path, sec):
    out = subprocess.run(["readelf", "-x", sec, path],
                         capture_output=True, text=True).stdout
    h = ""
    for line in out.splitlines():
        if line.startswith("0x"):
            h += "".join(p for p in line.split()[1:] if re.fullmatch(r"[0-9a-f]{8}", p))
    return bytes.fromhex(h)
def u32(b, o, le): return int.from_bytes(b[o:o+4], "little" if le else "big")
def cstr(b, o):
    if o < 0 or o >= len(b): return ""
    e = b.find(0, o); return b[o:e if e >= 0 else len(b)].decode("utf-8", "replace")
path = sys.argv[1]
b = raw(path, ".BTF")
le = (b[0] == 0x9f)
assert not le, "merged .BTF is little-endian, expected big-endian"
hdr = u32(b, 4, le)
to = u32(b, 8, le) + hdr; tl = u32(b, 12, le)
so = u32(b, 16, le) + hdr; sl = u32(b, 20, le)
st = b[so:so+sl]
pos = to; end = to + tl; recs = []
while pos < end:
    info = u32(b, pos+4, le); kind = (info >> 24) & 0x7f; vlen = info & 0xffffff
    recs.append((pos, kind, vlen)); pos += type_size(kind, vlen)
assert pos == end, "type table walk did not consume exactly type_len"
nm = {i: cstr(st, u32(b, p, le)) for i, (p, k, v) in enumerate(recs, 1)}
datasecs = []
for i, (p, kind, v) in enumerate(recs, 1):
    if kind == K_DATASEC:
        size = u32(b, p+8, le)
        vs = [(nm.get(u32(b, p+12+j*12, le), "<id%d>" % u32(b, p+12+j*12, le)),
               u32(b, p+16+j*12, le)) for j in range(v)]
        datasecs.append((nm[i], size, vs))
for name, size, vs in datasecs:
    print("  DATASEC %s size=%d: %s" % (name, size, vs))
data = [d for d in datasecs if d[0] == ".data"]
bss = [d for d in datasecs if d[0] == ".bss"]
assert data, "no .data DATASEC in merged .BTF"
assert all(d[1] == 32 for d in data), ".data DATASEC size != 32: %s" % data
assert len(bss) == 1 and bss[0][1] == 40, ".bss DATASEC size != 40: %s" % bss
off = {}
for name, size, vs in datasecs:
    for vn, o in vs:
        assert vn not in off or off[vn] == o, "%s at %d and %d" % (vn, off.get(vn), o)
        off[vn] = o
expected = {"g1": 0, "s2_f": 8, "g2": 16, "gp": 24, "s2_p": 0, "s2_arr": 8, "u2_td2": 32}
for vn, want in expected.items():
    assert off.get(vn) == want, "%s: got %s want %d" % (vn, off.get(vn), want)
print("  BE DATASEC varinfo offsets and sizes are correct")
PY
fi
