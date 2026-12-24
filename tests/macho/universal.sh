#!/bin/bash
source "$(dirname "$0")"/common.inc

cat <<EOF | $CC -o $t/a.o -c -xc -
#include <stdio.h>
void hello() {
  printf("Hello world\n");
}
EOF

lipo $t/a.o -create -output $t/fat.o

cat <<EOF | $CC -o $t/b.o -c -xc -
void hello();
int main() {
  hello();
}
EOF

> $t/trace
$CC --ld-path=$mold -o $t/exe $t/fat.o $t/b.o -Wl,-why_load,-trace_file,$t/trace 2> $t/log
$RUN $t/exe | grep 'Hello world'

# A universal object loads each time it is named. Only archive
# members belong in the archive trace and the -why_load report.
not grep -Fq 'fat.o' $t/log
not grep -Fq 'fat.o' $t/trace
not $CC --ld-path=$mold -o $t/exe $t/fat.o $t/b.o $t/fat.o 2> $t/dup
grep -q 'duplicate symbol' $t/dup
grep -q '_hello' $t/dup

# -force_load takes effect even if a file list also names the
# archive. With -all_load, both occurrences load the member.
ar rcs $t/liba.a $t/a.o
lipo -create $t/liba.a -output $t/libfat.a
echo $t/libfat.a > $t/list
echo 'int main() {}' | $CC -o $t/main.o -c -xc -
$CC --ld-path=$mold -o $t/forced $t/main.o -Wl,-filelist,$t/list,-force_load,$t/libfat.a
nm $t/forced | grep -q ' T _hello$'
not $CC --ld-path=$mold -o $t/dup-exe $t/main.o -Wl,-filelist,$t/list,-force_load,$t/libfat.a \
  -Wl,-all_load 2> $t/dup
grep -q 'duplicate symbol' $t/dup
grep -q '_hello' $t/dup

# ld-prime names an object of a fat file in a diagnostic by the fat
# file's real path, and a member of a fat archive by the archive's,
# the slice's architecture and the member's position.
for x in c d; do
  cat <<EOF2 | $CC -o $t/$x.o -c -xassembler -
.data
.globl _${x}0, _${x}1
_${x}0: .byte 0
_${x}1: .quad _main
.subsections_via_symbols
EOF2
done
lipo $t/c.o -create -output $t/fatc.o
rm -f $t/libd.a
ar rcs $t/libd.a $t/d.o
lipo $t/libd.a -create -output $t/libfatd.a
link() { $CC --ld-path=$mold -o $t/exe2 $t/b.o $t/a.o -Wl,-no_fixup_chains "$@"; }
if [ $ARCH = arm64e ]; then
  # Chained fixups are mandatory, so the link stops at the first pointer.
  not link $t/fatc.o 2> $t/log2
  not link $t/libfatd.a -Wl,-u,_d1 2>> $t/log2
else
  link $t/fatc.o $t/libfatd.a -Wl,-u,_d1 2> $t/log2
fi
grep -q "pointer not aligned.*'_c1' ($t/fatc.o(for architecture $ARCH))" $t/log2
grep -q "pointer not aligned.*'_d1' ($t/libfatd.a(for architecture $ARCH)(d.o))" $t/log2
