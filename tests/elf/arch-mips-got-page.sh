#!/usr/bin/env bash
. $(dirname $0)/common.inc

# x and x+4 share a GOT slot. The signed low half of x+8 forces it
# to use a different slot. On O32 the assembler puts the GOT16 for
# x+8 after the one for x in the relocation table.
cat <<'EOF' | $CC -fPIC -c -o $t/a.o -xassembler-with-cpp -
.section .foo,"a"
x: .word 2, 3, 5

.text
.set noreorder
.globl sum
.ent sum
sum:
#if _MIPS_SIM != _ABIO32
#if __SIZEOF_POINTER__ == 4
# define PTR_L lw
#else
# define PTR_L ld
#endif
  .cpsetup $25, $8, sum
  PTR_L $6, %got_page(x)($28)
  PTR_L $7, %got_page(x+8)($28)
  lw $2, %got_ofst(x)($6)
  lw $3, %got_ofst(x+4)($6)
  lw $4, %got_ofst(x+8)($7)

  /* fixed and x have the same link-time value. Only x is rebased. */
  .hidden fixed
  PTR_L $5, %got_page(fixed)($28)
  lui $9, 0x10
  tne $5, $9
  .cpreturn
#else
  .cpload $25
  lw $7, %got(x+8)($28)
  lw $6, %got(x)($28)
  lw $2, %lo(x)($6)
  lw $3, %lo(x+4)($6)
  lw $4, %lo(x+8)($7)
#endif
  addu $2, $2, $3
  jr $31
  addu $2, $2, $4
.end sum
EOF

cat <<EOF | $CC -c -o $t/b.o -xc -
int sum();
int main() { return sum() != 10; }
EOF

$CC -B. -shared -o $t/c.so $t/a.o \
  -Wl,--section-start=.foo=0x107ff8,--defsym=fixed=0x107ff8
$CC -B. -o $t/exe1 $t/b.o $t/c.so
$QEMU $t/exe1

# Move x by one word in a partial link. Both halves must keep their addends.
echo '.section .foo,"a"; .word 0' | $CC -c -o $t/d.o -xassembler -
./mold -r -o $t/e.o $t/d.o $t/a.o
$CC -B. -shared -o $t/f.so $t/e.o \
  -Wl,--section-start=.foo=0x107ff4,--defsym=fixed=0x107ff8
$CC -B. -o $t/exe2 $t/b.o $t/f.so
$QEMU $t/exe2
