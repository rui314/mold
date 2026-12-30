#!/usr/bin/env bash
. $(dirname $0)/common.inc

# Only b.o's copy of foo defines bar. The pointer to bar is outside
# the group, so it survives whichever copy of foo we keep.
cat <<'EOF' | $CC -c -o $t/a.o -x assembler -
.section .data.foo,"awG",%progbits,foo,comdat
.globl foo
foo: .long 1
EOF

cat <<'EOF' | $CC -fPIC -c -o $t/b.o -xc -
#include <stdio.h>
__asm__(".pushsection .data.foo,\"awG\",%progbits,foo,comdat\n"
        ".balign 4\n"
        ".globl foo\n"
        "foo: .long 2\n"
        ".weak bar\n"
        ".hidden bar\n"
        ".type bar, %object\n"
        "bar: .long 42\n"
        ".size bar, .-bar\n"
        ".popsection\n");
extern int bar;
int *p = &bar;
int main() { printf("%d\n", p ? *p : -1); }
EOF

$CC -B. -o $t/exe1 $t/a.o $t/b.o
$QEMU $t/exe1 | grep '^-1$'
$CC -B. -o $t/exe2 $t/b.o $t/a.o
$QEMU $t/exe2 | grep '^42$'

# A partial link must preserve the reference and its binding.
./mold -r -o $t/ab.o $t/a.o $t/b.o
readelf -Ws $t/ab.o | grep -E 'OBJECT +WEAK +HIDDEN +UND +bar$'
readelf -Wr $t/ab.o | grep -w bar
$CC -B. -o $t/exe3 $t/ab.o
$QEMU $t/exe3 | grep '^-1$'

# Another file may still supply the missing definition.
echo 'int bar = 5;' | $CC -c -o $t/c.o -xc -
$CC -B. -o $t/exe4 $t/ab.o $t/c.o
$QEMU $t/exe4 | grep '^5$'

# Losing a definition cannot make a hidden reference bind to a DSO.
./mold -shared -o $t/provider.so $t/c.o
./mold -shared -o $t/lib.so $t/a.o $t/b.o $t/provider.so
readelf -W --dyn-syms $t/lib.so | not grep -w bar

# PROVIDE sees the same reference even without a partial link.
echo 'PROVIDE(bar = 0x42);' > $t/script.ld
./mold -shared -o $t/provided.so $t/a.o $t/b.o $t/script.ld
readelf -Ws $t/provided.so | grep -E '42 +.* ABS +bar$'

# A strong reference in another file still requires a definition.
echo 'extern int bar; int *q = &bar;' | $CC -c -o $t/d.o -xc -
not $CC -B. -o $t/exe5 $t/a.o $t/b.o $t/d.o |& grep 'undefined symbol: bar'
./mold -r -o $t/abd.o $t/a.o $t/b.o $t/d.o
readelf -Ws $t/abd.o | grep -E 'GLOBAL +HIDDEN +UND +bar$'

# A discarded definition supplies neither an address nor a size.
if [ $MACHINE = x86_64 -o $MACHINE = i686 ]; then
  cat <<'EOF' | $CC -c -o $t/size.o -x assembler -
.weak bar
.section .sizes,"a"
.long bar@SIZE + 1
EOF
  ./mold -shared -o $t/direct.so $t/a.o $t/b.o $t/size.o
  ./mold -shared -o $t/staged.so $t/ab.o $t/size.o
  ./mold -shared -o $t/live.so $t/b.o $t/a.o $t/size.o
  readelf -x .sizes $t/direct.so | grep " 01000000 "
  readelf -x .sizes $t/staged.so | grep " 01000000 "
  readelf -x .sizes $t/live.so | grep " 05000000 "
fi
