#!/usr/bin/env bash
. $(dirname $0)/common.inc

# GNU ld makes the stack executable if an input file lacks .note.GNU-stack,
# and these options control its warning about that. mold makes the stack
# executable only if a -z option tells it to, so it accepts the options
# and ignores them.

cat <<EOF | $CC -o $t/a.o -c -xc -
#include <stdio.h>
int main() { printf("Hello world\n"); }
EOF

$CC -B. -o $t/exe $t/a.o -Wl,--warn-execstack -Wl,--warn-execstack-objects \
  -Wl,--no-warn-execstack -Wl,--error-execstack -Wl,--no-error-execstack
$QEMU $t/exe | grep 'Hello world'
