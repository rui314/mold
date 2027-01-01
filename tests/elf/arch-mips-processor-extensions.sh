#!/usr/bin/env bash
. $(dirname $0)/common.inc

for cpu in octeon octeon+ octeon2 gs464 gs464e vr4100 vr4111 vr4120 mips3 mips4 mips64r2 xlr; do
  echo nop | $GCC -c -march=$cpu -o $t/$cpu.o -xassembler -
done

# Only .MIPS.abiflags distinguishes Octeon+ from Octeon.
./mold -r -o $t/plus.o $t/octeon.o $t/octeon+.o
readelf -WA $t/plus.o | grep 'ISA Extension: .*OcteonP'

# The newer processor may be specified only in e_flags.
$OBJCOPY -R .MIPS.abiflags $t/octeon2.o $t/old.o
./mold -shared -o $t/out $t/old.o $t/plus.o
readelf -Wh $t/out | grep 'Flags: .*octeon2'
readelf -WA $t/out | grep 'ISA Extension: .*Octeon2'

./mold -r -o $t/out $t/gs464.o $t/gs464e.o
readelf -Wh $t/out | grep 'Flags: .*gs464e'

# VR4111 extends VR4100, which in turn extends MIPS III.
./mold -r -o $t/out $t/vr4111.o $t/mips3.o $t/vr4100.o
readelf -Wh $t/out | grep 'Flags: .*4111, .*mips3'

# These pairs each have a common ancestor, but neither ISA includes the other.
not ./mold -r -o $t/bad $t/vr4111.o $t/vr4120.o |& grep 'incompatible MIPS ISA'
not ./mold -r -o $t/bad $t/vr4100.o $t/mips4.o |& grep 'incompatible MIPS ISA'
not ./mold -r -o $t/bad $t/mips64r2.o $t/xlr.o |& grep 'incompatible MIPS ISA'

# MIPS64 includes both MIPS IV and MIPS32, even if it comes last.
if [[ $MACHINE = mips || $MACHINE = mipsel ]]; then
  echo nop | $GCC -c -mips32 -o $t/mips32.o -xassembler -
  echo nop | $GCC -c -mips64 -o $t/mips64.o -xassembler -
  not ./mold -r -o $t/bad $t/mips4.o $t/mips32.o |& grep 'incompatible MIPS ISA'
  ./mold -r -o $t/out $t/mips4.o $t/mips32.o $t/mips64.o
  readelf -Wh $t/out | grep 'Flags: .*mips64'
fi
