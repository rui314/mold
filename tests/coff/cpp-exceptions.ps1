. "$PSScriptRoot/common.ps1"

@'
struct Error { int code; };
struct Guard {
  int *p;
  ~Guard() { ++*p; }
};

__declspec(noinline) void raise_error(int *p) {
  Guard guard = { p };
  throw Error { 41 };
}

int main() {
  int n = 0;
  try {
    raise_error(&n);
  } catch (const Error &e) {
    return e.code + n;
  }
  return 0;
}
'@ | New-TestObject main.cpp /MD /EHsc /O2 /Gy

Invoke-Mold /out:test.exe main.obj /opt:ref
Test-ExitCode 42
