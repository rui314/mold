#!/usr/bin/env bash
. $(dirname $0)/common.inc

is_musl && skip

# glibc writes the address of r_debug to the word pointed to by
# DT_MIPS_RLD_MAP_REL. In a non-PIE the absolute tag points there too.
cat <<'END' | $CC -fPIC -c -o $t/a.o -xc -
#include <link.h>
#include <stdint.h>

int main() {
  uintptr_t addr = 0, rel = 0;
  for (ElfW(Dyn) *d = _DYNAMIC; d->d_tag != DT_NULL; d++) {
    if (d->d_tag == DT_MIPS_RLD_MAP)
      addr = d->d_un.d_ptr;
    if (d->d_tag == DT_MIPS_RLD_MAP_REL)
      rel = (uintptr_t)d + d->d_un.d_val;
  }
  if (!rel || (addr && addr != rel))
    return 1;
  struct r_debug *debug = *(struct r_debug **)rel;
  return !debug || !debug->r_map;
}
END

$CC -B. -no-pie -o $t/exe $t/a.o
readelf -Wd $t/exe | grep '(MIPS_RLD_MAP)'
$QEMU $t/exe

$CC -B. -pie -o $t/exe $t/a.o
readelf -Wd $t/exe | not grep '(MIPS_RLD_MAP)'
$QEMU $t/exe
