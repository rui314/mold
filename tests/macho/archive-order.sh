#!/bin/bash
source "$(dirname "$0")"/common.inc

# The first definition in archive and command line order wins, even if
# another worker finishes parsing a later member first.
is_mold || skip

for i in 1 2 3; do
  echo "int value(void) { return $i; }" | $CC -c -xc - -o $t/$i.o
done
echo 'int value(void); int main(void) { return value(); }' | $CC -c -xc - -o $t/main.o
rm -f $t/a.a $t/b.a
ar rcs $t/a.a $t/2.o $t/1.o
ar rcs $t/b.a $t/3.o

for n in 1 4; do
  $CC --ld-path=$mold -o $t/exe $t/main.o $t/a.a $t/b.a \
    -Wl,--threads=$n,-why_load,-t > $t/trace 2> $t/log
  grep -Fq "'_value' caused load of $t/a.a(2.o)" $t/log
  printf '%s\n' "$t/main.o" "$t/a.a(2.o)" "$t/a.a(1.o)" "$t/b.a(3.o)" > $t/expected
  grep -F "$t/" $t/trace > $t/actual
  diff -u $t/expected $t/actual

  $CC --ld-path=$mold -o $t/exe $t/b.a $t/main.o $t/a.a \
    -Wl,--threads=$n,-why_load 2> $t/log
  grep -Fq "'_value' caused load of $t/b.a(3.o)" $t/log
done

# Both roots reach the same member through different symbols. Its own
# reference brings in a second member. -why_load must keep the reason
# found by visiting the last root first.
echo 'int a(void); int main(void) { return a() != 1; }' | $CC -c -xc - -o $t/main.o
echo 'int b(void); int f(void) { return b(); }' | $CC -c -xc - -o $t/other.o
echo 'int value(void); int a(void) { return value(); } int b(void) { return 2; }' |
  $CC -c -xc - -o $t/both.o
rm -f $t/c.a
ar rcs $t/c.a $t/1.o $t/both.o

for n in 1 4; do
  $CC --ld-path=$mold -o $t/exe $t/main.o $t/other.o $t/c.a -Wl,--threads=$n
  $RUN $t/exe
  $CC --ld-path=$mold -o $t/exe $t/main.o $t/other.o $t/c.a \
    -Wl,--threads=$n,-why_load 2> $t/log
  grep -Fq "'_b' caused load of $t/c.a(both.o)" $t/log
  grep -Fq "'_value' caused load of $t/c.a(1.o)" $t/log
done
