#!/usr/bin/env bash
. $(dirname $0)/common.inc

# `extern "C++"` patterns match special names as GNU c++filt spells them,
# e.g. "vtable for foo::Bar", as in GNU ld and lld.

cat <<EOF | $CXX -c -o $t/a.o -fPIC -xc++ -
namespace foo {
struct Base { virtual ~Base(); virtual void f(); };
struct Bar : virtual Base { void f() override; };
Base::~Base() {}
void Base::f() {}
void Bar::f() {}
}
EOF

cat <<'EOF' > $t/b.ver
{
  global:
    extern "C++" {
      vtable*foo::*;
      VTT*foo::*;
      virtual*thunk*to*foo::*;
    };
  local: *;
};
EOF

$CXX -B. -shared -o $t/c.so $t/a.o -Wl,--version-script=$t/b.ver
readelf --dyn-syms -W $t/c.so > $t/log

grep -q ' _ZTVN3foo3BarE$' $t/log
grep -q ' _ZTTN3foo3BarE$' $t/log
grep -q ' _ZTv0_n.*_N3foo3Bar1fEv$' $t/log
not grep -q ' _ZN3foo3Bar1fEv$' $t/log
