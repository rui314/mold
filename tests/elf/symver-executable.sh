#!/usr/bin/env bash
. $(dirname $0)/common.inc

cat <<EOF | $CC -fPIC -c -o $t/a.o -xc -
int f1() { return 1; }
int f2() { return 2; }
__asm__(".symver f1, foo@V1");
__asm__(".symver f2, foo@@V2");
int main() {}
EOF

echo 'V1 { global: foo; }; V2 { global: foo; } V1;' > $t/b.ver
$CC -B. -o $t/exe $t/a.o -Wl,-E,--version-script=$t/b.ver
readelf -W --dyn-syms $t/exe > $t/log
grep ' foo@V1$' $t/log
grep ' foo@@V2$' $t/log

# An executable need not define all the versions used by a static library.
echo 'V1 { global: foo; };' > $t/b.ver
$CC -B. -o $t/exe $t/a.o -Wl,--export-dynamic-symbol='foo*',--version-script=$t/b.ver
readelf -W --dyn-syms $t/exe > $t/log
grep ' foo@V1$' $t/log
grep ' foo$' $t/log

# .symver by itself doesn't export symbols from an executable.
echo 'V1 {}; V2 {};' > $t/b.ver
$CC -B. -o $t/exe $t/a.o -Wl,--version-script=$t/b.ver
readelf -W --dyn-syms $t/exe | not grep ' foo'
