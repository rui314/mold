#!/bin/bash
source "$(dirname "$0")"/common.inc

# A later link must be able to find an assembler alias to a function,
# a re-export of an import, and an -alias of a tentative definition.
# Only the function has a place in the mergeable record's sections.
cat <<END | $CC -c -xassembler - -o $t/aliases.o
.globl _twice, _hello
.set _twice, _times2
.set _hello, _puts
.subsections_via_symbols
END
cat <<END | $CC -fcommon -c -xc - -o $t/base.o
int value;
int times2(int x) { return x * 2; }
END
cat <<END | $CC -c -xc - -o $t/main.o
int hello(const char *);
int twice(int);
int double_it(int);
int (*fn)(int) = twice;
extern int other, value;
int main(void) {
  other = 21;
  hello("merged");
  return fn(value) != 42 || twice(1) != 2 || double_it(7) != 14;
}
END

# Read a library from either linker and check that the system linker
# also understands the one we wrote.
for ld in '' --ld-path=$mold; do
  $CC $ld -dynamiclib -o $t/liba.dylib $t/base.o $t/aliases.o \
    -Wl,-make_mergeable,-alias,_value,_other -install_name @rpath/liba.dylib \
    -Wl,-alias,_middle,_double_it,-alias,_times2,_middle
  $CC --ld-path=$mold -o $t/exe $t/main.o -L$t -Wl,-merge-la,-dead_strip
  $RUN $t/exe | grep merged
  otool -L $t/exe > $t/deps
  not grep -q liba.dylib $t/deps
done
$CC -o $t/client $t/main.o -L$t -Wl,-merge-la
$RUN $t/client | grep merged
