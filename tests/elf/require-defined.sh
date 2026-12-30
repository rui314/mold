#!/usr/bin/env bash
. $(dirname $0)/common.inc

cat <<EOF | $CC -o $t/a.o -c -xc -
void foobar() {}
EOF

rm -f $t/b.a
ar rcs $t/b.a $t/a.o

cat <<EOF | $CC -o $t/c.o -c -xc -
int main() {}
EOF

$CC -B. -o $t/exe $t/c.o $t/b.a
readelf --symbols $t/exe | not grep foobar

$CC -B. -o $t/exe $t/c.o $t/b.a -Wl,-require-defined,foobar
readelf --symbols $t/exe | grep foobar

not $CC -B. -o $t/exe $t/c.o $t/b.a -Wl,-require-defined,xyz |&
  grep 'undefined symbol: xyz'

# An undefined weak reference has an owner but no definition.
echo 'extern int var __attribute__((weak)); int *p = &var;' |
  $CC -fPIC -c -o $t/d.o -xc -

for mode in -r -shared; do
  not ./mold $mode --require-defined=var -o $t/out $t/d.o |&
    grep 'require-defined: undefined symbol: var'
done
