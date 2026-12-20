#!/usr/bin/env bash
. $(dirname $0)/common.inc

cat <<EOF | $CC -c -o $t/a.o -xassembler -
  .abiversion 2
  .text
  .globl get_foo
  .type get_foo, @function
get_foo:
0:
  addis 2, 12, .TOC.-0b@ha
  addi 2, 2, .TOC.-0b@l
  .localentry get_foo, .-get_foo

  ld 4, foo@got(2)
  std 4, 0(3)

  addis 4, 2, foo@got@ha
  ld 4, foo@got@l(4)
  std 4, 8(3)
  blr

  .globl get_bar
  .type get_bar, @function
get_bar:
0:
  addis 2, 12, .TOC.-0b@ha
  addi 2, 2, .TOC.-0b@l
  .localentry get_bar, .-get_bar

  ld 3, bar@got@tprel(2)
  add 3, 3, bar@tls
  blr
EOF

cat <<EOF | $CC -c -o $t/b.o -xc -
#include <stdio.h>

int foo;
__thread int bar;
void get_foo(int **p);
int *get_bar();

int main() {
  int *p[2];
  get_foo(p);
  printf("%d %d %d\n", p[0] == &foo, p[1] == &foo, get_bar() == &bar);
}
EOF

$CC -B. -o $t/exe $t/a.o $t/b.o
$QEMU $t/exe | grep '^1 1 1$'
