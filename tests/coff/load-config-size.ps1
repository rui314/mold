. "$PSScriptRoot/common.ps1"

# Padding at the end of .rdata must not count towards the size of the
# load configuration supplied by the object.
@'
__declspec(align(8)) const unsigned _load_config_used = 280;
int start(void) { return 0; }
'@ | New-TestObject main.c /Zl /GS-
Test-LinkError 'invalid _load_config_used size' main.obj
