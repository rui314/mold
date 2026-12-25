#!/bin/bash
source "$(dirname "$0")/common.inc"

echo 'int main(void) { return 0; }' | gcc -c -x c - -o main.o
cc main.o -Wl,--major-os-version,6,--minor-os-version=1 \
  -Wl,--major-subsystem-version=8,--subsystem=console:7.2 \
  -Wl,--minor-subsystem-version=3,--tsaware,--no-bind,--no-isolation \
  -Wl,--wdmdriver,--no-seh,--forceinteg -o flags.exe
objdump -p flags.exe > dump
grep -E '^MajorOSystemVersion[[:space:]]+6' dump
grep -E '^MinorOSystemVersion[[:space:]]+1' dump
grep -E '^MajorSubsystemVersion[[:space:]]+7' dump
grep -E '^MinorSubsystemVersion[[:space:]]+3' dump
grep -E '^DllCharacteristics[[:space:]]+0000afe0' dump

# Removing base relocations disables ASLR. Re-enabling ASLR restores
# the relocations but leaves high-entropy ASLR off.
cc main.o -Wl,--disable-reloc-section -o fixed.exe
objdump -p fixed.exe > dump
grep 'relocations stripped' dump
grep -E '^DllCharacteristics[[:space:]]+00000100' dump
objdump -h fixed.exe > sections
if grep '\.reloc' sections; then
  exit 1
fi

cc main.o -Wl,--disable-reloc-section,--dynamicbase -o dynamic.exe
objdump -p dynamic.exe | grep -E '^DllCharacteristics[[:space:]]+00000140'
objdump -h dynamic.exe | grep '\.reloc'
./dynamic.exe

cc main.o -Wl,--default-image-base-low -o low.exe
objdump -p low.exe | grep -E '^ImageBase[[:space:]]+0000000000400000'
./low.exe

cc -shared main.o -Wl,--default-image-base-low,--disable-auto-image-base -o low.dll
objdump -p low.dll | grep -E '^ImageBase[[:space:]]+0000000010000000'
