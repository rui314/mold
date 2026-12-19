#!/bin/bash
source "$(dirname "$0")"/common.inc

# lipo -fat64 uses a table with 64-bit file offsets and sizes. Exercise
# both entries of the table, for an object, an archive and a dylib.
for arch in arm64 x86_64; do
  echo 'int answer(void) { return 42; }' | ${CC/$ARCH/$arch} -c -xc - -o $t/$arch.o
  ar rcs $t/$arch.a $t/$arch.o
  ${CC/$ARCH/$arch} -shared -o $t/$arch.dylib $t/$arch.o -Wl,-install_name,@loader_path/libfat.dylib
done

echo 'int answer(void); int main() { return answer() != 42; }' | $CC -o $t/main.o -c -xc -
for ext in o a dylib; do
  lipo -create -fat64 $t/arm64.$ext $t/x86_64.$ext -output $t/libfat.$ext
  $CC --ld-path=$mold -o $t/exe $t/main.o $t/libfat.$ext
  $RUN $t/exe
done

# A missing slice gets the same diagnostic as in a 32-bit table.
[ $ARCH = arm64 ] && other=x86_64 || other=arm64
lipo -create -fat64 $t/$other.o -output $t/other.o
not $mold -arch $ARCH -r -arch_errors_fatal -o $t/r.o $t/main.o $t/other.o 2> $t/log
grep -q "fat file missing arch '$ARCH', file has '$other'" $t/log
