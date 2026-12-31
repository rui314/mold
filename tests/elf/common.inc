# -*- mode: sh -*-

# Make sure all commands print out messages in English
export LC_ALL=C

canonical_name() {
  case $1 in
  i?86) echo i686 ;;
  amd64) echo x86_64 ;;
  armeb*) echo armeb ;;
  arm*) echo arm ;;
  powerpc) echo ppc ;;
  powerpc64) echo ppc64 ;;
  powerpc64le) echo ppc64le ;;
  *) echo $1
  esac
}

if [ -z "$MACHINE" ]; then
  MACHINE=$(canonical_name $(uname -m))
fi

# Set tool names
if [ -z "$TRIPLE" ]; then
  TESTDIR=out/test/$MACHINE
  CC="${TEST_CC:-cc}"
  CXX="${TEST_CXX:-c++}"
  GCC="${TEST_GCC:-gcc}"
  GXX="${TEST_GXX:-g++}"
  OBJDUMP=objdump
  OBJCOPY=objcopy
  STRIP=strip
  QEMU=
else
  MACHINE=$(canonical_name ${TRIPLE%%-*})
  # Keep TRIPLE intact for Clang even when using GCC's N64 multilib.
  tools=$TRIPLE
  abi=
  if [[ $TRIPLE = mips64*-linux-gnuabin32 ]]; then
    MACHINE=mipsn32${MACHINE#mips64}
    if ! command -v "$TRIPLE-gcc" > /dev/null; then
      tools=${TRIPLE%abin32}abi64
      abi=" -mabi=n32"
    fi
  fi
  TESTDIR=out/test/$MACHINE
  CC="${TEST_CC:-$tools-gcc$abi}"
  CXX="${TEST_CXX:-$tools-g++$abi}"
  GCC="${TEST_GCC:-$tools-gcc$abi}"
  GXX="${TEST_GXX:-$tools-g++$abi}"
  OBJDUMP="$tools-objdump"
  OBJCOPY="$tools-objcopy"
  STRIP="$tools-strip"

  case $MACHINE in
  i686)   QEMU="qemu-i386 -L /usr/$TRIPLE" ;;
  sh4aeb) QEMU="qemu-sh4eb -L /usr/$TRIPLE" ;;
  *)      QEMU="qemu-$MACHINE -L /usr/$tools" ;;
  esac
fi

if [ "$CPU" = power10 ]; then
  TESTDIR=out/test/ppc64le-power10
  CC="$CC -mcpu=power10"
  CXX="$CXX -mcpu=power10"
  GCC="$GCC -mcpu=power10"
  GXX="$GXX -mcpu=power10"
  [ -z "$QEMU" ] || QEMU="$QEMU -cpu power10"
fi

# GCC for MIPS may still use the GOT with -fno-PIC. To test absolute
# references, also request direct calls and disable small data.
nonpic=-fno-PIC
[[ $MACHINE = mips* ]] && nonpic="-fno-PIC -mno-abicalls -G0"

testname=$(basename "$0" .sh)
t=$TESTDIR/$testname
mkdir -p $t

case $MACHINE in
x86_64 | i686 | arm | armeb)
  tlsdesc_opt=-mtls-dialect=gnu2 ;;
aarch64 | riscv* | loongarch*)
  tlsdesc_opt=-mtls-dialect=desc ;;
esac

# We want to use GNU's binutils even on BSDs. `pkg install binutils`
# installs GNU binutils under /usr/local/bin.
if [ "$(uname)" = FreeBSD ]; then
  export PATH="/usr/local/bin:$PATH"
fi

# Common functions
not() {
  if "$@"; then return 1; else return 0; fi
}

test_cflags() {
  echo 'int main() {}' | $CC -B. "$@" -o /dev/null -xc - >& /dev/null
}

test_cxxflags() {
  echo 'int main() {}' | $CXX -B. "$@" -o /dev/null -xc++ - >& /dev/null
}

is_ppc64v1() {
  [ "$MACHINE" = ppc64 ] && $CC -dM -E -xc /dev/null | grep '^#define _CALL_ELF 1$' > /dev/null
}

is_musl() {
  { ldd --version; true; } |& grep musl > /dev/null
}

supports_ifunc() {
  ! is_musl &&
    echo 'void x() __attribute__((ifunc("y"))); void *y() { return 0; }' |
    $CC -c -o /dev/null -xc - >& /dev/null
}

supports_tlsdesc() {
  # musl's tlsdesc on arm32 seems to be broken
  [[ $MACHINE = arm* ]] && is_musl && return 1

  # FreeBSD's loader doesn't seem to support TLSDESC relocs in an executable
  [ "$(uname)" = FreeBSD ] && return 1

  [ "$tlsdesc_opt" = '' ] && return 1

  # TLSDESC may not be supported on old systems. Compile a DSO with
  # it to see if it is actually supported.
  echo '_Thread_local int x; int y() { return x; }' |
    $CC -shared -fPIC -xc -o $t/tlsdesc.so $tlsdesc_opt - 2> /dev/null ||
    return 1
  echo 'int y(); int main() { y(); }' | $CC -xc -c -o $t/tlsdesc.o -
  $CC -o $t/tlsdesc $t/tlsdesc.o $t/tlsdesc.so
  $QEMU $t/tlsdesc 2> /dev/null
}

on_qemu() {
  [ "$QEMU" != '' ]
}

skip() {
  echo skipped
  trap - EXIT
  exit 0
}

on_error() {
  code=$?
  echo "command failed: $1: $BASH_COMMAND"
  trap - EXIT
  exit $code
}

on_exit() {
  echo OK
  exit 0
}

trap 'on_error $LINENO' ERR
trap on_exit EXIT

# Print out the startup message
echo -n "Testing $testname ... "
set -o pipefail
set -x
