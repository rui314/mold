#!/usr/bin/env bash
. $(dirname $0)/common.inc

echo 'ver_x { global: *; };' > $t/a.ver

cat <<EOF > $t/b.s
.globl foo, bar, baz
foo:
  nop
bar:
  nop
baz:
  nop
EOF

$CC -B. -shared -o $t/c.so -Wl,-version-script,$t/a.ver $t/b.s
readelf --version-info $t/c.so > $t/log

grep -E 'Rev: 1 +Flags: BASE +Index: 1 +Cnt: 1 +Name: c\.so' $t/log
grep -E 'Rev: 1 +Flags: none +Index: 2 +Cnt: 1 +Name: ver_x' $t/log
