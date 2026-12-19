#!/bin/bash
source "$(dirname "$0")"/common.inc

# `ld -v` alone prints the banner (on stderr) and exits 0; build
# systems probe the linker that way.
banner='^mold-macho \|PROGRAM:ld'
$mold -v 2> $t/v.txt
grep "$banner" $t/v.txt

if grep -q '^mold-macho ' $t/v.txt; then
  # As in the ELF linker, --version writes to stdout and never links.
  $mold --version $t/missing.o > $t/version
  head -1 $t/v.txt | diff -u - $t/version

  # A probe such as is_mold can close its pipe as soon as it sees
  # the first line. Make the early close deterministic.
  python3 - "$mold" <<'EOF'
import os, subprocess, sys
r, w = os.pipe()
os.close(r)
for opt in ("-v", "-version_details", "--version", "-help"):
    subprocess.run([sys.argv[1], opt], stdout=w, stderr=w, check=True)
os.close(w)
EOF
fi

# Xcode runs `ld -version_details` before the first link and needs JSON
# with an ld64 "version" and the supported "architectures".
check_json() {
  python3 - "$1" "$ARCH" "$t/v.txt" <<'EOF'
import json, re, sys
d = json.load(open(sys.argv[1]))
assert re.fullmatch(r"\d+(\.\d+)*", d["version"]), d
assert sys.argv[2] in d["architectures"], d
banner = open(sys.argv[3]).read()
if banner.startswith("mold-macho "):
    archs = re.search(r"configured to support archs: (.*)", banner)[1].split()
    assert d["architectures"] == archs, d
EOF
}
$mold -version_details > $t/details.json
check_json $t/details.json

# With nothing to link, -v wins: the banner alone, wherever
# -version_details stands.
$mold -version_details -v > $t/out2 2> $t/err2
[ ! -s $t/out2 ]
grep "$banner" $t/err2

# With something to link, -version_details prints the JSON and, as -v
# does, the search paths (but no banner), then links.
echo 'int main() { return 0; }' | $CC -o $t/a.o -c -xc -
$CC --ld-path=$mold -o $t/exe $t/a.o -Wl,-version_details > $t/details3.json 2> $t/err3
check_json $t/details3.json
grep '^Library search paths:' $t/err3
not grep "$banner" $t/err3
$RUN $t/exe
