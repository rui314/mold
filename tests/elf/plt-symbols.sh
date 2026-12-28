#!/usr/bin/env bash
. $(dirname $0)/common.inc

cat <<EOF | $CC -c -o $t/a.o -xc - -fPIC
void bar();
void foo() { bar(); }
EOF

$CC -B. -shared -o $t/b.so $t/a.o
if [[ $MACHINE = mips* ]]; then
  # A PIC call on MIPS uses a GOT entry directly.
  readelf -Ws $t/b.so | grep 'LOCAL.*bar\$got$'
else
  readelf -Ws $t/b.so | grep 'LOCAL.*bar\$plt$'
  readelf -Ws $t/b.so | grep -E ' [0-9]+ _PROCEDURE_LINKAGE_TABLE_$'
fi

# glibc checks that ld.so has no undefined symbols, even if it has no PLT.
echo 'int x;' | $CC -c -o $t/c.o -xc -
./mold -shared -o $t/d.so $t/c.o
readelf -Ws $t/d.so | grep -E ' 0+ +0 .* ABS _PROCEDURE_LINKAGE_TABLE_$'
