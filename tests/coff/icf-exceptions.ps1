. "$PSScriptRoot/common.ps1"

# Both specializations have the same code. Their exception tables
# select different catch types, so ICF must keep the functions apart.
@'
struct A {};
struct B {};
int which;

__declspec(noinline) void raise_error() {
    if (which) throw B();
    throw A();
}

template<typename T> __declspec(noinline) void f() {
    try {
        raise_error();
    } catch (const T &) {
    }
}

int main() {
    try {
        f<A>();
        which = 1;
        f<B>();
    } catch (...) {
        return 1;
    }
    return 42;
}
'@ | New-TestObject main.cpp /MD /EHsc /O2 /Gy

Invoke-Mold /out:test.exe main.obj '/opt:ref,icf'
Test-ExitCode 42
