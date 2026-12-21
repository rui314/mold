#!/usr/bin/env bash
. $(dirname $0)/common.inc

is_mold || skip
work=$(mktemp -d "$PWD/$t/test.XXXXXXXX")
mkdir "$work/input" "$work/output"
cd "$work/input"
echo 'int answer(void) { return 42; }' | $CC -c -xc - -o answer.o
echo 'int answer(void); int main() { return answer() != 42; }' | $CC -c -xc - -o 'main file.o'
ln -s answer.o alias.o
printf '%s\n' "$PWD/main file.o" > list
echo _main > exports
echo _answer > order
echo payload > 'data"\file'
echo '-filelist list -exported_symbols_list exports -order_file ../input/order' > args

# Mix absolute and relative paths, including a symlink and paths from
# a response file. Put --repro last, after the option files were read.
$mold -arch $ARCH -platform_version ${PLATFORM_VERSION:-macos 14.0 14.0} \
  -syslibroot "$SDK" -lSystem @args alias.o -sectcreate __DATA __test 'data"\file' \
  -map "$work/output/map" -o "$work/output/exe" --repro
MOLD_REPRO=1 $mold -r -arch $ARCH alias.o -o ../output/combined.o

cd "$work"
mv input away
mv output original
tar xf original/exe.repro.tar
tar xf original/combined.o.repro.tar
cd exe.repro
grep -q mold-macho version.txt
test -f "root$SDK/usr/lib/libSystem.tbd"
$mold @response.txt
test -s map
not test -e exe.repro.tar
$RUN ./exe
cd ../combined.o.repro
$mold @response.txt
nm combined.o | grep ' T _answer$'
