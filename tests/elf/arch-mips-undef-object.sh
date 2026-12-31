#!/usr/bin/env bash
. $(dirname $0)/common.inc

# Old GCC declares the library functions it calls as STT_OBJECT.
cat <<'END' | $CC -c -o $t/a.o -xassembler -
  .globl get
  .type foo, @object
  .data
get:
  .dc.a foo
END

echo 'void foo() {}' | $CC -fPIC -c -o $t/b.o -xc -
readelf -Ws $t/a.o | grep 'OBJECT .*UND foo'

$CC -B. -shared -o $t/c.so $t/a.o $t/b.o 2> $t/log
not grep 'symbol type mismatch' $t/log
