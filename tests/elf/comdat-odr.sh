#!/usr/bin/env bash
. $(dirname $0)/common.inc

# ppc64v1 reports a bad .opd relocation for the discarded destructor.
is_ppc64v1 && skip
command -v $GXX >& /dev/null || skip

# These class definitions violate the C++ ODR. GCC puts all destructor
# variants in one COMDAT group, but only b.o defines the deleting
# destructor. At the ELF level it becomes an undefined weak symbol.
cat <<'EOF' | $GXX -fPIC -c -o $t/a.o -xc++ -
struct Foo { ~Foo() {} };
Foo a;
EOF

cat <<'EOF' | $GXX -fPIC -c -o $t/b.o -xc++ -
struct Foo { virtual ~Foo() {} };
Foo b;
EOF

./mold -shared -o $t/c.so $t/a.o $t/b.o
readelf -W --dyn-syms $t/c.so | grep -E 'WEAK +DEFAULT .*UND +_ZN3FooD0Ev$'
