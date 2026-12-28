#!/usr/bin/env bash
. $(dirname $0)/common.inc

# Clear $25 in the delay slot. The LA25 stub must set it to the
# address of foo so that the PIC prologue can compute the GP.
cat <<'EOF' | $CC -o $t/a.o -c -xassembler - -fno-pic -fno-pie
  .abicalls
  .option pic0
  .set noreorder
  .globl main
main:
  j foo
  move $25, $0
EOF

cat <<EOF | $CC -o $t/b.o -c -xc - -fPIC -O2
volatile int x = 42;
int foo() { return x != 42; }
EOF

$CC -B. -no-pie -o $t/exe $t/a.o $t/b.o
$QEMU $t/exe

# The first partial link sets STO_MIPS_PIC and the second must preserve it.
./mold -r -o $t/c.o $t/a.o $t/b.o
./mold -r -o $t/d.o $t/c.o
readelf -Ws $t/d.o | grep '\[MIPS PIC\] .* foo$'

# Also exercise stubs above 4 GiB on N64.
opts=
[[ $MACHINE = mips64* ]] && opts=-Wl,--image-base=0x120000000
$CC -B. -no-pie -o $t/exe $t/d.o $opts
$QEMU $t/exe
