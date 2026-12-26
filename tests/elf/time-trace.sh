#!/usr/bin/env bash
. $(dirname $0)/common.inc

cat <<EOF | $CC -o $t/a.o -c -xc -
int main() {}
EOF

$CC -B. -o $t/plain $t/a.o
test ! -e $t/plain.time-trace.json

$CC -B. -Wl,--time-trace -o $t/exe $t/a.o > $t/log
test ! -s $t/log
grep -Fq '"traceEvents"' $t/exe.time-trace.json
grep -Fq '"name":"all"' $t/exe.time-trace.json

$CC -B. -o $t/exe $t/a.o -Wl,--perf,--time-trace=$t/trace.json > $t/log
grep -q before_copy $t/log
grep -Fq '"name":"before_copy"' $t/trace.json

$CC -B. -r -o $t/b.o $t/a.o -Wl,--time-trace=- > $t/stdout
grep -Fq '"name":"all"' $t/stdout
