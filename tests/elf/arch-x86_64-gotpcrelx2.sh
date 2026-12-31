#!/usr/bin/env bash
. $(dirname $0)/common.inc

# We always relax GOTPCRELX against a symbol defined in the output, so the
# symbol doesn't need a GOT entry.
cat <<EOF | $CC -o $t/a.o -c -fPIC -fno-plt -Wa,-mrelax-relocations=yes -xc -
extern int foo;
void print(int x);
int main() { print(foo); }
EOF

readelf -rW $t/a.o | grep 'GOTPCRELX .* foo'
readelf -rW $t/a.o | grep 'GOTPCRELX .* print'

cat <<EOF | $CC -o $t/b.o -c -fPIC -xc -
#include <stdio.h>
int foo = 42;
void print(int x) { printf("%d\n", x); }
EOF

for flags in -no-pie -pie; do
  $CC -B. $flags -o $t/exe1 $t/a.o $t/b.o
  $QEMU $t/exe1 | grep '^42$'
  readelf -sW $t/exe1 > $t/log1
  not grep -F 'foo$got' $t/log1
  not grep -F 'print$got' $t/log1

  $CC -B. $flags -o $t/exe2 $t/a.o $t/b.o -Wl,--no-relax
  $QEMU $t/exe2 | grep '^42$'
  readelf -sW $t/exe2 > $t/log2
  grep -F 'foo$got' $t/log2
  grep -F 'print$got' $t/log2
done

# An imported symbol still needs one.
$CC -B. -shared -o $t/c.so $t/b.o
$CC -B. -o $t/exe3 $t/a.o $t/c.so
$QEMU $t/exe3 | grep '^42$'
readelf -sW $t/exe3 | grep -F 'print$got'
