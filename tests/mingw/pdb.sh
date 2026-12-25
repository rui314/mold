#!/bin/bash
source "$(dirname "$0")/common.inc"

echo 'int main(void) { return 0; }' > main.c
gcc -c main.c
mkdir symbols
cc main.o -Wl,--pdb=symbols/foo.pdb -o main.exe
grep -aF 'Microsoft C/C++ MSF 7.00' symbols/foo.pdb > /dev/null
objdump -p main.exe | grep 'RSDS .* age 1 pdb foo\.pdb)'
./main.exe

cc main.o -Wl,--pdb= -o default.exe
test -s default.pdb
objdump -p default.exe | grep 'RSDS .* age 1 pdb default\.pdb)'
