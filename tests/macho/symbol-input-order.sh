#!/bin/bash
source "$(dirname "$0")"/common.inc

is_mold || skip

# The private externals in a final image and the two groups of external
# symbols in a partial link follow the inputs. Exercise names whose input
# order differs from their alphabetical order.
# An early reference to mike must not move its later definition.
echo 'int *mike(void); int *probe(void) { return mike(); }' | $CC -c -xc - -o $t/probe.o
for name in zulu alpha mike; do
  cat <<SRC | $CC -c -xc - -o $t/$name.o
extern int data_$name;
__attribute__((visibility("hidden"))) int *$name(void) { return &data_$name; }
SRC
done

for threads in 1 4; do
  args=(-arch $ARCH -platform_version ${PLATFORM_VERSION:-macos 13.0 13.0}
        --threads=$threads $t/probe.o $t/zulu.o $t/alpha.o $t/mike.o)
  $mold "${args[@]}" -r -keep_private_externs -o $t/out.o
  $mold "${args[@]}" -dylib -undefined dynamic_lookup \
    $SDK/usr/lib/libSystem.tbd -o $t/out.dylib
  if [ $threads = 1 ]; then
    cp $t/out.o $t/first.o
    cp $t/out.dylib $t/first.dylib
  fi
done
cmp $t/first.o $t/out.o
cmp $t/first.dylib $t/out.dylib

python3 - "$t" <<'PY'
import macho, sys
names = [b'_zulu', b'_alpha', b'_mike']
imports = [b'_data' + name for name in names]
for file in ('out.o', 'out.dylib'):
    syms = [s.name for s in macho.MachO(sys.argv[1] + '/' + file).symbols()]
    assert [s for s in syms if s in names] == names, syms
    expected = imports if file == 'out.o' else sorted(imports)
    assert [s for s in syms if s in imports] == expected, syms
PY
