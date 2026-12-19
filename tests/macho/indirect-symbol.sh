#!/bin/bash
source "$(dirname "$0")"/common.inc

# An assembler alias to a definition outside the object is an N_INDR.
# One here names a function in a different object, the other an import.
cat <<END | $CC -c -xassembler - -o $t/aliases.o
.globl _twice, _hello
.set _twice, _times2
.set _hello, _puts
.subsections_via_symbols
END
cat <<END | $CC -c -xc - -o $t/main.o
int twice(int);
int hello(const char *);
int (*fn)(int) = twice;
int main(void) {
  hello("hello");
  return twice(12) + fn(9) != 42;
}
END
echo 'int times2(int n) { return 2*n; }' > $t/base.c
$CC -c $t/base.c -o $t/base.o
$CC --ld-path=$mold -o $t/exe $t/main.o $t/aliases.o $t/base.o
$RUN $t/exe | grep hello
nm -m $t/exe > $t/nm
grep -q 'indirect.*_hello (for _puts)' $t/nm
grep -q '__TEXT,__text.*_twice$' $t/nm

# Extract the member defining the alias and, only then, its target.
# Keep that target through LTO even though no relocation names it.
for opt in '' -flto -flto=thin; do
  $CC $opt -c $t/base.c -o $t/impl.o
  rm -f $t/lib.a
  ar rcs $t/lib.a $t/impl.o $t/aliases.o
  $CC --ld-path=$mold -o $t/exe $t/main.o $t/lib.a -Wl,-dead_strip
  $RUN $t/exe | grep hello
done

# The target may itself be the only caller of a bitcode function.
echo 'int helper(int); int times2(int n) { return helper(n); }' |
  $CC -c -xc - -o $t/bridge.o
echo 'int helper(int n) { return n*2; }' | $CC -flto -c -xc - -o $t/helper.o
$CC --ld-path=$mold -o $t/exe $t/main.o $t/aliases.o $t/bridge.o $t/helper.o -Wl,-dead_strip
$RUN $t/exe | grep hello

# Resolve an initializer before converting its pointer to an offset.
echo '.globl _startup
.set _startup, _initialize' | $CC -c -xassembler - -o $t/start.o
echo '.section __DATA,__mod_init_func,mod_init_funcs
.p2align 3
.quad _startup' | $CC -c -xassembler - -o $t/init.o
cat <<END | $CC -c -xc - -o $t/check.o
static int flag;
void initialize(void) { flag = 1; }
int main(void) { return flag != 1; }
END
$CC --ld-path=$mold -o $t/init $t/start.o $t/init.o $t/check.o -Wl,-dead_strip,-init_offsets
$RUN $t/init

# A dylib exports the second name. A client must reach the real
# function even when nobody in the dylib calls it.
$CC --ld-path=$mold -dynamiclib -o $t/lib.dylib $t/aliases.o $t/base.o \
  -Wl,-dead_strip,-dead_strip_dylibs -install_name $PWD/$t/lib.dylib
dyld_info -exports $t/lib.dylib > $t/exports
grep -q 're-export.*_hello.*_puts' $t/exports
$CC --ld-path=$mold -o $t/client $t/main.o $t/lib.dylib
$RUN $t/client | grep hello

# A missing target is an error unless the alias is dead.
echo 'int main(void) { return 0; }' | $CC -c -xc - -o $t/empty.o
not $CC --ld-path=$mold -o $t/missing $t/empty.o $t/aliases.o 2> $t/log
grep -q _times2 $t/log
$CC --ld-path=$mold -o $t/empty $t/empty.o $t/aliases.o -Wl,-dead_strip
nm -m $t/empty > $t/nm
not grep -E '_twice|_hello' $t/nm
ar rcs $t/unused.a $t/aliases.o
$CC --ld-path=$mold -o $t/empty $t/empty.o $t/unused.a

echo 'int twice(int n) { return n; }' | $CC -c -xc - -o $t/other.o
not $CC --ld-path=$mold -o $t/dup $t/main.o $t/aliases.o $t/base.o $t/other.o 2> $t/log
grep -q 'duplicate symbol.*_twice' $t/log

# Resolve a chain across object files and the command line and
# diagnose a cycle without following it indefinitely.
if is_mold; then
  echo '.globl _times2
.set _times2, _next' | $CC -c -xassembler - -o $t/next.o
  echo 'int real(int n) { return 2*n; }' | $CC -c -xc - -o $t/real.o
  $CC --ld-path=$mold -o $t/chain $t/main.o $t/aliases.o $t/next.o $t/real.o \
    -Wl,-alias,_real,_next,-dead_strip
  $RUN $t/chain | grep hello
  not $CC --ld-path=$mold -o $t/cycle $t/main.o $t/aliases.o $t/next.o \
    -Wl,-alias,_twice,_next 2> $t/log
  grep -q 'cycle in' $t/log
fi

# A partial link passes unresolved aliases to the next link. ld-prime
# misbinds a call to an imported alias in the same object.
$mold -arch $ARCH -r -o $t/pre.o $t/aliases.o $t/main.o
nm -m $t/pre.o > $t/nm
grep -q 'indirect.*_twice (for _times2)' $t/nm
if is_mold; then
  $CC --ld-path=$mold -o $t/frompre $t/pre.o $t/base.o
  $RUN $t/frompre | grep hello
fi
