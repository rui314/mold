#!/usr/bin/env bash
. $(dirname $0)/common.inc

# LLVM bitcode doesn't tell whether it's for ELFv1 or ELFv2, so if there are
# only bitcode files, we have to see what the LTO plugin has compiled.

[ $MACHINE = ppc64 ] || skip

# Ask clang where its plugin is.
plugin=$(clang -### -flto -fuse-ld=bfd -xc /dev/null 2>&1 | grep -o '[^" ]*LLVMgold.so') || skip
[ -f "$plugin" ] || skip

clang_v2="clang --target=powerpc64-linux-musl -mabi=elfv2 -ffreestanding -flto"

cat <<EOF | $clang_v2 -c -o $t/a.o -xc - || skip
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

char msg[] = "Hello world\n";
void hello(void) { syscall(4, 1, (long)msg, 12); }
void quit(void) { syscall(1, 0, 0, 0); }
EOF

cat <<EOF | $clang_v2 -c -o $t/b.o -xc -
void hello(void);
void quit(void);
void _start(void) { hello(); quit(); }
EOF

./mold -m elf64ppc -plugin "$plugin" -r -o $t/c.o $t/a.o $t/b.o
readelf -h $t/c.o | grep abiv2
readelf -sW $t/c.o | grep 'localentry.* hello$'

./mold -m elf64ppc -o $t/exe1 $t/c.o
$QEMU $t/exe1 | grep 'Hello world'

./mold -m elf64ppc -plugin "$plugin" -o $t/exe2 $t/a.o $t/b.o
readelf -h $t/exe2 | grep abiv2
$QEMU $t/exe2 | grep 'Hello world'

# Bitcode for ELFv1 still works.
echo 'void foo() {}' | clang --target=powerpc64-linux-gnu -flto -c -o $t/d.o -xc -
./mold -m elf64ppc -plugin "$plugin" -r -o $t/e.o $t/d.o
readelf -WS $t/e.o | grep -F .opd

# It can't be linked with ELFv2 files.
echo 'void bar() {}' | $CC -mabi=elfv2 -ffreestanding -c -o $t/f.o -xc -
not ./mold -m elf64ppc -plugin "$plugin" -shared -o $t/g.so $t/d.o $t/f.o 2> $t/log
grep 'ELFv1 object file cannot be linked with ELFv2 ones' $t/log
