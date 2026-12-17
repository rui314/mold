#!/usr/bin/env bash
. $(dirname $0)/common.inc

cat <<EOF | $CC -o $t/a.o -c -xc -fPIC -
#include <stdio.h>

int data_var = 1;
extern char sym[];

int main() {
  printf("sym: %p\n", sym);
  return 0;
}
EOF

echo 'PROVIDE_HIDDEN(sym = ADDR(.nonexistent));' > $t/s1.ld
not $CC -B. -o $t/exe $t/a.o -T $t/s1.ld 2>&1 |
  grep "ADDR() referenced non-existent section: .nonexistent"

# .copyrel exists prior to compute_section_headers() and is dropped when empty
echo 'PROVIDE_HIDDEN(sym = ADDR(.copyrel));' > $t/s2.ld
not $CC -B. -o $t/exe $t/a.o -T $t/s2.ld 2>&1 |
  grep "ADDR() referenced non-existent section: .copyrel"
./mold -shared --noinhibit-exec -o $t/b.so $t/a.o -T $t/s2.ld 2>&1 |
  grep "ADDR() referenced non-existent section: .copyrel"

echo 'PROVIDE_HIDDEN(sym = ADDR(.text) + ADDR(.data));' > $t/s3.ld
not $CC -B. -o $t/exe $t/a.o -T $t/s3.ld 2>&1 |
  grep "invalid addition of two section-relative values: .text and .data"

echo 'PROVIDE_HIDDEN(sym = 0x1000 - ADDR(.text));' > $t/s4.ld
not $CC -B. -o $t/exe $t/a.o -T $t/s4.ld 2>&1 |
  grep "invalid subtraction of section-relative value: .text"

echo 'PROVIDE_HIDDEN(sym = 0x+10);' > $t/s5.ld
not $CC -B. -o $t/exe $t/a.o -T $t/s5.ld 2>&1 |
  grep "malformed expression"

for op in PROVIDE PROVIDE_HIDDEN; do
  echo "$op(sym = ADDR(.text));" > $t/s6.ld
  not ./mold -r -o $t/b.o $t/a.o -T $t/s6.ld 2>&1 | grep 'not supported with -r'
done
