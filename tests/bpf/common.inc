# -*- mode: sh -*-

# Common setup for the BPF test scripts. BPF programs run in the kernel, not
# under a user-mode emulator, so there is no $CC, $CXX, $QEMU or $TRIPLE; the
# scripts build objects with clang (or bpf-none-gcc) and inspect them with
# readelf, and mold auto-detects the object's endianness.

export LC_ALL=C

testname=$(basename "$0" .sh)
t="out/test/${MACHINE:-bpf}/$testname"
mkdir -p $t

# Common functions
not() {
  if "$@"; then return 1; else return 0; fi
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
