#!/usr/bin/env bash
. $(dirname $0)/common.inc

# Every kind of defined symbol must keep its visibility in a
# relocatable output.
cat <<'EOF' | $CC -fPIC -fcommon -c -o $t/a.o -xc -
#define HIDDEN __attribute__((visibility("hidden")))
#define PROTECTED __attribute__((visibility("protected")))

HIDDEN _Thread_local int hidden_tdata = 3;
HIDDEN _Thread_local int hidden_tbss;
PROTECTED _Thread_local int protected_tdata = 3;
HIDDEN int hidden_common;
HIDDEN int hidden_data = 3;
HIDDEN void hidden_func(void) {}
_Thread_local int default_tdata = 3;
int default_common;

__asm__(".globl hidden_abs\n"
        ".hidden hidden_abs\n"
        "hidden_abs = 3\n"
        ".section .rodata.str1.1,\"aMS\",%progbits,1\n"
        ".globl hidden_str\n"
        ".hidden hidden_str\n"
        "hidden_str: .string \"foo\"\n");
EOF

./mold -r -o $t/b.o $t/a.o
readelf -Ws $t/b.o > $t/log
grep -E 'TLS +GLOBAL +HIDDEN .* hidden_tdata$' $t/log
grep -E 'TLS +GLOBAL +HIDDEN .* hidden_tbss$' $t/log
grep -E 'TLS +GLOBAL +PROTECTED .* protected_tdata$' $t/log
grep -E 'GLOBAL +HIDDEN +COM +hidden_common$' $t/log
grep -E 'GLOBAL +HIDDEN +ABS +hidden_abs$' $t/log
grep -E 'GLOBAL +HIDDEN .* hidden_str$' $t/log
grep -E 'GLOBAL +HIDDEN .* hidden_data$' $t/log
grep -E 'GLOBAL +HIDDEN .* hidden_func$' $t/log
grep -E 'TLS +GLOBAL +DEFAULT .* default_tdata$' $t/log
grep -E 'GLOBAL +DEFAULT +COM +default_common$' $t/log

$CC -B. -shared -o $t/c.so $t/b.o
readelf -W --dyn-syms $t/c.so > $t/log2
grep default_tdata $t/log2
not grep hidden_ $t/log2

# Each module must keep using its own copy of a hidden thread-local
# variable even if it is linked through a relocatable object file.
cat <<'EOF' | $CC -fPIC -c -o $t/d.o -xc -
__attribute__((visibility("hidden"))) _Thread_local int counter = 5;
int get_counter(void) { return counter; }
EOF

./mold -r -o $t/e.o $t/d.o
$CC -B. -shared -o $t/libfoo.so $t/e.o

cat <<'EOF' | $CC -fPIC -c -o $t/f.o -xc -
#include <stdio.h>
_Thread_local int counter = 7;
int get_counter(void);
int main() { printf("%d %d\n", counter, get_counter()); }
EOF

$CC -B. -o $t/exe $t/f.o $t/libfoo.so
$QEMU $t/exe | grep '^7 5$'
