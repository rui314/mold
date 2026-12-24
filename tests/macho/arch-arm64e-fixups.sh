#!/bin/bash
source "$(dirname "$0")"/common.inc

[ "$ARCH" = arm64e ] && [ "$PLATFORM" = macos ] || skip

# Mix plain and signed pointers in one chain. The two binds of arr
# have different addends: one goes in the import table, the other in
# the pointer itself. Pass through -r to check that it preserves the
# signing information in the upper half of the pointer.
echo 'int arr[1001] = { 4, 5 };' | $CC -mmacosx-version-min=11 -shared \
  --ld-path=$mold -o $t/lib.dylib -xc -

cat <<EOF2 | $CC -mmacosx-version-min=11 -o $t/a.o -c -xc -
#include <stdio.h>

extern int arr[1001];
int data[] = { 1, 2 };
int local(void) { return 42; }
int (*volatile f)(void) = local;
int (*volatile g)(const char *) = puts;
int *__ptrauth(2, 1, 0x1234) volatile p = arr + 1;
int *__ptrauth(3, 0, 0x5678) volatile q = data + 1;
int *r = arr + 1000;
int *s = data;

int main() {
  if (f() != 42 || *p != 5 || *q != 2 || r[-1000] != 4 || *s != 1)
    return 1;
  return g("hello") < 0;
}
EOF2
$mold -r -o $t/b.o $t/a.o

check() {
  local format=$1
  shift
  $CC --ld-path=$mold -o $t/exe $t/b.o $t/lib.dylib "$@" 2> $t/log
  $RUN $t/exe | grep '^hello$'
  dyld_info -fixups -fixup_chains $t/exe > $t/out
  grep -Eq "pointer_format: +$format " $t/out
  grep -q 'auth-bind .*_arr .*div=0x1234 ad=1 key=DA' $t/out
  grep -q 'auth-rebase .*div=0x5678 ad=0 key=DB' $t/out
}

check 1 -mmacosx-version-min=11
check 12 -mmacosx-version-min=12
check 12 -mmacosx-version-min=12 -Wl,-undefined,dynamic_lookup
check 1 -mmacosx-version-min=12 -Wl,-no_fixup_chains
grep -q 'bind opcodes are no longer supported with arm64e, switching to chained fixups' $t/log

# The linker fills bits 51..62 in each authenticated pointer.
python3 - "$t" <<'PY'
import macho, sys
t = sys.argv[1]
m = macho.MachO(t + '/a.o')
s = m.section('__data')
off = s.offset + next(a for _, a, info in m.relocs(s) if info >> 28 == 11)
m.set_u32(off + 4, 0)
m.save(t + '/unsigned.o')
m.set_u32(off + 4, 0x80080000)
m.save(t + '/reserved.o')
PY
not $mold -r -o $t/b.o $t/unsigned.o 2> $t/log
grep -q 'content should have 1 in the high bit' $t/log
not $mold -r -o $t/b.o $t/reserved.o 2> $t/log
grep -q "content should have 0's in bits 51..62" $t/log
