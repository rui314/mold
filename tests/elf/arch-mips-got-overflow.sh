#!/usr/bin/env bash
. $(dirname $0)/common.inc

# A secondary GOT has 0xfff0 bytes within reach of GP. Leave just one
# slot for GOT_PAGE references. The long reference to wide can go
# beyond GP+32767.
cat <<'EOF' > $t/a.S
#if __SIZEOF_POINTER__ == 8
#define LOAD ld
#define ADD daddu
#else
#define LOAD lw
#define ADD addu
#endif

#ifdef LARGE
  lui $2, %got_hi(wide)
#if _MIPS_SIM != _ABIO32
  ADD $2, $2, $28
  LOAD $2, %got_lo(wide)($2)
.macro ref
  LOAD $2, %got_disp(v\@)($28)
.endm
  LOAD $2, %got_page(x)($28)
  LOAD $2, %got_page(x+4)($28)
#else
  addu $2, $2, $28
  lw $2, %got_lo(wide)($2)
.macro ref
  lw $2, %got(v\@)($28)
.endm
  lw $2, %got(x)($28)
  addiu $2, $2, %lo(x)
  lw $2, %got(x+4)($28)
  addiu $2, $2, %lo(x+4)
#endif
.rept 0xfff0 / __SIZEOF_POINTER__ - 1
  ref
.endr

.section .foo,"a"
x: .word 1, 2
#endif

.section .init,"ax"
  lw $2, wide

.section .table,"a"
.globl target
.hidden target
#ifdef LARGE
target:
#endif
#if __SIZEOF_POINTER__ == 8
  .gpdword target
#else
  .gpword target
#endif
EOF

# Both .init fragments share a GP. Their short references to wide must
# not use a short slot in the secondary GOT used by .text.
$CC -fPIC -c -o $t/i.o $t/a.S
$CC -fPIC -c -o $t/a.o -DLARGE $t/a.S

# Only the final address of .foo determines whether x and x+4 need
# one slot or two.
./mold -shared -o $t/b.so $t/i.o $t/a.o --section-start=.foo=0x1000000
$OBJDUMP -d -j .text $t/b.so | grep 'lui.*v0,0x1$'

# These jump tables have identical input bytes and relocations, but
# their offsets from the two GPs are different. ICF must keep both.
./mold -shared --icf=all --ignore-data-address-equality -o $t/icf.so \
  $t/i.o $t/a.o --section-start=.foo=0x1000000
$OBJCOPY -O binary -j .table $t/icf.so $t/table
case $MACHINE in
mips | mipsel | mipsn32 | mipsn32el) word=4 ;;
mips64 | mips64el) word=8 ;;
esac
[ "$(wc -c < $t/table)" -eq $((2 * word)) ]
od -An -v -tx$word $t/table | awk '$1 != $2 { ok=1 } END { exit !ok }'

not ./mold -shared -o $t/c.so $t/i.o $t/a.o --section-start=.foo=0x1007ffc |&
  grep 'GOT overflow'
