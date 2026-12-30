#!/usr/bin/env bash
. $(dirname $0)/common.inc

cat <<EOF | $CC -c -o $t/a.o -fPIC -xc -
int member;
void foo() {}
EOF

rm -f $t/b.a
ar rcs $t/b.a $t/a.o

cat <<EOF | $CC -shared -o $t/c.so -fPIC -xc -
void foo() {}
EOF

cat <<EOF | $CC -o $t/d.o -fPIC -c -xc -
__attribute__((visibility("hidden"))) void foo();
int main() { foo(); }
EOF

$CC -B. -o $t/exe $t/d.o $t/c.so $t/b.a
$QEMU $t/exe

# Ignoring a DSO definition must not by itself extract an archive member.
for vis in hidden protected; do
  cat <<EOF | $CC -c -fPIC -o $t/e.o -xc -
__attribute__((weak, visibility("$vis"))) void foo();
void (*p)() = foo;
EOF

  for libs in "$t/c.so $t/b.a" "$t/b.a $t/c.so"; do
    ./mold -shared --trace-symbol=foo -o $t/weak.so $t/e.o $libs > $t/log
    test "$(grep -c 'weak reference to foo' $t/log)" = 1
    readelf -W --dyn-syms $t/weak.so | not grep -w member
  done

  # An explicit request for foo does pull in the member.
  ./mold -shared --require-defined=foo -o $t/forced.so $t/e.o $t/c.so $t/b.a
  readelf -W --dyn-syms $t/forced.so | grep -w member
done
