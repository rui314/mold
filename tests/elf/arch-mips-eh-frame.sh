#!/usr/bin/env bash
. $(dirname $0)/common.inc

case $MACHINE in
mips | mipsel | mipsn32 | mipsn32el) bits=32 ;;
mips64 | mips64el) bits=64 ;;
*) skip ;;
esac

# The GNU assembler emits absolute pointers even with -fPIC.
cat <<'END' | $GCC -fPIC -c -o $t/a.o -xassembler -
  .globl foo
  .ent foo
foo:
  .cfi_startproc
  jr $31
  nop
  .cfi_endproc
  .end foo
END

./mold -r -o $t/b.o $t/a.o
readelf -Wr $t/b.o | grep "R_MIPS_$bits .*\\.text"

# The CIE and the retained relocation must agree on the width and
# PC-relative encoding of the FDE pointer.
./mold -shared --emit-relocs -o $t/c.so $t/b.o
readelf -Wr $t/c.so | sed -nE '/\.rela?\.eh_frame/,/^$/p' > $t/rel
grep 'R_MIPS_PC32 .*\.text' $t/rel
if [ $bits = 64 ]; then
  grep 'Type2: R_MIPS_64' $t/rel
fi
addr=$(nm $t/c.so | awk '$3 == "foo" {print $1}')
readelf -wf $t/c.so | grep "FDE .*pc=$addr\\.\\."
readelf -Wd $t/c.so | not grep TEXTREL
