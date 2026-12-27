#!/usr/bin/env bash
. $(dirname $0)/common.inc

# With only LLVM bitcode the ABI isn't known until the plugin emits
# machine code. An ELFv2 link needs an explicit emulation in this case.
cc="clang --target=powerpc64-linux-gnu -flto"
echo 'int foo() { return 42; }' | $cc -c -o $t/a.o -xc - >& /dev/null || skip
ld="$cc -B. -nostdlib -r -Wl,-plugin-opt=-target-abi=elfv2"
$ld -Wl,-m,ppc64v2be -o $t/b.o $t/a.o >& /dev/null || skip
readelf -h $t/b.o | grep abiv2

not $ld -o $t/c.o $t/a.o 2> $t/log
grep 'LTO.*ppc64v2be' $t/log
