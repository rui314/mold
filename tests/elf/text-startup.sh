#!/usr/bin/env bash
. $(dirname $0)/common.inc

# .text.startup and .text.exit are output sections of their own, and
# they are placed right after .init and .fini, before the other code.

cat <<EOF | $CC -o $t/a.o -c -xc -fPIC -
#include <stdio.h>

__attribute__((constructor, section(".text.startup.foo")))
void foo() { printf("foo "); }

__attribute__((destructor, section(".text.exit.bar")))
void bar() { printf("bar\n"); }

void baz() { printf("baz "); }
EOF

# Keep both sides of the call PIC to avoid a .text.la25 stub on MIPS.
cat <<EOF | $CC -o $t/b.o -c -xc -fPIC -
void baz();
int main() { baz(); }
EOF

# Prints the names of the code sections in the order they are laid out.
code_sections() {
  readelf -SW $1 | sed -n 's/.*\] \(\.[^ ]*\) .* AX .*/\1/p' | tr '\n' ' '
}

order='^(\.init \.fini )?\.text\.startup \.text\.exit .*\.text $'

$CC -B. -o $t/c.so -shared $t/a.o
code_sections $t/c.so | grep -E "$order"

$CC -B. -o $t/exe1 $t/a.o $t/b.o
code_sections $t/exe1 | grep -E "$order"
$QEMU $t/exe1 | grep 'foo baz bar'

# No section is created if no input file has such code.
$CC -B. -o $t/exe2 $t/b.o $t/c.so
code_sections $t/exe2 | not grep -F .text.startup
code_sections $t/exe2 | not grep -F .text.exit
$QEMU $t/exe2 | grep 'foo baz bar'
