#!/usr/bin/env bash
. $(dirname $0)/common.inc

[ $MACHINE = $(uname -m) ] || skip

echo 'int main() {}' | $GXX -B. -flto -o /dev/null -xc++ - >& /dev/null || skip
echo 'int foo() { return 0; }' |
  $GXX -flto -fno-fat-lto-objects -c -o /dev/null -xc++ - >& /dev/null || skip

# Each object that uses weakfn() defines a weak copy of it.
cat <<'EOF' > $t/weak.h
inline __attribute__((noinline)) int weakfn(int x) { return x * 3 + 1; }
EOF

cat <<'EOF' | $GXX -O2 -I$t -c -o $t/dead.o -xc++ -
#include "weak.h"
extern int helper_fn();
int dead_fn() { return weakfn(6) + helper_fn(); }
EOF

cat <<'EOF' | $GXX -O2 -I$t -c -o $t/used.o -xc++ -
#include "weak.h"
int used_fn() { return weakfn(6); }
EOF

ar rcs $t/libreg.a $t/dead.o $t/used.o

cat <<'EOF' | $GXX -O2 -I$t -flto -fno-fat-lto-objects -c -o $t/ir_used.o -xc++ -
#include "weak.h"
int ir_fn() { return weakfn(6); }
EOF

# Only dead.o refers to helper_fn(), so GCC never compiles it.
cat <<'EOF' | $GXX -O2 -flto -fno-fat-lto-objects -c -o $t/ir_dead.o -xc++ -
int helper_fn() { return 1; }
EOF

ar rcs $t/libir.a $t/ir_used.o $t/ir_dead.o

# Before LTO, main pulls in used.o and ir_used.o. The definition of
# weakfn() in used.o wins, so GCC emits a reference to it. Resolving
# that reference to dead.o would leave helper_fn() undefined.
cat <<'EOF' | $GXX -O2 -c -o $t/main.o -xc++ -
extern int used_fn();
extern int ir_fn();
int main() { return used_fn() + ir_fn() == 38 ? 0 : 1; }
EOF

$GXX -B. -o $t/exe $t/main.o $t/libreg.a $t/libir.a
$QEMU $t/exe
