#!/usr/bin/env bash
. $(dirname $0)/common.inc

cat <<'EOF' | $CC -c -o $t/a.o -xassembler -
  add x0, x0, #:tprel_hi12:foo
  movz x1, #:tprel_g1:foo
  movk x1, #:tprel_g0_nc:foo
.section .tdata,"awT"
foo: .word 42
EOF

not ./mold -shared -o $t/a.so $t/a.o 2> $t/log
grep R_AARCH64_TLSLE_ADD_TPREL_HI12 $t/log
grep R_AARCH64_TLSLE_MOVW_TPREL_G1 $t/log
grep R_AARCH64_TLSLE_MOVW_TPREL_G0_NC $t/log
