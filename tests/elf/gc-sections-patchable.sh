#!/usr/bin/env bash
. $(dirname $0)/common.inc

# Some toolchains emit a single patch table even with -ffunction-sections.
flags="-ffunction-sections -fpatchable-function-entry=2"
echo 'int live() { return 42; }' | $CC $flags -c -o $t/a.o -xc - || skip
echo 'int dead() { return 0; }' | $CC $flags -c -o $t/b.o -xc -

# Old toolchains don't set SHF_LINK_ORDER.
readelf -SW $t/a.o | grep -E '__patchable_function_entries .* WAL ' || skip

./mold --gc-sections -e live -o $t/exe1 $t/a.o $t/b.o
readelf -SW $t/exe1 | grep __patchable_function_entries

# Referencing the table must not keep dead functions alive.
cat <<EOF | $CC -c -o $t/c.o -xc -
extern void *__start___patchable_function_entries[];
extern void *__stop___patchable_function_entries[];
int live();
int main() {
  return live() != 42 ||
    __stop___patchable_function_entries - __start___patchable_function_entries != 1;
}
EOF

$CC -B. -Wl,--gc-sections -o $t/exe2 $t/a.o $t/b.o $t/c.o
$QEMU $t/exe2
nm $t/exe2 | not grep -w dead
