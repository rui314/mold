#!/usr/bin/env bash
. $(dirname $0)/common.inc

# In the medany code model, GCC may use AUIPC to compute the address of a
# weak symbol. If the symbol is unresolved and the program is linked at a
# high address, AUIPC can't reach address 0, so we replace it with LUI.
cat <<EOF | $CC -o $t/a.o -c -mcmodel=medany -fno-PIC -xc -
#include <stdio.h>
__attribute__((weak)) int foo(void);
int main() { printf("%d\n", foo ? foo() : 3); }
EOF

# We pass -no-pie only to the linker because non-PIC startup files can't be
# linked at this address.
$CC -B. -o $t/exe $t/a.o -pie -Wl,-no-pie,-Ttext-segment=0x200000000
$QEMU $t/exe | grep '^3$'
