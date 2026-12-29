#!/usr/bin/env bash
. $(dirname $0)/common.inc

[[ $MACHINE = mips* ]] && skip
supports_ifunc || skip

cat <<'END' | $CC -fPIC -c -o $t/a.o -xc -
static int impl() { return 17; }
static void *resolve() { return impl; }
int foo() __attribute__((ifunc("resolve")));
int bar() { return 7; }
END

$CC -B. -shared -o $t/liba.so $t/a.o -Wl,--bind-by-offset,-soname,liba.so
cat <<'END' | $CC -fPIC -c -o $t/b.o -xc -
int foo(), bar();
int (*p)() = foo;
int main() { return foo() != 17 || p() != 17 || bar() != 7; }
END

$CC -B. -o $t/exe $t/b.o $t/liba.so -Wl,--bind-by-offset,-rpath,"$PWD/$t"
readelf -W --dyn-syms $t/exe > $t/log
grep ' foo$' $t/log
not grep ' bar$' $t/log
$QEMU $t/exe
