#!/usr/bin/env bash
. $(dirname $0)/common.inc

nm mold | grep '__tsan_init' && skip
test_cflags -flto || skip

echo 'void foo() {}' > $t/a.c
$CC -o $t/a.o -c -flto $t/a.c
$CC -o $t/b.o -c $t/a.c

echo 'int main() {}' | $CC -o $t/main.o -c -xc - -flto

for objs in "$t/a.o $t/a.o" "$t/a.o $t/b.o" "$t/b.o $t/a.o"; do
  not $CC -B. -o $t/exe $objs $t/main.o -flto |& grep 'duplicate symbol.*: foo$'
done
