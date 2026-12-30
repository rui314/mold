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

# The binding must be the same with and without an intermediate -r link.
./mold -shared -o $t/ab.so $t/a.o $t/b.o
./mold -shared -o $t/ba.so $t/b.o $t/a.o
for so in $t/ab.so $t/ba.so; do
  readelf --dyn-syms -W $so | grep -E 'GLOBAL +DEFAULT +UND +foo$'
done
not ./mold -shared -z defs -o $t/c.so $t/b.o $t/a.o |& grep 'undefined symbol: foo'

# The only relocation is in the file with the weak reference. It still
# refers to the merged symbol, which has global binding.
echo '.globl foo' | $CC -c -o $t/d.o -x assembler -
./mold -r -o $t/bd.o $t/b.o $t/d.o
not ./mold -shared -z defs -o $t/bd.so $t/b.o $t/d.o |& grep 'undefined symbol: foo'
not ./mold -shared -z defs -o $t/bd.so $t/bd.o |& grep 'undefined symbol: foo'

echo 'extern _Thread_local int foo; int get() { return foo; }' |
  $CC -c -o $t/c.o -xc -

for mode in -r -shared; do
  not ./mold $mode -o $t/ac.o $t/a.o $t/c.o |& grep 'TLS attribute mismatch: foo'
  not ./mold $mode -o $t/ca.o $t/c.o $t/a.o |& grep 'TLS attribute mismatch: foo'
done
