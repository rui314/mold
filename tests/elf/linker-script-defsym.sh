#!/usr/bin/env bash
. $(dirname $0)/common.inc

cat <<EOF | $CC -o $t/a.o -c -xc -
int foo() { return 42; }
EOF

cat <<EOF > $t/script
bar = foo;
EOF

$CC -B. -o $t/b.so -shared $t/script $t/a.o
readelf -sW $t/b.so | grep 'FUNC .* bar'

cat <<EOF | $CC -o $t/c.o -c -xc -
#include <stdio.h>
int bar();
int main() {
  printf("%d\n", bar());
  return 0;
}
EOF

$CC -B. -o $t/exe $t/c.o $t/b.so
$QEMU $t/exe | grep 42

# An alias pulls its target out of an archive and keeps it live under GC.
ar rcs $t/a.a $t/a.o
$CC -B. -Wl,--gc-sections -o $t/exe $t/c.o $t/script $t/a.a
$QEMU $t/exe | grep 42
