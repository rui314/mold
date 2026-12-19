#!/bin/bash
source "$(dirname "$0")"/common.inc

# Check the table and the slices before reading them. Neither the
# offset nor the size of a fat_arch_64 may be truncated to 32 bits.
echo 'int main() {}' | $CC -o $t/a.o -c -xc -
python3 - "$t" <<'PY'
import struct, sys
from pathlib import Path

t = Path(sys.argv[1])
obj = (t / 'a.o').read_bytes()
cpu, subtype = struct.unpack_from('<II', obj, 4)
for bits, magic, fmt in [(32, 0xcafebabe, '>IIIII'), (64, 0xcafebabf, '>IIQQI4x')]:
    def write(name, count, offset, size):
        header = struct.pack('>II', magic, count)
        entry = struct.pack(fmt, cpu, subtype, offset, size, 3)
        (t / (name + str(bits))).write_bytes((header + entry).ljust(64, b'\0') + obj)

    (t / ('short' + str(bits))).write_bytes(struct.pack('>II', magic, 4) + bytes(56))
    write('count', 17, 64, len(obj))
    write('offset', 1, (1 << (bits - 1)) + 64, len(obj))
    write('size', 1, 64, (1 << bits) - 1)
PY

for bits in 32 64; do
  not $mold -arch $ARCH -r -o $t/r.o $t/a.o $t/short$bits 2> $t/log
  grep -q "slice headers extend beyond end of file in '$t/short$bits'" $t/log
  not $mold -arch $ARCH -r -o $t/r.o $t/a.o $t/count$bits 2> $t/log
  grep -q "fat file has too many slices (17) in '$t/count$bits'" $t/log
  for name in offset size; do
    not $mold -arch $ARCH -r -o $t/r.o $t/a.o $t/$name$bits 2> $t/log
    grep -q "$ARCH slice extends beyond end of file in '$t/$name$bits'" $t/log
  done
done
