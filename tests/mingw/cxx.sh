#!/bin/bash
source "$(dirname "$0")/common.inc"

cat > hello.cc <<'EOF'
#include <iostream>
#include <stdexcept>

int initialized;
struct A {
  A() { initialized = 42; }
  ~A() { std::cout << "destructor\n"; }
} a;

int main() {
  if (initialized != 42)
    return 1;
  try {
    throw std::runtime_error("exception");
  } catch (const std::exception &e) {
    std::cout << e.what() << '\n';
  }
}
EOF

# The shared version uses auto-imports for std::cout. The static
# version has many copies of the same COMDAT unwind information.
for option in -shared-libgcc -static; do
  cxx "$option" -Wl,--gc-sections hello.cc -o hello.exe
  ./hello.exe > out
  grep exception out
  grep destructor out
done
