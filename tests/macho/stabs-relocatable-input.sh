#!/bin/bash
source "$(dirname "$0")"/common.inc

# A -r output carries its objects' debug notes, and a final link copies
# them, but as ld-prime reads them: by the symbol an N_GSYM names. A
# private external, which the -r link demoted to a local, gets an
# N_STSYM of its address instead, as a local in a unit with DWARF
# would; an external keeps its N_GSYM, with no address. The notes of
# a weak definition another object's copy won are dropped with it.
cat <<EOF > $t/x.c
__attribute__((weak)) int wg = 1;
__attribute__((weak, visibility("hidden"))) int wh = 2;
__attribute__((weak)) int wf(void) { return 3; }
int xf(void) { return wg + wh + wf(); }
EOF
cat <<EOF > $t/y.c
__attribute__((weak)) int wg = 1;
__attribute__((weak, visibility("hidden"))) int wh = 2;
__attribute__((weak)) int wf(void) { return 3; }
int xf(void);
int main(void) { return xf() + wg + wh + wf() - 12; }
EOF
$CC -g -c $t/x.c -o $t/x.o
$CC -g -c $t/y.c -o $t/y.o
$mold -r -arch $ARCH -o $t/xr.o $t/x.o
$mold -r -arch $ARCH -o $t/yr.o $t/y.o
nm -ap $t/xr.o | grep -q ' GSYM _wh$'

$CC --ld-path=$mold -o $t/exe $t/xr.o $t/yr.o
$RUN $t/exe

nm -ap $t/exe > $t/stabs
[ "$(grep -c ' STSYM _wh$' $t/stabs)" = 2 ]
not grep -q ' GSYM _wh$' $t/stabs
grep -q '^0000000000000000 - 00 0000  GSYM _wg$' $t/stabs
[ "$(grep -c ' GSYM _wg$' $t/stabs)" = 1 ]
[ "$(grep -c ' FUN _wf$' $t/stabs)" = 1 ]

# Keep only the live symbols of each unit. A global's note carries
# no address, but it too goes away when its data is dead-stripped.
echo 'int x = 1, y = 2; int live(void) { return x; }' > $t/live.c
echo 'int z = 3; int dead(void) { return z; }' > $t/dead.c
echo 'int live(void); int main(void) { return live() - 1; }' > $t/main.c
$CC -g -c $t/live.c -o $t/live.o
$CC -g -c $t/dead.c -o $t/dead.o
$CC -g -c $t/main.c -o $t/main.o
$mold -r -arch $ARCH -o $t/r.o $t/live.o $t/dead.o
grep -q dead.o $t/r.o
$CC --ld-path=$mold -o $t/exe2 $t/main.o $t/r.o -Wl,-dead_strip
$RUN $t/exe2
nm -ap $t/exe2 > $t/stabs2
grep -q ' OSO .*/live.o$' $t/stabs2
grep -q ' GSYM _x$' $t/stabs2
not grep -Eq ' GSYM _[yz]$' $t/stabs2
not grep -q ' OSO .*/dead.o$' $t/stabs2
not grep -q ' SO dead.c$' $t/stabs2
not grep -q ' FUN _dead$' $t/stabs2
# ld-prime writes an extra closing N_SO before the first unit.
if is_mold; then
  [ "$(grep -c ' SO $' $t/stabs2)" = 2 ]
fi
mv $t/dead.o $t/dead-away.o
dsymutil -o $t/exe2.dSYM $t/exe2 > $t/dsym.log 2>&1
not grep -qi warning $t/dsym.log
