#!/bin/bash
source "$(dirname "$0")"/common.inc

cat <<EOF | $CC -o $t/a.o -c -xc -
#include <ptrauth.h>
#include <stdio.h>

int main();

void print() {
  printf("%d\n", (char *)ptrauth_strip(&print, ptrauth_key_function_pointer) <
                 (char *)ptrauth_strip(&main, ptrauth_key_function_pointer));
}

int main() {
  print();
}
EOF

cat <<EOF > $t/order1
_print
_main
EOF

cat <<EOF > $t/order2
_main
_print
EOF

$CC --ld-path=$mold -o $t/exe1 $t/a.o -Wl,-order_file,$t/order1
$RUN $t/exe1 | grep '^1$'

$CC --ld-path=$mold -o $t/exe2 $t/a.o -Wl,-order_file,$t/order2
$RUN $t/exe2 | grep '^0$'
# Arch and object-file qualifiers: lines for other arches are ignored,
# and a file qualifier restricts the match to that object's symbols.
OTHER=x86_64; [ $ARCH = x86_64 ] && OTHER=arm64
cat <<EOF > $t/order3
$OTHER:_main
$ARCH:_print
_main
EOF
$CC --ld-path=$mold -o $t/exe3 $t/a.o -Wl,-order_file,$t/order3
$RUN $t/exe3 | grep '^1$'

cat <<EOF > $t/order4
nosuch.o:_main
a.o:_print
EOF
$CC --ld-path=$mold -o $t/exe4 $t/a.o -Wl,-order_file,$t/order4
$RUN $t/exe4 | grep '^1$'

# The qualifier is a leaf name: one with a directory names no file.
cat <<EOF > $t/order5
$t/a.o:_main
_print
EOF
$CC --ld-path=$mold -o $t/exe5 $t/a.o -Wl,-order_file,$t/order5
$RUN $t/exe5 | grep '^1$'

# A line names a subsection by any symbol of it, a C string's or a
# literal's label too. (ld-prime orders only by the names its -map
# gives subsections: a C string is known by its contents there, so its
# label orders nothing.)
cat <<EOF2 | $CC -o $t/s.o -c -xassembler -
.globl _main
.p2align 2
_main: ret
.section __TEXT,__cstring,cstring_literals
l_.str: .asciz "first"
l_.str.1: .asciz "second"
.section __TEXT,__const
lc1: .quad 1
lc2: .quad 2
.subsections_via_symbols
EOF2
printf 'l_.str.1\nlc2\n' > $t/order6
$CC --ld-path=$mold -o $t/exe6 $t/s.o -Wl,-order_file,$t/order6
otool -X -v -s __TEXT __cstring $t/exe6 | head -1 | grep -q 'second$'
[ "$(otool -X -s __TEXT __const $t/exe6 | head -1 | awk '{ print $2 + 0 }')" = 2 ]

# A parallel sort must keep all unlisted subsections in input order.
python3 - <<'PY' | $CC -o $t/items.o -c -xassembler -
print('.subsections_via_symbols')
print('.section __DATA,__items')
for i in range(12000):
    print(f'_item{i}: .long {i}')
PY
printf '_item11999\n_item6000\n' > $t/order7
$CC --ld-path=$mold -dynamiclib -o $t/items.dylib $t/items.o -Wl,-order_file,$t/order7
python3 - "$t/items.dylib" <<'PY'
import macho, struct, sys

m = macho.MachO(sys.argv[1])
items = struct.unpack('<12000I', m.contents(m.section('__items')))
assert items == (11999, 6000, *range(6000), *range(6001, 11999))
PY
