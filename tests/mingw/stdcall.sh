#!/bin/bash
source "$(dirname "$0")/common.inc"

# Win64 has no stdcall decoration. Accept flags shared with 32-bit
# builds without rewriting names or matching different symbols.
cat > lib.s <<'EOF'
.text
.globl foo@4
foo@4:
  mov $42, %eax
  ret
EOF

cc -shared lib.s -Wl,--kill-at,--add-stdcall-alias -o foo.dll
objdump -p foo.dll > dump
grep 'foo@4' dump
if grep -E ' foo[[:space:]]*$' dump; then
  exit 1
fi

echo 'int foo(void); int main(void) { return foo(); }' > main.c
if cc main.c lib.s -Wl,--disable-stdcall-fixup,--enable-stdcall-fixup -o bad.exe >& log; then
  exit 1
fi
grep 'undefined symbol: foo' log
