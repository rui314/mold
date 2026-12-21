. "$PSScriptRoot/common.ps1"

foreach ($runtime in '/MT', '/MD') {
    @'
#include <stdio.h>
#include <string.h>

int main(void) {
  char buf[32];
  sprintf_s(buf, sizeof(buf), "%s-%d", "answer", 42);
  return strcmp(buf, "answer-42") ? 1 : 0;
}
'@ | New-TestObject main.c $runtime /O2 /Gy

    Invoke-Mold /out:test.exe main.obj
    Test-ExitCode 0
}
