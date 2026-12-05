#!/usr/bin/env bash
. $(dirname $0)/common.inc

[ $MACHINE = $(uname -m) ] || skip

echo 'int main() {}' | clang -B. -flto -ffat-lto-objects -o /dev/null -xc - >& /dev/null || skip

cat <<EOF | clang -O2 -flto -ffat-lto-objects -c -o $t/a.o -xc -
#include <stdio.h>
void hello() { printf("Hello world\n"); }
EOF

cat <<EOF | clang -O2 -flto -ffat-lto-objects -c -o $t/b.o -xc -
void hello();
int main() { hello(); }
EOF

# Old versions of clang accept -ffat-lto-objects and ignore it.
readelf -SW $t/a.o 2> /dev/null | grep -F .llvm.lto || skip

# With LLVM's plugin, FAT LTO objects are linked as LTO objects: `hello`
# is inlined into `main` and removed.
clang -B. -o $t/exe1 -O2 -flto $t/a.o $t/b.o
$t/exe1 | grep 'Hello world'
nm $t/exe1 > $t/log1
not grep -w hello $t/log1

# Without the plugin, they are regular object files.
clang -B. -o $t/exe2 -O2 $t/a.o $t/b.o
$t/exe2 | grep 'Hello world'
nm $t/exe2 > $t/log2
grep -w hello $t/log2

# The last of --fat-lto-objects and --no-fat-lto-objects wins.
clang -B. -o $t/exe3 -O2 -flto $t/a.o $t/b.o -Wl,--no-fat-lto-objects
$t/exe3 | grep 'Hello world'
nm $t/exe3 > $t/log3
grep -w hello $t/log3

clang -B. -o $t/exe4 -O2 -flto $t/a.o $t/b.o \
  -Wl,--no-fat-lto-objects,--fat-lto-objects
$t/exe4 | grep 'Hello world'
nm $t/exe4 > $t/log4
not grep -w hello $t/log4

# FAT LTO objects in an archive
rm -f $t/c.a
ar rc $t/c.a $t/a.o

clang -B. -o $t/exe5 -O2 -flto $t/b.o $t/c.a
$t/exe5 | grep 'Hello world'
nm $t/exe5 > $t/log5
not grep -w hello $t/log5

# With -r, the output file contains only the code compiled from the bitcode.
clang -B. -r -o $t/d.o -O2 -flto $t/a.o $t/b.o
readelf -SW $t/d.o > $t/log6
not grep -F .llvm.lto $t/log6
nm $t/d.o > $t/log7
grep ' T hello$' $t/log7
grep ' T main$' $t/log7

clang -B. -o $t/exe6 $t/d.o
$t/exe6 | grep 'Hello world'
