#!/usr/bin/env bash
. $(dirname $0)/common.inc

command -v clang >/dev/null || skip "clang is required"

# Combining BPF objects with -r must produce a valid merged .BTF/.BTF.ext
# pair that libbpf (and bpftool) can consume. libbpf's own linker is the
# reference model: it bakes the final offsets into the metadata and drops
# the .rel.BTF/.rel.BTF.ext sections, because libbpf's loader ignores those
# relocations entirely. This test checks the observable consequences of
# that merge at the ELF level, without requiring a kernel.

# Both inputs carry a full .BTF. The merge concatenates the two type tables
# and string tables into one self-contained .BTF (no dedup: identical types
# appear once per input, which is still valid BTF), and replaces the two
# input BTF headers with a single header. So the merged .BTF must be
# strictly smaller than the sum of the two inputs' .BTF sections.
cat <<'EOF' | clang -target bpf -g -c -o $t/a.o -xc -
struct xdp_md { unsigned int data; unsigned int data_end; };
__attribute__((section("xdp"), used))
int entry_a(struct xdp_md *ctx) { return ctx->data ? 2 : 1; }
int g1 = 1;
EOF

cat <<'EOF' | clang -target bpf -g -c -o $t/b.o -xc -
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
  # readelf -SW pads the section-number column (e.g. "[ 5]" vs "[13]"), so
  # the size column shifts with the index's digit count. Anchor on the
  # section-name field and take the field four positions after it:
  # name, type, address, off, size.
  readelf -SW "$1" 2>/dev/null | awk -v name="$2" '
    { for (i = 1; i <= NF; i++) if ($i == name) { print $(i + 4); exit } }
  '
}

# --- merged: a.o + b.o ---
./mold -r $t/a.o $t/b.o -o $t/ab.o

# The merged object carries .BTF and .BTF.ext.
readelf -SW $t/ab.o | grep -Fw .BTF
readelf -SW $t/ab.o | grep -Fw .BTF.ext

# The merge bakes the final offsets, so the .rel.BTF and .rel.BTF.ext
# sections are dropped (an empty rel section is not emitted).
readelf -SW $t/ab.o | not grep -F " .rel.BTF "
readelf -SW $t/ab.o | not grep -F " .rel.BTF.ext "

