#!/bin/bash
source "$(dirname "$0")/common.inc"

cat > lib.cc <<'EOF'
namespace api {
int answer() { return 42; }
}
extern "C" int public_one() { return 1; }
extern "C" int public_hidden() { return 2; }
extern "C" int internal() { return 3; }
EOF

cat > exports.map <<'EOF'
V1 {
  global: public_*;
  local: public_hidden; *;
};
V2 {
  global: extern "C++" { api::*; };
} V1;
EOF

cxx -shared lib.cc -Wl,--version-script=exports.map,--out-implib,libfoo.dll.a \
  -o foo.dll
objdump -p foo.dll > dump
if grep -E 'public_hidden|internal' dump; then
  exit 1
fi

cat > main.cc <<'EOF'
namespace api { int answer(); }
extern "C" int public_one();
int main() { return api::answer() != 42 || public_one() != 1; }
EOF
cxx main.cc libfoo.dll.a -o main.exe
./main.exe

# A version script only filters automatic exports.
echo '__declspec(dllexport) int explicit_export(void) { return 42; }' > explicit.c
echo '{ local: *; };' > hide.map
cc -shared explicit.c -Wl,--version-script,hide.map -o explicit.dll
objdump -p explicit.dll > dump
grep explicit_export dump

echo '{ local: *;' > bad.map
if cc -shared explicit.c -Wl,--version-script=bad.map -o bad.dll >& log; then
  exit 1
fi
grep 'bad.map.*expected' log
