#!/bin/bash
source "$(dirname "$0")/common.inc"

cat > lib.c <<'EOF'
int value = 42;
int add(int x) { return value + x; }
EOF

cat > main.c <<'EOF'
__declspec(dllimport) int add(int);
extern int value;
int *ptr = &value;
int main(void) {
  if (value != 42 || *ptr != 42)
    return 1;
  *ptr = 10;
  return add(5) != 15;
}
EOF

# Read a GNU import library. Both the pointer initializer and the
# reference to the variable need runtime pseudo-relocations.
gcc -shared lib.c -o foo.dll -Wl,--out-implib,libfoo.dll.a
cc main.c -L. -lfoo -Wl,--no-allow-shlib-undefined -o main.exe
./main.exe

# Without runtime pseudo-relocations, only live references that need
# the CRT should fail. An explicit dllimport uses the IAT directly.
if cc main.c -L. -lfoo -Wl,--disable-runtime-pseudo-reloc -o bad.exe >& log; then
  exit 1
fi
grep 'auto-import of value requires runtime pseudo-relocations' log
cc main.c -L. -lfoo -Wl,--disable-runtime-pseudo-reloc,--enable-runtime-pseudo-reloc -o main.exe
./main.exe

cat > explicit.c <<'EOF'
__declspec(dllimport) extern int value;
int main(void) { return value != 42; }
EOF
cat > unused.s <<'EOF'
.section .data$unused,"dw"
.linkonce discard
.globl unused
unused:
  .quad value
EOF
cc explicit.c unused.s -L. -lfoo -Wl,--disable-runtime-pseudo-reloc,--gc-sections -o explicit.exe
./explicit.exe

# Read mold's short imports with both linkers.
cc -shared lib.c -o foo.dll -Wl,--allow-shlib-undefined,--out-implib=libfoo.dll.a \
  -Wl,--fatal-warnings,-Bsymbolic-functions
cc main.c -L. -lfoo -o main.exe
./main.exe
gcc main.c -L. -lfoo -o main.exe
./main.exe

# Meson's --allow-shlib-undefined does not relax checks on object files.
if cc main.c -L. -lfoo -o bad.exe \
     -Wl,--allow-shlib-undefined,--disable-auto-import >& log; then
  exit 1
fi
grep 'undefined symbol: value' log
