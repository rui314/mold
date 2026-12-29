#!/usr/bin/env bash
. $(dirname $0)/common.inc

# Sort a large and a small string section. Include a duplicate
# string from another file.
echo '.section .debug_str,"MS",%progbits,1' > $t/a.s
seq 1 10000 | sed 's/.*/.asciz "name&"/' >> $t/a.s
$CC -c -o $t/a.o $t/a.s

cat <<EOF | $CC -c -o $t/b.o -xassembler -
.section .debug_str,"MS",%progbits,1
.asciz "name42"
.section .debug_line_str,"MS",%progbits,1
.Lfile:
.asciz "z.c"
.asciz "alpha.c"
.section .debug_ref,"",%progbits
.long .Lfile
EOF

./mold -shared --compress-debug-sections=zlib -o $t/a.so $t/a.o $t/b.o

seq 1 10000 | sed 's/^/name/' | sort > $t/expected
readelf -z -p .debug_str $t/a.so | awk '/name/ { print $NF }' > $t/actual
cmp $t/expected $t/actual

printf 'alpha.c\nz.c\n' > $t/expected
readelf -z -p .debug_line_str $t/a.so | awk '/\.c$/ { print $NF }' > $t/actual
cmp $t/expected $t/actual

# The reference to z.c now skips over "alpha.c" and its terminating NUL.
readelf -z -x .debug_ref $t/a.so | grep -E ' (08000000|00000008) '
