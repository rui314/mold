#!/bin/bash
source "$(dirname "$0")"/common.inc

[ "$ARCH" = arm64e ] && [ "$PLATFORM" = macos ] || skip

# In LC_ATOM_INFO a signed pointer shares its signing information
# with a 28-bit addend. Exercise a negative addend, one using the high
# seven bits and one in the large addend table, in both directions.
cat <<'END' | $CC -o $t/a.o -c -xassembler -
.data
.p2align 3
.globl _target, _p, _q, _r
_target: .quad 0
_p: .quad (_target - 7)@AUTH(da,0x1234,addr)
_q: .quad (_target + 0x1234567)@AUTH(db,0x5678)
_r: .quad (_target + 0x10000000)@AUTH(da,0xabcd,addr)
END

cat <<'END' | $CC -o $t/main.o -c -xc -
#include <stdint.h>
extern char target;
extern char *__ptrauth(2, 1, 0x1234) p;
extern char *__ptrauth(3, 0, 0x5678) q;
extern char *__ptrauth(2, 1, 0xabcd) r;
int main(void) {
  uintptr_t base = (uintptr_t)&target;
  return (uintptr_t)p != base - 7 || (uintptr_t)q != base + 0x1234567 ||
         (uintptr_t)r != base + 0x10000000;
}
END

merge() {
  $CC $1 -shared -o $t/lib.dylib $t/a.o -Wl,-make_mergeable
  $CC $2 -o $t/exe $t/main.o -Wl,-merge_library,$t/lib.dylib
  $RUN $t/exe
}
merge "" --ld-path=$mold
merge --ld-path=$mold ""
