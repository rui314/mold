#!/usr/bin/env bash
. $(dirname $0)/common.inc

echo 'int three(void); int wrapped(void) { return three(); }' |
  $CC -c -xc - -o $t/wrapper.o
echo 'int wrapped(void), four(void); int main(void) { return wrapped() + four() != 7; }' |
  $CC -c -xc - -o $t/main.o

# The archive's definition satisfies the native reference but is
# private to the dylib. Even when LTO merges the archive member and
# public.o, only the member's symbols should be hidden.
for opt in '' -flto -flto=thin; do
  echo 'int three(void) { return 3; } int unused(void) { return 0; }' |
    $CC $opt -c -xc - -o $t/a.o
  echo 'int four(void) { return 4; }' | $CC $opt -c -xc - -o $t/public.o
  rm -f $t/libfoo.a
  ar rcs $t/libfoo.a $t/a.o

  $CC --ld-path=$mold -dynamiclib -o $t/lib.dylib $t/wrapper.o $t/public.o \
    -L$t -Wl,-hidden-lfoo -install_name $PWD/$t/lib.dylib
  dyld_info -exports $t/lib.dylib > $t/exports
  grep -q _wrapped $t/exports
  grep -q _four $t/exports
  # ld-prime currently exports bitcode definitions even with -hidden-l.
  if [ -z "$opt" ] || is_mold; then
    not grep -E '_three|_unused' $t/exports
    nm $t/lib.dylib | grep 't _three'
  fi

  $CC --ld-path=$mold -o $t/exe $t/main.o $t/lib.dylib
  $RUN $t/exe

  $CC --ld-path=$mold -o $t/direct $t/main.o $t/wrapper.o $t/public.o -Wl,-load_hidden,$t/libfoo.a
  $RUN $t/direct
  if [ -z "$opt" ] || is_mold; then
    nm $t/direct | grep 't _three'
  fi
done
