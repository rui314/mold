#!/usr/bin/env bash
. $(dirname $0)/common.inc

cat <<EOF | $CC -fPIC -c -o $t/a.o -xc -
extern int hidden_ref(void) __attribute__((visibility("hidden")));
extern int protected_ref(void) __attribute__((visibility("protected")));
extern int default_ref(void);
extern int weak_ref(void) __attribute__((weak, visibility("hidden")));
int restricted_refs(void) {
  return hidden_ref() + protected_ref() + default_ref() + (weak_ref ? weak_ref() : 0);
}
EOF

cat <<EOF | $CC -fPIC -c -o $t/b.o -xc -
extern int hidden_ref(void);
extern int protected_ref(void);
extern int default_ref(void);
int ordinary_refs(void) {
  return hidden_ref() + protected_ref() + default_ref();
}
EOF

# An unresolved symbol must retain the most restrictive visibility from
# every reference, independently of which object claims it first.
for order in 'a b' 'b a'; do
  set -- $order
  ./mold -r -o $t/combined.o $t/$1.o $t/$2.o
  readelf -Ws $t/combined.o > $t/syms
  grep -E 'GLOBAL +HIDDEN +UND +hidden_ref$' $t/syms
  grep -E 'GLOBAL +PROTECTED +UND +protected_ref$' $t/syms
  grep -E 'GLOBAL +DEFAULT +UND +default_ref$' $t/syms
  grep -E 'WEAK +HIDDEN +UND +weak_ref$' $t/syms
done

# Non-default visibility requires a local definition. A DSO cannot
# provide it, even when we link through a relocatable intermediate.
echo 'int private_helper(void) { return 0; }' |
  $CC -shared -fPIC -o $t/provider.so -xc -

for vis in hidden protected; do
  cat <<EOF | $CC -fPIC -c -o $t/private.o -xc -
extern int private_helper(void) __attribute__((visibility("$vis")));
int main(void) { return private_helper(); }
EOF

  not $CC -B. -o $t/direct $t/private.o $t/provider.so |&
    grep 'undefined symbol: private_helper'

  ./mold -r -o $t/intermediate.o $t/private.o
  not $CC -B. -o $t/staged $t/intermediate.o $t/provider.so |&
    grep 'undefined symbol: private_helper'

  # A weak reference with the same visibility resolves to zero.
  cat <<EOF | $CC -fPIC -c -o $t/weak.o -xc -
extern int var __attribute__((weak, visibility("$vis")));
int *p = &var;
EOF
  ./mold -shared -o $t/weak.so $t/weak.o
  readelf -W --dyn-syms $t/weak.so | not grep -w var
done
