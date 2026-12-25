#!/bin/bash
source "$(dirname "$0")/common.inc"

cat > lib.c <<'EOF'
__thread int tls_value = 42;
int helper(void) { return tls_value; }
int another_function(void) { return 1; }
int common_value;
EOF

echo 'int unused_member(void) { return 0; }' > unused.c
echo 'int helper(void); int call_helper(void) { return helper(); }' > root.c
gcc -fcommon -c lib.c unused.c
ar rcs libfoo.a lib.o unused.o

# Only extracted members contribute exports. The TLS template and
# the startup code from libmingw32.a must not be exported.
cc -shared root.c libfoo.a -o foo.dll -Wl,--out-implib,libfoo.dll.a
objdump -p foo.dll > dump
grep another_function dump
if grep -E 'unused_member|tls_value|__mingw_' dump; then
  exit 1
fi

cat > main.c <<'EOF'
int helper(void), call_helper(void);
__declspec(dllimport) extern int common_value;
int main(void) { return helper() != 42 || call_helper() != 42 || common_value; }
EOF
cc main.c libfoo.dll.a -o main.exe
./main.exe

# Exclude library symbols without hiding the object that calls them.
for libs in 'unrelated.a:LIBFOO.A' ALL; do
  cc -shared root.c libfoo.a -Wl,--exclude-libs="$libs" -o filtered.dll
  objdump -p filtered.dll > dump
  grep call_helper dump
  if grep -E 'another_function|common_value' dump; then
    exit 1
  fi
done

# Explicit exports survive both exclusions even with --export-all-symbols.
echo 'EXPORTS another_function' > keep.def
cc -shared root.c libfoo.a keep.def -Wl,--export-all-symbols,--exclude-libs=ALL \
  -Wl,--exclude-symbols=call_helper:another_function -o filtered.dll
objdump -p filtered.dll > dump
grep another_function dump
if grep -E 'call_helper|common_value' dump; then
  exit 1
fi
