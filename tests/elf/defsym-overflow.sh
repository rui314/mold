#!/usr/bin/env bash
. $(dirname $0)/common.inc

echo 'int data;' | $CC -c -o $t/a.o -xc -

./mold -o $t/exe $t/a.o -e data \
  --defsym=max_dec=18446744073709551615 \
  --defsym=max_hex=0xffffffffffffffff --defsym=zero=0 \
  --defsym=neg_dec=-1 --defsym=neg_hex=-0x1 --defsym=pos_dec=+1
nm --format=posix $t/exe > $t/symbols
awk '
  $1 == "max_dec" { dec = $3 }
  $1 == "max_hex" { hex = $3 }
  $1 == "zero" { zero = $3; found_zero = 1 }
  $1 == "neg_dec" && tolower($2) == "a" { neg_dec = $3 }
  $1 == "neg_hex" && tolower($2) == "a" { neg_hex = $3 }
  $1 == "pos_dec" && tolower($2) == "a" { pos_dec = $3 }
  END {
    exit !(dec != "" && dec == hex && dec == neg_dec && dec == neg_hex &&
           found_zero && zero == 0 && pos_dec == 1)
  }
' $t/symbols

for value in 18446744073709551616 99999999999999999999999999999999999999 \
             0x10000000000000000 -18446744073709551616 -0x10000000000000000; do
  not ./mold -o $t/overflow $t/a.o -e data --defsym=overflow=$value > $t/log 2>&1
  grep -F -- "-defsym: not a number: $value" $t/log
done
