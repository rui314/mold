#!/usr/bin/env bash
. $(dirname $0)/common.inc

cat <<EOF | $CC -o $t/a.o -c -xc -fPIC -
static int x;
int *p[] = { &x, &x };
extern int y;
int *q = &y;
EOF

$CC -B. -shared -o $t/b.so $t/a.o
count=$(readelf -W --relocs $t/b.so | grep -Ec 'R_[A-Z0-9_]+_RELATIVE')
readelf -W --dynamic $t/b.so | grep -Eq "\(REL(A)?COUNT\) +$count\$"
