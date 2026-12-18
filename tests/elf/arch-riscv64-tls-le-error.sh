#!/usr/bin/env bash
. $(dirname $0)/common.inc

cat <<'EOF' | $CC -c -o $t/a.o -xassembler -
  lw a0, %tprel_lo(foo)(tp)
  sw a0, %tprel_lo(foo)(tp)
  add a0, a0, tp, %tprel_add(foo)
.section .tdata,"awT"
foo: .word 42
EOF

not ./mold -shared -o $t/a.so $t/a.o 2> $t/log
grep R_RISCV_TPREL_LO12_I $t/log
grep R_RISCV_TPREL_LO12_S $t/log
grep R_RISCV_TPREL_ADD $t/log
