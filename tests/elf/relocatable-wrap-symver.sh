#!/usr/bin/env bash
. $(dirname $0)/common.inc

cat <<EOF | $CC -fPIC -c -o $t/a.o -xc -
void foo_v1();
void real_v1();
__asm__(".symver foo_v1, foo@V1");
__asm__(".symver real_v1, __real_foo@V1");
void bar() { foo_v1(); real_v1(); }
EOF

./mold -r --wrap=foo@V1 -o $t/b.o $t/a.o
readelf -Ws $t/b.o > $t/log
grep 'UND __wrap_foo@V1$' $t/log
grep 'UND foo@V1$' $t/log

./mold -r --wrap=foo -o $t/c.o $t/a.o
readelf -Ws $t/c.o > $t/log
grep 'UND foo@V1$' $t/log
grep 'UND __real_foo@V1$' $t/log
