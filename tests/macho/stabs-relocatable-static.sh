#!/bin/bash
source "$(dirname "$0")"/common.inc

# A static variable in one unit mustn't take another unit's N_GSYM
# when a -r link has put both in the same object.
echo 'int count = 1; int first(void) { return count; }' > $t/a.c
echo 'static int count = 2; int second(void) { return count; }' > $t/b.c
echo 'int first(void), second(void); int main(void) { return first() + second() - 3; }' > $t/main.c
$CC -g -c $t/a.c -o $t/a.o
$CC -g -c $t/b.c -o $t/b.o
$CC -c $t/main.c -o $t/main.o
$mold -r -arch $ARCH -o $t/r.o $t/a.o $t/b.o
$CC --ld-path=$mold -o $t/exe $t/main.o $t/r.o
$RUN $t/exe
nm -ap $t/exe > $t/stabs
grep -q ' GSYM _count$' $t/stabs
[ "$(grep -c ' STSYM _count$' $t/stabs)" = 1 ]

# The global's note goes away with its definition, too.
echo 'int second(void); int main(void) { return second() - 2; }' | $CC -c -xc - -o $t/only.o
$CC --ld-path=$mold -o $t/only $t/only.o $t/r.o -Wl,-dead_strip
$RUN $t/only
nm -ap $t/only > $t/stabs
not grep -q ' OSO .*/a.o$' $t/stabs
[ "$(grep -c ' STSYM _count$' $t/stabs)" = 1 ]

# A private external becomes a local in a -r link. Its N_GSYM becomes
# an N_STSYM at its own address, even with a static of the same name.
echo '__attribute__((visibility("hidden"))) int count = 1; int first(void) { return count; }' | \
  $CC -g -xc -c - -o $t/hidden.o
$mold -r -arch $ARCH -o $t/hr.o $t/hidden.o $t/b.o
$CC --ld-path=$mold -o $t/hidden $t/main.o $t/hr.o
$RUN $t/hidden
nm -ap $t/hidden > $t/stabs
[ "$(grep ' STSYM _count$' $t/stabs | cut -d' ' -f1 | sort -u | wc -l)" -eq 2 ]
