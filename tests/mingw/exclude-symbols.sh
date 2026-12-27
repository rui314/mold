#!/bin/bash
source "$(dirname "$0")/common.inc"

# LLVM embeds a MinGW -exclude-symbols directive in .drectve sections
# (Rust does this for its own symbols). It must be accepted and keep
# the named symbols out of the automatic exports.
cat > lib.c <<'EOF'
int keep_me(void) { return 1; }
int hidden_one(void) { return 2; }
int hidden_two(void) { return 3; }
__attribute__((used, section(".drectve")))
static const char drectve[] = "-exclude-symbols:hidden_one,hidden_two";
EOF

cc -shared lib.c -o foo.dll
objdump -p foo.dll > dump
grep keep_me dump
if grep -E 'hidden_one|hidden_two' dump; then
  exit 1
fi

# The directive also applies to symbols in a pulled archive member,
# and accepting it must not break executables, where automatic
# exports do not apply.
cat > builtins.c <<'EOF'
int hidden_builtin(void) { return 42; }
__attribute__((used, section(".drectve")))
static const char drectve[] = "-exclude-symbols:hidden_builtin";
EOF

cat > main.c <<'EOF'
int hidden_builtin(void);
int keep_me(void) { return hidden_builtin(); }
int main(void) { return keep_me() != 42; }
EOF

gcc -c builtins.c
ar rcs libbuiltins.a builtins.o
cc -shared main.c libbuiltins.a -o builtins.dll
objdump -p builtins.dll > dump
grep keep_me dump
if grep hidden_builtin dump; then
  exit 1
fi

cc main.c libbuiltins.a -o main.exe
./main.exe
