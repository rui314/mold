#!/usr/bin/env bash
. $(dirname $0)/common.inc

[[ $MACHINE = mips* ]] && skip

cat <<'END' | $CC -fPIC -c -o $t/a.o -xc -
int values[] = { 3, 5 };
int foo() { return 7; }
int bar() { return 11; }
END

# Export the base symbol even when the version script hides everything
# except the public API.
echo 'VER { global: foo; bar; values; local: *; };' > $t/a.ver
$CC -B. -shared -o $t/liba.so $t/a.o -Wl,--bind-by-offset,-soname,liba.so,--version-script=$t/a.ver
readelf -W --dyn-syms $t/liba.so | grep -E 'NOTYPE +GLOBAL +DEFAULT +[0-9]+ +\.liba\.so\.[[:alnum:]]+$'

# A DSO can import one base symbol while exporting its own.
cat <<'END' | $CC -fPIC -c -o $t/b.o -xc -
int foo();
int baz() { return foo() + 1; }
END

$CC -B. -shared -o $t/libb.so $t/b.o $t/liba.so -Wl,--bind-by-offset,-soname,libb.so,-rpath,"$PWD/$t"
readelf -W --dyn-syms $t/libb.so > $t/log
grep -E 'GLOBAL +DEFAULT +UND +\.liba\.so\.[[:alnum:]]+$' $t/log
grep -E 'GLOBAL +DEFAULT +[0-9]+ +\.libb\.so\.[[:alnum:]]+$' $t/log
not grep ' foo' $t/log

cat <<'END' | $CC -fPIC -c -o $t/main.o -xc -
extern int values[];
int foo(), bar(), baz();
int *p = values + 1;
int (*f)() = foo;
int main() {
  return !(values[0] == 3 && *p == 5 &&
           f == foo && f() == 7 && bar() == 11 && baz() == 8);
}
END

$CC -B. -o $t/exe $t/main.o $t/liba.so $t/libb.so \
  -Wl,--bind-by-offset,--gc-sections,-rpath,"$PWD/$t"
readelf -W --dyn-syms $t/exe > $t/log
grep -E 'GLOBAL +DEFAULT +UND +\.liba\.so\.[[:alnum:]]+$' $t/log
grep -E 'GLOBAL +DEFAULT +UND +\.libb\.so\.[[:alnum:]]+$' $t/log
not grep -E ' (foo|bar|baz|values)' $t/log
readelf -Wr $t/exe | grep -F ' .liba.so'
readelf -Wr $t/exe | grep -F ' .libb.so'
$QEMU $t/exe

# A conventional link against the very same libraries must still work.
$CC -B. -o $t/exe $t/main.o $t/liba.so $t/libb.so \
  -Wl,--bind-by-offset,--no-bind-by-offset,-rpath,"$PWD/$t"
readelf -W --dyn-syms $t/exe > $t/log
not grep -F ' .liba.so' $t/log
grep ' foo@VER' $t/log
$QEMU $t/exe
