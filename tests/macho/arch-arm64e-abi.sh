#!/bin/bash
source "$(dirname "$0")"/common.inc

[ "$ARCH" = arm64e ] && [ "$PLATFORM" = macos ] || skip

# On macOS the dynamic executable uses arm64e.v1, but dyld refuses
# to load a dylib or bundle marked with that same ABI version.
echo 'int main() { return 0; }' | $CC -c -xc - -o $t/a.o
$CC --ld-path=$mold -o $t/exe $t/a.o
$CC --ld-path=$mold -shared -o $t/lib.dylib $t/a.o
$CC --ld-path=$mold -bundle -o $t/bundle $t/a.o
$mold -r -o $t/rel.o $t/a.o
$mold -static -e _main -o $t/static $t/a.o
$mold -static -kernel -e _main -o $t/kernel $t/a.o
$mold -kext -o $t/kext $t/a.o

python3 - "$t" <<'PY'
import macho, sys

def check(name, subtype):
    m = macho.MachO(sys.argv[1] + '/' + name)
    assert m.u32(8) == subtype, (name, hex(m.u32(8)))

check('exe', 0x81000002)
for name in ['lib.dylib', 'bundle', 'rel.o', 'static']:
    check(name, 0x80000002)
for name in ['kernel', 'kext']:
    check(name, 0xc0000002)
PY
