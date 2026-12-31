#!/usr/bin/env bash
. $(dirname $0)/common.inc

# On RV32, a 32-bit value can represent any address or any distance between
# two addresses because addresses wrap around at 4 GiB.
for model in medlow medany; do
  cat <<EOF | $CC -march=rv32gc -mabi=ilp32 -mcmodel=$model -fno-PIC -O2 -o $t/a.o -c -xc - || skip
extern int foo;
int bar(int *);
int _start() { return bar(&foo) + 1; }
EOF

  ./mold -o $t/exe1 $t/a.o -Ttext=0x10000000 --defsym=foo=0xb0000010 --defsym=bar=0xa0000010

  $OBJDUMP -d $t/exe1 > $t/log
  grep 'b0000010 <foo>' $t/log
  grep 'jalr.*a0000010 <bar>' $t/log

  # .eh_frame is more than 2 GiB away from .text.
  ./mold -o $t/exe2 $t/a.o -Ttext=0x90000000 --defsym=foo=0xb0000010 --defsym=bar=0xa0000010 \
    --no-eh-frame-hdr
  readelf --debug-dump=frames $t/exe2 | grep 'pc=0*90000000\.\.'
done
