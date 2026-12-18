#!/usr/bin/env bash
. $(dirname $0)/common.inc

# Emit the relocations for two FDEs in reverse order in both sections.
cat <<'EOF' | $CC -c -xassembler -o $t/a.o -
.text
.globl _start
_start: nop
foo: ret

.section .eh_frame,"a",@progbits
.Lcie: .long 16, 0; .byte 1; .asciz "zR"; .byte 1, 0x78, 16, 1, 0x1b, 0, 0, 0
.Lfde1: .long 16, . - .Lcie, 0, 1, 0
.Lfde2: .long 16, . - .Lcie, 0, 1, 0
.reloc .Lfde2+8, R_X86_64_PC32, foo
.reloc .Lfde1+8, R_X86_64_PC32, _start

# SFrame v3 with one frame row per function.
.section .sframe,"a"
.short 0xdee2
.byte 3, 4, 3, 0, -8, 0
.long 2, 2, 16, 0, 32
.Lidx1: .quad 0; .long 1, 0
.Lidx2: .quad 0; .long 1, 8
.byte 1, 0, 0, 0, 0, 0, 3, 8
.byte 1, 0, 0, 0, 0, 0, 3, 8
.reloc .Lidx2, R_X86_64_PC64, foo
.reloc .Lidx1, R_X86_64_PC64, _start
EOF

# Check .sframe even with versions of readelf that cannot decode it.
./mold -r -o $t/b.o $t/a.o
readelf -Wr $t/b.o | grep -E '\.rela\.sframe.*contains 2 entries'

./mold -o $t/exe -Ttext=0x400000 $t/b.o
readelf -wf $t/exe > $t/log
grep -F 'pc=0000000000400000..0000000000400001' $t/log
grep -F 'pc=0000000000400001..0000000000400002' $t/log
