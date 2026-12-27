#!/usr/bin/env bash
. $(dirname $0)/common.inc

# Simulate objects from older toolchains which leave e_flags unset.
cat <<EOF | $CC -c -o $t/v1.o -xassembler -
  .section .opd, "aw"
  .quad 0, 0, 0
EOF

cat <<EOF | $CC -c -o $t/v2.o -xassembler - || skip
  .text
  .globl func
  .type func, @function
func:
  nop
  nop
  .localentry func, .-func
  blr
EOF

for i in v1 v2; do
  printf '\0\0\0\0' | dd of=$t/$i.o bs=1 seek=48 conv=notrunc
  ./mold -r -o $t/$i.ro $t/$i.o
  readelf -h $t/$i.ro | grep abi$i
done

not ./mold -r -o $t/c.o $t/v1.o $t/v2.o 2> $t/log
grep ppc64v2be $t/log
not ./mold -m ppc64v2be -r -o $t/c.o $t/v1.o 2> $t/log
grep ppc64v1be $t/log

# Skip a library of the wrong ABI even if it has no explicit ABI tag.
mkdir -p $t/old $t/new
ar crs $t/old/libfoo.a $t/v1.o
ar crs $t/new/libfoo.a $t/v2.o
./mold -m ppc64v2be -r -u func -L$t/old -L$t/new -o $t/c.o -lfoo
nm $t/c.o | grep ' T func$'
