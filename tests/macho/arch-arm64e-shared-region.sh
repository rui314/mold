#!/bin/bash
source "$(dirname "$0")"/common.inc

[ "$ARCH" = arm64e ] && [ "$PLATFORM" = macos ] || skip

# The shared cache keeps data that needs signing on separate pages.
# Subsections of the same input section can go to different segments.
cat <<EOF | $CC -o $t/a.o -c -xassembler -
.text
_f: ret
.data
.p2align 3
.globl _p, _q, _r
_p: .quad _f
_q: .quad _f, _f@AUTH(ia,0,addr)
_r: .quad _f
.section __DATA,__const
.p2align 3
.globl _s, _t
_s: .quad _f@AUTH(ia,0,addr)
_t: .quad _f
.section __DATA,__auth_ptr
.p2align 3
.globl _u
_u: .quad _f
.subsections_via_symbols
EOF

cat <<EOF | $CC -o $t/b.o -c -xc -
_Thread_local int x = 42;
_Thread_local int y;
EOF

link() {
  $CC --ld-path=$mold -shared -o $t/a.dylib $t/a.o $t/b.o "$@"
  nm -nm $t/a.dylib > $t/syms
}

link -Wl,-add_split_seg_info
grep -q '(__DATA,__data) external _p$' $t/syms
grep -q '(__AUTH,__data) external _q$' $t/syms
grep -q '(__DATA,__data) external _r$' $t/syms
grep -q '(__AUTH_CONST,__const) external _s$' $t/syms
grep -q '(__DATA_CONST,__const) external _t$' $t/syms
grep -q '(__AUTH_CONST,__auth_ptr) external _u$' $t/syms
grep -q '(__AUTH,__thread_vars) external _x$' $t/syms
grep -q '(__AUTH,__thread_data)' $t/syms
grep -q '(__AUTH,__thread_bss)' $t/syms

link -Wl,-add_split_seg_info,-no_data_const
grep -q '(__AUTH,__const) external _s$' $t/syms
grep -q '(__DATA,__const) external _t$' $t/syms
not grep -q '__AUTH_CONST' $t/syms

link -Wl,-add_split_seg_info,-not_for_dyld_shared_cache
not grep -q '__AUTH' $t/syms
grep -q '(__DATA,__data) external _q$' $t/syms
grep -q '(__DATA_CONST,__const) external _s$' $t/syms
