#!/usr/bin/env bash
. $(dirname $0)/common.inc

[ $MACHINE = x86_64 ] || skip
supports_ifunc || skip

cat <<'EOF' | $CC -c -x assembler -o $t/a.o -
.section .text.foo,"axG",@progbits,foo,comdat
.globl foo
foo:
  mov $42, %eax
  ret
EOF

cat <<'EOF' | $CC -c -x assembler -o $t/b.o -
.section .text.foo,"axG",@progbits,foo,comdat
.globl foo
foo:
  mov $42, %eax
  ret
.weak bar
.hidden bar
.type bar, @gnu_indirect_function
bar:
  lea foo(%rip), %rax
  ret

.data
.globl ptr
ptr: .quad bar
EOF

cat <<'EOF' | $CC -fPIE -c -xc -o $t/c.o -
#include <stdio.h>
extern int (*ptr)(void);
int main() { printf("%d\n", ptr ? ptr() : -1); }
EOF

# Only b.o has a resolver for bar. Dropping it must not produce an
# IRELATIVE relocation that would call a resolver at address zero.
./mold -r -o $t/ab.o $t/a.o $t/b.o
readelf -Ws $t/ab.o | grep -E ' FUNC +WEAK +HIDDEN +UND +bar$'
for objs in "$t/a.o $t/b.o" "$t/ab.o"; do
  $CC -B. -pie -o $t/exe $objs $t/c.o
  readelf -Wr $t/exe | not grep IRELATIVE
  $QEMU $t/exe | grep '^-1$'
done

$CC -B. -pie -o $t/exe $t/b.o $t/a.o $t/c.o
$QEMU $t/exe | grep '^42$'
