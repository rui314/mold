#!/usr/bin/env bash
. $(dirname $0)/common.inc

[ $MACHINE = x86_64 ] || skip

cat <<'EOF' | $CC -o $t/a.o -c -x assembler -
.section .text.foo,"axG",@progbits,foo,comdat
.globl foo
.type foo, @function
foo:
  .cfi_startproc
  ret
  .cfi_endproc
EOF

cat <<'EOF' | $CC -o $t/b.o -c -x assembler -
.section .text.foo,"axG",@progbits,foo,comdat
.globl foo
.type foo, @function
foo:
  .cfi_startproc
.Ldead:
  .globl bar
bar:
  ret
  .cfi_endproc

.section .debug_addr,"",@progbits
  .quad .Ldead + 26, bar + 8

.section .debug_ranges,"",@progbits
  .quad .Ldead + 26, bar + 8
EOF

cat <<'EOF' | $CC -o $t/c.o -c -x assembler -
.text
.globl _start
_start:
  call foo
  ret
EOF

$CC -B. -nostdlib -Wl,-e,_start -o $t/exe $t/a.o $t/b.o $t/c.o

# The FDE and debug relocations in b.o refer to a discarded COMDAT member.
test "$(readelf -wf $t/exe | grep -c 'FDE cie=')" = 1
# Both the local label and the global symbol need tombstones.
$OBJDUMP -s -j .debug_addr $t/exe | grep '0000 00000000 00000000 00000000 00000000'
$OBJDUMP -s -j .debug_ranges $t/exe | grep '0000 01000000 00000000 01000000 00000000'

# Even if a different file supplies the undefined symbol, b.o's debug
# relocations still refer to its discarded definition of bar.
echo '.globl bar' | $CC -c -o $t/d.o -x assembler -
./mold -e _start -o $t/exe2 $t/a.o $t/d.o $t/b.o $t/c.o
$OBJDUMP -s -j .debug_ranges $t/exe2 | grep '0000 01000000 00000000 01000000 00000000'
