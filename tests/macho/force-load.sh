#!/bin/bash
source "$(dirname "$0")"/common.inc

cat <<EOF | $CC -o $t/a.o -c -xc -
int foo = 3;
EOF

rm -f $t/b.a
ar rc $t/b.a $t/a.o

cat <<EOF | $CC -o $t/c.o -c -xc -
int bar = 5;
EOF

rm -f $t/d.a
ar rc $t/d.a $t/c.o

cat <<EOF | $CC -o $t/e.o -c -xc -
int main() {}
EOF

$CC --ld-path=$mold -o $t/exe $t/e.o -Wl,-force_load,$t/b.a $t/d.a

nm $t/exe > $t/log
grep -q 'D _foo$' $t/log
! grep -q 'D _bar$' $t/log || false

# An archive named before -force_load names it is force loaded all the
# same.
$CC --ld-path=$mold -o $t/exe2 $t/e.o $t/d.a -Wl,-force_load,$t/d.a 2> $t/log2
nm $t/exe2 > $t/syms2
grep -q 'D _bar$' $t/syms2

# An auto-link option can force-load an archive read from a file list.
# Walk the newly loaded member's references too, even if every archive
# has already been read. An explicit library option takes precedence.
echo 'extern int foo; int *ptr = &foo;' | $CC -o $t/p.o -c -xc -
ar rcs $t/libp.a $t/p.o
echo ".linker_option \"-force_load\", \"$t/libp.a\"" | $CC -o $t/auto.o -c -xassembler -
echo $t/libp.a > $t/list
$CC --ld-path=$mold -o $t/exe3 $t/e.o $t/auto.o $t/b.a -Wl,-filelist,$t/list
nm $t/exe3 > $t/syms3
grep -q 'D _ptr$' $t/syms3
grep -q 'D _foo$' $t/syms3

$CC --ld-path=$mold -o $t/exe4 $t/e.o $t/auto.o $t/b.a $t/libp.a
nm $t/exe4 > $t/syms4
not grep -qE 'D _(ptr|foo)$' $t/syms4

# Only repeated library options draw a duplicate library warning.
echo $t/libp.a >> $t/list
$CC --ld-path=$mold -o $t/exe5 $t/e.o -Wl,-filelist,$t/list 2> $t/log5
not grep -q 'duplicate libraries' $t/log5
