#!/usr/bin/env bash
. $(dirname $0)/common.inc

cat <<EOF > $t/a.c
char foo[4000L * 1000 * 1000];
EOF

cat <<EOF > $t/b.c
char bar[1000 * 1000];
EOF

cat <<EOF > $t/c.c
#include <stdio.h>

extern char foo[4000L * 1000 * 1000];
extern char bar[1000 * 1000];

int main() {
  printf("%d %d\n", foo[0], bar[0]);
}
EOF

# In the small code model, all symbols must be within 2 GiB. bar isn't
# because it comes after foo.
flags="-c -fPIC -fno-common -Wa,-mrelax-relocations=yes"
$CC -o $t/a.o $flags $t/a.c
$CC -o $t/b.o $flags $t/b.c
$CC -o $t/c.o $flags $t/c.c

not $CC -B. -o $t/exe1 $t/a.o $t/b.o $t/c.o |&
  grep 'GOTPCRELX against `bar. is out of range; .* relink with --no-relax'

$CC -B. -o $t/exe1 $t/a.o $t/b.o $t/c.o -Wl,--no-relax
$QEMU $t/exe1 | grep '^0 0$'

# In the medium code model, large data can be anywhere.
$CC -o $t/d.o $flags -mcmodel=medium $t/a.c
$CC -o $t/e.o $flags -mcmodel=medium $t/b.c
$CC -o $t/f.o $flags -mcmodel=medium $t/c.c

$CC -B. -o $t/exe2 $t/d.o $t/e.o $t/f.o
$QEMU $t/exe2 | grep '^0 0$'
