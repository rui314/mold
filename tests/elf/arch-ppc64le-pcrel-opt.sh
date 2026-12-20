#!/usr/bin/env bash
. $(dirname $0)/common.inc

[ "$CPU" = power10 ] || skip

# R_PPC64_PCREL_OPT marks a GOT load whose result is used by the
# instruction that follows. Clang emits it by default for Power10.
cat <<EOF | $CC -c -o $t/a.o -xassembler -
  .abiversion 2
  .text
  .globl get_foo
  .type get_foo, @function
get_foo:
  .localentry get_foo, 1
  pld 9, foo@got@pcrel
0:
  .reloc 0b-8, R_PPC64_PCREL_OPT, .-(0b-8)
  lwz 3, 0(9)
  blr
EOF

cat <<EOF | $CC -c -o $t/b.o -xc -
#include <stdio.h>

int foo = 42;
int get_foo();

int main() {
  printf("%d\n", get_foo());
}
EOF

$CC -B. -o $t/exe $t/a.o $t/b.o
$QEMU $t/exe | grep '^42$'
