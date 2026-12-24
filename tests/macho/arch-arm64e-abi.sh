#!/bin/bash
source "$(dirname "$0")"/common.inc

[ "$ARCH" = arm64e ] && [ "$PLATFORM" = macos ] || skip

# On macOS the dynamic executable uses arm64e.v1, but dyld refuses
# to load a dylib or bundle marked with that same ABI version.
echo 'int main() { return 0; } int (*f)() = main;' | $CC -c -xc - -o $t/a.o
$CC --ld-path=$mold -o $t/exe $t/a.o
$CC --ld-path=$mold -shared -o $t/lib.dylib $t/a.o
$CC --ld-path=$mold -bundle -o $t/bundle $t/a.o

# An arm64e image dyld loads requires at least macOS 11. An object
# for a subsequent link keeps the requested version.
$mold -platform_version macos 10.15 15 -r -o $t/rel.o $t/a.o
otool -l $t/rel.o | grep -q 'minos 10.15$'
$mold -platform_version macos 10.15 15 -syslibroot "$SDK" -lSystem $t/a.o -o $t/old 2> $t/log
grep -q 'increasing deployment target to 11.0' $t/log
otool -l $t/old | grep -q 'minos 11.0$'

$mold -static -e _main -o $t/static $t/a.o 2> $t/log
grep -q 'stripped authenticated pointers .* without fixups' $t/log
$mold -static -pie -e _main -o $t/pie $t/a.o 2> $t/log
grep -q 'stripped authenticated pointers .* with classic relocations' $t/log
$mold -static -kernel -e _main -o $t/kernel $t/a.o
$mold -kext -o $t/kext $t/a.o
for image in kernel kext; do
  dyld_info -fixups $t/$image | grep -q 'auth-rebase .*div=0x0000 ad=0 key=IA'
done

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
