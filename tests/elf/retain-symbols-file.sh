#!/usr/bin/env bash
. $(dirname $0)/common.inc

cat <<EOF | $CC -ffunction-sections -c -o $t/a.o -xc -
static void foo() {}
void bar() {}
void baz() {}
int main() { foo(); }
EOF

cat <<EOF > $t/symbols
foo
baz
EOF

$CC -B. -o $t/exe $t/a.o -Wl,--retain-symbols-file=$t/symbols
readelf -W --symbols $t/exe > $t/log

not grep -E ' foo( |$)' $t/log
not grep -E ' bar( |$)' $t/log
not grep -E ' main( |$)' $t/log

grep -E ' baz( |$)' $t/log

# --retain-symbols-file doesn't keep a section alive.
$CC -B. -o $t/exe2 $t/a.o -Wl,--gc-sections,--retain-symbols-file=$t/symbols
nm $t/exe2 > $t/log2
not grep -w baz $t/log2

# Listing an unused DSO symbol should not add it to .symtab.
cat <<EOF | $CC -shared -fPIC -o $t/b.so -xc -
int dso_used() { return 1; }
int dso_unused() { return 2; }
EOF

cat <<EOF | $CC -c -o $t/c.o -xc -
int dso_used();
int main() { return dso_used() - 1; }
EOF

cat <<EOF > $t/dso-symbols
dso_used
dso_unused
EOF

$CC -B. -o $t/exe3 $t/c.o $t/b.so -Wl,--retain-symbols-file=$t/dso-symbols
$QEMU $t/exe3
nm $t/exe3 > $t/log3
grep -w dso_used $t/log3
not grep -w dso_unused $t/log3
