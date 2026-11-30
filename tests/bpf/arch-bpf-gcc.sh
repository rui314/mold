#!/usr/bin/env bash
. $(dirname $0)/common.inc

command -v bpf-none-gcc >/dev/null || skip "bpf-none-gcc is required"

# Objects compiled with GCC use the same conventions as those compiled with
# clang: SHT_REL relocations with a zero addend field, the actual addend
# stored in the instruction itself. Both -r and final links must work.

cat <<'EOF' | bpf-none-gcc -c -o $t/a.o -xc -
int g = 7;
int foo(void) { return g + 1; }
EOF

cat <<'EOF' | bpf-none-gcc -c -o $t/b.o -xc -
int foo(void);
int bar(void) { return foo() + 1; }
EOF

# Combining with -r must preserve the relocations.
./mold -r $t/a.o $t/b.o -o $t/c.o
readelf -h $t/c.o | grep -F 'Class:                             ELF64'
readelf -h $t/c.o | grep -E 'Machine:.*(Linux BPF|EM_BPF)'
readelf -SW $t/c.o | grep -Fw .rel.text | grep -w REL
readelf -r $t/c.o | grep -F R_BPF_64_64 | grep -Fw g
readelf -r $t/c.o | grep -F R_BPF_64_32 | grep -Fw foo

# A final link must apply all the relocations.
./mold $t/a.o $t/b.o -o $t/out 2> $t/err
grep -F 'entry symbol is not defined: _start' $t/err
readelf -r $t/out | not grep -F R_BPF

# The instruction that loads g must now contain g's address.
gaddr=$((16#$(readelf -sW $t/out | awk '$8 == "g" { print $2 }')))
imm=$(printf '%02x%02x%02x%02x' $((gaddr & 255)) $(((gaddr >> 8) & 255)) \
    $(((gaddr >> 16) & 255)) $(((gaddr >> 24) & 255)))
readelf -x .text $t/out | grep -F $imm

# The call instruction must contain the distance to foo in units of
# 8-byte instructions, minus one.
fooaddr=$((16#$(readelf -sW $t/out | awk '$8 == "foo" { print $2 }')))
callimm=$(printf '%02x%02x%02x%02x' $(((fooaddr / 8 - 1) & 255)) \
    $((((fooaddr / 8 - 1) >> 8) & 255)) $((((fooaddr / 8 - 1) >> 16) & 255)) \
    $((((fooaddr / 8 - 1) >> 24) & 255)))
readelf -x .text $t/out | grep -F $callimm
