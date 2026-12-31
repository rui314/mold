#!/usr/bin/env bash
. $(dirname $0)/common.inc

# Each object needs just over half of the GOT reachable from one GP.
case $MACHINE in
mips | mipsel | mipsn32 | mipsn32el) n=8200 ;;
mips64 | mips64el) n=4100 ;;
*) skip ;;
esac

for name in a b; do
  {
    seq 1 $n | sed "s/.*/int $name& = &;/"
    echo "extern _Thread_local int x; int $name() { int sum = x++;"
    seq 1 $n | sed "s/.*/sum += $name&;/"
    echo "return sum; }"
  } | $CC -fPIC -c -o $t/$name.o -xc -
done

# -mxgot uses long loads and calls, but TLS still needs a short offset.
# Write through the long references and read back through both GPs.
cat <<EOF | $CC -fPIC -mxgot -c -o $t/c.o -xc -
extern int a1, b$n;
int a(), b();
_Thread_local int x = 10;
int check() {
  int sum = $n * ($n + 1) / 2;
  a1 += 2;
  b$n += 3;
  return a() == sum + 12 && b() == sum + 14 && x == 12;
}
EOF

$CC -B. -shared -o $t/d.so $t/c.o $t/a.o $t/b.o -Wl,-z,lazy
readelf -Wd $t/d.so | grep BIND_NOW

# Only the secondary GOT needs explicit relocations for these variables.
readelf -Wr $t/d.so | grep -Ec 'R_MIPS_REL32 .* [ab][0-9]+$' | grep -x $n

cat <<EOF | $CC -B. -o $t/exe -xc - -xnone $t/d.so
int check();
int main() { return !check(); }
EOF
$QEMU $t/exe
