#!/bin/bash
source "$(dirname "$0")"/common.inc

# Every pointer dyld fixes up should be 8-aligned, as the links of a
# fixup chain are words. For a deployment target that gets chained
# fixups by default, an unaligned one is a warning if the image has
# classic dyld info. With chained fixups, an arm64 link fails at one; an
# x86-64 image gets classic dyld info instead, which dyld applies at
# any alignment. For an older target nothing is said.

# _r0 puts the pointers of _r1 and _r2 off 8-byte boundaries.
cat <<EOF | $CC -o $t/a.o -c -xassembler -
.section __DATA,__foo
.globl _r0
_r0: .byte 1
.globl _r1
_r1: .quad _bar
.quad _bar
.globl _r2
_r2: .quad _bar
.subsections_via_symbols
EOF
cat <<EOF | $CC -o $t/b.o -c -xc -
#include <string.h>
int bar = 3;
extern char r1[], r2[];
int main() {
  void *p, *q, *s;
  memcpy(&p, r1, 8);
  memcpy(&q, r1 + 8, 8);
  memcpy(&s, r2, 8);
  return !(p == &bar && q == &bar && s == &bar);
}
EOF

if is_arm64; then
  not $CC --ld-path=$mold -o $t/exe $t/a.o $t/b.o 2> $t/log
  grep -q "pointer not aligned.*'_r1'" $t/log
else
  $CC --ld-path=$mold -o $t/exe $t/a.o $t/b.o 2> $t/log
  grep -q 'disabling chained fixups because of unaligned pointers' $t/log
  grep -q "warning: pointer not aligned.*'_r1' " $t/log
  grep -q "warning: pointer not aligned.*'_r1'+0x8 " $t/log
  grep -q "warning: pointer not aligned.*'_r2' " $t/log
  otool -l $t/exe > $t/lc
  grep -q LC_DYLD_INFO_ONLY $t/lc
  not grep -q LC_DYLD_CHAINED_FIXUPS $t/lc
  $RUN $t/exe
fi

# An unaligned pointer in any section fails an arm64 chain.
cat <<EOF | $CC -o $t/d.o -c -xassembler -
.section __DATA,__const
.globl _c0
_c0: .byte 1
.globl _c1
_c1: .quad _bar
.data
.globl _d0
_d0: .byte 1
.globl _d1
_d1: .quad _bar
.subsections_via_symbols
EOF
echo 'int bar = 3; int main() { return 0; }' | $CC -o $t/m.o -c -xc -
if is_arm64; then
  not $CC --ld-path=$mold -o $t/exe1 $t/d.o $t/m.o 2> $t/log1
  grep -q 'pointer not aligned' $t/log1
fi

# arm64e cannot fall back to classic dyld info, even when requested.
if [ $ARCH = arm64e ]; then
  not $CC --ld-path=$mold -o $t/exe2 $t/a.o $t/b.o -Wl,-no_fixup_chains 2> $t/log2
  grep -q "pointer not aligned.*'_r1'" $t/log2
else
  $CC --ld-path=$mold -o $t/exe2 $t/a.o $t/b.o -Wl,-no_fixup_chains 2> $t/log2
  not grep -q 'disabling chained fixups' $t/log2
  grep -q "warning: pointer not aligned.*'_r1' " $t/log2
  grep -q "warning: pointer not aligned.*'_r2' " $t/log2
  $RUN $t/exe2
fi

$mold -r -arch $ARCH -o $t/r.o $t/a.o 2> $t/log3
not grep -q aligned $t/log3

cat <<EOF | $CC -o $t/c.o -c -xassembler - -mmacosx-version-min=11.0
.section __DATA,__foo
.globl _r0
_r0: .byte 1
.globl _r1
_r1: .quad _bar
.quad _bar
.globl _r2
_r2: .quad _bar
.subsections_via_symbols
EOF
echo 'int bar = 3; extern char r1[]; int main() { return !r1[0]; }' |
  $CC -o $t/e.o -c -xc - -mmacosx-version-min=11.0
if [ $ARCH = arm64e ]; then
  not $CC --ld-path=$mold -o $t/exe4 $t/c.o $t/e.o -mmacosx-version-min=11.0 2> $t/log4
  grep -q "pointer not aligned.*'_r1'" $t/log4
elif ! on_simulator; then
  $CC --ld-path=$mold -o $t/exe4 $t/c.o $t/e.o -mmacosx-version-min=11.0 2> $t/log4
  not grep -q aligned $t/log4
fi

