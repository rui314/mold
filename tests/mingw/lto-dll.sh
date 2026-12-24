#!/bin/bash
source "$(dirname "$0")/common.inc"

cat > lib.c <<'EOF'
int value = 40;
int foo(int x) { return x + value; }
EOF

cat > main.c <<'EOF'
__declspec(dllimport) int foo(int);
extern int value;
int main(void) { return value != 40 || foo(2) != 42; }
EOF

# Neither definition has an external reference until auto-export runs.
cc -O2 -flto -shared lib.c -o foo.dll -Wl,--out-implib,libfoo.dll.a
cc -O2 -flto main.c libfoo.dll.a -o main.exe
./main.exe

# LTO can combine lib.c and the archive member in a single object.
# The member defines helper but only references value.
echo 'extern int value; int helper(void) { return value; }' > helper.c
gcc -O2 -flto -fno-fat-lto-objects -c helper.c
gcc-ar rcs libhelper.a helper.o
cc -O2 -flto -shared lib.c libhelper.a -Wl,-u,helper,--exclude-libs=libhelper.a -o foo.dll
objdump -p foo.dll > dump
if grep ' helper$' dump; then
  exit 1
fi
./main.exe
