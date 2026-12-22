#!/usr/bin/env bash
. $(dirname $0)/common.inc

# Both sections have 256-byte alignment, but _lo starts eight bytes
# into its section. The folded function must satisfy _hi's alignment.
cat <<'EOF' | $CC -c -xassembler -o $t/lo.o -
.subsections_via_symbols
.text
.p2align 8
.globl _main
_main:
  ret
.p2align 3
.private_extern _lo
_lo:
  nop
  ret
EOF

cat <<'EOF' | $CC -c -xassembler -o $t/hi.o -
.subsections_via_symbols
.text
.p2align 8
.private_extern _hi
_hi:
  nop
  ret
EOF

$CC --ld-path=$mold -o $t/exe $t/lo.o $t/hi.o -Wl,-deduplicate
nm $t/exe > $t/nm
lo=$(awk '$3 == "_lo" { print $1 }' $t/nm)
hi=$(awk '$3 == "_hi" { print $1 }' $t/nm)
[ -n "$hi" ]
[ "$lo" = "$hi" ]
[ $((0x$hi % 256)) = 0 ]
