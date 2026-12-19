#!/bin/bash
source "$(dirname "$0")"/common.inc

is_mold || skip

echo 'int main(void) { return 0; }' | $CC -c -xc - -o $t/a.o
check() {
  local n=$1
  shift
  RAYON_NUM_THREADS=3 $CC --ld-path=$mold -o $t/exe $t/a.o -Wl,--perf "$@" 2> $t/log
  grep -q "workers: $n$" $t/log
  $RUN $t/exe
}
check 1 -Wl,-no-threads
check 1 -Wl,--thread-count=0
check 2 -Wl,-threads=2
check 2 -Wl,--no-threads,--thread-count,2
check 3 -Wl,--threads=1,--threads
not $CC --ld-path=$mold -o $t/exe $t/a.o -Wl,--threads=bad 2> $t/log
grep -q 'invalid argument for --threads' $t/log

# Cross a writer block boundary in both single- and multi-worker
# links. Check the final, partially filled page as well.
python3 -c 'import sys; sys.stdout.buffer.write(b"x" * (8 << 20) + b"end")' > $t/blob
for n in 1 4; do
  $CC --ld-path=$mold -o $t/exe $t/a.o -Wl,--threads=$n,-adhoc_codesign \
    -Wl,-sectcreate,__DATA,__blob,$t/blob
  codesign -v $t/exe
  $RUN $t/exe
  python3 - "$t/blob" "$t/exe" <<'END'
from pathlib import Path
import sys
assert Path(sys.argv[1]).read_bytes() in Path(sys.argv[2]).read_bytes()
END
done
