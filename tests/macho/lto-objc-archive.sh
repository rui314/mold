#!/bin/bash
source "$(dirname "$0")"/common.inc

# -ObjC must load a class found by name and a category that contributes
# a method to another object. Neither has an incoming symbol reference.
cat <<'EOF' > $t/class.m
__attribute__((objc_root_class)) @interface Loose @end
@implementation Loose @end
EOF

cat <<'EOF' > $t/category.m
__attribute__((objc_root_class)) @interface Host @end
@interface Host (Extra)
+ (int)answer;
@end
@implementation Host (Extra)
+ (int)answer { return 42; }
@end
EOF

cat <<'EOF' | $CC -xobjective-c -c - -o $t/main.o
#include <objc/runtime.h>
#include <stdio.h>
__attribute__((objc_root_class)) @interface Host @end
@implementation Host @end
@interface Host (Extra)
+ (int)answer;
@end
int main(void) {
  int found = objc_getClass("Loose") != Nil;
  int extra = class_getClassMethod(objc_getClass("Host"), @selector(answer)) != NULL;
  printf("%d %d\n", found, extra ? [Host answer] : 0);
}
EOF

for opt in -flto -flto=thin; do
  $CC $opt -c $t/class.m -o $t/class.o
  $CC $opt -c $t/category.m -o $t/category.o
  # A plain member should stay unloaded.
  echo 'void exit(int); __attribute__((constructor)) static void init(void) { exit(1); }' |
    $CC $opt -xc -c - -o $t/plain.o
  rm -f $t/libclasses.a
  ar rcs $t/libclasses.a $t/class.o $t/category.o $t/plain.o

  $CC --ld-path=$mold -o $t/exe $t/main.o $t/libclasses.a -lobjc
  $RUN $t/exe | grep '^0 0$'
  $CC --ld-path=$mold -o $t/exe $t/main.o $t/libclasses.a -Wl,-ObjC,-dead_strip -lobjc
  $RUN $t/exe | grep '^1 42$'

  # An auto-linked archive is exempt, as for native objects.
  $CC --ld-path=$mold -o $t/exe $t/main.o -L$t -Wl,-possible-lclasses,-ObjC -lobjc
  $RUN $t/exe | grep '^0 0$'
done
