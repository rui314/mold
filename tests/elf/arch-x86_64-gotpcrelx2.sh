#!/usr/bin/env bash
. $(dirname $0)/common.inc

# A relaxed GOT load doesn't use the symbol's GOT entry, so we shouldn't
# create it. arch-x86_64-gotpcrelx.sh covers symbols that are out of reach.
cat <<EOF | $CC -o $t/a.o -c -x assembler -Wa,-mrelax-relocations=yes -
.globl main
main:
  sub \$8, %rsp
  mov foo@GOTPCREL(%rip), %rax
  mov (%rax), %edi
  call *print@GOTPCREL(%rip)
  xor %eax, %eax
  add \$8, %rsp
  ret
.section .note.GNU-stack,"",@progbits
EOF

cat <<EOF | $CC -o $t/b.o -c -xc - -fPIC
#include <stdio.h>
int foo = 42;
void print(int x) { printf("%d\n", x); }
EOF

for flags in -no-pie -pie; do
  $CC -B. $flags -o $t/exe $t/a.o $t/b.o
  $QEMU $t/exe | grep '^42$'
  readelf -W --symbols $t/exe > $t/log
  not grep -F 'foo$got' $t/log
  not grep -F 'print$got' $t/log
done

# These symbols are out of reach even though all sections are small.
cat <<EOF | $CC -o $t/c.o -c -x assembler -Wa,-mrelax-relocations=yes -
.globl main, foo
main:
  mov foo@GOTPCREL(%rip), %rax
  mov __rela_iplt_start@GOTPCREL(%rip), %rax
  xor %eax, %eax
  ret
.set foo, main + 0x200000000
.section .note.GNU-stack,"",@progbits
EOF

for flags in -no-pie -pie; do
  $CC -B. $flags -o $t/exe2 $t/c.o
  $QEMU $t/exe2
  readelf -W --symbols $t/exe2 > $t/log2
  grep -F 'foo$got' $t/log2
done

# A large alignment can put a section out of reach. FreeBSD can't run a
# program with such an alignment, so only look at the output.
cat <<EOF | $CC -o $t/d.o -c -x assembler -Wa,-mrelax-relocations=yes -
.globl main, bar
main:
  mov bar@GOTPCREL(%rip), %rax
  ret
.section .far,"aw",@nobits
bar: .zero 4
.section .note.GNU-stack,"",@progbits
EOF

for flags in -no-pie -pie; do
  $CC -B. $flags -o $t/exe3 $t/d.o -Wl,--section-align=.far=0x100000000
  readelf -W --symbols $t/exe3 > $t/log3
  grep -F 'bar$got' $t/log3
done
