#!/usr/bin/env bash
. $(dirname $0)/common.inc

[[ $MACHINE = mips64* || $MACHINE = mipsn32* ]] || skip

# Each Octeon generation can run the code for the previous ones.
for cpu in octeon octeon+ octeon2 octeon3 xlr; do
  echo nop | $CC -march=$cpu -c -o $t/$cpu.o -xassembler -
done

./mold -r -o $t/out1.o $t/octeon.o $t/octeon2.o
readelf -h $t/out1.o | grep 'Flags:.* octeon2'
readelf -A $t/out1.o | grep 'ISA Extension: .*Octeon2'

./mold -r -o $t/out2.o $t/octeon3.o $t/octeon+.o $t/octeon.o
readelf -h $t/out2.o | grep 'Flags:.* octeon3'
readelf -A $t/out2.o | grep 'ISA Extension: .*Octeon3'

not ./mold -r -o $t/out3.o $t/octeon.o $t/xlr.o |&
  grep 'incompatible MIPS processor extensions'
