#!/usr/bin/env bash
. $(dirname $0)/common.inc

# SPARC has no .got.plt, so .rela.plt does not set sh_info or SHF_INFO_LINK.
[ $MACHINE = sparc64 ] && skip

# MIPS PIC calls go through the GOT with no PLT.
[[ $MACHINE = mips* ]] && CC="$CC $nonpic -no-pie"

cat <<EOF | $CC -c -o $t/a.o -xc -
#include <stdio.h>
int main(void) { return puts("hello") < 0; }
EOF

$CC -B. -o $t/exe $t/a.o
readelf -SW $t/exe > $t/log1
grep -E '\.rela?\.plt[[:space:]]+RELA?.* AI ' $t/log1

$OBJCOPY $t/exe $t/exe2
readelf -SW $t/exe2 > $t/log2
grep -E '\.rela?\.plt[[:space:]]+RELA?.* AI ' $t/log2
