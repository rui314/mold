#!/usr/bin/env bash
. $(dirname $0)/common.inc

echo ' -version_details' > "$t/args with spaces"
$mold "@$t/args with spaces" > $t/details
grep -q '"architectures"' $t/details

# Some versions of Apple's ld do not recognize -help.
if is_mold; then
  echo ' -help' > $t/rsp
  $mold @$t/rsp > $t/help
  grep Usage $t/help
  $mold --help > $t/help2
  diff -u $t/help $t/help2
  for opt in -framework -dead_strip --threads= --perf --no-fork; do
    grep -q -- "$opt" $t/help
  done
fi
