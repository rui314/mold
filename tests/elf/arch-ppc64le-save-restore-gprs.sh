#!/usr/bin/env bash
. $(dirname $0)/common.inc

cat <<EOF | $CC -o $t/a.o -c -xassembler -
  .globl _start
_start:
  blr
EOF

cat <<EOF | $CC -o $t/b.o -c -xassembler -
  .globl foo
foo:
  bl _savegpr0_29
  bl _restgpr0_29
EOF

# An unextracted archive member must not pull in the routines.
ar rcs $t/b.a $t/b.o
./mold -o $t/exe $t/a.o $t/b.a
readelf -SW $t/exe > $t/log
not grep -F .save_restore_regs $t/log

# Saving r29 falls through to the entries for r30 and r31. Restoring
# r29 returns before the separate sequence for r30 and r31.
./mold -o $t/exe $t/a.o $t/b.o
$OBJCOPY -O binary --only-section=.save_restore_regs $t/exe $t/code
[ "$(wc -c < $t/code)" -eq 44 ]
$OBJDUMP -d $t/exe > $t/log
grep -F '<_savegpr0_29>:' $t/log
grep -F '<_savegpr0_30>:' $t/log
grep -F '<_savegpr0_31>:' $t/log
grep -F '<_restgpr0_29>:' $t/log
not grep -F '<_restgpr0_30>:' $t/log

# Keep the instruction for r31 without overriding a user-defined symbol.
cat <<EOF | $CC -o $t/c.o -c -xassembler -
  .globl _savegpr0_31
_savegpr0_31:
  blr
EOF

./mold -o $t/exe $t/a.o $t/b.o $t/c.o
$OBJDUMP -t $t/exe | grep -E '\.text[[:space:]].* _savegpr0_31$'
$OBJCOPY -O binary --only-section=.save_restore_regs $t/exe $t/code2
cmp $t/code $t/code2

# If GC discards the input definition, label the instruction as usual.
./mold --gc-sections -e foo -o $t/exe $t/b.o $t/c.o
$OBJDUMP -t $t/exe | grep -E '\.save_restore_regs[[:space:]].* _savegpr0_31$'

# Drop both calls with foo, but keep the entry requested by -u.
# These routines must be local even if a DSO exports the same name.
./mold -shared -o $t/c.so $t/c.o
./mold --gc-sections -u _savegpr0_31 -o $t/exe $t/a.o $t/b.o $t/c.so
$OBJCOPY -O binary --only-section=.save_restore_regs $t/exe $t/code
[ "$(wc -c < $t/code)" -eq 12 ]
$OBJDUMP -t $t/exe | grep -E '\.save_restore_regs[[:space:]].* _savegpr0_31$'
