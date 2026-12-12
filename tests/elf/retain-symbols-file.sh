#!/usr/bin/env bash
. $(dirname $0)/common.inc

cat <<EOF | $CC -c -o $t/a.o -xc -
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

# --retain-symbols-file naming a symbol removed by --gc-sections should not crash
cat <<EOF | $CC -ffunction-sections -c -o $t/b.o -xc -
int unused(void) { return 7; }
int main(void) { return 0; }
EOF

cat <<EOF > $t/gc-symbols
unused
EOF

$CC -B. -o $t/exe2 $t/b.o -Wl,--gc-sections -Wl,--retain-symbols-file=$t/gc-symbols
$QEMU $t/exe2
readelf -W --symbols $t/exe2 > $t/log2

not grep -E ' unused( |$)' $t/log2
not grep -E ' main( |$)' $t/log2

# --retain-symbols-file naming an unused DSO symbol alongside a used one
cat <<EOF | $CC -shared -fPIC -o $t/libfoo.so -xc -
int dso_used(void) { return 1; }
int dso_unused(void) { return 2; }
EOF

cat <<EOF | $CC -c -o $t/c.o -xc -
int dso_used(void);
int main(void) { return dso_used() - 1; }
EOF

cat <<EOF > $t/dso-symbols
dso_used
dso_unused
EOF

$CC -B. -o $t/exe3 $t/c.o $t/libfoo.so -Wl,-rpath,$t -Wl,--retain-symbols-file=$t/dso-symbols
$QEMU $t/exe3
readelf -W --symbols $t/exe3 > $t/log3

grep -E ' dso_used( |$)' $t/log3
not grep -E ' dso_unused( |$)' $t/log3
