#!/usr/bin/env bash
. $(dirname $0)/common.inc

cat <<EOF | $CC -o $t/a.o -c -xc -fno-PIC -
__attribute__((section(".sum"))) __attribute__((aligned(8192))) void sum() {};
int x __attribute__((aligned(131072)));
int y __attribute__((common, aligned(262144)));
int main() {}
EOF

$CC -B. -o $t/exe1 $t/a.o
lines=$(readelf -Wl $t/exe1 | grep "LOAD")
filesize=$(wc -c < $t/exe1)

while read -ra row; do
  offset=${row[1]}
  vaddr=${row[2]}
  align=${row[-1]}
  (( offset <= filesize ))
  (( offset % align == vaddr % align ))
done <<< "$lines"
