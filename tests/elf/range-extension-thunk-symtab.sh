#!/usr/bin/env bash
. $(dirname $0)/common.inc

case $MACHINE in
  arm* | aarch64* | ppc*) ;;
  *) skip ;;
esac

# The call crosses output sections but is in range. Removing its thunk
# should leave no null symbols other than the first entry in .symtab.
cat <<EOF | $CC -c -o $t/a.o -xc -
__attribute__((section(".foo"))) int foo() { return 42; }
int _start() { return foo(); }
EOF

./mold -static -o $t/exe $t/a.o
readelf -Ws $t/exe | not grep -E '^ *[1-9][0-9]*:.*NOTYPE +LOCAL +DEFAULT +UND *$'

# The thunk name can be the last string in .strtab.
./mold -static -o $t/exe $t/a.o --retain-symbols-file=/dev/null

# .symtab_shndx must shrink along with .symtab.
if [ "$MACHINE" = aarch64 ]; then
  seq 1 65300 | sed 's/.*/.section .sec&,""\n.byte 0/' |
    $CC -c -xassembler -o $t/b.o -
  ./mold -static -o $t/exe $t/a.o $t/b.o
  readelf -WS $t/exe > $t/log
  symtab=$(awk '$2 == ".symtab" {print $(NF-4)}' $t/log)
  shndx=$(awk '$2 == ".symtab_shndx" {print $(NF-4)}' $t/log)
  [ $((0x$symtab / 24)) -eq $((0x$shndx / 4)) ]
fi
