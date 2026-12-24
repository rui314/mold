#!/bin/bash
source "$(dirname "$0")"/common.inc

# ld64 takes a dynamic image that would load no dylib at all for one
# linked without libSystem by mistake, and refuses it: an executable
# unless -static, and a dylib or bundle (-dylib after -static still
# makes a dylib). Any dylib left after -dead_strip_dylibs will do,
# libSystem or not, and so will a bundle loader. libsystem_kernel,
# which libSystem is built on, and a link with an exit-asm.o are let
# off.
cat <<EOF | $CC -o $t/a.o -c -xassembler -
.text
.globl _main
_main:
  ret
EOF
cat > $t/libfoo.tbd <<EOF
--- !tapi-tbd
tbd-version:     4
targets:         [ $ARCH-$PLATFORM ]
install-name:    '/usr/local/lib/libfoo.dylib'
exports:
  - targets:         [ $ARCH-$PLATFORM ]
    symbols:         [ _foo ]
...
EOF
link() { $mold -arch $ARCH -platform_version ${PLATFORM_VERSION:-macos 14.0 14.0} -syslibroot "$SDK" "$@"; }
msg='dynamic executables or dylibs must link with libSystem.dylib'

not link -o $t/exe $t/a.o 2> $t/log1
grep -q "$msg" $t/log1
not link -dylib -o $t/b.dylib $t/a.o 2> $t/log2
grep -q "$msg" $t/log2
not link -bundle -o $t/c.bundle $t/a.o 2> $t/log3
grep -q "$msg" $t/log3
not link -static -dylib -o $t/d.dylib $t/a.o 2> $t/log4
grep -q "$msg" $t/log4
not link -dylib -undefined dynamic_lookup -o $t/e.dylib $t/a.o 2> $t/log5
grep -q "$msg" $t/log5
link -static -e _main -o $t/exe2 $t/a.o

link -dylib -o $t/f.dylib $t/a.o $t/libfoo.tbd
not link -dylib -o $t/g.dylib $t/a.o $t/libfoo.tbd -dead_strip_dylibs 2> $t/log6
grep -q "$msg" $t/log6
# libSystem stays whether or not anything uses it.
link -dylib -o $t/h.dylib $t/a.o -lSystem -dead_strip_dylibs

link -o $t/exe3 $t/a.o -lSystem
link -bundle -o $t/i.bundle $t/a.o -bundle_loader $t/exe3
not link -bundle -o $t/j.bundle $t/a.o -bundle_loader $t/exe3 -dead_strip_dylibs 2> $t/log7
grep -q "$msg" $t/log7

link -dylib -o $t/k.dylib $t/a.o -install_name /usr/lib/system/libsystem_kernel.dylib
cp $t/a.o $t/exit-asm.o
link -dylib -o $t/l.dylib $t/exit-asm.o

# Before macOS 12, a stub binds lazily, entering dyld through
# libSystem's dyld_stub_binder: an image that loads no dylib is refused.
# (ld-prime checks for libSystem before it looks for dyld_stub_binder.)
cat <<EOF2 | $CC -o $t/m.o -c -xc - -mmacosx-version-min=11.0
void foo(void);
int main() { foo(); return 0; }
EOF2
if ! on_simulator; then
  not $mold -arch $ARCH -platform_version macos 11.0 11.0 -syslibroot "$SDK" -o $t/exe4 $t/m.o \
    -undefined dynamic_lookup 2> $t/log8
  grep -q "$msg" $t/log8
fi

# With a dylib that doesn't export dyld_stub_binder, an image that may
# look symbols up dynamically binds it so too, with a flat lookup.
link -o $t/exe5 $t/m.o $t/libfoo.tbd -no_fixup_chains -undefined dynamic_lookup
link -o $t/exe6 $t/m.o $t/libfoo.tbd -no_fixup_chains -U dyld_stub_binder
for exe in $t/exe5 $t/exe6; do
  if [ "$ARCH" = arm64e ]; then
    # A chained image binds foo eagerly and needs no binder.
    dyld_info -fixups $exe > $t/fixups
    grep -q '__auth_got .*auth-bind .*libfoo/_foo' $t/fixups
    not grep -q dyld_stub_binder $t/fixups
  else
    objdump --macho --bind $exe | grep -q 'flat-namespace *dyld_stub_binder'
  fi
done
