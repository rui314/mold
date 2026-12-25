#!/bin/bash
source "$(dirname "$0")/common.inc"

cat > lib.c <<'EOF'
int value = 40;
int add(int x) { return x + value; }
int hidden(void) { return 0; }
EOF

# Only automatic exports that survive filtering get ordinals.
gcc -c lib.c
cc -shared lib.o -Wl,-exclude-symbols,hidden,-output-def,auto.def -o auto.dll
cat > expected <<'EOF'
EXPORTS
    add @1
    value @2 DATA
EOF
diff -u expected auto.def

cat > custom.def <<'EOF'
LIBRARY example
EXPORTS
  inc=add @7 NONAME
  "private name"=hidden @10 PRIVATE
  sleep=KERNEL32.Sleep @12
  value @14 DATA
EOF
cc -shared lib.o custom.def -Wl,--output-def=out.def -o example.dll
grep '^LIBRARY "example.dll" BASE=' out.def
grep '^    inc = add @7 NONAME$' out.def
grep '^    "private name" = hidden @10 PRIVATE$' out.def
grep '^    sleep = KERNEL32.Sleep @12$' out.def
grep '^    value @14 DATA$' out.def

# The generated definition must be usable as input to another link.
cc -shared lib.o out.def -Wl,--output-def=again.def,--out-implib,libexample.dll.a \
  -o example.dll
cmp out.def again.def
cat > main.c <<'EOF'
__declspec(dllimport) int inc(int);
__declspec(dllimport) extern int value;
int main(void) { return inc(2) != 42 || value != 40; }
EOF
cc main.c libexample.dll.a -o main.exe
./main.exe

# GNU dlltool can recreate an import library from the same file.
dlltool -d out.def -l from-def.a
gcc main.c from-def.a -o main.exe
./main.exe

cc -shared lib.o -Wl,--exclude-all-symbols,--output-def,none.def -o none.dll
test -f none.def && test ! -s none.def
