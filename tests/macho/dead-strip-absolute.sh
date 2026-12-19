#!/bin/bash
source "$(dirname "$0")"/common.inc

# An absolute symbol is stripped on its own, even in a file whose
# sections can't be split at symbols.
cat <<EOF | $CC -c -xassembler - -o $t/defs.o
.globl _answer, _unused, _hidden, _forced
.private_extern _hidden, _forced
_answer = 42
_unused = 43
_hidden = 44
_forced = 45
_local = 46
_kept = 47
.no_dead_strip _kept
EOF
cat <<EOF | $CC -c -xc - -o $t/main.o
extern char answer, unused;
char *live = &answer;
char *dead = &unused;
int main() { return (long)live != 42; }
EOF
$CC --ld-path=$mold -o $t/exe $t/main.o $t/defs.o -Wl,-dead_strip,-u,_forced \
  -Wl,-why_live,_answer,-why_live,_unused,-why_live,_kept,-why_live,_forced 2> $t/log
$RUN $t/exe
nm $t/exe > $t/syms
grep -q ' A _answer$' $t/syms
grep -q ' a _forced$' $t/syms
grep -q ' a _kept$' $t/syms
not grep -Eq ' _(unused|local|hidden)$' $t/syms
dyld_info -exports $t/exe > $t/exports
grep -q '_answer .*absolute' $t/exports
not grep -q _unused $t/exports
grep -A1 '^_answer from .*defs.o$' $t/log | grep -q '^  _live from .*main.o$'
not grep -q '^_unused from ' $t/log
grep -q '^_kept from .*defs.o$' $t/log
grep -q '^_forced from .*defs.o$' $t/log

$CC --ld-path=$mold -o $t/export $t/main.o $t/defs.o -Wl,-dead_strip,-export_dynamic
nm $t/export > $t/syms
grep -q ' A _unused$' $t/syms
not grep -Eq ' _(hidden|forced|local)$' $t/syms

# A duplicate is an error only if the winning definition is live.
printf '.globl _unused\n_unused = 48\n' | $CC -c -xassembler - -o $t/dup.o
$CC --ld-path=$mold -o $t/ok $t/main.o $t/defs.o $t/dup.o -Wl,-dead_strip
not $CC --ld-path=$mold -o $t/err $t/main.o $t/defs.o $t/dup.o \
  -Wl,-dead_strip,-u,_unused 2> $t/log
grep -q 'duplicate symbol.*_unused' $t/log
$CC --ld-path=$mold -o $t/ok $t/main.o $t/defs.o $t/dup.o \
  -Wl,-dead_strip,-u,_unused,-allow_dead_duplicates
