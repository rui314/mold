#!/usr/bin/env bash
. $(dirname $0)/common.inc

cat <<EOF | $CC -o $t/a.o -c -xc -fPIC -
static int x;
int *p[] = { &x, &x };
extern int y;
int *q = &y;
EOF

$CC -B. -shared -o $t/b.so $t/a.o
# MIPS uses REL32 with a zero symbol index for base relocations.
if [[ $MACHINE = mips* ]]; then
  readelf -Wr $t/b.so | grep R_MIPS_REL32
  readelf -Wd $t/b.so | not grep RELCOUNT
  exit 0
fi

count=$(readelf -W --relocs $t/b.so | grep -Ec 'R_[A-Z0-9_]+_RELATIVE')
readelf -W --dynamic $t/b.so | grep -E "\(REL(A)?COUNT\) +$count\$"
