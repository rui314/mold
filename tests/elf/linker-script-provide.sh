#!/usr/bin/env bash
. $(dirname $0)/common.inc

cat <<EOF | $CC -o $t/a.o -c -xc -fPIC -
int foo = 3;
extern char provided;
extern char hidden_sym;
void *use1() { return &provided; }
void *use2() { return &hidden_sym; }
EOF

cat <<'EOF' > $t/script.ld
PROVIDE(foo = 0x999);
PROVIDE(provided = 0x40 + (0x10 - 0xe));
PROVIDE(provided = ADDR(.nonexistent));
PROVIDE_HIDDEN(hidden_sym = 0x43);
PROVIDE(unreferenced = ADDR(.nonexistent));
EOF

$CC -B. -o $t/b.so -shared $t/a.o -Wl,-T,$t/script.ld
readelf -sW $t/b.so > $t/log

# A PROVIDE'd symbol must yield to a definition in an input file
grep -w foo $t/log | grep -v 999

# Referenced PROVIDE'd symbols are defined with their evaluated values
grep -E '42 .* ABS provided' $t/log
grep -E '43 .* ABS hidden_sym' $t/log

# An unreferenced PROVIDE is not defined, nor is its expression evaluated
not grep -w unreferenced $t/log

# PROVIDE is exported from a shared library while PROVIDE_HIDDEN is not
readelf --dyn-syms -W $t/b.so > $t/log2
grep -w provided $t/log2
not grep -w hidden_sym $t/log2

# Only the default-visibility definition can be preempted by the executable.
cat <<EOF > $t/script.ld
PROVIDE(provided = ADDR(.text));
PROVIDE_HIDDEN(hidden_sym = ADDR(.text));
EOF

cat <<EOF | $CC -o $t/c.o -c -xc -
char provided = 0, hidden_sym = 0;
void *use1(void);
void *use2(void);
int main() {
  return use1() != &provided || use2() == &hidden_sym;
}
EOF

$CC -B. -shared -o $t/d.so $t/a.o -T $t/script.ld
$CC -B. -o $t/exe $t/c.o $t/d.so -Wl,-E
$QEMU $t/exe
