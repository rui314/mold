#!/bin/bash
source "$(dirname "$0")"/common.inc

# An alias is a strong definition from the command line. It satisfies
# a reference before an archive is searched. ld-prime does this only
# with -dead_strip.
echo 'int base(void) { return 42; }' | $CC -c -xc - -o $t/base.o
echo 'int alt(void); int main(void) { return alt() != 42; }' |
  $CC -c -xc - -o $t/main.o
echo 'int alt(void) { return 1; }' | $CC -c -xc - -o $t/alt.o
ar rcs $t/libalt.a $t/alt.o
if is_mold; then
  $CC --ld-path=$mold -o $t/exe $t/main.o $t/libalt.a $t/base.o -Wl,-alias,_base,_alt
  $RUN $t/exe
fi
$CC --ld-path=$mold -o $t/exe $t/main.o $t/libalt.a $t/base.o \
  -Wl,-dead_strip,-alias,_base,_alt
$RUN $t/exe

# A weak definition, a dylib's export and a tentative definition
# likewise give way to the alias.
echo '__attribute__((weak)) int alt(void) { return 2; }' | $CC -c -xc - -o $t/weak.o
$CC --ld-path=$mold -dynamiclib -o $t/libalt.dylib $t/alt.o
for obj in weak.o libalt.dylib; do
  $CC --ld-path=$mold -o $t/exe $t/main.o $t/$obj $t/base.o -Wl,-dead_strip,-alias,_base,_alt
  $RUN $t/exe
done

echo 'int data = 42, tentative;' | $CC -fcommon -c -xc - -o $t/common.o
echo 'extern int tentative; int main(void) { return tentative != 42; }' |
  $CC -c -xc - -o $t/get.o
$CC --ld-path=$mold -o $t/exe $t/get.o $t/common.o -Wl,-alias,_data,_tentative
$RUN $t/exe

# A strong definition conflicts with the alias, even in the same
# object as the base. With -allow_dead_duplicates the alias wins.
echo 'int base(void) { return 42; } int alt(void) { return 3; }' |
  $CC -c -xc - -o $t/both.o
for obj in "$t/base.o $t/alt.o" "$t/both.o" "$t/base.o -Wl,-force_load,$t/libalt.a"; do
  not $CC --ld-path=$mold -o $t/exe $t/main.o $obj -Wl,-dead_strip,-alias,_base,_alt 2> $t/log
  grep -q 'duplicate symbol.*_alt' $t/log
  $CC --ld-path=$mold -o $t/exe $t/main.o $obj \
    -Wl,-dead_strip,-allow_dead_duplicates,-alias,_base,_alt
  $RUN $t/exe
done

# An alias must not let LTO optimize away a competing definition.
for opt in -flto -flto=thin; do
  echo 'int alt(void) { return 1; }' | $CC $opt -c -xc - -o $t/bc.o
  not $CC --ld-path=$mold -o $t/exe $t/main.o $t/base.o $t/bc.o \
    -Wl,-alias,_base,_alt 2> $t/log
  grep -q 'duplicate symbol.*_alt' $t/log
done

# No conflict remains when the only reference was dead.
echo 'int alt(void); int unused(void) { return alt(); } int main(void) { return 0; }' |
  $CC -c -xc - -o $t/dead.o
$CC --ld-path=$mold -o $t/exe $t/dead.o $t/both.o -Wl,-dead_strip,-alias,_base,_alt
nm -m $t/exe > $t/nm
not grep -q ' _alt$' $t/nm
