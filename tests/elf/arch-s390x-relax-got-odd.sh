#!/usr/bin/env bash
. $(dirname $0)/common.inc

# LARL can't compute an odd address, so we can't relax a GOT load of a
# symbol at an odd address. One of foo and bar is at an odd address.
cat <<EOF | $CC -o $t/a.o -c -fPIC -xc -
__attribute__((aligned(1))) char foo = 3;
__attribute__((aligned(1))) char bar = 5;
EOF

cat <<EOF | $CC -o $t/b.o -c -fPIC -O2 -xc -
#include <stdio.h>
extern __attribute__((aligned(1))) char foo;
extern __attribute__((aligned(1))) char bar;
int main() { printf("%d %d %d\n", foo, bar, ((long)&foo ^ (long)&bar) & 1); }
EOF

readelf -rW $t/b.o | grep 'R_390_GOTENT .* foo'
readelf -rW $t/b.o | grep 'R_390_GOTENT .* bar'

$CC -B. -o $t/exe $t/a.o $t/b.o
$QEMU $t/exe | grep '^3 5 1$'
