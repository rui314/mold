#!/usr/bin/env bash
. $(dirname $0)/common.inc

cat <<EOF2 | $CC -o $t/a.o -c -xc -
int main() {}
EOF2

echo hello > $t/foo.swiftmodule

$CC --ld-path=$mold -o $t/exe $t/a.o -Wl,-add_ast_path,$t/foo.swiftmodule
nm -ap $t/exe | grep ' a .*foo.swiftmodule'

# -S, which drops the debugger's notes, drops the paths too.
$CC --ld-path=$mold -o $t/exe2 $t/a.o -Wl,-add_ast_path,$t/foo.swiftmodule -Wl,-S
nm -ap $t/exe2 > $t/log2
not grep -q swiftmodule $t/log2

# A -r output lists them after the local symbols, in the order given,
# with or without debug notes.
cat <<EOF2 | $CC -o $t/b.o -c -xc -
static int s(void) { return 1; }
int f(void) { return s(); }
EOF2
$mold -arch $ARCH -r -o $t/c.o $t/b.o -add_ast_path /x/one.swiftmodule \
  -add_ast_path /x/two.swiftmodule
nm -ap $t/c.o > $t/log3
grep -A2 ' t _s$' $t/log3 > $t/after
grep -q ' a /x/one.swiftmodule' $t/after
tail -1 $t/after | grep -q ' a /x/two.swiftmodule'

# The earlier link's module paths don't carry through with its
# objects' debug notes. A module may only exist during that build.
echo 'int value = 1;' | $CC -g -o $t/d.o -c -xc -
$mold -arch $ARCH -r -o $t/e.o $t/d.o -add_ast_path /x/old.swiftmodule
nm -ap $t/e.o | grep -q ' a /x/old.swiftmodule$'
$mold -arch $ARCH -r -o $t/f.o $t/e.o
$CC --ld-path=$mold -o $t/exe3 $t/a.o $t/e.o -Wl,-add_ast_path,/x/new.swiftmodule
for file in f.o exe3; do
  nm -ap $t/$file > $t/notes
  grep -q ' OSO .*/d.o$' $t/notes
  not grep -q 'old.swiftmodule' $t/notes
done
grep -q ' a /x/new.swiftmodule$' $t/notes
