#!/usr/bin/env bash
. $(dirname $0)/common.inc

echo 'extern int foo; int *p = &foo;' |
  $CC -c -o $t/a.o -xc -
echo 'extern int foo __attribute__((weak)); int *q = &foo;' |
  $CC -c -o $t/b.o -xc -

./mold -r -o $t/ab.o $t/a.o $t/b.o
./mold -r -o $t/ba.o $t/b.o $t/a.o
for obj in $t/ab.o $t/ba.o; do
  readelf -sW $obj | grep -E 'GLOBAL +DEFAULT +UND +foo$'
done

echo 'extern _Thread_local int foo; int get() { return foo; }' |
  $CC -c -o $t/c.o -xc -

not ./mold -r -o $t/ac.o $t/a.o $t/c.o |& grep 'TLS attribute mismatch: foo'
not ./mold -r -o $t/ca.o $t/c.o $t/a.o |& grep 'TLS attribute mismatch: foo'
