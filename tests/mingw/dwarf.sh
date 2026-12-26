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

# The loader requires the sections of an image to be adjacent, so
# strip must not leave a hole in front of .reloc.
strip main.exe -o no-dwarf.exe
./no-dwarf.exe

# Adding .reloc moves DWARF, and the symbols defined there with it.
cat > sym.c <<'EOF'
__attribute__((section(".debug_sym"))) const int sym = 42;
EOF

cat > use.c <<'EOF'
extern const int sym;
int main(void) {
  return sym != 42;
}
EOF

cc sym.c use.c -o sym.exe
./sym.exe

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
