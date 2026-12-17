#!/usr/bin/env bash
. $(dirname $0)/common.inc

# Tag_GNU_Power_ABI_FP specifies hard float with long double left
# unspecified (1), IBM long double (5) or IEEE long double (13).
for val in 1 5 13; do
  echo ".gnu_attribute 4, $val" | $CC -c -o $t/$val.o -xassembler -
done

./mold -r -o $t/a.o $t/1.o $t/5.o
./mold -r -o $t/b.o $t/5.o $t/1.o
readelf -A $t/a.o | grep 'IBM long double'
readelf -A $t/b.o | grep 'IBM long double'

not ./mold -r -o $t/c.o $t/5.o $t/13.o 2> $t/log
grep 'incompatible long double ABI' $t/log

# Older versions of mold concatenated the two sections verbatim.
for val in 1 5; do
  $OBJCOPY --dump-section .gnu.attributes=$t/$val.attr $t/$val.o
done
cat $t/1.attr $t/5.attr > $t/attrs
$OBJCOPY --update-section .gnu.attributes=$t/attrs $t/1.o $t/old.o
./mold -r -o $t/d.o $t/old.o
readelf -A $t/d.o | grep 'IBM long double'
