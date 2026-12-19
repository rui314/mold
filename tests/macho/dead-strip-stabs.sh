#!/bin/bash
source "$(dirname "$0")"/common.inc

# When dead stripping removes everything in an object, dsymutil no
# longer needs the file. Its N_SO and N_OSO notes must go too.
echo 'int main() { return 0; }' | $CC -g -c -xc - -o $t/a.o
echo 'int unused(int x) { return x; }' | $CC -g -c -xc - -o $t/b.o
echo 'static int x = 5; int *unused2(void) { return &x; }' | $CC -g -c -xc - -o $t/c.o
$CC --ld-path=$mold -o $t/exe $t/a.o $t/b.o $t/c.o -Wl,-dead_strip
nm -ap $t/exe > $t/nm
grep -q ' OSO .*/a.o$' $t/nm
not grep -Eq ' OSO .*/[bc]\.o$' $t/nm
not grep -q -e ' FUN _unused' -e ' STSYM _x$' $t/nm
mv $t/b.o $t/b-away.o
mv $t/c.o $t/c-away.o
dsymutil -o $t/exe.dSYM $t/exe > $t/log 2>&1
not grep -qi warning $t/log
