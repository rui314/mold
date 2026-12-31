#!/usr/bin/env bash
. $(dirname $0)/common.inc

# Old MIPS dynamic linkers (glibc before 2.9) don't support
# R_MIPS_JUMP_SLOT. The CIE of non-PIC code made by old compilers has an
# absolute pointer to its personality routine, a function in a shared
# library. It is read from the GOT, as with GNU ld, instead of being
# called through a PLT entry.
cat <<EOF | $CC -fPIC -shared -o $t/a.so -xc -
#include <unwind.h>

int called;

_Unwind_Reason_Code personality(int v, _Unwind_Action a, _Unwind_Exception_Class c,
                                struct _Unwind_Exception *e, struct _Unwind_Context *ctx) {
  called = 1;
  return _URC_CONTINUE_UNWIND;
}
EOF

# The directive makes the CIE refer to the personality routine with
# DW_EH_PE_absptr, which is a R_MIPS_32 or R_MIPS_64 relocation.
cat <<EOF | $CC -fno-pic -mabicalls -mno-shared -fexceptions -c -o $t/b.o -xc -
extern void (*cb)(void);

void leaf(void) {
  asm volatile(".cfi_personality 0, personality");
  cb();
}
EOF

readelf -rW $t/b.o | sed -nE '/\.rel.*\.eh_frame/,/^$/p' |
  grep -E 'R_MIPS_(32|64) .*personality'

cat <<EOF | $CC -fPIC -fexceptions -c -o $t/c.o -xc -
#include <stdio.h>
#include <stdlib.h>
#include <unwind.h>

void (*cb)(void);
extern int called;
void leaf(void);
static struct _Unwind_Exception exc;

static _Unwind_Reason_Code stop(int v, _Unwind_Action a, _Unwind_Exception_Class c,
                                struct _Unwind_Exception *e, struct _Unwind_Context *ctx,
                                void *arg) {
  if (a & _UA_END_OF_STACK) {
    printf("called=%d\n", called);
    exit(0);
  }
  return _URC_NO_REASON;
}

static void thrower(void) { _Unwind_ForcedUnwind(&exc, stop, 0); }

int main() {
  cb = thrower;
  leaf();
  return 2;
}
EOF

$CC -B. -no-pie -o $t/exe $t/b.o $t/c.o $t/a.so -Wl,-rpath,$t
$QEMU $t/exe | grep '^called=1$'

readelf -SW $t/exe | not grep -E ' \.(plt|rel\.plt|got\.plt)'
