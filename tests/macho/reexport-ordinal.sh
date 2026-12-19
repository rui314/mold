#!/bin/bash
source "$(dirname "$0")"/common.inc

# The export trie always names the dylib that provides the symbol,
# even if references in the same image bind by flat lookup.
echo 'int foo(void) { return 21; }' |
  $CC --ld-path=$mold -dynamiclib -xc - -o $t/libfoo.dylib -install_name $PWD/$t/libfoo.dylib
echo 'int foo(void); int bar(void); int main(void) { return foo() + bar() != 42; }' |
  $CC -c -xc - -o $t/main.o
echo _foo > $t/list
$CC --ld-path=$mold -dynamiclib $t/libfoo.dylib -o $t/libflat.dylib \
  -install_name $PWD/$t/libflat.dylib -Wl,-flat_namespace,-alias,_foo,_bar \
  -Wl,-reexported_symbols_list,$t/list
dyld_info -exports $t/libflat.dylib > $t/exports
grep -q 're-export.*_bar.*_foo from libfoo' $t/exports
grep -q 're-export.*_foo (from libfoo' $t/exports
$CC --ld-path=$mold $t/main.o $t/libflat.dylib -o $t/exe
$RUN $t/exe

if is_mold; then
  # With two private re-exports, internal references bind to the
  # image itself. Using that ordinal for _bar makes dyld abort.
  echo 'int baz(void) { return 0; }' |
    $CC --ld-path=$mold -dynamiclib -xc - -o $t/libbaz.dylib -install_name $PWD/$t/libbaz.dylib
  $CC --ld-path=$mold -dynamiclib -o $t/libouter.dylib -install_name $PWD/$t/libouter.dylib \
    -Wl,-reexport_library,$t/libfoo.dylib,-reexport_library,$t/libbaz.dylib,-alias,_foo,_bar
  dyld_info -exports $t/libouter.dylib | grep -q 're-export.*_bar.*_foo from libfoo'
  $CC --ld-path=$mold $t/main.o $t/libouter.dylib -o $t/exe
  $RUN $t/exe

  # A dynamic lookup has no load command to re-export from.
  echo '.globl _bar
  .set _bar, _foo' | $CC -c -xassembler - -o $t/alias.o
  $CC --ld-path=$mold -dynamiclib -o $t/liblookup.dylib $t/alias.o \
    -Wl,-undefined,dynamic_lookup 2> $t/log
  grep -q "cannot re-export '_bar'.*_foo" $t/log
  dyld_info -exports $t/liblookup.dylib > $t/exports
  not grep -q _bar $t/exports
fi
