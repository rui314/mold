#!/bin/bash
source "$(dirname "$0")/common.inc"

cat > main.c <<'EOF'
int foo(int);
int main(void) {
  return foo(40) != 42;
}
EOF

cat > foo.c <<'EOF'
int foo(int x) {
  return x + 2;
}
EOF

# A debug reference to a discarded function must not keep it alive.
cat > dead.s <<'EOF'
.section .text$dead,"xr"
.linkonce discard
.globl dead
dead:
  ret
.section .debug_test,"dr"
.quad dead + 5
EOF

gcc -g -c main.c foo.c
cc main.o foo.o dead.s -Wl,--gc-sections,-Map,main.map -o main.exe
./main.exe

# The second compilation unit needs relocated offsets into other
# DWARF sections as well as the final address of foo.
addr=$(awk '$2 == "foo" { print $3 }' main.map)
addr2line -e main.exe "$addr" | grep 'foo.c:1'
objdump -s -j .debug_test main.exe | grep '00000000 00000000'

# GNU strip preserves the RVAs of the sections it keeps. Windows
# rejects an image with a gap where DWARF used to be.
strip -o external.exe main.exe
./external.exe

cc main.o foo.o dead.s -Wl,--gc-sections,-S -o stripped.exe
objdump -h stripped.exe > dump
if grep '\.debug_' dump; then
  exit 1
fi

# Loading the image at another address must not modify DWARF.
objdump -p main.exe | grep -c DIR64 > full.txt
objdump -p stripped.exe | grep -c DIR64 > stripped.txt
cmp full.txt stripped.txt

cc main.o foo.o -Wl,--disable-long-section-names -o short.exe
objdump -h short.exe | grep '\.debug_i '

echo '.section .longsection,"dr"; .long 1' > long.s
cc main.o foo.o long.s -s -Wl,--enable-long-section-names -o long.exe
objdump -h long.exe | grep '\.longsection '
