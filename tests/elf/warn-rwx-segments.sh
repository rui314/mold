#!/usr/bin/env bash
. $(dirname $0)/common.inc

# .plt is writable and executable on sparc, so the warning is off by
# default and an ordinary file has such a segment
[ $MACHINE = sparc64 ] && skip

cat <<EOF | $CC -o $t/a.o -c -xassembler -
.section .foo,"awx"
.ascii "foo\0"
EOF

cat <<EOF | $CC -o $t/b.o -c -xc -
int main() {}
EOF

# A section that is writable and executable makes a segment that is both,
# which is reported as a warning by default.
$CC -B. -o $t/exe1 $t/a.o $t/b.o |&
  grep 'warning: .*exe1 has a LOAD segment with RWX permissions'

$CC -B. -o $t/exe2 $t/a.o $t/b.o -Wl,--no-warn-rwx-segments |& not grep RWX

# --error-rwx-segments turns the warning into an error.
not $CC -B. -o $t/exe3 $t/a.o $t/b.o -Wl,--error-rwx-segments |&
  grep 'error: .*exe3 has a LOAD segment with RWX permissions'

$CC -B. -o $t/exe4 $t/a.o $t/b.o \
  -Wl,--error-rwx-segments,--no-error-rwx-segments |& grep 'warning: .*RWX'

# It doesn't turn the warning on, though.
$CC -B. -o $t/exe5 $t/a.o $t/b.o \
  -Wl,--no-warn-rwx-segments,--error-rwx-segments |& not grep RWX

not $CC -B. -o $t/exe6 $t/a.o $t/b.o \
  -Wl,--no-warn-rwx-segments,--error-rwx-segments,--warn-rwx-segments |&
  grep 'error: .*RWX'

# Nothing is reported if no segment is writable and executable.
$CC -B. -o $t/exe7 $t/b.o -Wl,--error-rwx-segments |& not grep RWX
