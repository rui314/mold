#!/bin/bash
source "$(dirname "$0")"/common.inc

# An object for another subtype of the link's CPU type, x86_64h in an
# x86_64 link, is one ld-prime ignores with a warning, unless
# -allow_sub_type_mismatches: it links it then, with a warning (ld-prime
# warns again once the link uses it). arm64 and arm64e objects use
# different pointer ABIs and cannot be mixed even with this option.
echo 'int main() { return 0; }' | $CC -o $t/a.o -c -xc -
link() { $CC --ld-path=$mold -o $t/exe $t/a.o "$@"; }

if is_arm64; then
  [ "$ARCH" = arm64 ] && other=arm64e || other=arm64
  echo 'int foo() { return 1; }' | ${CC/$ARCH/$other} -o $t/b.o -c -xc -
  link $t/b.o -Wl,-allow_sub_type_mismatches 2> $t/log
  grep -q "ignoring file '$t/b.o': found architecture '$other', required architecture '$ARCH'" $t/log
  exit
fi

echo 'int foo() { return 1; }' | ${CC/$ARCH/x86_64h} -o $t/b.o -c -xc -
rm -f $t/libb.a
ar rcs $t/libb.a $t/b.o
msg="linking x86_64h file '$t/b.o' into x86_64 link"

link $t/b.o 2> $t/log
grep -q "ignoring file '$t/b.o': found architecture 'x86_64h', required architecture 'x86_64'" $t/log

link $t/b.o -Wl,-allow_sub_type_mismatches 2> $t/log
[ "$(grep -c "warning: $msg" $t/log)" = 1 ]
nm $t/exe | grep -q ' T _foo$'

link $t/libb.a -Wl,-allow_sub_type_mismatches,-u,_foo 2> $t/log
[ "$(grep -c "warning: linking x86_64h file '$t/libb.a(b.o)' into x86_64 link" $t/log)" = 1 ]
nm $t/exe | grep -q ' T _foo$'

link $t/libb.a -Wl,-allow_sub_type_mismatches 2> $t/log
[ "$(grep -c "warning: linking x86_64h file '$t/libb.a(b.o)' into x86_64 link" $t/log)" = 1 ]

# A fat file with no slice for the link's architecture gives up one of
# another subtype the same way, named by the fat file's path.
lipo $t/b.o -create -output $t/fat.o
lipo $t/libb.a -create -output $t/libfat.a
link $t/fat.o 2> $t/log
grep -q "ignoring file '$t/fat.o': fat file missing arch 'x86_64', file has 'x86_64h'" $t/log
link $t/fat.o -Wl,-allow_sub_type_mismatches 2> $t/log
[ "$(grep -c "warning: linking x86_64h file '$t/fat.o' into x86_64 link" $t/log)" = 1 ]
nm $t/exe | grep -q ' T _foo$'
link $t/libfat.a -Wl,-allow_sub_type_mismatches,-u,_foo 2> $t/log
[ "$(grep -c "warning: linking x86_64h file '$t/libfat.a(b.o)' into x86_64 link" $t/log)" = 1 ]
nm $t/exe | grep -q ' T _foo$'
