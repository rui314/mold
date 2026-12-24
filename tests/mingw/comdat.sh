#!/bin/bash
source "$(dirname "$0")/common.inc"

# GCC can emit a switch table outside the COMDAT containing the
# function. Only the winning table's offsets remain meaningful.
cat > func.s <<'EOF'
.section .text$func,"xr"
.linkonce discard
.globl func
func:
  mov $42, %eax
  ret
EOF

cp func.s other.s
cat >> other.s <<'EOF'
.section .rdata,"dr"
.globl table
table:
  .quad .text$func + 5
  .long .text$func + 5 - .
  .long 123
  .quad func
EOF

cat > main.c <<'EOF'
extern const struct {
  void *p;
  int offset;
  int sentinel;
  int (*f)(void);
} table;

int main(void) {
  return table.p != 0 || table.offset != 0 || table.sentinel != 123 ||
         table.f() != 42;
}
EOF

cc func.s other.s main.c -Wl,--gc-sections -o main.exe
./main.exe
