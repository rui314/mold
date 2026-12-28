#!/usr/bin/env bash
. $(dirname $0)/common.inc

cat <<EOF | $CC -c -xc -o $t/a.o -
#include <stdio.h>
#include <unistd.h>
#include <elf.h>

#if __SIZEOF_POINTER__ == 8
typedef Elf64_Ehdr Ehdr;
typedef Elf64_Phdr Phdr;
#else
typedef Elf32_Ehdr Ehdr;
typedef Elf32_Phdr Phdr;
#endif

extern char __ehdr_start[];

int main() {
  Ehdr *ehdr = (Ehdr *)__ehdr_start;
  Phdr *phdr = (Phdr *)(__ehdr_start + ehdr->e_phoff);
  int pagesz = sysconf(_SC_PAGESIZE);

  for (int i = 0; i < ehdr->e_phnum; i++) {
    if (phdr[i].p_type == PT_GNU_RELRO) {
      if ((phdr[i].p_vaddr + phdr[i].p_memsz) % pagesz == 0) {
        printf("Aligned: vaddr=%lx memsz=%lx pagesize=%x\n",
               (unsigned long)phdr[i].p_vaddr, (unsigned long)phdr[i].p_memsz, pagesz);
      } else {
        printf("Unaligned: vaddr=%lx memsz=%lx pagesize=%x\n",
               (unsigned long)phdr[i].p_vaddr, (unsigned long)phdr[i].p_memsz, pagesz);
      }
      return 0;
    }
  }
  printf("PT_GNU_RELRO missing\n");
}
EOF

$CC -B. -o $t/exe1 $t/a.o -Wl,-z,relro
$QEMU $t/exe1 | grep Aligned

$CC -B. -o $t/exe2 $t/a.o -Wl,-z,relro,-z,separate-loadable-segments
$QEMU $t/exe2 | grep Aligned
