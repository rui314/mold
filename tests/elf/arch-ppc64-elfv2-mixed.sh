#!/usr/bin/env bash
. $(dirname $0)/common.inc

# ELFv1 and ELFv2 object files can't be linked together.

[ $MACHINE = ppc64 ] || skip

echo 'void foo() {}' | $CC -mabi=elfv2 -c -o $t/a.o -xc - 2> /dev/null || skip
readelf -h $t/a.o | grep abiv2 || skip

echo 'void foo(); void _start() { foo(); }' | $CC -mabi=elfv1 -c -o $t/b.o -xc - 2> /dev/null || skip

not ./mold -m elf64ppc -o $t/exe $t/a.o $t/b.o 2> $t/log
grep 'b.o: ELFv1 object file cannot be linked with ELFv2 ones' $t/log

not ./mold -m elf64ppc -o $t/exe $t/b.o $t/a.o 2> $t/log
grep 'b.o: ELFv1 object file cannot be linked with ELFv2 ones' $t/log
