#!/bin/bash
source "$(dirname "$0")/common.inc"

cat > hello.c <<'EOF'
#include <stdio.h>
int main(void) {
  puts("hello");
}
EOF

# Make sure GCC actually found the linker in the build tree.
cc -Wl,--version hello.c 2>/dev/null | grep '^mold '
cc -o hello.exe hello.c -Wl,--as-needed,-Map,hello.map,--no-as-needed
./hello.exe | grep hello
grep mainCRTStartup hello.map

gcc -c hello.c -o "hello world.o"
echo '"hello world.o"' > objects.rsp
cc -Wl,@objects.rsp -o rsp.exe
./rsp.exe | grep hello

# Invoke mold under its own name so only the response file selects MinGW.
ln ../../../../ld.mold.exe mold.exe
echo '"-m" "i386pep" --help' > options.rsp
./mold.exe @options.rsp | grep 'Usage: ld -m i386pep'

cc -mwindows -o gui.exe hello.c
objdump -p gui.exe | grep 'Windows GUI'
