#!/usr/bin/env bash
. $(dirname $0)/common.inc

[ $MACHINE = $(uname -m) ] || skip

echo 'int main() {}' | clang -B. -flto -o /dev/null -xc - >& /dev/null || skip

cat <<EOF | clang -flto -c -o $t/a.o -xc -
#include <stdio.h>
__attribute__((visibility("hidden"))) void hello() { printf("Hello world\n"); }
EOF

cat <<EOF | clang -flto -c -o $t/b.o -xc -
void hello();
int main() { hello(); }
EOF

# With -r, the plugin compiles the bitcode into an object file that
# still defines every symbol, since it is going to be linked again.
clang -B. -r -o $t/c.o -flto $t/a.o $t/b.o
nm $t/c.o > $t/log
grep ' T hello$' $t/log
grep ' T main$' $t/log

clang -B. -o $t/exe $t/c.o
$t/exe | grep 'Hello world'
