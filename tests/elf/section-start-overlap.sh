#!/usr/bin/env bash
. $(dirname $0)/common.inc

cat <<EOF | $CC -c -o $t/a.o -xassembler -
.section .rodata,"a"
.space 0x2000
.text
.globl _start
_start:
.byte 0
.section .tbss,"awT",%nobits
.space 0x100
.data
.byte 1
EOF

# -Ttext places .text in the middle of .rodata.
not ./mold -o $t/exe1 $t/a.o --section-start=.rodata=0x400000 -Ttext=0x401000 |&
  grep -E '\.rodata.*overlaps.*\.text'

# .tbss can overlap the sections that follow it.
./mold -o $t/exe2 $t/a.o --section-start=.rodata=0x400000 -Ttext=0x800000
