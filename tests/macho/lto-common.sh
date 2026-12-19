#!/bin/bash
source "$(dirname "$0")"/common.inc

# Tentative definitions from different bitcode files must share one
# address, even when the modules go to different code generators.
cat > $t/a.c <<'END'
int value;
int *addr(void) { return &value; }
END
cat > $t/b.c <<'END'
int value;
int *addr(void);
int main(void) {
  value = 42;
  return addr() != &value || *addr() != 42;
}
END

for mode in full thin; do
  $CC -O2 -flto=$mode -fcommon -c $t/a.c -o $t/a-$mode.o
  $CC -O2 -flto=$mode -fcommon -c $t/b.c -o $t/b-$mode.o
done

for a in full thin; do
  for b in full thin; do
    # ld-prime gives each code generator its own copy in a mixed link.
    if [ "$a" != "$b" ] && ! is_mold; then
      continue
    fi
    $CC --ld-path=$mold -o $t/exe $t/a-$a.o $t/b-$b.o
    $RUN $t/exe
  done
done

# A real definition in an archive overrides the common, even when the
# common is the only reason to extract its member.
echo 'int value = 42;' | $CC -c -xc - -o $t/c.o
rm -f $t/libval.a
ar rcs $t/libval.a $t/c.o
echo 'int *addr(void); int main(void) { return *addr() != 42; }' |
  $CC -c -xc - -o $t/main.o

for mode in full thin; do
  $CC --ld-path=$mold -o $t/exe $t/main.o $t/a-$mode.o $t/libval.a
  $RUN $t/exe
done

# Like other definitions from a hidden archive, a common gets storage
# without becoming a dylib export.
if is_mold; then
  echo 'int *addr(void); int get(void) { return *addr(); }' |
    $CC -c -xc - -o $t/get.o
  for mode in full thin; do
    rm -f $t/liba.a
    ar rcs $t/liba.a $t/a-$mode.o
    $CC --ld-path=$mold -dynamiclib -o $t/lib.dylib $t/get.o -Wl,-load_hidden,$t/liba.a
    dyld_info -exports $t/lib.dylib > $t/exports
    grep -q _get $t/exports
    not grep -q _value $t/exports
    nm $t/lib.dylib | grep ' _value$'
  done
fi
