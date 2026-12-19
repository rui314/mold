#!/bin/bash
source "$(dirname "$0")"/common.inc

# A bitcode file's auto-link options appear in the Mach-O object
# libLTO compiles. The library it names may itself contain bitcode.
mkdir -p $t/mm
echo 'module Foo { header "foo.h" link "foo" }' > $t/mm/module.modulemap
echo 'int foo(int);' > $t/mm/foo.h
cat > $t/main.c <<'END'
#include "foo.h"
int main(void) { return foo(41) != 42; }
END
echo 'int foo(int x) { return x + 1; }' > $t/foo.c
for mode in full thin; do
  $CC -flto=$mode -g -fmodules -fmodules-cache-path=$t/mm/cache -I$t/mm \
    -c $t/main.c -o $t/main-$mode.o
  $CC -flto=$mode -g -c $t/foo.c -o $t/foo-$mode.o
done

# ld-prime diagnoses the bitcode as loaded too late. mold compiles the
# newly selected members, keeping earlier objects for the debug map.
for a in full thin; do
  for b in full thin; do
    rm -rf $t/objs
    mkdir $t/objs
    rm -f $t/libfoo.a $t/exe.*lto.o
    ar rcs $t/libfoo.a $t/foo-$b.o

    # The first generator's in-memory object must remain valid while
    # the linker compiles the archive member in a second round.
    $CC --ld-path=$mold -o $t/exe $t/main-$a.o -L$t -Wl,-cache_path_lto,$t/cache
    $RUN $t/exe

    $CC --ld-path=$mold -o $t/exe $t/main-$a.o -L$t \
      -Wl,-object_path_lto,$t/objs,-save-temps
    $RUN $t/exe
    nm -ap $t/exe | sed -n 's/^.* OSO //p' | sort -u > $t/paths
    [ "$(wc -l < $t/paths)" -eq 2 ]
    while IFS= read -r path; do
      nm -g "$path"
    done < $t/paths > $t/syms
    grep -q ' T _main$' $t/syms
    grep -q ' T _foo$' $t/syms
    nm -g $t/exe.*lto.o > $t/saved
    grep -q ' T _main$' $t/saved
    grep -q ' T _foo$' $t/saved
  done
done

not $CC --ld-path=$mold -o $t/ignored $t/main-full.o -L$t -Wl,-ignore_auto_link 2> $t/log
grep -q 'undefined symbol.*_foo' $t/log
