#!/usr/bin/env bash
# Check that two immutable libraries with one SONAME keep distinct bases.
. $(dirname $0)/common.inc

[[ $MACHINE = mips* ]] && skip

soname=libsame.so.1
mkdir -p $t/left $t/right

# Each caller imports a different function at the same offset in its provider.
for side in left right; do
  path=$PWD/$t/$side/$soname
  value=11
  if [[ $side = right ]]; then
    value=22
  fi
  echo "int $side() { return $value; }" |
    $CC -B. -shared -fPIC -o "$path" -xc - -Wl,-soname,$soname,--bind-by-offset="$path"
  readelf -Wd "$path" | grep -F "SONAME" | grep -F "[$soname]"

  echo "int $side(); int call_$side() { return $side(); }" |
    $CC -fPIC -c -o $t/$side.o -xc -
  $CC -B. -shared -o $t/lib$side.so $t/$side.o "$path" -Wl,--bind-by-offset
  readelf -Wd $t/lib$side.so | grep NEEDED | grep -F "[$path]"
  readelf -Wr $t/lib$side.so | grep -F " .$path"

  # Ordinary consumers still request the public SONAME.
  $CC -B. -shared -o $t/ordinary.so $t/$side.o "$path"
  readelf -Wd $t/ordinary.so | grep NEEDED | grep -F "[$soname]"
done

cat <<'END' | $CC -fPIC -c -o $t/main.o -xc -
int call_left(), call_right();
int main() { return call_left() != 11 || call_right() != 22; }
END

$CC -B. -o $t/exe $t/main.o $t/libleft.so $t/libright.so -Wl,--bind-by-offset
$QEMU $t/exe

# A direct link must not discard the second provider as a duplicate.
echo 'int left(), right(); int main() { return left() != 11 || right() != 22; }' |
  $CC -fPIC -c -o $t/direct.o -xc -
$CC -B. -o $t/exe $t/direct.o $t/left/$soname $t/right/$soname -Wl,--bind-by-offset
$QEMU $t/exe

not $CC -B. -shared -o $t/bad.so $t/left.o -Wl,-soname,$soname,--bind-by-offset=relative >& $t/log
grep 'absolute path' $t/log

not $CC -B. -shared -o $t/bad.so $t/left.o -Wl,--bind-by-offset="$path" >& $t/log
grep 'requires -shared and -soname' $t/log

# Disabling offset binding also clears the install path.
$CC -B. -shared -o $t/disabled.so $t/left.o \
  -Wl,-soname,$soname,--bind-by-offset="$path",--no-bind-by-offset
readelf -W --dyn-syms $t/disabled.so | not grep -F " .$path"
