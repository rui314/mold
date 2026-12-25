#!/bin/bash
source "$(dirname "$0")/common.inc"

cat > lib.c <<'EOF'
int value = 40;
int add(int x) { return value + x; }
int unused_export(void) { return 0; }
EOF
cat > main.c <<'EOF'
extern int value;
int add(int);
int main(void) { return value != 40 || add(2) != 42; }
EOF
gcc -c main.c lib.c
gcc -shared lib.o -o libfoo.dll
cc -shared lib.o -o pref-foo.dll

# Use only the named exports that are actually referenced.
cc main.o -L. -lfoo -o main.exe
objdump -p main.exe > dump
grep 'DLL Name: libfoo.dll' dump
if grep unused_export dump; then
  exit 1
fi
./main.exe

cc main.o -L. -lfoo -Wl,--dll-search-prefix=pref-,--gc-sections -o pref.exe
objdump -p pref.exe | grep 'DLL Name: pref-foo.dll'
./pref.exe

# Use the name in the export directory, even if the input was renamed.
cp pref-foo.dll copy.dll
cc main.o copy.dll -o copy.exe
objdump -p copy.exe | grep 'DLL Name: pref-foo.dll'
./copy.exe

if cc main.o -L. -Wl,-Bstatic,-lfoo,-Bdynamic -o static.exe >& log; then
  exit 1
fi
grep 'cannot find -lfoo' log

# A library in the same directory has priority over a DLL.
ar rcs libfoo.a lib.o
cc main.o -L. -Wl,--dll-search-prefix=pref- -lfoo -o static.exe
objdump -p static.exe > dump
if grep 'DLL Name: .*foo.dll' dump; then
  exit 1
fi
./static.exe

# The RVA of a forwarder is inside the export directory.
echo 'EXPORTS forward = libfoo.add' > forward.def
cc -shared lib.o forward.def -o forward.dll
echo 'int forward(int); int main(void) { return forward(2) != 42; }' > forward.c
cc forward.c forward.dll -o forward.exe
./forward.exe

printf 'MZ' > broken.dll
if cc main.o broken.dll -o bad.exe >& log; then
  exit 1
fi
grep 'broken.dll: truncated DOS header' log
