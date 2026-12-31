#!/usr/bin/env bash
. $(dirname $0)/common.inc

[ $MACHINE = armeb ] && skip
[[ $MACHINE = loongarch* ]] && skip
[[ $MACHINE = mipsn32* ]] && skip

cat <<EOF | $CC -o $t/a.o -c -xc -
void foo() {}
EOF

mkdir -p $t/foo/bar
rm -f $t/foo/bar/libfoo.a
ar rcs $t/foo/bar/libfoo.a $t/a.o

cat <<EOF > $t/foo/bar/b.script
INPUT(/foo/bar/libfoo.a)
EOF

cat <<EOF | $CC -o $t/c.o -c -xc -
void foo();
int main() { foo(); }
EOF

$CC -B. -o $t/exe $t/c.o -Wl,--sysroot=$t/ $t/foo/bar/b.script

# Without --sysroot, an absolute path is not searched for in library paths.
not ./mold -o $t/exe -L$t $t/c.o $t/foo/bar/b.script |& grep 'cannot open /foo/bar/libfoo.a'

# A script in the sysroot may be a symlink to a file outside it.
echo 'INPUT(/bar/libfoo.a)' > $t/backing.script
ln -sf ../../backing.script $t/foo/bar/libscript.so
$CC -B. -o $t/exe $t/c.o -Wl,--sysroot=$t/foo -L$t/foo/bar -lscript
$CC -B. -o $t/exe $t/c.o -Wl,--sysroot=$t/foo $t/foo/bar/libscript.so

# A missing input in the sysroot must not fall back to the host copy.
obj=$(realpath $t/a.o)
echo "INPUT($obj)" > $t/backing.script
not ./mold --sysroot=$t/foo -o $t/exe $t/c.o $t/foo/bar/libscript.so |&
  grep -F "cannot open $t/foo$obj"
