#!/usr/bin/env bash
. $(dirname $0)/common.inc

case $MACHINE in
mips | mipsel) isa=mips32 reginfo=.reginfo ;;
mipsn32 | mipsn32el) isa=mips64 reginfo=.reginfo ;;
mips64 | mips64el) isa=mips64 reginfo=.MIPS.options ;;
*) skip ;;
esac

echo 'addu $2, $2, $2' | $CC -o $t/a.o -c -xassembler - -$isa -mhard-float
echo 'addu $3, $3, $3' | $CC -o $t/b.o -c -xassembler - -${isa}r2 -mhard-float
echo nop | $CC -o $t/c.o -c -xassembler - -${isa}r2 -msoft-float

for opt in -r -shared; do
  ./mold $opt -o $t/out $t/a.o $t/b.o
  readelf -Wh $t/out | grep "Flags: .*${isa}r2"
  readelf -WA $t/out | grep -i "ISA: ${isa}r2"
  readelf -WS $t/out | grep 'MIPS_ABIFLAGS .* 000018 '

  # The merged register mask must contain bits 2 and 3.
  readelf -x $reginfo $t/out | grep -E ' (0000000c|0c000000) '

  not ./mold $opt -o $t/bad $t/a.o $t/c.o 2> $t/log
  grep 'incompatible floating-point ABI' $t/log
done

readelf -Wl $t/out | grep ABIFLAGS

# N32 and O32 both use ELFCLASS32, but they are incompatible.
case $MACHINE in
mipsn32*) echo nop | $CC -c -mips32r2 -mabi=32 -o $t/d.o -xassembler - ;;
*) echo nop | $CC -c -mips64r2 -mabi=n32 -o $t/d.o -xassembler - ;;
esac
not ./mold -r -o $t/bad $t/a.o $t/d.o |& grep 'incompatible'
