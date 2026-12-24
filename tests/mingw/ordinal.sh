#!/bin/bash
source "$(dirname "$0")/common.inc"

cat > lib.c <<'EOF'
int f(void) { return 5; }
int hidden(void) { return 7; }
EOF

cat > main.c <<'EOF'
int f(void);
int main(void) { return f() != 5; }
EOF

echo 'EXPORTS
  f @11 NONAME' > api.def

# Supplying a .def file also disables automatic exports.
for linker in gcc cc; do
  "$linker" -shared lib.c api.def -o foo.dll -Wl,--out-implib,libfoo.dll.a
  objdump -p foo.dll > dump
  if grep hidden dump; then exit 1; fi
  cc main.c -L. -lfoo -o main.exe
  ./main.exe
done
