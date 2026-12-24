#!/usr/bin/env bash
. $(dirname $0)/common.inc

# Big-endian PPC64 usually uses ELFv1, but musl uses ELFv2. Both use the
# same `-m elf64ppc`, so we have to look at input files to tell which.
# https://github.com/rui314/mold/issues/1699

[ $MACHINE = ppc64 ] || skip

# An assembly file usually has no ABI version in its ELF header.
cat <<EOF | $CC -mabi=elfv2 -c -o $t/a.o -xassembler -
  .text
  .globl get_foo
  .type get_foo, @function
get_foo:
  addis 3, 2, foo@got@ha
  ld 3, foo@got@l(3)
  blr
EOF

not grep abiv2 <(readelf -h $t/a.o)

# We can't use libc because a cross compiler for ELFv1 doesn't come with
# an ELFv2 one.
cat <<EOF | $CC -mabi=elfv2 -O2 -ffreestanding -fno-stack-protector -c -o $t/b.o -xc - 2> /dev/null || skip
char foo[] = "Hello world\n";
extern char *get_foo(void);
char *(*volatile fp)(void) = get_foo;

static long syscall(long nr, long a, long b, long c) {
  register long r0 __asm__("r0") = nr;
  register long r3 __asm__("r3") = a;
  register long r4 __asm__("r4") = b;
  register long r5 __asm__("r5") = c;
  __asm__ volatile("sc" : "+r"(r0), "+r"(r3), "+r"(r4), "+r"(r5)
                   :: "r6", "r7", "r8", "r9", "r10", "r11", "r12",
                      "cr0", "ctr", "memory");
  return r3;
}

void _start(void) {
  if (get_foo() == foo && fp() == foo)
    syscall(4, 1, (long)foo, 12);
  syscall(1, 0, 0, 0);
}
EOF

readelf -h $t/b.o | grep abiv2 || skip

# The first file doesn't always tell the ABI.
./mold -m elf64ppc -o $t/exe1 $t/a.o $t/b.o
readelf -h $t/exe1 | grep abiv2
not grep -F .opd <(readelf -WS $t/exe1)
$QEMU $t/exe1 | grep 'Hello world'

./mold -o $t/exe2 $t/b.o $t/a.o
readelf -h $t/exe2 | grep abiv2
$QEMU $t/exe2 | grep 'Hello world'

rm -f $t/c.a
ar rcs $t/c.a $t/a.o
./mold -m elf64ppc -o $t/exe3 $t/b.o $t/c.a
$QEMU $t/exe3 | grep 'Hello world'

# -r should keep the ABI version.
./mold -m elf64ppc -r -o $t/d.o $t/a.o $t/b.o
readelf -h $t/d.o | grep abiv2
./mold -m elf64ppc -o $t/exe4 $t/d.o
$QEMU $t/exe4 | grep 'Hello world'
