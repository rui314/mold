#!/bin/bash
source "$(dirname "$0")"/common.inc

# Two identical functions that call two other identical functions fold
# together once their callees do. A debug build checks each folded
# class against its leader, and used to see different callees there
# and panic.
cat <<EOF | $CXX -o $t/a.o -c -xc++ - -O0
template <int N> __attribute__((noinline)) int leaf(int x) { return x + 1; }
template <int N> __attribute__((noinline)) int mid(int x) { return leaf<N>(x) * 2; }
int main() { return mid<1>(1) + mid<2>(2) != 10; }
EOF
$CXX --ld-path=$mold -o $t/exe $t/a.o -Wl,-deduplicate
$RUN $t/exe

# A difference at a leaf must propagate through every caller, including
# callers in another batch of candidates. Only three distinct chains
# should remain.
awk 'BEGIN {
  for (i = 0; i < 60; i++)
    printf "int f0_%d(void) { return %d; }\n", i, i%3
  for (n = 1; n <= 8; n++)
    for (i = 0; i < 60; i++)
      printf "int f%d_%d(void) { return f%d_%d(); }\n", n, i, n-1, i
  print "int main(void) {"
  for (i = 0; i < 60; i++)
    printf "  if (f8_%d() != %d) return 1;\n", i, i%3
  print "  return 0; }"
}' | $CC -fvisibility=hidden -O0 -c -xc - -o $t/chains.o
$CC --ld-path=$mold -o $t/chains $t/chains.o -Wl,-deduplicate
$RUN $t/chains
nm $t/chains > $t/nm
[ "$(awk '/ _f8_/ {print $1}' $t/nm | sort -u | wc -l)" -eq 3 ]

# A fresh ICF hash key and a different worker count must leave the
# same functions at the same addresses.
if is_mold; then
  mv $t/chains $t/first
  $CC --ld-path=$mold -o $t/chains $t/chains.o -Wl,-deduplicate,--threads=1
  cmp $t/first $t/chains
fi
