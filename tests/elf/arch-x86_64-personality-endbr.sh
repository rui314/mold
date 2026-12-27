#!/usr/bin/env bash
. $(dirname $0)/common.inc

# In a position-dependent executable, a CIE refers to a personality
# routine in a DSO by the address of its PLT entry, which an unwinder
# calls. So the entry has to start with endbr64 for IBT.
cat <<EOF | $CXX -fno-PIE -c -o $t/a.o -xc++ -
#include <cstdio>
#include <stdexcept>

int main() {
  try {
    throw std::runtime_error("boom");
  } catch (const std::exception &e) {
    printf("%s\n", e.what());
  }
}
EOF

$CXX -B. -no-pie -o $t/exe $t/a.o
$QEMU $t/exe | grep '^boom$'
$OBJDUMP -d -j .plt $t/exe | grep -A1 '<__gxx_personality_v0\$plt>:' | grep 'f3 0f 1e fa'
