#!/usr/bin/env bash
. $(dirname $0)/common.inc

[ "$CC" = cc ] || skip
nm mold | grep '__[at]san_init' && skip

cat <<'END' | $CC -xc -o $t/exe -
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

// Include argv[0] and leave one slot for NULL.
#define A2 "x", "x"
#define A4 A2, A2
#define A8 A4, A4
#define A16 A8, A8
#define A32 A16, A16
#define A64 A32, A32
#define A128 A64, A64
#define A256 A128, A128
#define A512 A256, A256
#define A1024 A512, A512
#define A2048 A1024, A1024
#define ARGS A2048,A1024,A512,A256,A128,A64,A32,A16,A8,A4,A2

int main(int argc, char **argv) {
  if (argc > 1) {
    assert(argc == 4095);
    assert(!strcmp(getenv("LAST"), "ok"));
    return 0;
  }

  // A missing file distinguishes reaching the real exec from rejection
  // by the wrapper. These calls all have space for the terminating NULL.
  const char *missing = "./no-such-program";
  char *args[] = {"prog", NULL};
  assert(execl(missing, "prog", ARGS, (char *)0) == -1 && errno == ENOENT);
  assert(execlp(missing, "prog", ARGS, (char *)0) == -1 && errno == ENOENT);
  assert(execl(missing, "prog", ARGS, "x", (char *)0) == -1 && errno == E2BIG);
  assert(execlp(missing, "prog", ARGS, "x", (char *)0) == -1 && errno == E2BIG);
  assert(execle(missing, "prog", ARGS, "x", (char *)0, args) == -1 && errno == E2BIG);

  // Already assembled argument and environment vectors pass through.
  static char *many[4097];
  for (int i = 0; i < 4096; i++)
    many[i] = "X=x";
  assert(execve(missing, many, many) == -1 && errno == ENOENT);

  // Reuse the wrapper descriptor to force an environment copy.
  int fd = atoi(getenv("MOLD_WRAPPER_FD"));
  int other = open("/dev/null", O_RDONLY);
  assert(other >= 0 && dup2(other, fd) == fd);
  assert(execve(missing, args, many) == -1 && errno == E2BIG);
  pid_t pid;
  assert(posix_spawn(&pid, missing, NULL, NULL, args, many) == E2BIG);
  assert(posix_spawnp(&pid, missing, NULL, NULL, args, many) == E2BIG);
  many[4095] = NULL;
  assert(execve(missing, args, many) == -1 && errno == ENOENT);

  // The preload buffer holds the variable name, value and NUL.
#ifdef __FreeBSD__
  char preload[8193] = "LD_PRELOAD_FDS=";
#else
  char preload[8193] = "LD_PRELOAD=";
#endif
  char *env[] = {preload, NULL};
  size_t n = strlen(preload);
  memset(preload + n, 'x', 8192 - n);
  assert(execve(missing, args, env) == -1 && errno == E2BIG);
  preload[8191] = 0;
  assert(execve(missing, args, env) == -1 && errno == ENOENT);

  // execle reads envp immediately after the last argument's NULL.
  many[4094] = "LAST=ok";
  execle(argv[0], argv[0], ARGS, (char *)0, many);
  perror("execle");
  return 1;
}
END

./mold -run $t/exe
