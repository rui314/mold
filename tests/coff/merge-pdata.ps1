. "$PSScriptRoot/common.ps1"

# The exception directory must contain the delay-load stub's unwind
# record alongside the compiler's records, with no other data in between.
'__declspec(dllexport) int answer(void) { return 42; }' | New-TestObject a.c /GS- /Zl
Invoke-Mold /dll /noentry /out:a.dll a.obj

@'
extern "C" __declspec(dllimport) int answer(void);

__declspec(noinline) void raise_error() { throw answer(); }

int main() {
  try {
    raise_error();
  } catch (int result) {
    return result;
  }
  return 1;
}
'@ | New-TestObject main.cpp /MD /EHsc /O2

Invoke-Mold /out:test.exe /merge:.pdata=.rdata /delayload:a.dll main.obj a.lib delayimp.lib kernel32.lib
Test-ExitCode 42