# The merge concatenates the inputs' .BTF into one and drops one of the two
# BTF headers, so the merged .BTF is strictly smaller than the sum of the
# two inputs' .BTF sections. (No dedup: shared types are kept once per
# input; the savings come from the single merged header.)
a=$(btf_size $t/a.o .BTF); b=$(btf_size $t/b.o .BTF); m=$(btf_size $t/ab.o .BTF)
[ -n "$a" ] && [ -n "$b" ] && [ -n "$m" ]
[ $((16#$m)) -lt $((16#$a + 16#$b)) ]

# Both inputs' symbols are present in the merged .BTF string table.
readelf -p .BTF $t/ab.o | grep -F entry_a
readelf -p .BTF $t/ab.o | grep -F entry_b

# The merge is order-independent: b.o + a.o produces the same-sized .BTF
# and .BTF.ext as a.o + b.o.
./mold -r $t/b.o $t/a.o -o $t/ba.o
[ "$(btf_size $t/ab.o .BTF)" = "$(btf_size $t/ba.o .BTF)" ]
[ "$(btf_size $t/ab.o .BTF.ext)" = "$(btf_size $t/ba.o .BTF.ext)" ]

# --- single input: behavior unchanged ---
# A single-input -r link does not run the merge, so its .BTF is byte-
# identical to the input and its .rel.BTF/.rel.BTF.ext are preserved for
# the normal relocation path.
./mold -r $t/a.o -o $t/s.o
[ "$(btf_size $t/s.o .BTF)" = "$(btf_size $t/a.o .BTF)" ]
readelf -SW $t/s.o | grep -F " .rel.BTF "
readelf -SW $t/s.o | grep -F " .rel.BTF.ext "

# --- value-level check: the baked DATASEC varinfo offsets must be correct ---
# A parseable .BTF is not enough. The merge must bake each variable's final
# in-section offset (the section's merged base offset plus the variable's
# offset within its input section, taken from the input symtab's st_value)
# and the DATASEC's size to the merged section's size. Without this the
# kernel rejects the BTF (btf_datasec_check_meta rejects size 0 and
# varinfo offsets that fall outside the section size), so the check is at
# the value level, matching what libbpf's own linker bakes.
#
# clang emits a varinfo offset of 0 for globals in non-SHF_GNU_RETAIN
# sections, so the only source of the per-variable in-section offset is the
# ELF symtab; a merge that naively adds the (zero) BTF offset loses every
# offset except the first variable of a section.
#
# Expected for this fixture (a.o = one .data var g1; b.o = .data {s2_f, g2,
# gp} and .bss {s2_p, s2_arr[3], u2_td2}). The global pointer `gp = &g2`
# puts a relocation (R_BPF_64_ABS64) in b.o's .data, so the merge must still
# bake that section's base offset even though it carries a relocation table:
#   .data size=32: g1@0, s2_f@8, g2@16, gp@24
#   .bss  size=40: s2_p@0, s2_arr@8, u2_td2@32
command -v python3 >/dev/null || { echo "skip value check: python3 not found"; }

if command -v python3 >/dev/null; then
  python3 - "$t/ab.o" <<'PY'
import re, subprocess, sys
# BTF type kinds (from include/uapi/linux/btf.h, mirrored in src/target/btf.rs).
K_INT=1;K_PTR=2;K_ARRAY=3;K_STRUCT=4;K_UNION=5;K_ENUM=6;K_FWD=7;K_TYPEDEF=8
K_VOLATILE=9;K_CONST=10;K_RESTRICT=11;K_FUNC=12;K_FUNC_PROTO=13;K_VAR=14
K_DATASEC=15;K_FLOAT=16;K_DECL_TAG=17;K_TYPE_TAG=18;K_ENUM64=19
def type_size(kind, vlen):
    # Mirrors mold's type_size (12-byte base + kind-specific extra).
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
# BTF magic is 0x9feb (little-endian) or 0xeb9f (big-endian); byte 2 is the
# version (always 1) and says nothing about endianness.
le = (b[0] == 0x9f)
hdr = u32(b, 4, le)
to = u32(b, 8, le) + hdr; tl = u32(b, 12, le)
so = u32(b, 16, le) + hdr; sl = u32(b, 20, le)
st = b[so:so+sl]
# Walk the type table; a record's type ID is its 1-based index, not a field.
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
        # btf_var_secinfo {type, offset, size}; type is a type ID -> VAR name.
        vs = [(nm.get(u32(b, p+12+j*12, le), "<id%d>" % u32(b, p+12+j*12, le)),
               u32(b, p+16+j*12, le)) for j in range(v)]
        datasecs.append((nm[i], size, vs))
for name, size, vs in datasecs:
    print("  DATASEC %s size=%d: %s" % (name, size, vs))
# Every DATASEC naming .data is the merged .data (size 32); the single .bss
# is size 40.
data = [d for d in datasecs if d[0] == ".data"]
bss = [d for d in datasecs if d[0] == ".bss"]
assert data, "no .data DATASEC in merged .BTF"
assert all(d[1] == 32 for d in data), ".data DATASEC size != 32: %s" % data
assert len(bss) == 1 and bss[0][1] == 40, ".bss DATASEC size != 40: %s" % bss
# A variable must have one consistent offset across all DATASECs.
off = {}
for name, size, vs in datasecs:
    for vn, o in vs:
        assert vn not in off or off[vn] == o, "%s at %d and %d" % (vn, off.get(vn), o)
        off[vn] = o
expected = {"g1": 0, "s2_f": 8, "g2": 16, "gp": 24, "s2_p": 0, "s2_arr": 8, "u2_td2": 32}
for vn, want in expected.items():
    assert off.get(vn) == want, "%s: got %s want %d" % (vn, off.get(vn), want)
print("  DATASEC varinfo offsets and sizes are correct")
PY
fi
