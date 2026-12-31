#!/usr/bin/env bash
. $(dirname $0)/common.inc

# Non-PIC functions compiled with -mno-shared load $gp from
# __gnu_local_gp. With a single GOT it is the same address as _gp.
cat <<'END' | $CC -o $t/a.o -c -xassembler - -fno-pic -fno-pie
  .abicalls
  .option pic0
  .set noreorder
  .globl main
main:
  lui $2, %hi(__gnu_local_gp)
  addiu $2, $2, %lo(__gnu_local_gp)
  lui $3, %hi(_gp)
  addiu $3, $3, %lo(_gp)
  jr $31
  xor $2, $2, $3
END

$CC -B. -no-pie -o $t/exe $t/a.o
$QEMU $t/exe
