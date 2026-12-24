#!/bin/bash
source "$(dirname "$0")"/common.inc

# A chained-fixups image lists its imports in a table the bind words
# index: one entry per symbol and table addend (8 fits in either
# format's bind word, 0x40000 in neither). Each import names itself in a pool after a leading
# NUL, padded to 8 - 8 zero bytes for no imports at all.
cat <<EOF | $CC -o $t/a.o -c -xassembler -
.data
.p2align 3
.globl _a0
_a0: .quad _free
.globl _a1
_a1: .quad _puts, _abort, _strlen
.globl _a2
_a2: .quad _free + 0x40000, _free + 0x40000, _free + 8
.subsections_via_symbols
EOF
cat <<EOF | $CC -o $t/main.o -c -xc -
// The .quad directives above hold plain addresses. Take the addresses
// of the same symbols without forming signed function pointers.
extern char free_addr[] __asm__("_free");
extern char puts_addr[] __asm__("_puts");
extern char abort_addr[] __asm__("_abort");
extern char strlen_addr[] __asm__("_strlen");
extern char *a0, *a1[3], *a2[3];
int main() {
  return !(a0 == free_addr && a1[0] == puts_addr && a1[1] == abort_addr &&
           a1[2] == strlen_addr && a2[0] == free_addr + 0x40000 &&
           a2[1] == free_addr + 0x40000 && a2[2] == free_addr + 8);
}
EOF

$CC --ld-path=$mold -o $t/exe $t/main.o $t/a.o -mmacosx-version-min=13.0
$RUN $t/exe
dyld_info -fixup_chain_header $t/exe | sed -n '/targets:/,$p' | \
  awk '$1 == "symbol" { print $2 }' | sort | tr '\n' ' ' > $t/targets
[ "$(cat $t/targets)" = '_abort _free _free _puts _strlen ' ]

echo 'int main() { return 0; }' | $CC -o $t/empty.o -c -xc -
$CC --ld-path=$mold -o $t/exe3 $t/empty.o -mmacosx-version-min=13.0
$RUN $t/exe3
symoff=$(dyld_info -fixup_chain_header $t/exe3 | awk '$1 == "symbols_offset" { print $2 }')
size=$(otool -l $t/exe3 | grep -A3 LC_DYLD_CHAINED_FIXUPS | awk '$1 == "datasize" { print $2 }')
[ $((size - symoff)) = 8 ]
