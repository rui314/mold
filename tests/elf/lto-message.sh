#!/usr/bin/env bash
. $(dirname $0)/common.inc

[ "$CC" = cc ] || skip

# Exercise the plugin's variadic callback with both integer and
# floating-point arguments.
cat <<'EOF' | $CC -shared -fPIC -o $t/plugin.so -xc -
enum { LDPT_MESSAGE = 11, LDPL_FATAL = 3 };
struct tv {
  int tag;
  int (*message)(int, const char *, ...);
};

int onload(struct tv *tv) {
  for (; tv->tag; tv++)
    if (tv->tag == LDPT_MESSAGE)
      tv->message(LDPL_FATAL, "%s %d %.1f", "test message", 42, 1.5);
  return 1;
}
EOF

echo 'int x;' | $CC -c -o $t/a.o -xc -
printf 'BC\xc0\xde' > $t/b.bc
not ./mold -plugin $t/plugin.so $t/a.o $t/b.bc -o $t/exe 2>&1 |
  grep -F 'test message 42 1.5'
