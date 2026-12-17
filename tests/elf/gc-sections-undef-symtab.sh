#!/usr/bin/env bash
. $(dirname $0)/common.inc

# Only a dead section refers to undef_fn and weak_dead.
cat <<EOF | $CC -c -o $t/a.o -fPIC -ffunction-sections -xc -
void undef_fn();
void weak_dead() __attribute__((weak));
void weak_live() __attribute__((weak));

__attribute__((visibility("hidden"))) void dead() {
  undef_fn();
  weak_dead();
}

int main() {
  if (weak_live)
    weak_live();
  return 0;
}
EOF

$CC -B. -o $t/exe $t/a.o -Wl,--gc-sections
nm $t/exe > $t/log
grep -E ' weak_live$' $t/log
not grep -wE 'undef_fn|weak_dead' $t/log

# These links normally promote undefined symbols to dynamic symbols.
$CC -B. -shared -o $t/b.so $t/a.o -Wl,--gc-sections
$CC -B. -pie -o $t/exe2 $t/a.o -Wl,--gc-sections,-z,dynamic-undefined-weak
for i in $t/b.so $t/exe2; do
  readelf -W --dyn-syms $i > $t/dynsym
  grep -w weak_live $t/dynsym
  not grep -wE 'undef_fn|weak_dead' $t/dynsym
done
