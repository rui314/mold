#!/usr/bin/env bash
. $(dirname $0)/common.inc

case $MACHINE in
  ppc* | m68k | sparc64) tag=4 ;;
  s390x) tag=8 ;;
  *) skip ;;
esac

for val in 1 2; do
  echo ".gnu_attribute $tag, $val" | $CC -c -o $t/$val.o -xassembler -
done

# Emit a single attribute record even if several files contain it.
for opt in -shared -r; do
  ./mold $opt -o $t/out $t/1.o $t/1.o
  readelf -A $t/out > $t/log 2>&1
  [ "$(grep -c Tag_GNU_ $t/log)" = 1 ]
  not grep -Fi error $t/log
done

# SPARC hardware capabilities are additive. The other tags specify ABIs.
if [ "$MACHINE" = sparc64 ]; then
  ./mold -r -o $t/out $t/1.o $t/2.o
  readelf -A $t/out | grep -F 'mul32|div32'
else
  not ./mold -r -o $t/out $t/1.o $t/2.o 2> $t/log
  grep -E 'incompatible .* ABI' $t/log
fi
