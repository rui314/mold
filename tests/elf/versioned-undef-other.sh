#!/usr/bin/env bash
. $(dirname $0)/common.inc

# `foo@VER1` and `foo` are one symbol only if `foo` is resolved to the
# library that defines `foo@@VER1`.

cat <<EOF | $CC -fPIC -c -o $t/a.o -xc -
int foo() { return 1; }
int bar = 3;
EOF

echo 'VER1 { global: foo; bar; local: *; };' > $t/a.ver
$CC -B. -shared -o $t/b.so $t/a.o -Wl,--version-script=$t/a.ver

echo 'VER2 { global: foo; local: *; };' > $t/c.ver
$CC -B. -shared -o $t/c.so $t/a.o -Wl,--version-script=$t/c.ver

cat <<EOF | $CC -fno-PIC -c -o $t/d.o -xc -
int foo();
extern int bar;
int (*get_foo())() { return foo; }
int *get_bar() { return &bar; }
EOF

cat <<EOF | $CC -fno-PIC -c -o $t/e.o -xc -
#include <stdio.h>
int foo_v1();
extern int bar_v1;
__asm__(".symver foo_v1, foo@VER1");
__asm__(".symver bar_v1, bar@VER1");
int (*get_foo())();
int *get_bar();
int main() {
  printf("%d %d\n", get_foo() == foo_v1, get_bar() == &bar_v1);
}
EOF

$CC -B. -no-pie -o $t/exe1 $t/d.o $t/e.o $t/b.so
$QEMU $t/exe1 | grep '^1 1$'
[ $(readelf -W --dyn-syms $t/exe1 | grep -c ' foo@VER1') = 1 ]

$CC -B. -no-pie -o $t/exe2 $t/e.o $t/d.o $t/b.so
$QEMU $t/exe2 | grep '^1 1$'

# `foo` is another library's.
$CC -B. -no-pie -o $t/exe3 $t/d.o $t/e.o $t/c.so $t/b.so
readelf -W --dyn-syms $t/exe3 > $t/log
grep -F ' foo@VER1' $t/log
grep -F ' foo@VER2' $t/log
