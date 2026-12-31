#!/usr/bin/env bash
. $(dirname $0)/common.inc

case $MACHINE in
aarch64 | riscv64 | loongarch64 | s390x) ;;
*) skip ;;
esac

# If all loads of a GOT entry are relaxed, the entry shouldn't be created.
cat <<EOF | $CC -o $t/a.o -c -fPIC -xc -
extern int foo;
void print(int x);
int main() { print(foo); }
EOF

cat <<EOF | $CC -o $t/b.o -c -fPIC -xc -
#include <stdio.h>
int foo = 42;
void print(int x) { printf("%d\n", x); }
EOF

for flags in -no-pie -pie; do
  $CC -B. $flags -o $t/exe1 $t/a.o $t/b.o
  $QEMU $t/exe1 | grep '^42$'
  readelf -sW $t/exe1 > $t/log1
  not grep -F 'foo$got' $t/log1

  $CC -B. $flags -o $t/exe2 $t/a.o $t/b.o -Wl,--no-relax
  $QEMU $t/exe2 | grep '^42$'
  readelf -sW $t/exe2 > $t/log2
  grep -F 'foo$got' $t/log2
done

# A preemptible symbol still needs one.
$CC -B. -shared -o $t/c.so $t/b.o
$CC -B. -o $t/exe3 $t/a.o $t/c.so
$QEMU $t/exe3 | grep '^42$'
readelf -sW $t/exe3 | grep -F 'foo$got'

# There's no GOT entry to fall back on if a symbol is out of reach.
cat <<EOF | $CC -o $t/d.o -c -fPIC -xc -
__attribute__((section(".far"))) int foo = 42;
void print(int x) {}
EOF

not $CC -B. -o $t/exe4 $t/a.o $t/d.o -Wl,--section-start=.far=0x1000000000 |&
  grep 'against foo out of range'
