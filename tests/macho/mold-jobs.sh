#!/bin/bash
source "$(dirname "$0")"/common.inc

is_mold || skip

# MOLD_JOBS=1 uses the same lock as the ELF linker, whether or not
# the work runs in a child process.
echo 'int main(void) { return 0; }' | $CC -c -xc - -o $t/a.o
export XDG_RUNTIME_DIR=$PWD/$t
for opt in --fork --no-fork; do
  rm -f $t/mold-lock
  MOLD_JOBS=1 $CC --ld-path=$mold -o $t/exe $t/a.o -Wl,$opt,--perf 2> $t/log
  test -f $t/mold-lock
  grep -q 'objects: 1 alive' $t/log
  $RUN $t/exe
done

rm -f $t/mold-lock
MOLD_JOBS=0 $CC --ld-path=$mold -o $t/exe $t/a.o
not test -f $t/mold-lock
