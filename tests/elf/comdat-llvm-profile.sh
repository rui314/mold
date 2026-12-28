#!/usr/bin/env bash
. $(dirname $0)/common.inc

# Only b.o defines the weak function alias. Its LLVM profile record
# survives when a.o wins and should contain a null function pointer.
echo '.section .text.f,"axG",%progbits,f,comdat' > $t/a.s

cat <<'EOF' > $t/b.c
__asm__(".pushsection .text.f,\"axG\",%progbits,f,comdat\n"
        ".weak alias\n"
        ".hidden alias\n"
        ".type alias,%function\n"
        "alias:\n"
        ".popsection\n");
extern void alias(void);
void (*p)(void) __attribute__((section("__llvm_prf_data"))) = alias;
int main() { return p != 0; }
EOF

$CC -B. -o $t/exe $t/a.s $t/b.c
$QEMU $t/exe
