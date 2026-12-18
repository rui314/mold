#!/usr/bin/env bash
. $(dirname $0)/common.inc

echo '__attribute__((section(".keep"), retain)) int kept = 1;' |
  $CC -c -o $t/a.o -xc -

# Older compilers ignore the retain attribute.
readelf -SW $t/a.o | grep -E '\.keep .*WAR' || skip

cat <<EOF | $CC -c -o $t/b.o -xc -
__attribute__((section(".keep"))) int unused = 2;
int main() {}
EOF

# Only the first .keep section should survive the final link.
./mold -r -o $t/c.o $t/a.o $t/b.o
$CC -B. -Wl,--gc-sections -o $t/exe $t/c.o
nm $t/exe > $t/log
grep -w kept $t/log
not grep -w unused $t/log
