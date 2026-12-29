#!/usr/bin/env bash
. $(dirname $0)/common.inc

[ $MACHINE = $(uname -m) ] || skip
echo 'int main() {}' | clang -B. -flto -o /dev/null -xc - || skip

echo '' | clang -S -emit-llvm -flto -o $t/a.ll -xc - || skip

cat <<'EOF' >> $t/a.ll
$foo = comdat any
@foo = global i32 42, comdat($foo)
EOF

cp $t/a.ll $t/b.ll

clang -S -emit-llvm -flto -o $t/a.bc $t/a.ll
clang -S -emit-llvm -flto -o $t/b.bc $t/b.ll

cat <<'EOF' | clang -o $t/c.o -c -flto -xc -
#include <stdio.h>
extern int foo;
int main() { printf("%d\n", foo); }
EOF

clang -B. -o $t/exe -flto $t/a.bc $t/b.bc $t/c.o
$QEMU $t/exe | grep 42

# A discarded IR definition must not preempt the native COMDAT.
clang -c -o $t/d.o $t/a.ll
clang -B. -o $t/exe -flto $t/a.bc $t/d.o $t/c.o
$QEMU $t/exe | grep 42

# The second IR copy alone defines this alias. The plugin must keep
# it even when the first copy wins the COMDAT group.
cat <<'EOF' >> $t/b.ll
@foo_alias = weak_odr hidden alias i32, i32* @foo
@ptr = global i32* @foo_alias
EOF
clang -flto -c -o $t/b.o $t/b.ll
echo 'extern int *ptr; int main() { return *ptr != 42; }' |
  clang -flto -c -o $t/main.o -xc -
clang -B. -flto -o $t/exe $t/a.bc $t/b.o $t/main.o
$QEMU $t/exe
