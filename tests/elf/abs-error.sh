#!/usr/bin/env bash
. $(dirname $0)/common.inc

[ $MACHINE = aarch64 ] && skip
[ $MACHINE = ppc64 ] && skip
[ $MACHINE = ppc64le ] && skip
[ $MACHINE = s390x ] && skip
[[ $MACHINE = loongarch* ]] && skip

cat <<EOF | $CC -fPIC -c -o $t/a.o -xassembler -
.globl foo
foo = 3;
EOF

cat <<EOF | $CC $nonpic -c -o $t/b.o -xc -
#include <stdio.h>
extern char foo;
int main() { printf("foo=%p\n", &foo); }
EOF

not $CC -B. -o $t/exe -pie $t/a.o $t/b.o -Wl,-z,text |&
  grep 'recompile with -fPIC'

# An absolute symbol in a DSO has no backing section to copy from.
./mold -shared -o $t/a.so $t/a.o
not $CC -B. -o $t/exe -no-pie $t/b.o $t/a.so |&
  grep 'cannot create a copy relocation for absolute symbol'

# Only foo moves with the DSO's load address. Even though bar has the
# same value, copying foo must not create an alias for bar.
echo 'char foo = 1;' | $CC -fPIC -c -o $t/c.o -xc -
./mold -shared -o $t/c.so $t/c.o --section-start=.data=0x100000 --defsym=bar=0x100000
$CC -B. -o $t/exe -no-pie $t/b.o $t/c.so
readelf -Wr $t/exe | grep 'COPY.*foo'
readelf -W --dyn-syms $t/exe | not grep ' bar$'
