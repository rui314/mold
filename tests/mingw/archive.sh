#!/bin/bash
source "$(dirname "$0")/common.inc"

echo 'int f(void) { return 1; }' > shared.c
echo 'int f(void) { return 2; }' > static.c
echo 'int f(void); int main(void) { return f() != EXPECTED; }' > main.c

mkdir lib
cc -shared shared.c -o foo.dll -Wl,--out-implib,lib/libfoo.dll.a
gcc -c static.c -o static.o
ar rcs lib/libfoo.a static.o

cc main.c -DEXPECTED=1 -lfoo -Llib -o main.exe
./main.exe
# -L applies to the entire command line, even after popping the state.
cc main.c -DEXPECTED=2 -Wl,--push-state,-Bstatic -lfoo -Llib \
  -Wl,--pop-state -o main.exe
./main.exe
cc main.c -DEXPECTED=1 -Wl,--push-state,-Bstatic -Llib \
  -Wl,--pop-state -lfoo -o main.exe
./main.exe
cc main.c -DEXPECTED=2 -Llib -Wl,-Bstatic -lfoo -Wl,-Bdynamic -o main.exe
./main.exe
cc main.c -DEXPECTED=2 -Llib -l:libfoo.a -o main.exe
./main.exe
mv lib/libfoo.a lib/other
cc main.c -DEXPECTED=2 -Llib -l:other -o main.exe
./main.exe
