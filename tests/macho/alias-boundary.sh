#!/bin/bash
source "$(dirname "$0")"/common.inc

# The addresses of layout symbols and their aliases are known only
# after layout. An N_INDR must slide with the image even though the
# object defining it has no section for it.
is_mold || skip
cat <<'END' | $CC -c -xassembler - -o $t/aliases.o
.globl _limit, _header
.set _limit, section$end$__DATA$__table
.set _header, ___dso_handle
END
cat <<'END' | $CC -c -xc - -o $t/data.o
char table[8] __attribute__((section("__DATA,__table"))) = "hello";
extern char first[], limit[], header[];
extern char image[] asm("___dso_handle");
extern char linkedit[] asm("segment$end$__LINKEDIT");
char *p[] = {first, limit, header, image, linkedit};
END
cat <<'END' | $CC -c -xc - -o $t/main.o
extern char table[], first[], limit[], header[], last[], *p[];
int main(void) {
  return p[0] != table || p[1] != table + 8 || p[2] != p[3] ||
         p[0] != first || p[1] != limit || p[2] != header || p[4] != last;
}
END

opts=('-Wl,-alias,section$start$__DATA$__table,_first' '-Wl,-alias,segment$end$__LINKEDIT,_last')
$CC --ld-path=$mold -o $t/exe $t/main.o $t/data.o $t/aliases.o "${opts[@]}"
$RUN $t/exe
nm -m $t/exe > $t/nm
grep -q '(__DATA,__table).*_first$' $t/nm
grep -q '(__DATA,__table).*_limit$' $t/nm

# A client finds the same addresses via the export trie, including
# the end of the segment that contains the trie itself.
$CC --ld-path=$mold -dynamiclib -o $t/lib.dylib $t/data.o $t/aliases.o "${opts[@]}" \
  -Wl,-dead_strip,-rename_section,__DATA,__table,__DATA,__renamed -install_name $PWD/$t/lib.dylib
$CC --ld-path=$mold -o $t/client $t/main.o $t/lib.dylib
$RUN $t/client
