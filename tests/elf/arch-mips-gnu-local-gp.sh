#!/usr/bin/env bash
. $(dirname $0)/common.inc

[[ $MACHINE = mips64 || $MACHINE = mips64el ]] || skip

# Each function uses __gnu_local_gp to load its own address from the GOT.
# Reserve just over half a GOT in each file so they need different GPs.
for name in a b; do
  cat <<'EOF' | $GCC -DNAME=$name -c -o $t/$name.o -xassembler-with-cpp -
.text
.option pic0
.set noreorder
.globl NAME
NAME:
  dla $2, __gnu_local_gp
  ld $2, %got_disp(NAME)($2)
  jr $31
  nop

.rept 4100
  ld $3, %got_disp(1f)($28)
1:
.endr
EOF
done

# Put the two GPs on opposite sides of 2^31 so that even the HIGHER
# relocation in the dla expansion must use the referring file's GP.
cat <<'EOF' | $GCC -B. -no-pie -o $t/exe $t/a.o $t/b.o -xc - \
  -Wl,-Ttext-segment=0x7ff00000,--section-start=.got=0x7fff0000
void *a(void), *b(void);
int main() { return a() != a || b() != b; }
EOF
$QEMU $t/exe
