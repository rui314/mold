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
cc -o hello.exe hello.c -Wl,-Map,hello.map
./hello.exe | grep hello
grep mainCRTStartup hello.map

gcc -c hello.c -o "hello world.o"
echo '"hello world.o"' > objects.rsp
cc -Wl,@objects.rsp -o rsp.exe
./rsp.exe | grep hello

cc -mwindows -o gui.exe hello.c
objdump -p gui.exe | grep 'Windows GUI'