# A CFString constant is aligned to a pointer whatever its section
# says; ld-prime warns of a section that says otherwise, in every
# object it reads.
cat <<EOF | $CC -o $t/f.o -c -xassembler -
.section __TEXT,__cstring,cstring_literals
L_s: .asciz "hi"
.section __DATA,__cfstring
.p2align 2
L_c: .quad ___CFConstantStringClassReference
.long 1992
.space 4
.quad L_s
.quad 2
.data
.globl _cf
.p2align 3
_cf: .quad L_c
EOF
echo 'extern void *cf; int main() { return !cf; }' | $CC -o $t/g.o -c -xc -
$CC --ld-path=$mold -o $t/exe5 $t/g.o $t/f.o -framework CoreFoundation 2> $t/log5
grep -q "section __DATA/__cfstring is not pointer aligned in $t/f.o$" $t/log5
not grep -q 'pointer not aligned' $t/log5
$RUN $t/exe5
$mold -r -arch $ARCH -o $t/r.o $t/f.o 2> $t/log6
grep -q "section __DATA/__cfstring is not pointer aligned in $t/f.o$" $t/log6
rm -f $t/lib.a
ar rcs $t/lib.a $t/f.o
echo 'int main() { return 0; }' | $CC -o $t/h.o -c -xc -
$CC --ld-path=$mold -o $t/exe7 $t/h.o $t/lib.a 2> $t/log7
grep -q "section __DATA/__cfstring is not pointer aligned in $t/lib.a(f.o)$" $t/log7

# -unaligned_pointers turns those warnings into an error, which stops at
# the first unaligned pointer, or silences them (x86-64 still gives
# chained fixups up, saying so). An arm64 image with chained fixups
# fails all the same, with a warning if the option says warning.
if [ $ARCH = arm64e ]; then
  not $CC --ld-path=$mold -o $t/exe8 $t/a.o $t/b.o -Wl,-no_fixup_chains \
    -Wl,-unaligned_pointers,suppress 2> $t/log8
  grep -q "pointer not aligned.*'_r1'" $t/log8
else
  $CC --ld-path=$mold -o $t/exe8 $t/a.o $t/b.o -Wl,-no_fixup_chains \
    -Wl,-unaligned_pointers,suppress 2> $t/log8
  not grep -q aligned $t/log8
fi
not $CC --ld-path=$mold -o $t/exe9 $t/a.o $t/b.o -Wl,-no_fixup_chains \
  -Wl,-unaligned_pointers,error 2> $t/log9
grep -q "pointer not aligned.*'_r1' " $t/log9
not grep -q 'warning: pointer not aligned' $t/log9
[ "$(grep -c 'pointer not aligned' $t/log9)" = 1 ]
if [ $ARCH = arm64e ]; then
  not $CC --ld-path=$mold -o $t/exe10 $t/c.o $t/e.o -mmacosx-version-min=11.0 \
    -Wl,-unaligned_pointers,warn 2> $t/log10
  grep -q "pointer not aligned.*'_r1'" $t/log10
elif ! on_simulator; then
  $CC --ld-path=$mold -o $t/exe10 $t/c.o $t/e.o -mmacosx-version-min=11.0 \
    -Wl,-unaligned_pointers,warn 2> $t/log10
  grep -q "pointer not aligned.*'_r1' " $t/log10
fi
if is_arm64; then
  not $CC --ld-path=$mold -o $t/exe11 $t/a.o $t/b.o -Wl,-unaligned_pointers,warning 2> $t/log11
  grep -q 'warning: unaligned pointer errors are fatal when using chained fixups' $t/log11
  grep -q "pointer not aligned.*'_r1' " $t/log11
else
  $CC --ld-path=$mold -o $t/exe11 $t/a.o $t/b.o -Wl,-unaligned_pointers,suppress 2> $t/log11
  grep -v '^+' $t/log11 | sed -E 's/^(ld|mold): //' > $t/msgs11
  [ "$(cat $t/msgs11)" = 'warning: disabling chained fixups because of unaligned pointers' ]
  $RUN $t/exe11
fi
not $mold -o $t/exe12 $t/a.o -unaligned_pointers foo 2> $t/log12
grep -q -- '-unaligned_pointers invalid option (warning | error | suppress)' $t/log12

# Only the pointers dyld fixes up in the image count: not those of a
# subsection dead stripping drops, nor one to an absolute symbol, which
# nothing slides.
cat <<EOF | $CC -o $t/u.o -c -xassembler -
.data
.globl _u0, _u1, _u2, _u3
_u0: .byte 1
_u1: .quad _bar
_u2: .byte 1
_u3: .quad _abs, _own
.globl _own
_own = 0x1234
.subsections_via_symbols
EOF
cat <<EOF | $CC -o $t/abs.o -c -xassembler -
.globl _abs
_abs = 0x5678
EOF
echo 'int bar = 3; extern char u3[]; int main() { return !u3[0]; }' | $CC -o $t/n.o -c -xc -
$CC --ld-path=$mold -o $t/exe13 $t/n.o $t/u.o $t/abs.o -Wl,-dead_strip 2> $t/log13
not grep -q 'pointer not aligned' $t/log13
$RUN $t/exe13
