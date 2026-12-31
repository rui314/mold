#!/usr/bin/env bash
. $(dirname $0)/common.inc

cat <<'EOF' | $CC -c -x assembler -o $t/a.o -
.section .tdata,"awT",%progbits
.globl var
var: .long 1

.section .rodata.cst4,"aM",%progbits,4
.globl constant
constant: .long 2

.globl number
number = 3
.comm buffer,16,4
EOF

# The visibility can come from a different file than the definition.
cat <<'EOF' | $CC -c -x assembler -o $t/b.o -
.type var, %tls_object
.protected var
.protected constant
.protected number
.hidden buffer
EOF

./mold -r -o $t/c.o $t/a.o $t/b.o
readelf -Ws $t/c.o > $t/log
grep -E 'GLOBAL +HIDDEN +COM +buffer$' $t/log

./mold -shared -o $t/d.so $t/c.o
readelf -W --dyn-syms $t/d.so > $t/dynsym
not grep -w buffer $t/dynsym

for f in $t/log $t/dynsym; do
  grep -E 'TLS +GLOBAL +PROTECTED .* var$' $f
  grep -E 'GLOBAL +PROTECTED .* constant$' $f
  grep -E 'GLOBAL +PROTECTED +ABS +number$' $f
done
