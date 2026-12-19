#!/bin/bash
source "$(dirname "$0")"/common.inc

# Dead stripping keeps an -alias base, which ld-prime counts among the
# initial undefines (-why_live says so, in mold's words), but drops the
# alias itself where nothing exports or refers to it: an executable's.
cat <<EOF | $CC -c -xc - -o $t/a.o
int base(void) { return 3; }
int main() { return 0; }
EOF
$CC --ld-path=$mold -o $t/exe $t/a.o -Wl,-dead_strip,-alias,_base,_other \
  -Wl,-why_live,_base 2> $t/log
nm -m $t/exe > $t/nm
grep -q 'external _base$' $t/nm
not grep -q _other $t/nm
grep -A1 '^_base from ' $t/log | grep -q '^  root: the entry point, -u or -alias$'

# An exported alias stays.
$CC --ld-path=$mold -o $t/exe2 $t/a.o -Wl,-dead_strip,-alias,_base,_other,-export_dynamic
nm -m $t/exe2 > $t/nm2
grep -q 'external _base$' $t/nm2
grep -q 'external _other$' $t/nm2

# A reference from dead code keeps neither a local alias nor an
# indirect alias. Both bases are still required by the command line.
cat <<END | $CC -c -xc - -o $t/dead.o
int other(void);
int other_puts(const char *);
int unused(void) { return other() + other_puts("unused"); }
END
$CC --ld-path=$mold -o $t/exe3 $t/a.o $t/dead.o \
  -Wl,-dead_strip,-alias,_base,_other,-alias,_puts,_other_puts
nm -m $t/exe3 > $t/nm3
grep -q 'external _base$' $t/nm3
grep -q 'undefined.*external _puts ' $t/nm3
not grep -q _other $t/nm3

# An export list can hide an alias that would be a dylib root.
$CC --ld-path=$mold -dynamiclib -o $t/lib.dylib $t/a.o \
  -Wl,-dead_strip,-alias,_base,_other,-exported_symbol,_base
nm -m $t/lib.dylib > $t/nm4
grep -q 'external _base$' $t/nm4
not grep -q _other $t/nm4
