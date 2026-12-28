#!/usr/bin/env bash
. $(dirname $0)/common.inc

# Each layer spans more than one ICF block. The three different return
# values at the leaves must distinguish callers several blocks away.
awk 'BEGIN {
  for (i = 0; i < 67; i++)
    printf "int f0_%d(void) { return %d; }\n", i, i%3
  for (n = 1; n <= 8; n++)
    for (i = 0; i < 67; i++)
      printf "int f%d_%d(void) { return f%d_%d(); }\n", n, i, n-1, i
  print "int main(void) {"
  for (i = 0; i < 67; i++)
    printf "  if (f8_%d() != %d) return 1;\n", i, i%3
  print "  return 0; }"
}' | $CC -ffunction-sections -O0 -c -xc - -o $t/a.o

$CC -B. -o $t/exe $t/a.o -Wl,--icf=all
$QEMU $t/exe
nm $t/exe > $t/nm
[ "$(awk '/ f8_[0-9]+$/ {print $1}' $t/nm | sort -u | wc -l)" -eq 3 ]
