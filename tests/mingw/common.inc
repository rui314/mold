# Run each test in its own directory under the test runner's work tree.
set -euo pipefail
export LC_ALL=C
dir=out/test/mingw/$(basename "$0" .sh)
rm -rf "$dir"
mkdir -p "$dir"
cd "$dir"

cc() { gcc -B../../../../ -fuse-ld=mold "$@"; }
cxx() { g++ -B../../../../ -fuse-ld=mold "$@"; }
