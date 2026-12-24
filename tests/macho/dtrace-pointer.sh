#!/bin/bash
source "$(dirname "$0")"/common.inc

# A pointer in data to a DTrace symbol, which nothing defines, is left
# to dyld as a bind by flat lookup, addend and all, chained or classic;
# the symbol gets no symbol table entry.
# Use plain pointers as a C initializer taking a function's address
# plus an offset cannot be expressed as a signed pointer on arm64e.
cat <<'EOF' | $CC -o $t/a.o -c -xassembler -
.data
.p2align 3
.globl _ptrs
_ptrs:
.quad ___dtrace_probe$foo$bar$v1 + 8
.quad ___dtrace_isenabled$foo$bar$v1
EOF
echo 'int main() { return 0; }' | $CC -o $t/main.o -c -xc -

for opt in -Wl,-fixup_chains -Wl,-no_fixup_chains; do
  $CC --ld-path=$mold -o $t/exe $t/main.o $t/a.o $opt
  dyld_info -fixups $t/exe > $t/fixups
  grep -q 'bind  <flat-namespace>/___dtrace_probe$foo$bar$v1 + 0x8$' $t/fixups
  grep -q 'bind  <flat-namespace>/___dtrace_isenabled$foo$bar$v1$' $t/fixups
  not grep -q rebase $t/fixups
  nm -m $t/exe > $t/syms
  not grep -q dtrace $t/syms
done
