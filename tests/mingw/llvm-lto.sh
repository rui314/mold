#!/bin/bash
source "$(dirname "$0")/common.inc"

if ! command -v clang >/dev/null || ! command -v llvm-ar >/dev/null; then
  echo skipped
  exit 0
fi

echo 'int helper(void) { return 42; }' > helper.c
echo 'int helper(void); int answer(void) { return helper(); }' > api.c
echo 'int answer(void); int main(void) { return answer() != 42; }' > main.c

for mode in full thin; do
  clang --target=x86_64-w64-windows-gnu -O2 -flto=$mode -c api.c helper.c
  llvm-ar rcs libhelper.a helper.o

  # Preserve both automatic exports even if LLVM could inline helper.
  cc -shared api.o libhelper.a -o foo.dll
  objdump -p foo.dll > dump
  grep ' helper$' dump

  # Force helper to survive code generation even though it is private.
  cc -shared api.o libhelper.a -Wl,-u,helper,--exclude-libs=ALL \
    -Wl,--out-implib,libfoo.dll.a -o foo.dll
  objdump -p foo.dll > dump
  if grep ' helper$' dump; then
    exit 1
  fi
  cc main.c libfoo.dll.a -o main.exe
  ./main.exe
done
