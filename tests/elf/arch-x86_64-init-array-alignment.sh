#!/usr/bin/env bash
. $(dirname $0)/common.inc

# The first 10000 sections contain 10001 pointers. The next pointer
# brings the offset to a multiple of 16, as the last section requires.
# Aligning the entire second group to 16 would insert null pointers.
awk 'BEGIN {
  for (i = 1; i <= 10002; i++) {
    printf ".section .init_array.%d,\"aw\",@init_array\n", i + 1000
    print (i == 10002 ? ".p2align 4" : ".p2align 3")
    print ".quad inc"
    if (i == 1)
      print ".quad inc"
  }
}' | $CC -c -o $t/a.o -x assembler -

cat <<'END' | $CC -c -o $t/b.o -xc -
static int count;
void inc(void) { count++; }
int main(void) { return count != 10003; }
END

$CC -B. -o $t/exe $t/a.o $t/b.o
$QEMU $t/exe
