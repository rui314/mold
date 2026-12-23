#!/bin/bash
source "$(dirname "$0")"/common.inc

# Like the ELF linker, mold reads the thin archives llvm-ar makes.
is_mold || skip
mkdir -p $t/obj
echo 'int answer(void) { return 42; }' | $CC -g -c -xc - -o $t/obj/answer.o
touch -t 202001020304.05 $t/obj/answer.o
echo 'int extra(void) { return 7; }' | $CC -c -xc - -o $t/extra.o
echo 'int answer(void); int main() { return answer() != 42; }' | $CC -c -xc - -o $t/main.o

# Apple's ar can't write a thin archive. Write its GNU name table and
# the member headers, one relative to the archive and one absolute.
python3 - "$t" <<'PY'
import os, sys
from pathlib import Path

t = Path(sys.argv[1])
def header(name, size):
    return f'{name:<16}{0:<12}{0:<6}{0:<6}{644:<8}{size:<10}`\n'.encode()

names = bytearray()
members = bytearray()
for path in [Path('obj/answer.o'), (t / 'extra.o').resolve()]:
    members += header('/' + str(len(names)), (t / path).stat().st_size)
    names += os.fsencode(path) + b'/\n'
if len(names) % 2:
    names += b'\n'
(t / 'lib.a').write_bytes(b'!<thin>\n' + header('//', len(names)) + names + members)
PY

$CC --ld-path=$mold -o $t/exe $t/main.o $t/lib.a -Wl,-dependency_info,$t/deps,-why_load 2> $t/log
$RUN $t/exe
grep -Fq "'_answer' caused load of $t/lib.a(obj/answer.o)" $t/log
nm -ap $t/exe > $t/nm
mtime=$(printf '%016x' $(stat -f %m $t/obj/answer.o))
grep -q "^$mtime .* OSO .*/$t/obj/answer.o$" $t/nm
not grep -q ' _extra$' $t/nm

# Every external member is an input, even one the link didn't load.
tr '\000' '\n' < $t/deps > $t/paths
for f in lib.a obj/answer.o extra.o; do
  grep -q "/$t/$f$" $t/paths
done

$CC --ld-path=$mold -o $t/forced $t/main.o -Wl,-force_load,$t/lib.a,--repro
nm $t/forced | grep -q ' T _extra$'

mv $t/extra.o $t/away.o
not $CC --ld-path=$mold -o $t/exe $t/main.o $t/lib.a 2> $t/log
grep -q "cannot open .*/$t/extra.o" $t/log

# Report missing members in command line and archive order.
mv $t/obj/answer.o $t/away2.o
cp $t/lib.a $t/obj/second.a
not $CC --ld-path=$mold -o $t/exe $t/main.o $t/lib.a $t/obj/second.a 2> $t/log
grep -Fq "cannot open $t/obj/answer.o" $t/log
not $CC --ld-path=$mold -o $t/exe $t/main.o $t/obj/second.a $t/lib.a 2> $t/log
grep -Fq "cannot open $t/obj/obj/answer.o" $t/log

# Both external members must be available when replaying the archive.
tar -C $t -xf $t/forced.repro.tar
cd $t/forced.repro
$mold @response.txt
$RUN ./forced
