#!/usr/bin/env bash
. $(dirname $0)/common.inc

# J takes the high bits of its destination from PC+4. At the last
# instruction in a 256 MiB region we can jump into the next region,
# but we can't jump back by even one instruction.
cat <<'END' | $CC $nonpic -c -o $t/a.o -xassembler -
  .section .caller,"ax"
  .set noreorder
  .globl __start
__start:
  j target
  nop
END

./mold -o $t/exe $t/a.o --section-start=.caller=0xffffffc --defsym=target=0x10000040
$OBJDUMP -d $t/exe | grep 'j.*10000040 <target>'

not ./mold -o $t/exe $t/a.o --section-start=.caller=0xffffffc --defsym=target=0xffffff8 |&
  grep 'R_MIPS_26.*out of range'
