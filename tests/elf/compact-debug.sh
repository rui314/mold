#!/usr/bin/env bash
. $(dirname $0)/common.inc

test_cflags -gdwarf-5 -ggnu-pubnames || skip

# Re-encoding should save space even when all functions are retained.
seq 0 199 | sed 's/.*/int compact_fn_&(int my_parameter) { return my_parameter + &; }/' > $t/a.c
echo 'int main(void) { return compact_fn_0(0); }' >> $t/a.c
$CC -c -o $t/a.o -O0 -g -gdwarf-5 -ffunction-sections $t/a.c

$CC -B. -o $t/exe1 $t/a.o
$CC -B. -o $t/exe2 $t/a.o -Wl,--compact-debug
[ $(wc -c < $t/exe2) -lt $(wc -c < $t/exe1) ]
readelf --debug-dump=info $t/exe2 > $t/log
[ $(grep -c 'DW_AT_name.*compact_fn_' $t/log) -eq 200 ]
[ $(grep -c 'DW_AT_name.*my_parameter$' $t/log) -eq 200 ]

# Only the function called by main should keep its DIE after section GC.
$CC -B. -o $t/exe3 $t/a.o -Wl,--compact-debug,--gc-sections
readelf --debug-dump=info $t/exe3 > $t/log
grep 'DW_AT_name.*compact_fn_0$' $t/log
[ $(grep -c 'DW_AT_name.*compact_fn_' $t/log) -eq 1 ]
$QEMU $t/exe3
