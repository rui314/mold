#!/bin/bash
source "$(dirname "$0")"/common.inc

# Suppress ranlib so the archive contains a universal object. Otherwise
# Apple's ranlib turns it into a universal file of separate archives.
echo 'int answer(void); int main() { return answer() != 42; }' | $CC -c -xc - -o $t/main.o
for arch in arm64 x86_64; do
  echo 'int answer(void) { return 42; }' | ${CC/$ARCH/$arch} -g -c -xc - -o $t/$arch.o
done
for opt in '' -fat64; do
  lipo -create $opt $t/arm64.o $t/x86_64.o -output $t/both.o
  rm -f $t/lib.a
  ar rcS $t/lib.a $t/both.o
  $CC --ld-path=$mold -o $t/exe $t/main.o $t/lib.a -Wl,-why_load 2> $t/log
  $RUN $t/exe
  grep -q "'_answer' caused load of .*lib.a.*(both.o)" $t/log
  nm -ap $t/exe | grep -q ' OSO .*lib.a(both.o)$'
done

[ $ARCH = arm64 ] && other=x86_64 || other=arm64
lipo -create $t/$other.o -output $t/other.o
rm -f $t/foreign.a
ar rcS $t/foreign.a $t/other.o
not $mold -arch $ARCH -r -arch_errors_fatal -o $t/r.o $t/main.o $t/foreign.a 2> $t/log
grep -q "fat file missing arch '$ARCH', file has '$other' in '$t/foreign.a(other.o)'" $t/log

# A dylib in an archive never supplies object code, even with -all_load.
$CC -shared -o $t/lib.dylib $t/$ARCH.o
rm -f $t/dylib.a
ar rcs $t/dylib.a $t/lib.dylib
echo 'int main() {}' | $CC -c -xc - -o $t/empty.o
$CC --ld-path=$mold -o $t/empty $t/empty.o -Wl,-all_load $t/dylib.a 2> $t/log
grep -q 'warning: archive member is not an object file' $t/log
nm $t/empty > $t/syms
not grep -q _answer $t/syms

echo hello > $t/data
rm -f $t/bad.a
ar rcS $t/bad.a $t/data
not $CC --ld-path=$mold -o $t/empty $t/empty.o $t/bad.a 2> $t/log
grep -qF "archive member 'data' not a mach-o file in '$t/bad.a'" $t/log
