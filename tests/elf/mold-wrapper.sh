#!/usr/bin/env bash
. $(dirname $0)/common.inc

[ "$CC" = cc ] || skip

nm mold | grep '__[at]san_init' && skip

cat <<'EOF' > $t/a.sh
#!/usr/bin/env bash
echo "$0" "$@" $FOO
EOF

chmod 755 $t/a.sh

cat <<'EOF' | $CC -xc -o $t/exe -
#define _GNU_SOURCE 1

#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

extern char **environ;

int main(int argc, char **argv) {
  if (!strcmp(argv[1], "execl")) {
    execl("/usr/bin/ld", "/usr/bin/ld", "execl", (char *)0);
    perror("execl");
    return 1;
  }

  if (!strcmp(argv[1], "execlp")) {
    execlp("/usr/bin/ld", "/usr/bin/ld", "execlp", (char *)0);
    perror("execl");
    return 1;
  }

  if (!strcmp(argv[1], "execle")) {
    execle("/usr/bin/ld", "/usr/bin/ld", "execle", (char *)0, environ);
    perror("execl");
    return 1;
  }

  if (!strcmp(argv[1], "execv")) {
    execv("/usr/bin/ld", (char *[]){"/usr/bin/ld", "execv", (char *)0});
    perror("execl");
    return 1;
  }

  if (!strcmp(argv[1], "execvp")) {
    execvp("/usr/bin/ld", (char *[]){"/usr/bin/ld", "execvp", (char *)0});
    perror("execl");
    return 1;
  }

  if (!strcmp(argv[1], "execvpe")) {
    char *env[] = {"FOO=bar", NULL};
    // A failed execvpe must leave the caller's environment intact.
    assert(execvpe("./no-such-program", argv, env) == -1);
    assert(!strcmp(getenv("FOO"), "original"));
    execvpe("/usr/bin/ld", (char *[]){"/usr/bin/ld", "execvpe", (char *)0}, env);
    perror("execl");
    return 1;
  }

  fprintf(stderr, "unreachable: %s\n", argv[1]);
  return 1;
}
EOF

./mold -run env MOLD_PATH=$t/a.sh $t/exe execl | grep 'a.sh execl'
./mold -run env MOLD_PATH=$t/a.sh $t/exe execlp | grep 'a.sh execlp'
./mold -run env MOLD_PATH=$t/a.sh $t/exe execle | grep 'a.sh execle'
./mold -run env MOLD_PATH=$t/a.sh $t/exe execv | grep 'a.sh execv'
./mold -run env MOLD_PATH=$t/a.sh $t/exe execvp | grep 'a.sh execvp'
./mold -run env MOLD_PATH=$t/a.sh FOO=original $t/exe execvpe | grep 'a.sh execvpe bar'
