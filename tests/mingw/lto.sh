#!/bin/bash
source "$(dirname "$0")/common.inc"

cat > main.c <<'EOF'
int foo(int);
int main(void) { return foo(40) != 42; }
EOF

echo 'int foo(int x) { return x + 2; }' > foo.c
cat > unused.c <<'EOF'
void missing(void);
__attribute__((constructor)) static void init(void) { missing(); }
int unused(void) { return 0; }
EOF

gcc -O2 -g -flto -fno-fat-lto-objects -c main.c foo.c unused.c

# The plugin must skip the unused member and pass the archive offset
# of foo.o to lto-wrapper. A thin archive refers to the file itself.
gcc-ar rcs libfoo.a unused.o foo.o
gcc-ar rcsT thin.a unused.o foo.o
cc -O2 -g -flto main.o libfoo.a -o main.exe
./main.exe

# A reference from a regular object prevents internalization.
gcc -c main.c -o native.o
cc -flto native.o thin.a -o main.exe
./main.exe

# A fat object also works without the plugin. A slim one needs it.
gcc -flto -ffat-lto-objects -c foo.c -o fat.o
cc -fno-lto native.o fat.o -o main.exe
./main.exe
if cc -fno-lto native.o foo.o -o main.exe >& log; then
  exit 1
fi
grep 'GCC LTO object requires a linker plugin' log

# Diagnose conflicting definitions before the plugin drops one.
# GNU ld also processes repeated occurrences of the same object.
for obj in fat.o ./foo.o; do
  if cc -flto main.o foo.o "$obj" -o main.exe >& log; then
    exit 1
  fi
  grep 'duplicate symbol: foo' log
done
