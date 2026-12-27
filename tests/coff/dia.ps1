. "$PSScriptRoot/common.ps1"

# Inspect the PDB with Visual Studio's Debug Interface Access SDK.
$vs = $env:VSINSTALLDIR
if (-not $vs -and $env:VCINSTALLDIR) {
    $vs = Split-Path -Parent ($env:VCINSTALLDIR.TrimEnd('\'))
}
if (-not $vs -or -not (Test-Path -LiteralPath "$vs\DIA SDK")) {
    Write-Output 'DIA SDK unavailable, skipped'
    exit 0
}
$dia = Join-Path $vs 'DIA SDK'
$arch = switch ($machine) {
    'x86' { '.' }
    'x64' { 'amd64' }
    'arm64' { 'arm64' }
}
Copy-Item -LiteralPath "$dia\bin\$arch\msdia140.dll" -Destination .

# Mix /Z7 records in the object file and /Zi records in a compiler PDB.
# Keep the lexical block in shadow and force an inline site in scale.
@'
extern "C" int shadow(int x) {
    volatile int tmp = x + 1;
    {
        volatile int tmp = x + 2;
        x = tmp;
    }
    return x + tmp;
}
'@ | New-TestObject shadow.cpp /MD /Od /Z7

@'
__forceinline int twice(int x) {
    volatile int product = x * 2;
    return product;
}
extern "C" int scale(int x) { return twice(x); }
'@ | New-TestObject inline.cpp /MD /O2 /Zi /Fdtypes.pdb

@'
#include <windows.h>
#include <dia2.h>
#include <diacreate.h>
#include <stdio.h>
#include <stdlib.h>
extern "C" int shadow(int), scale(int);
IDiaSession *session;

#define CHECK(call) do { if ((call) != S_OK) { \
    fprintf(stderr, "DIA call %s failed at line %d\n", #call, __LINE__); exit(1); \
} } while (0)

IDiaSymbol *child(IDiaSymbol *parent, enum SymTagEnum tag, const wchar_t *name = nullptr) {
    IDiaEnumSymbols *it;
    CHECK(session->findChildrenEx(parent, tag, name, nsCaseSensitive, &it));
    IDiaSymbol *symbol;
    ULONG count;
    CHECK(it->Next(1, &symbol, &count));
    return symbol;
}

int main() {
    CHECK(CoInitialize(nullptr));
    IDiaDataSource *source;
    CHECK(NoRegCoCreate(L"msdia140.dll", CLSID_DiaSource, IID_IDiaDataSource,
                        (void **)&source));
    CHECK(source->loadDataForExe(L"test.exe", L".", nullptr));
    CHECK(source->openSession(&session));
    IDiaSymbol *global;
    CHECK(session->get_globalScope(&global));

    auto fn = child(global, SymTagFunction, L"shadow");
    auto block = child(fn, SymTagBlock);
    LONG a, b;
    CHECK(child(fn, SymTagData, L"tmp")->get_offset(&a));
    CHECK(child(block, SymTagData, L"tmp")->get_offset(&b));
    if (a == b) return 2;

    auto site = child(child(global, SymTagFunction, L"scale"), SymTagInlineSite);
    child(site, SymTagData, L"product");
    IDiaEnumLineNumbers *lines;
    CHECK(session->findInlineeLines(site, &lines));
    IDiaLineNumber *line;
    ULONG count;
    CHECK(lines->Next(1, &line, &count));
    IDiaSourceFile *file;
    CHECK(line->get_sourceFile(&file));
    BSTR path;
    CHECK(file->get_fileName(&path));
    if (!wcsstr(path, L"inline.cpp")) return 3;
    return scale(shadow(9));
}
'@ | New-TestObject inspect.cpp /MD "/I$dia\include"

Invoke-Mold /out:test.exe shadow.obj inline.obj inspect.obj /debug:full /pdb:test.pdb `
    "$dia\lib\$arch\diaguids.lib" ole32.lib oleaut32.lib advapi32.lib
Test-ExitCode 42
