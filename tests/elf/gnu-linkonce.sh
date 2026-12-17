#!/usr/bin/env bash
. $(dirname $0)/common.inc

cat <<EOF | $CC -c -o $t/a.o -xc -
#include <stdio.h>
__attribute__((section(".gnu.linkonce.t.foo"))) int foo(void) { return 3; }
__attribute__((section(".gnu.linkonce.d.bar"))) int bar = 4;
__attribute__((section(".gnu.linkonce.t.baz"))) int baz(void) { return bar; }
__attribute__((section(".gnu.linkonce.d.rel.ro.ptr"))) int *const ptr = &bar;
int main() { printf("%d %d\n", foo(), baz()); }
EOF

$CC -B. -o $t/exe $t/a.o
$QEMU $t/exe | grep '^3 4$'
readelf -SW $t/exe > $t/log
test "$(grep -Fc ' .gnu.linkonce.t ' $t/log)" = 1
not grep -F ' .gnu.linkonce.t.' $t/log
grep -F ' .gnu.linkonce.d ' $t/log
grep -F ' .gnu.linkonce.d.rel.ro ' $t/log

# GNU ld uses the full section name to discard duplicates.
./mold -r --relocatable-merge-sections -o $t/b.o $t/a.o
readelf -SW $t/b.o > $t/log
grep -F .gnu.linkonce.t.foo $t/log
grep -F .gnu.linkonce.t.baz $t/log
