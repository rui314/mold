#!/usr/bin/env bash
. $(dirname $0)/common.inc

cat <<EOF | $CC -o $t/a.o -c -xc -
#include <stdio.h>
int main() { printf("Hello world\n"); }
EOF

# GNU ld's PowerPC-specific options are accepted for compatibility.
$CC -B. -o $t/exe $t/a.o -Wl,--no-toc-optimize,--no-tls-optimize \
  -Wl,--tls-get-addr-optimize,--no-tls-get-addr-optimize \
  -Wl,--tls-get-addr-regsave,--no-tls-get-addr-regsave \
  -Wl,--no-opd-optimize,--no-multi-toc,--no-toc-sort \
  -Wl,--no-pcrel-optimize,--no-inline-optimize \
  -Wl,--plt-align,--plt-align=5,--no-plt-align \
  -Wl,--plt-static-chain,--no-plt-static-chain \
  -Wl,--plt-thread-safe,--no-plt-thread-safe \
  -Wl,--plt-localentry,--no-plt-localentry \
  -Wl,--emit-stub-syms,--no-emit-stub-syms \
  -Wl,--stub-group-size=1,--stub-group-size,1 \
  -Wl,--dotsyms,--no-dotsyms,--non-overlapping-opd \
  -Wl,--no-save-restore-funcs
$QEMU $t/exe | grep 'Hello world'

# We always use Power10 instructions in thunks for Power10 code.
not $CC -B. -o $t/exe $t/a.o -Wl,--no-power10-stubs |&
  grep 'unknown command line option: --no-power10-stubs'
