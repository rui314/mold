#!/usr/bin/env bash
. $(dirname $0)/common.inc

# A backslash in a quoted symbol name is literal.
echo 'int foo; int main() {}' | $CC -fPIC -c -o $t/a.o -xc -
$OBJCOPY --redefine-sym 'foo=a\b' $t/a.o

echo 'V1 { global: "a\b"; local: *; };' > $t/ver
$CC -B. -shared -o $t/a.so $t/a.o -Wl,--version-script=$t/ver
readelf --dyn-syms -W $t/a.so | grep -F ' a\b@@V1'

echo '{ "a\b"; };' > $t/list
$CC -B. -o $t/exe $t/a.o -Wl,--dynamic-list=$t/list
readelf --dyn-syms -W $t/exe | grep -F ' a\b'
