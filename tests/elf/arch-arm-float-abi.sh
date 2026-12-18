#!/usr/bin/env bash
. $(dirname $0)/common.inc

for abi in hard soft softfp; do
  echo "float $abi(float x) { return x; }" |
    $CC -mfpu=vfp -mfloat-abi=$abi -c -o $t/$abi.o -xc -
done

not ./mold -e hard -o $t/exe $t/hard.o $t/soft.o 2> $t/log
grep 'incompatible floating-point ABI' $t/log

not ./mold -r -o $t/a.o $t/softfp.o $t/hard.o 2> $t/log
grep 'incompatible floating-point ABI' $t/log

./mold -r -o $t/b.o $t/soft.o $t/softfp.o

echo '.text' | $CC -c -o $t/asm.o -xassembler -
cat <<EOF | $CC -c -o $t/both.o -xassembler -
.eabi_attribute 23, 3
.eabi_attribute 28, 3
EOF

./mold -r -o $t/c.o $t/asm.o $t/hard.o $t/both.o
