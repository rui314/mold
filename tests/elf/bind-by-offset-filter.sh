#!/usr/bin/env bash
. $(dirname $0)/common.inc

[[ $MACHINE = mips* ]] && skip

# The loader can resolve foo to a different DSO even though the filter
# exports both foo and the base symbol.
echo 'int foo() { return 42; }' | $CC -B. -shared -fPIC -o $t/libimpl.so -xc -
echo 'int foo() { return 1; }' | $CC -fPIC -c -o $t/a.o -xc -
echo 'int foo(); int main() { return foo() != 42; }' | $CC -fPIC -c -o $t/b.o -xc -

for opt in --filter --auxiliary; do
  $CC -B. -shared -o $t/liba.so $t/a.o -Wl,--bind-by-offset,-soname,liba.so \
    -Wl,$opt,libimpl.so,-rpath,"$PWD/$t"
  $CC -B. -o $t/exe $t/b.o $t/liba.so -Wl,--bind-by-offset,-rpath,"$PWD/$t"
  readelf -W --dyn-syms $t/exe > $t/log
  grep ' foo$' $t/log
  not grep -F ' .liba.so' $t/log
  if ! is_musl; then
    $QEMU $t/exe
  fi
done
