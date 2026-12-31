#!/usr/bin/env bash
. $(dirname $0)/common.inc

case $MACHINE in
i686|arm*|ppc|mips|mipsel|mipsn32*|riscv32*|sh4*|m68k) skip ;;
esac

# An unresolved weak function resolves to address 0. If a program is linked
# more than 4 GiB away from it, no call relocation can encode a call to the
# function, but such a call is guarded by a null check and never executed.
cat <<EOF | $CC -o $t/a.o -c -xc - -fPIE
#include <stdio.h>
__attribute__((weak)) void foo(void);
int main() {
  if (foo)
    foo();
  printf("Hello world\n");
}
EOF

$CC -B. -o $t/exe $t/a.o -pie -Wl,-Ttext-segment=0x100000000
$QEMU $t/exe | grep 'Hello world'

# In a position-dependent executable, the address of foo is a link-time
# constant, but we still have to load it from the GOT because it's too far
# to compute relative to the PC. We pass -no-pie only to the linker because
# non-PIC startup files can't be linked at this address.
$CC -B. -o $t/exe2 $t/a.o -pie -Wl,-no-pie,-Ttext-segment=0x200000000
readelf -hW $t/exe2 | grep 'Type:.*EXEC'
$QEMU $t/exe2 | grep 'Hello world'
