#!/usr/bin/env bash
. $(dirname $0)/common.inc

# An ELFv1 toolchain may have no ELFv2 libc. Use the exit syscall directly.
cat <<EOF | $CC -c -o $t/a.o -xassembler -
  .abiversion 2
  .text
  .globl twice
  .type twice, @function
twice:
  add 3, 3, 3
  blr
EOF

cat <<EOF | $CC -mabi=elfv2 -ffreestanding -fno-stack-protector -O2 -c -o $t/b.o -xc - 2> /dev/null || skip
extern long twice(long);
long (*volatile fn)(long) = twice;
long n = 21;

void _start() {
  long x = fn(n);
  register long status __asm__("r3") = x != 42;
  register long nr __asm__("r0") = 1;
  __asm__ volatile("sc" : : "r"(nr), "r"(status) : "memory");
}
EOF

readelf -h $t/b.o | grep abiv2 || skip

./mold -m ppc64v2be -o $t/exe $t/a.o $t/b.o
readelf -h $t/exe | grep abiv2
$QEMU $t/exe
