#!/usr/bin/env bash
. $(dirname $0)/common.inc

# Use putchar so the far functions don't need to reach strings in .rodata.
# Declare it here because <stdio.h> can inline it and refer to stdout.
cat <<EOF > $t/a.c
int putchar(int);
void fn3();
void fn4();

__attribute__((section(SEC))) void fn1() { putchar('1'); fn3(); }
__attribute__((section(SEC))) void fn2() { putchar('2'); fn4(); }

int main() {
  fn1();
  putchar('\n');
}
EOF

cat <<EOF > $t/b.c
int putchar(int);
void fn2();

__attribute__((section(SEC))) void fn3() { putchar('3'); fn2(); }
__attribute__((section(SEC))) void fn4() { putchar('4'); }
EOF

# .high is placed billions of bytes away from the rest of the program.
# Functions there cannot have unwind tables because an FDE refers to its
# function with a 32-bit PC-relative relocation. We put fn1 and fn2 in
# either section to test calls in both directions.
flags="-fno-asynchronous-unwind-tables -fno-unwind-tables"
$CC -c -o $t/c.o $t/a.c $flags -DSEC='".low"'
$CC -c -o $t/d.o $t/b.c $flags -DSEC='".high"'
$CC -c -o $t/e.o $t/a.c $flags -DSEC='".high"'
$CC -c -o $t/f.o $t/b.c $flags -DSEC='".low"'

starts="-Wl,--section-start=.low=0x10000000,--section-start=.high=0x100000000"
$CC -B. -o $t/exe1 $t/c.o $t/d.o $starts
$QEMU $t/exe1 | grep -x 1324

$CC -B. -o $t/exe2 $t/e.o $t/f.o $starts
$QEMU $t/exe2 | grep -x 1324

starts="-Wl,--section-start=.low=0x10000000,--section-start=.high=0x400000000"
$CC -B. -o $t/exe3 $t/c.o $t/d.o -pie $starts
$QEMU $t/exe3 | grep -x 1324

$CC -B. -o $t/exe4 $t/e.o $t/f.o -pie $starts
$QEMU $t/exe4 | grep -x 1324
