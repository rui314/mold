#!/usr/bin/env bash
. $(dirname $0)/common.inc

test_cflags -gdwarf-5 -gdwarf64 || skip

cat <<'END' > $t/wide.c
int wide_dead(int x) { return x + 1; }
int wide_live(int x) { return x + 2; }
END
cat <<'END' > $t/narrow.c
int wide_live(int);
int narrow_dead(int x) { return x + 3; }
int main(void) { return wide_live(40) != 42; }
END

$CC -c -O0 -g -gdwarf-5 -gdwarf64 -ffunction-sections -o $t/wide.o $t/wide.c
$CC -c -O0 -g -gdwarf-5 -gdwarf32 -ffunction-sections -o $t/narrow.o $t/narrow.c

# Both units should lose their discarded functions and retain their format.
MOLD_DEBUG=1 $CC -B. -o $t/exe $t/wide.o $t/narrow.o -Wl,--gc-sections,--compact-debug
$QEMU $t/exe
readelf --debug-dump=info $t/exe > $t/log
grep 'DW_AT_name.*wide_live$' $t/log
grep 'DW_AT_name.*main$' $t/log
not grep -E 'DW_AT_name.*(wide|narrow)_dead$' $t/log
grep 'Length:.*(32-bit)' $t/log
grep 'Length:.*(64-bit)' $t/log

# Move the unsupported DWARF 3 unit to the front. Compact the DWARF 4
# and 5 units in DWARF32-first order. GCC emits .debug_macro with -g3.
$CC -c -O0 -g3 -gdwarf-4 -gdwarf64 -ffunction-sections -o $t/wide.o $t/wide.c
echo 'int legacy(void) { return 0; }' | $CC -c -g -gdwarf-3 -gdwarf64 -o $t/legacy.o -xc -
MOLD_DEBUG=1 $CC -B. -o $t/exe2 $t/wide.o $t/narrow.o $t/legacy.o \
  -Wl,--gc-sections,--compact-debug
readelf --debug-dump=info $t/exe2 > $t/log
awk '
  /DW_AT_name.*legacy$/    { legacy = NR }
  /DW_AT_name.*narrow\.c$/ { narrow = NR }
  /DW_AT_name.*wide\.c$/   { wide = NR }
  END { exit !(legacy && legacy < narrow && narrow < wide) }
' $t/log
not grep -E 'DW_AT_name.*(wide|narrow)_dead$' $t/log
