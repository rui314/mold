#!/bin/bash
source "$(dirname "$0")"/common.inc

# A reference to an -alias of an import binds to the original name in
# the dylib. The N_INDR entry publishes the alias but has no address.
cat <<EOF2 | $CC --ld-path=$mold -dynamiclib -xc - -o $t/liba.dylib \
  -install_name $PWD/$t/liba.dylib
int data = 9;
int foo(void) { return 33; }
int start(void) { return 0; }
EOF2
cat <<EOF2 | $CC -c -xc - -o $t/main.o
extern int alt_data;
int alt_foo(void);
int *p = &alt_data;
int (*fn)(void) = alt_foo;
int main(void) {
  return alt_foo() + alt_data != 42 || fn() + *p != 42;
}
EOF2

for opt in '' -Wl,-no_fixup_chains; do
  $CC --ld-path=$mold -o $t/exe $t/main.o $t/liba.dylib $opt \
    -Wl,-dead_strip,-dead_strip_dylibs,-alias,_foo,_alt_foo,-alias,_data,_alt_data
  $RUN $t/exe
  nm -m $t/exe > $t/nm
  grep -q 'indirect.*_alt_foo (for _foo)' $t/nm
  grep -q 'indirect.*_alt_data (for _data)' $t/nm
done

# Every link in a chain re-exports the original name in the dylib.
$CC --ld-path=$mold -o $t/chain $t/main.o $t/liba.dylib \
  -Wl,-alias,_foo,_f,-alias,_f,_alt_foo,-alias,_d,_alt_data,-alias,_data,_d
$RUN $t/chain
nm -m $t/chain > $t/nm
grep -q 'indirect.*_alt_foo (for _foo)' $t/nm
grep -q 'indirect.*_alt_data (for _data)' $t/nm

# The unwind records name their personality function directly.
echo 'int main() { try { throw 42; } catch (int x) { return x != 42; } }' |
  $CXX -S -xc++ - -o - | sed 's/___gxx_personality_v0/_personality/g' > $t/catch.s
$CXX --ld-path=$mold -o $t/catch $t/catch.s \
  -Wl,-dead_strip,-alias,___gxx_personality_v0,_personality
$RUN $t/catch

# An alias used as the entry point needs the import's stub, too.
# ld-prime currently writes a zero entry offset here.
if is_mold; then
  echo 'int dummy;' | $CC -c -xc - -o $t/dummy.o
  $CC --ld-path=$mold -o $t/entry $t/dummy.o $t/liba.dylib \
    -Wl,-dead_strip,-alias,_start,_main
  $RUN $t/entry

  # A reference to a displaced weak definition in the same object
  # also has to bind to the import, even without an undefined entry.
  cat <<EOF2 | $CC -c -xc - -o $t/weak.o
__attribute__((weak)) int alt(void) { return 0; }
int main(void) { return alt() != 33; }
EOF2
  for opt in '' -Wl,-dead_strip; do
    $CC --ld-path=$mold -o $t/weak $t/weak.o $t/liba.dylib $opt -Wl,-alias,_foo,_alt
    $RUN $t/weak
  done
fi
