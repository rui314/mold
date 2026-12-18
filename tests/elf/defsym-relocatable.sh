#!/usr/bin/env bash
. $(dirname $0)/common.inc

cat <<EOF | $CC -c -o $t/a.o -xc -
void bar() {}
extern int missing;
int *ptr = &missing;
EOF

./mold -r -o $t/b.o $t/a.o --defsym=extra=bar --defsym=konst=0x1234 \
  --section-order='!marker TEXT DATA BSS RODATA'

readelf -sW $t/b.o > $t/log
grep -E ' FUNC +GLOBAL .* [1-9][0-9]* +extra$' $t/log
grep -E ' 0*1234 +0 +NOTYPE +GLOBAL +DEFAULT +ABS +konst$' $t/log
not grep ' marker$' $t/log

not ./mold -r -o $t/c.o $t/a.o --defsym=extra=missing |&
  grep 'undefined symbol: missing'

cat <<EOF | $CC -fcommon -c -o $t/d.o -xc -
int foo;
extern int extra;
int main() {
  foo = 42;
  return extra != 42;
}
EOF

not ./mold -r -o $t/e.o $t/d.o --defsym=extra=foo |&
  grep 'cannot alias common symbol foo with -r'

$CC -B. -o $t/exe $t/d.o -Wl,--defsym=extra=foo
$QEMU $t/exe
