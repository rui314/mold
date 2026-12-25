#!/bin/bash
source "$(dirname "$0")/common.inc"

# GCC stores the explicit alignment in a -aligncomm directive.
echo 'int x __attribute__((aligned(256)));' > x.c
cat > main.c <<'EOF'
#include <stdint.h>
extern int x;
int main(void) { return (uintptr_t)&x % 256 != 0; }
EOF
cc -fcommon x.c main.c -Wl,--sort-common -o main.exe
./main.exe
