#!/usr/bin/env bash
. $(dirname $0)/common.inc

[[ $MACHINE = mips || $MACHINE = mipsel ]] || skip

# Both HI16 relocations share one LO16. Moving .Lx from offset 0x10
# to 0x8000 makes the low half negative, carrying into both high halves.
echo '.data; .space 0x7ff0' | $CC -o $t/a.o -c -xassembler -

cat <<'EOF' | $CC -o $t/b.o -c -xassembler -
  .data
  .space 16
.Lx:
  .word 0

  .text
  .globl foo
foo:
  lui $2, %hi(.Lx)
  lui $3, %hi(.Lx)
  addiu $2, $2, %lo(.Lx)
EOF

./mold -r -o $t/c.o $t/a.o $t/b.o
for objs in "$t/a.o $t/b.o" "$t/c.o"; do
  ./mold -o $t/exe -e foo -Tdata=0x500000 $objs
  $OBJDUMP -d $t/exe > $t/log
  grep 'lui.*v0,0x51' $t/log
  grep 'lui.*v1,0x51' $t/log
  grep 'addiu.*-32768' $t/log
done

# The two instructions that form each address need not be adjacent.
# The assembler puts the matching HI16 and LO16 together in the
# relocation table. Both must follow the string when it moves.
cat <<'EOF' | $CC -o $t/d.o -c -xassembler - -fno-pic -fno-pie
  .section .rodata.str1.1,"aMS",@progbits,1
  .space 0x8000
  .asciz "A"
  .asciz "B"
  .text
  .set noreorder
  .globl main
main:
  lui $2, %hi(.rodata.str1.1+0x8000)
  lui $3, %hi(.rodata.str1.1+0x8002)
  lbu $3, %lo(.rodata.str1.1+0x8002)($3)
  lbu $2, %lo(.rodata.str1.1+0x8000)($2)
  subu $2, $3, $2
  jr $31
  addiu $2, $2, -1
EOF

$CC -B. -no-pie -o $t/exe $t/d.o -Wl,--gc-sections
$QEMU $t/exe
