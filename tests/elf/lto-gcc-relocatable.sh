#!/usr/bin/env bash
. $(dirname $0)/common.inc

echo 'int main() {}' | $GCC -B. -flto -o /dev/null -xc - >& /dev/null || skip

# Older GCC versions compile the IR to machine code even with -r.
echo 'int main() {}' | $GCC -flto -r -nostdlib -o $t/test.o -xc - >& /dev/null || skip
readelf -SW $t/test.o | grep -F .gnu.lto_ || skip

cat <<EOF | $GCC -flto -ffat-lto-objects -c -o $t/a.o -xc -
#include <stdio.h>
void hello() { printf("Hello world\n"); }
EOF

cat <<EOF | $GCC -flto -ffat-lto-objects -c -o $t/b.o -xc -
void hello();
void greet() { hello(); }
EOF

cat <<EOF | $GCC -c -o $t/c.o -xc -
void greet();
int main() { greet(); }
EOF

# With -r, GCC merges the IR of the input files and writes it to the
# output file, which is again a FAT LTO object if they are.
$GCC -B. -r -o $t/d.o -flto -ffat-lto-objects $t/a.o $t/b.o
readelf -SW $t/d.o | grep -F .gnu.lto_

# The output file can be linked with and without LTO.
$GCC -B. -o $t/exe1 -fno-lto $t/c.o $t/d.o
$QEMU $t/exe1 | grep 'Hello world'

$GCC -B. -o $t/exe2 -flto $t/c.o $t/d.o
$QEMU $t/exe2 | grep 'Hello world'
