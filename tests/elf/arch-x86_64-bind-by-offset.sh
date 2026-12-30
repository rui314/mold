#!/usr/bin/env bash
. $(dirname $0)/common.inc

cat <<'END' | $CC -fPIC -c -o $t/a.o -xc -
int var = 7;
int foo() { return 42; }
int bar() { return 5; }
__asm__(".globl absvar\n.type absvar,@object\n.set absvar, 1232");
END

$CC -B. -shared -o $t/liba.so $t/a.o -Wl,--bind-by-offset,-soname,liba.so

# PLT calls use .plt.got. With -fno-plt the calls use the GOT directly.
for flag in -fplt -fno-plt; do
  cat <<'END' | $CC -fPIC $flag -c -o $t/b.o -xc -
extern int var, absvar;
int foo(), bar();
int main() { return foo() + bar() + var != 54 || (long)&absvar != 1232; }
END

  $CC -B. -o $t/exe $t/b.o $t/liba.so -Wl,--bind-by-offset,-rpath,"$PWD/$t"
  readelf -Wr $t/exe > $t/log
  test "$(grep -c 'R_X86_64_64 .* \.liba\.so\.[[:alnum:]]* ' $t/log)" = 3
  grep 'R_X86_64_GLOB_DAT .* absvar ' $t/log
  not grep -E ' (foo|bar|var) ' $t/log
  $QEMU $t/exe
done

# Non-PIE executables can use offset binding too.
echo 'int foo(); int main() { return foo() != 42; }' | $CC -fno-PIC -c -o $t/c.o -xc -
$CC -B. -no-pie -o $t/exe $t/c.o $t/liba.so -Wl,--bind-by-offset,-rpath,"$PWD/$t"
readelf -Wr $t/exe | grep 'R_X86_64_64 .* \.liba\.so\.[[:alnum:]]* '
$QEMU $t/exe

# A direct PC-relative reference to data needs a copy relocation even in
# a PIE. Taking a function's absolute address needs a canonical PLT.
cat <<'END' | $CC -c -xassembler -o $t/d.o -
.globl main
main:
  mov var(%rip), %eax
  ret
END
not $CC -B. -pie -o $t/exe $t/d.o $t/liba.so -Wl,--bind-by-offset >& $t/log
grep 'cannot use --bind-by-offset for symbol var.*-fPIC' $t/log
$CC -B. -pie -o $t/exe $t/d.o $t/liba.so -Wl,--bind-by-offset,--noinhibit-exec
readelf -Wr $t/exe | grep 'R_X86_64_COPY .* var '

cat <<'END' | $CC -c -xassembler -o $t/e.o -
.globl main
main:
  mov $foo, %eax
  ret
END
not $CC -B. -no-pie -o $t/exe $t/e.o $t/liba.so -Wl,--bind-by-offset >& $t/log
grep 'cannot use --bind-by-offset for symbol foo.*-fPIC' $t/log

# A copy relocation for an untyped alias also moves the typed object.
cat <<'END' | $CC -B. -shared -o $t/libb.so -Wl,--bind-by-offset,-soname,libb.so -xassembler -
.data
.globl obj, alias
.type obj, @object
.size obj, 4
.size alias, 4
obj:
alias:
  .long 7
END

cat <<'END' | $CC -c -xassembler -o $t/f.o -
.globl main
main:
  lea alias(%rip), %rax
  cmp ptr(%rip), %rax
  setne %al
  movzbl %al, %eax
  ret
.data
ptr:
  .quad obj
END
not $CC -B. -pie -o $t/exe $t/f.o $t/libb.so -Wl,--bind-by-offset >& $t/log
grep 'cannot use --bind-by-offset for symbol alias.*-fPIC' $t/log
$CC -B. -pie -o $t/exe $t/f.o $t/libb.so -Wl,--bind-by-offset,--noinhibit-exec,-rpath,"$PWD/$t"
$QEMU $t/exe
