#!/usr/bin/env bash
. $(dirname $0)/common.inc

[[ $MACHINE = mips* ]] && skip

# Export enough symbols to get more than one GNU hash bucket.
for value in 42 99; do
  echo "int a, b, c, d, e, f, g, h; int foo() { return $value; }" |
    $CC -fPIC -c -o $t/$value.o -xc -
done
echo 'int foo(); int main() { return foo() != 42; }' | $CC -fPIC -c -o $t/main.o -xc -

build() {
  $CC -B. -shared -o $t/libfoo.so "$@" -Wl,--bind-by-offset,-soname,libfoo.so
}

anchor() {
  readelf -W --dyn-syms $t/libfoo.so | awk '$NF ~ /^\.libfoo\.so\./ {print $NF}'
}

# Without EHDR and PHDR, .dynsym starts at address zero. The base
# should be in the next section, .dynstr.
build $t/42.o -Wl,--section-order='.dynsym .dynstr RODATA TEXT DATA BSS'
readelf -W --dyn-syms $t/libfoo.so | grep -E 'NOTYPE +GLOBAL +DEFAULT +2 +\.libfoo\.so\.'

# Make sure either hash table can find the final name. Replacing the
# provider with a different build must fail at load time.
for style in gnu sysv both; do
  build $t/42.o -Wl,--hash-style=$style
  name=$(anchor)
  test -n "$name"
  readelf -Ws $t/libfoo.so > $t/log
  test "$(grep -Fc " $name" $t/log)" = 2
  $CC -B. -o $t/exe $t/main.o $t/libfoo.so -Wl,--bind-by-offset,-rpath,"$PWD/$t"
  readelf -Wr $t/exe | grep -F " $name"
  $QEMU $t/exe

  build $t/99.o -Wl,--hash-style=$style
  test "$name" != "$(anchor)"
  not $QEMU $t/exe >& $t/log
  grep -F "$name" $t/log
done

# Only the .<SONAME>. prefix matters. A provider can use its own ID format.
echo 'int base __asm__(".libfoo.so.v_1") = 1;' | $CC -fPIC -c -o $t/base.o -xc -
$CC -B. -shared -o $t/libfoo.so $t/42.o $t/base.o -Wl,-soname,libfoo.so
$CC -B. -o $t/exe $t/main.o $t/libfoo.so -Wl,--bind-by-offset,-rpath,"$PWD/$t"
readelf -Wr $t/exe | grep -F ' .libfoo.so.v_1'
$QEMU $t/exe

# An explicit build ID determines the name. All of its bytes count.
build $t/42.o -Wl,--build-id=0x01
name=$(anchor)
build $t/99.o -Wl,--build-id=0x01
test "$name" = "$(anchor)"
build $t/42.o -Wl,--build-id=0x1111111111111111111111111111111100
name=$(anchor)
build $t/42.o -Wl,--build-id=0x1111111111111111111111111111111101
test "$name" != "$(anchor)"

# Without a build ID note we still need a reproducible, build-specific name.
build $t/42.o -Wl,--no-build-id,-s
readelf -n $t/libfoo.so | not grep 'Build ID'
name=$(anchor)
test -n "$name"
build $t/42.o -Wl,--no-build-id,-s
test "$name" = "$(anchor)"
build $t/99.o -Wl,--no-build-id,-s
test "$name" != "$(anchor)"

# A separate debug file must agree with .dynstr in the main file.
build $t/42.o -Wl,--separate-debug-file,--no-detach
name=$(anchor)
test -n "$name"
readelf -Ws $t/libfoo.so.dbg | grep -F " $name"
