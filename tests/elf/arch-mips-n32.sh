#!/usr/bin/env bash
. $(dirname $0)/common.inc

case $MACHINE in
mipsn32) format=elf32-ntradbigmips ;;
mipsn32el) format=elf32-ntradlittlemips ;;
*) skip ;;
esac

# Only the middle word has a standalone absolute relocation. The other
# two expressions negate a pointer and widen a pointer, respectively.
cat <<'EOF' | $GCC -c -o $t/a.o -xassembler -
.macro emit_values
  .reloc ., R_MIPS_32, values+4
  .reloc ., R_MIPS_SUB
  .reloc ., R_MIPS_32
  .word 0
  .word values+4
  .reloc ., R_MIPS_32, values+8
  .reloc ., R_MIPS_64
  .dword 0
.endm

.section .values,"aw"
.balign 8
.globl values
values:
  emit_values

.section .debug_values,""
  emit_values
EOF

echo "OUTPUT_FORMAT($format) INPUT($t/a.o)" > $t/a.script
./mold -r -o $t/b.o $t/a.script
readelf -Wh $t/b.o | grep 'Flags: .*abi2'

cat <<'EOF' | $CC -B. -no-pie -Wl,--emit-relocs -o $t/exe $t/b.o -xc -
extern struct {
  unsigned neg;
  unsigned ptr;
  unsigned long long wide;
} values;

int main() {
  unsigned addr = (unsigned)&values;
  return values.neg != -(addr + 4) || values.ptr != addr + 4 ||
         values.wide != addr + 8;
}
EOF
$QEMU $t/exe

# A consumer of the output must see all six operations in input order.
for file in $t/a.o $t/b.o $t/exe; do
  readelf -Wr $file | sed -n '/\.rela\.values/,/^$/p' | awk '/R_MIPS_/ {print $3}' > $file.ops
done
diff -u $t/a.o.ops $t/b.o.ops
diff -u $t/a.o.ops $t/exe.ops

# Non-allocated sections use a separate relocation pass.
$OBJCOPY --dump-section .values=$t/data --dump-section .debug_values=$t/debug $t/exe $t/copy
cmp $t/data $t/debug
