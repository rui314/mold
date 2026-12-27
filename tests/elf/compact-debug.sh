#!/usr/bin/env bash
. $(dirname $0)/common.inc

test_cflags -gdwarf-5 -ggnu-pubnames || skip

seq 0 199 | sed 's/.*/int compact_fn_&(int my_parameter) { return my_parameter + &; }/' > $t/a.c
echo 'int main(void) { return compact_fn_0(0); }' >> $t/a.c

for version in 4 5; do
  # Older versions of readelf can't decode DW_FORM_strx.
  if [ "$version" = 5 ]; then
    readelf -v | grep -E 'GNU readelf .+ (2\.3[6-9]|2\.[4-9]|[3-9])' || skip
  fi

  $CC -c -o $t/a.o -O0 -g -gdwarf-$version -ffunction-sections $t/a.c

  # Re-encoding should save space even when all functions are retained.
  $CC -B. -o $t/exe1 $t/a.o
  $CC -B. -o $t/exe2 $t/a.o -Wl,--compact-debug
  [ $(wc -c < $t/exe2) -lt $(wc -c < $t/exe1) ]
  readelf --debug-dump=info $t/exe2 > $t/log
  grep "Version:.*$version$" $t/log
  [ $(grep -c 'DW_AT_name.*compact_fn_' $t/log) -eq 200 ]
  [ $(grep -c 'DW_AT_name.*my_parameter$' $t/log) -eq 200 ]

  # Only the function called by main should keep its DIE after section GC.
  $CC -B. -o $t/exe3 $t/a.o -Wl,--compact-debug,--gc-sections
  readelf --debug-dump=info $t/exe3 > $t/log
  grep 'DW_AT_name.*compact_fn_0$' $t/log
  [ $(grep -c 'DW_AT_name.*compact_fn_' $t/log) -eq 1 ]
  $QEMU $t/exe3
done

# Build an index for a mix of DWARF 4 and 5 units.
$CC -c -o $t/a.o -g -gdwarf-5 -ggnu-pubnames $t/a.c
echo 'int legacy_fn(void) { return 42; }' | $CC -c -o $t/b.o -g -gdwarf-4 -ggnu-pubnames -xc -
$CC -B. -o $t/exe4 $t/a.o $t/b.o \
  -Wl,--compact-debug,--gdb-index,--compress-debug-sections=zlib
readelf -WS $t/exe4 | grep '\.debug_info .* [Cx] '
readelf --debug-dump=info --debug-dump=gdb_index $t/exe4 > $t/log
grep 'compact_fn_199: .* \[global, function\]' $t/log
grep 'legacy_fn: .* \[global, function\]' $t/log
grep 'DW_AT_name.*compact_fn_199$' $t/log
grep 'DW_AT_name.*legacy_fn$' $t/log

# Moving the compacted DWARF to a separate file should preserve both
# the DIEs and the CU offsets and sizes in the index.
$CC -B. -o $t/exe5 $t/a.o $t/b.o -Wl,--separate-debug-file,--no-detach \
  -Wl,--compact-debug,--gdb-index,--compress-debug-sections=zlib
readelf --debug-dump=info --debug-dump=gdb_index $t/exe5.dbg > $t/separate
diff -u $t/log $t/separate
