#!/usr/bin/env bash
. $(dirname $0)/common.inc

# A common symbol takes precedence over an uninitialized or weak variable
# in a DSO, which may be smaller.
cat <<EOF | $CC -fPIC -shared -o $t/libfoo.so -Wl,-soname,libfoo.so -xc -
int uninit[1];
__attribute__((weak)) int weak[1] = {5};
int init[8] = {7};
int get() { return uninit[0] * 10 + weak[0]; }
EOF

cat <<EOF | $CC -fcommon -fPIC -c -o $t/a.o -xc -
#include <stdio.h>
int uninit[8];
int weak[8];
int init[8];
int get();

int main() {
  int x = get();
  uninit[0] = 1;
  weak[0] = 2;
  printf("%d %d %d\n", x, get(), init[0]);
}
EOF

for i in "$t/a.o $t/libfoo.so" "$t/libfoo.so $t/a.o"; do
  $CC -B. -o $t/exe1 -Wl,-no-as-needed $i -Wl,-rpath,$t

  # An initialized variable still replaces a common symbol.
  $QEMU $t/exe1 | grep '^0 12 7$'

  readelf -W --dyn-syms $t/exe1 > $t/log1
  grep -E ' 32 OBJECT +GLOBAL +DEFAULT +[0-9]+ uninit$' $t/log1
  grep -E ' 32 OBJECT +GLOBAL +DEFAULT +[0-9]+ weak$' $t/log1
done

# Such a DSO isn't needed unless something else refers to it.
cat <<EOF | $CC -fcommon -fPIC -c -o $t/b.o -xc -
int uninit[8];
int main() { return uninit[7]; }
EOF

$CC -B. -o $t/exe2 $t/b.o -Wl,-as-needed $t/libfoo.so
readelf --dynamic $t/exe2 | not grep -F 'Shared library: [libfoo.so]'
$QEMU $t/exe2

# The largest common symbol wins as usual.
echo 'int uninit[16];' | $CC -fcommon -fPIC -c -o $t/c.o -xc -
$CC -B. -o $t/exe3 $t/a.o $t/libfoo.so $t/c.o -Wl,-rpath,$t
$QEMU $t/exe3 | grep '^0 12 7$'
readelf -W --dyn-syms $t/exe3 | grep -E ' 64 OBJECT .* uninit$'

# If the DSO's variable is larger, the common symbol grows to its size, as
# the DSO will use the common symbol as well.
cat <<EOF | $CC -fPIC -shared -o $t/libbar.so -Wl,-soname,libbar.so -xc -
int large[64] __attribute__((aligned(256)));
void fill() { for (int i = 0; i < 64; i++) large[i] = i; }
EOF

cat <<EOF | $CC -fcommon -fPIC -c -o $t/d.o -xc -
#include <stdio.h>
int large[1];
void fill();
int main() {
  fill();
  printf("%d %d\\n", (int)((unsigned long)large % 256), large[0]);
}
EOF

$CC -B. -o $t/exe4 $t/d.o $t/libbar.so -Wl,-rpath,$t
$QEMU $t/exe4 | grep '^0 0$'
readelf -W --dyn-syms $t/exe4 | grep -E ' 256 OBJECT .* large$'

# An absolute symbol in a DSO has no section to infer an alignment from.
cat <<'EOF' | $CC -fPIC -shared -o $t/libbaz.so -Wl,-soname,libbaz.so -xc -
__asm__(".weak abs_var\n.type abs_var, %object\n.size abs_var, 4\nabs_var = 0x1000\n");
EOF

cat <<EOF | $CC -fcommon -fPIC -c -o $t/e.o -xc -
int abs_var[8];
int main() { return abs_var[7]; }
EOF

$CC -B. -o $t/exe5 -Wl,-no-as-needed $t/e.o $t/libbaz.so -Wl,-rpath,$t
$QEMU $t/exe5
