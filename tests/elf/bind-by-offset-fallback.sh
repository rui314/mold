#!/usr/bin/env bash
. $(dirname $0)/common.inc

[[ $MACHINE = mips* ]] && skip

# TLS still requires dynamic symbol lookup. Other DSOs may lack the
# base symbol or the SONAME, and unused DSOs must still be dropped.
cat <<'END' | $CC -fPIC -c -o $t/a.o -xc -
_Thread_local int tls = 1;
int foo() { return 2; }
END

$CC -B. -shared -o $t/liba.so $t/a.o -Wl,--bind-by-offset,-soname,liba.so
echo 'int bar() { return 3; }' | $CC -B. -shared -fPIC -o $t/libb.so -xc - -Wl,-soname,libb.so
echo 'int baz() { return 4; }' | $CC -B. -shared -fPIC -o $t/libc1.so -xc - -Wl,--bind-by-offset
echo 'int qux() { return 5; }' | $CC -B. -shared -fPIC -o $t/libd.so -xc - \
  -Wl,--bind-by-offset,-soname,libd.so

cat <<'END' | $CC -fPIC -c -o $t/main.o -xc -
extern _Thread_local int tls;
int foo(), bar(), baz();
int main() { return tls + foo() + bar() + baz() != 10; }
END

$CC -B. -o $t/exe $t/main.o -Wl,--as-needed,--bind-by-offset,-rpath,"$PWD/$t" \
  -L$t -la -lb -lc1 -ld
readelf -W --dyn-syms $t/exe > $t/log
grep -F ' .liba.so' $t/log
not grep ' foo' $t/log
grep ' tls$' $t/log
grep ' bar$' $t/log
grep ' baz$' $t/log
readelf -Wd $t/exe | not grep -F libd.so
$QEMU $t/exe
