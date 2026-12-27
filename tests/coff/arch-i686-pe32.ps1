. "$PSScriptRoot/common.ps1"

@'
#include <windows.h>
extern IMAGE_DOS_HEADER __ImageBase;
int start(void) {
    BYTE *base = (BYTE *)&__ImageBase;
    IMAGE_NT_HEADERS32 *nt = (IMAGE_NT_HEADERS32 *)(base + __ImageBase.e_lfanew);
    IMAGE_OPTIONAL_HEADER32 *hdr = &nt->OptionalHeader;
    if (!(nt->FileHeader.Characteristics & IMAGE_FILE_32BIT_MACHINE)) return 1;
    if (nt->FileHeader.SizeOfOptionalHeader != sizeof(*hdr)) return 2;
    if (hdr->Magic != IMAGE_NT_OPTIONAL_HDR32_MAGIC || hdr->ImageBase != 0x400000) return 3;
    if (hdr->DllCharacteristics & IMAGE_DLLCHARACTERISTICS_HIGH_ENTROPY_VA) return 4;
    if (!(hdr->DllCharacteristics & IMAGE_DLLCHARACTERISTICS_NO_SEH)) return 5;
    IMAGE_SECTION_HEADER *sec = IMAGE_FIRST_SECTION(nt);
    for (int i = 0; i < nt->FileHeader.NumberOfSections; ++i) {
        if (sec[i].Characteristics & IMAGE_SCN_CNT_INITIALIZED_DATA) {
            if (sec[i].VirtualAddress != hdr->BaseOfData) return 6;
            return nt->FileHeader.Characteristics & IMAGE_FILE_LARGE_ADDRESS_AWARE ? 43 : 42;
        }
    }
    return 7;
}
'@ | New-TestObject main.c /Zl /GS-

# With ASLR the loader can rewrite ImageBase in the mapped header.
New-TestExe /fixed main.obj
Test-ExitCode 42
New-TestExe /fixed main.obj /largeaddressaware
Test-ExitCode 43
Test-LinkError '/base exceeds 32 bits' main.obj /base:0x100000000
