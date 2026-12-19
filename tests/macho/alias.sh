#!/bin/bash
source "$(dirname "$0")"/common.inc

cat <<EOF | $CC -o $t/a.o -c -xc -
#include <stdio.h>
void real_impl() { printf("hello\n"); }
EOF

cat <<EOF | $CC -o $t/b.o -c -xc -
void official_name();
int main() { official_name(); }
EOF

# _official_name resolves to the same code as _real_impl.
$CC --ld-path=$mold -o $t/exe $t/a.o $t/b.o -Wl,-alias,_real_impl,_official_name
$RUN $t/exe | grep hello
nm $t/exe > $t/nm
[ "$(grep ' _real_impl$' $t/nm | awk '{print $1}')" = \
  "$(grep ' _official_name$' $t/nm | awk '{print $1}')" ]

# The same through a list file, with comments.
cat <<EOF > $t/aliases
# compatibility names
_real_impl _official_name
EOF
$CC --ld-path=$mold -o $t/exe2 $t/a.o $t/b.o -Wl,-alias_list,$t/aliases
$RUN $t/exe2 | grep hello

# The base name pulls in an archive member even when every reference
# uses the alias. This also has to happen before LTO selects its inputs.
for opt in '' -flto -flto=thin; do
  echo 'extern int puts(const char *); void real_impl(void) { puts("from archive"); }' |
    $CC $opt -c -xc - -o $t/impl.o
  rm -f $t/lib.a
  ar rcs $t/lib.a $t/impl.o
  $CC --ld-path=$mold -o $t/fromlib $t/b.o $t/lib.a \
    -Wl,-dead_strip,-alias,_real_impl,_official_name
  $RUN $t/fromlib | grep 'from archive'
done

# An alias of nothing is an undefined symbol, wanted by the command
# line. (ld-prime says by the alias in its command-line-aliases-file.)
not $CC --ld-path=$mold -o $t/exe3 $t/a.o $t/b.o -Wl,-alias,_nonexistent,_official_name 2> $t/log
grep -q '_nonexistent' $t/log
grep -q 'the command line' $t/log
