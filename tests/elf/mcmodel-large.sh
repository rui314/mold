#!/usr/bin/env bash
. $(dirname $0)/common.inc

test_cflags -static -mcmodel=large || skip

# GCC's output for this combination doesn't assemble.
[ "$CPU" = power10 ] && skip

cat <<EOF | $CC -o $t/a.o -c -xc - -fno-PIC -mcmodel=large
#include <stdio.h>
int main() {
  printf("Hello world\n");
}
EOF

$CC -B. -o $t/exe $t/a.o -static -no-pie
$QEMU $t/exe | grep 'Hello world'
