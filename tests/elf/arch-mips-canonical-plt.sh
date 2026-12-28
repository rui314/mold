#!/usr/bin/env bash
. $(dirname $0)/common.inc

# musl's MIPS loader resolves the DSO's GOT entry to the definition
# even when the executable has a canonical PLT entry.
is_musl && skip

cat <<EOF | $CC -B. -o $t/a.so -shared -fPIC -O2 -xc -
typedef int (*fn)(int);
int foo(int x) { return x + 1; }
static fn volatile ptr = foo;
fn from_got() { return foo; }
fn from_data() { return ptr; }
EOF

# GCC needs 32-bit symbol addresses to emit direct calls on N64.
cat <<EOF | $GCC -o $t/b.o -c -xc - -O2 -fno-pic -fno-pie -mplt -msym32
typedef int (*fn)(int);
int foo(int);
fn from_got(), from_data();

int main() {
  return foo(41) != 42 || foo != from_got() || foo != from_data();
}
EOF

$GCC -B. -no-pie -o $t/exe $t/b.o $t/a.so -Wl,-Ttext-segment=0x400000
readelf -Ws $t/exe | grep 'LOCAL.*foo\$plt$'
readelf -Ws $t/exe | grep -E ' [0-9]+ _PROCEDURE_LINKAGE_TABLE_$'
readelf -Wr $t/exe | grep 'R_MIPS_JUMP_SLOT .*foo'
readelf -W --dyn-syms $t/exe | grep '\[MIPS PLT\] *UND foo'
$QEMU $t/exe
