#!/usr/bin/env bash
. $(dirname $0)/common.inc

echo nop | $CC -mabi=lp64d -c -o $t/d.o -xassembler -
echo nop | $CC -mabi=lp64s -c -o $t/s.o -xassembler -

# objcopy creates a data-only object with e_flags == 0.
echo foo > $t/data
$OBJCOPY -I binary -O elf64-loongarch -B loongarch $t/data $t/data.o

for opt in -shared -r; do
  ./mold $opt -o $t/out $t/data.o $t/d.o
  readelf -h $t/out | grep -E 'Flags: +0x43'

  ./mold $opt -o $t/out $t/s.o
  readelf -h $t/out | grep -E 'Flags: +0x41'
done

for opt in -shared -r --oformat=binary; do
  not ./mold $opt -o $t/out $t/d.o $t/s.o 2> $t/log
  grep 'incompatible floating-point ABI' $t/log
done

# Clear the object ABI version in e_flags to simulate an ABI v0 object.
printf '\003' | dd of=$t/d.o bs=1 seek=48 conv=notrunc
not ./mold -r -o $t/out $t/d.o 2> $t/log
grep 'unsupported LoongArch object ABI version' $t/log
