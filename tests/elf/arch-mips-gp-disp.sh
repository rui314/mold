#!/usr/bin/env bash
. $(dirname $0)/common.inc

# Old O32 DSOs exported an absolute _gp_disp, sometimes with version
# index zero. The only .dynsym entries here are the null symbol and _gp_disp.
echo nop | $CC -c -o $t/a.o -xassembler -
echo 'V1 {};' > $t/a.ver
./mold -shared -o $t/a.so $t/a.o --version-script=$t/a.ver --defsym=_gp_disp=123
printf '\0\0\0\0' > $t/versym
$OBJCOPY --update-section .gnu.version=$t/versym $t/a.so $t/b.so

cat <<'EOF' | $CC -c -o $t/b.o -xassembler -
.globl foo
foo:
  lui $2, %hi(_gp_disp)
  addiu $2, $2, %lo(_gp_disp)
EOF

if [[ $MACHINE = mips || $MACHINE = mipsel ]]; then
  for so in $t/a.so $t/b.so; do
    ./mold -e foo --as-needed -o $t/exe $t/b.o $so
    readelf -Wd $t/exe | not grep NEEDED
  done
else
  # On N32 and N64, _gp_disp is an ordinary symbol.
  not ./mold -e foo -o $t/exe $t/b.o |& grep 'undefined symbol: _gp_disp'
  not ./mold -shared -o $t/c.so $t/b.so |& grep 'invalid version index 0'
fi
