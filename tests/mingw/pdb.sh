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

# A standalone build ID has a CodeView entry but no PDB filename.
cc main.o -Wl,--build-id -o id.exe
test ! -f id.pdb
objdump -p id.exe | grep -E 'RSDS signature [0-9a-f]{32} age 1 pdb \(none\)'
cc main.o -Wl,--build-id,--build-id=none -o no-id.exe
objdump -p no-id.exe > dump
if grep 'RSDS' dump; then
  exit 1
fi

# GUID fields in the file are little-endian.
cc main.o -Wl,--pdb=explicit.pdb,--build-id=0x123456789abc -o explicit.exe
objdump -p explicit.exe | grep 'RSDS signature 123456789abc00000000000000000000'
grep -aF $'\x78\x56\x34\x12\xbc\x9a' explicit.pdb > /dev/null
