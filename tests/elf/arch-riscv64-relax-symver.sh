#!/usr/bin/env bash
. $(dirname $0)/common.inc

cat <<EOF | $CC -o $t/a.o -c -xassembler -
.option relax
  call foo
.globl impl
.symver impl, foo@@V
impl:
  ret
EOF

echo 'V {};' > $t/v.map
./mold -shared --relax -Ttext=0x10000 --version-script=$t/v.map -o $t/a.so $t/a.o

# Relaxing the call to a single JAL shifts both names by four bytes.
readelf --dyn-syms $t/a.so | grep '0000000000010004 .* impl$'
readelf --dyn-syms $t/a.so | grep '0000000000010004 .* foo@@V$'
