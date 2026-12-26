#!/bin/bash
source "$(dirname "$0")"/common.inc

# Pass the level directly with -Wl, since clang adds -no_deduplicate
# at some optimization levels.
cat <<EOF | $CC -o $t/a.o -c -xc - -O2
#define H __attribute__((noinline, visibility("hidden")))
H int f1(int x) { return x * 3 + 7; }
H int f2(int x) { return x * 3 + 7; }
int main(int argc, char **argv) { return f1(argc) + f2(argc) != argc * 6 + 14; }
EOF

# Count the distinct addresses of f1 and f2.
check() {
  local expected=$1
  shift
  $CC --ld-path=$mold -o $t/exe $t/a.o "$@"
  nm $t/exe > $t/nm
  [ "$(awk '/ _f[12]$/ {print $1}' $t/nm | sort -u | wc -l)" -eq "$expected" ]
}

check 2
check 2 -Wl,-ObjC
check 2 -Wl,-O0
for opt in -O1 -O2 -O3 -Os -Oz -O -O4 -Ofast -Og -Ofoo; do
  check 1 -Wl,$opt
done

# The last level wins, but either explicit option overrides all levels.
check 2 -Wl,-O2,-O0
check 1 -Wl,-O0,-O2
check 2 -Wl,-no_deduplicate,-O2
check 2 -Wl,-O2,-no_deduplicate
check 1 -Wl,-deduplicate,-O0
check 1 -Wl,-O0,-deduplicate
$RUN $t/exe
