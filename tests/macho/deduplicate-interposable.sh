#!/bin/bash
source "$(dirname "$0")"/common.inc

# foo and bar start at the same address in the dylib. The executable
# overrides just bar. Folding these two jumps together would make
# both calls bind to the same name.
if [ $ARCH = arm64 ]; then
  branch=b
  body='mov w0, #1'
else
  branch=jmp
  body='movl $1, %eax'
fi
cat <<EOF2 | $CC -c -xassembler -o $t/jumps.o -
.text
.subsections_via_symbols
.globl _call_foo, _call_bar
.private_extern _call_foo, _call_bar
_call_foo: $branch _foo
_call_bar: $branch _bar
EOF2

cat <<EOF2 | $CC -O2 -c -xc -o $t/use.o -
int call_foo(void), call_bar(void);
int result(void) { return 10 * call_foo() + call_bar(); }
EOF2

cat <<EOF2 | $CC -O2 -c -xc -o $t/main.o -
int bar(void) { return 2; }
int result(void);
int main(void) { return result() != 12; }
EOF2

for mode in flat weak; do
  if [ $mode = flat ]; then
    opt=-Wl,-flat_namespace
    decl=
  else
    opt=
    decl='.weak_definition _foo, _bar'
  fi
  cat <<EOF2 | $CC -c -xassembler -o $t/defs.o -
.text
.subsections_via_symbols
.globl _foo, _bar
$decl
_foo:
_bar:
  $body
  ret
EOF2

  $CC --ld-path=$mold -dynamiclib -o $t/lib.dylib $t/defs.o $t/jumps.o $t/use.o \
    -Wl,-deduplicate $opt -install_name $PWD/$t/lib.dylib
  $CC --ld-path=$mold -o $t/exe $t/main.o $t/lib.dylib -Wl,-export_dynamic
  $RUN $t/exe
done
