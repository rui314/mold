#!/usr/bin/env bash
. $(dirname $0)/common.inc

# A function `foo` that wraps a library's `foo@@VER1` calls it as
# `foo@VER1`. The reference binds to the library, although `foo` is
# resolved to the wrapper.

cat <<EOF | $CC -fPIC -c -o $t/a.o -xc -
int foo() { return 1; }
EOF

echo 'VER1 { global: foo; local: *; };' > $t/a.ver
$CC -B. -shared -o $t/libfoo.so $t/a.o -Wl,--version-script=$t/a.ver

cat <<EOF > $t/b.c
int real_foo();
__asm__(".symver real_foo, foo@VER1");
__attribute__((visibility("hidden"))) int foo() { return real_foo() + 10; }
int call_foo() { return foo(); }
EOF

cat <<EOF | $CC -c -o $t/c.o -xc -
#include <stdio.h>
int call_foo();
int main() { printf("%d\n", call_foo()); }
EOF

check() {
  $CC -B. -o $t/exe $t/c.o -Wl,--as-needed "$@"
  $QEMU $t/exe | grep '^11$'
}

$CC -fPIC -c -o $t/b.o $t/b.c
check $t/b.o $t/libfoo.so
check $t/libfoo.so $t/b.o

# The wrapper may be extracted from an archive after `foo` was resolved
# to the library.
rm -f $t/d.a
ar rcs $t/d.a $t/b.o
check $t/d.a $t/libfoo.so
check $t/libfoo.so $t/d.a

$CC -B. -shared -o $t/e.so $t/b.o $t/libfoo.so
check $t/e.so
$CC -B. -shared -o $t/e.so $t/libfoo.so $t/b.o
check $t/e.so

# An exported wrapper is defined as `foo` and imports `foo@VER1`.
sed 's/__attribute__((visibility("hidden")))//' $t/b.c |
  $CC -fPIC -c -o $t/f.o -xc -
echo 'VER2 { global: foo; call_foo; local: *; };' > $t/f.ver
$CC -B. -shared -o $t/g.so $t/libfoo.so $t/f.o -Wl,--version-script=$t/f.ver
readelf -W --dyn-syms $t/g.so > $t/log
grep -F 'UND foo@VER1' $t/log
grep -F ' foo@@VER2' $t/log

if test_cflags -flto; then
  $CC -fPIC -flto -c -o $t/b.o $t/b.c
  check -flto $t/b.o $t/libfoo.so
  check -flto $t/libfoo.so $t/b.o
fi
