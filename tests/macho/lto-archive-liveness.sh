#!/usr/bin/env bash
. $(dirname $0)/common.inc

cat <<EOF | $CC -flto -c -xc - -o $t/unused.o
#include <stdio.h>
__attribute__((constructor)) static void init() { puts("constructor"); }
int unused() { return 42; }
EOF
echo 'int used() { return 3; }' | $CC -flto -c -xc - -o $t/used.o
echo 'int main() { return 0; }' | $CC -c -xc - -o $t/empty.o
rm -f $t/libunused.a $t/libmixed.a
ar rcs $t/libunused.a $t/unused.o
ar rcs $t/libmixed.a $t/used.o $t/unused.o

# No live bitcode at all: the archive's constructor must stay out.
$CC --ld-path=$mold $t/empty.o $t/libunused.a -o $t/empty
$RUN $t/empty > $t/log
test ! -s $t/log

cat <<EOF | $CC -c -xc - -o $t/main.o
#include <stdio.h>
int used();
int main() { printf("%d\n", used()); }
EOF
$CC --ld-path=$mold $t/main.o $t/libmixed.a -o $t/mixed
$RUN $t/mixed > $t/log
test "$(cat $t/log)" = 3

# Explicitly loading every member must still keep its initializer.
> $t/trace
> $t/syms
$CC --ld-path=$mold $t/main.o -Wl,-force_load,$t/libmixed.a -o $t/forced \
  -Wl,-trace_file,$t/trace,-trace_symbols_file,$t/syms
$RUN $t/forced > $t/log
printf 'constructor\n3\n' > $t/expected
cmp $t/log $t/expected

# The archive counts as loaded even after LTO replaces both members
# with the compiled object. The symbols now belong to that object.
path=$(cd $t && pwd -P)/libmixed.a
jq -e --arg path "$path" '.archives == [$path]' $t/trace > /dev/null
jq -e --arg path "$path" '.archives == [$path] and ."linked-archives" == [] and
  (."unused-archives" | index($path) == null)' $t/syms > /dev/null

# -force_load of an archive already in a file list still loads its
# bitcode members, even those not needed for symbol resolution.
lipo -create $t/libunused.a -output $t/libfat.a
for lib in libunused.a libfat.a; do
  echo $t/$lib > $t/list
  $CC --ld-path=$mold $t/empty.o -Wl,-filelist,$t/list,-force_load,$t/$lib -o $t/forced
  $RUN $t/forced | grep -x constructor
done
