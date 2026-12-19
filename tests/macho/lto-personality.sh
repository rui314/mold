#!/bin/bash
source "$(dirname "$0")"/common.inc

# The personality is referenced only by unwind info. Before LTO it has
# a name but no input section for the dead-strip walk to visit.
cat <<'END' | $CXX -O1 -S -xc++ - -o - | sed 's/___gxx_personality_v0/_my_personality/g' > $t/main.s
int main() {
  try { throw 42; }
  catch (int i) { return i != 42; }
}
END
$CC -c $t/main.s -o $t/compact.o
# A DW_CFA_nop forces DWARF unwind info.
perl -pe 's/^(\s*\.cfi_startproc.*)$/$1\n\t.cfi_escape 0x0/' $t/main.s > $t/dwarf.s
$CC -c $t/dwarf.s -o $t/dwarf.o

cat > $t/pers.c <<'END'
#include <unwind.h>
extern _Unwind_Reason_Code __gxx_personality_v0(int, _Unwind_Action,
    _Unwind_Exception_Class, struct _Unwind_Exception *, struct _Unwind_Context *);

_Unwind_Reason_Code my_personality(int version, _Unwind_Action actions,
    _Unwind_Exception_Class cls, struct _Unwind_Exception *exc, struct _Unwind_Context *ctx) {
  return __gxx_personality_v0(version, actions, cls, exc, ctx);
}
END

for mode in full thin; do
  $CC -O2 -flto=$mode -c $t/pers.c -o $t/pers.o
  for unwind in compact dwarf; do
    $CXX --ld-path=$mold -o $t/exe $t/$unwind.o $t/pers.o -Wl,-dead_strip
    $RUN $t/exe
  done
done
