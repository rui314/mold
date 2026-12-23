//! Delay-loaded imports. Each IAT slot initially points to a resolver
//! thunk in the image. The first call passes the slot and DLL descriptor
//! to __delayLoadHelper2, which loads the DLL and patches the slot. Later
//! calls through that slot go straight to the resolved function.
//!
//! Three pieces of generated code participate in the first call. The
//! optional call thunk for foo jumps through __imp_foo as usual.
//! The resolver thunks put the arguments for __delayLoadHelper2 in two
//! scratch registers. A shared stub saves the caller's arguments, calls
//! the helper, restores the arguments and jumps to the returned address.
//!
//! ```text
//!     foo -> [__imp_foo] -> resolver for foo    (r11 = &__imp_foo)
//!                            -> resolver for DLL (r10 = &descriptor)
//!                                -> shared stub -> real foo
//! ```
//!
//! Only the stub modifies the stack. Sharing it across all functions
//! and DLLs lets us describe the entire sequence with one unwind record.

use mold_common::endian::{write_il32, write_ul32, write_ul64};
use mold_common::fatal;

use crate::arch::{Address, Target};
use crate::coff::IMAGE_FILE_MACHINE_AMD64;
use crate::context::Context;
use crate::symbol::{SymbolId, SymbolTable};

use super::imports::{Dll, Import, Tables, checked_size};
use super::output_section::ChunkId;

const DESCRIPTOR_SIZE: u32 = 32;

#[derive(Default)]
pub struct DelayImports {
    tables: Tables,
    /// Offset of the runtime function's unwind information.
    unwind: u32,
    /// Offset of the original IAT to restore on unload, or zero.
    unload: u32,
    size: u32,
    data_size: u32,
}

impl DelayImports {
    pub(super) fn new(files: &[Import], unload: bool) -> Self {
        if files.is_empty() {
            return Self::default();
        }

        let tables = Tables::new(files, &[], DESCRIPTOR_SIZE, true);
        // Append the unwind information and optional unload table to
        // the read-only import names and descriptors. On unload the
        // delay-load helper copies this original IAT over the live one,
        // so the next call starts at the resolver again.
        let unwind = u64::from(tables.size).next_multiple_of(8);
        let mut size = unwind + UNWIND.len() as u64;
        let mut unload_offset = 0;
        if unload {
            unload_offset = checked_size(size);
            size += u64::from(tables.table_size);
        }
        // The writable IAT is followed by a module handle for each DLL.
        let data_size = checked_size(u64::from(tables.table_size) + 8 * tables.dlls.len() as u64);
        Self {
            tables,
            unwind: unwind as u32,
            unload: unload_offset,
            size: checked_size(size),
            data_size,
        }
    }

    pub fn size(&self) -> u32 {
        self.size
    }

    pub fn data_size(&self) -> u32 {
        self.data_size
    }

    pub fn directory(&self) -> (u32, u32) {
        (0, self.tables.directory_size)
    }

    pub fn pdata_size(&self) -> u32 {
        if self.size == 0 { 0 } else { 12 }
    }

    /// Each non-null IAT entry maps to a 16-byte leaf thunk. The null
    /// slot following a DLL's entries maps to that DLL's own leaf thunk.
    /// Thus an IAT byte offset of N gives a thunk byte offset of 2*N,
    /// and the shared stub starts at twice the size of the IAT.
    fn stub(&self) -> u32 {
        checked_size(2 * u64::from(self.tables.table_size))
    }

    /// Direct calls land in this final array of jumps through the IAT.
    fn call_thunks(&self) -> u32 {
        checked_size((u64::from(self.stub()) + STUB.len() as u64).next_multiple_of(16))
    }

    pub(super) fn align_thunks(&mut self) {
        self.tables.align_thunks = true;
    }

    /// Before the first call each IAT slot points to a resolver thunk.
    /// CFG needs these targets for address-taken imports in .giats$y.
    pub fn loaders(&self) -> impl Iterator<Item = (SymbolId, u32)> + '_ {
        self.tables.slots().map(|(slot, import)| (import.iat, 2 * slot))
    }

    pub fn thunk_size<E: Target>(&self) -> u32 {
        if self.size == 0 {
            return 0;
        }
        checked_size(u64::from(self.call_thunks()) + u64::from(self.tables.thunk_size::<E>()))
    }

    pub fn assign_addresses<E: Target>(
        &self,
        symbols: &mut SymbolTable,
        data: Address,
        text: Address,
    ) {
        if self.size != 0 {
            self.tables.assign_addresses::<E>(symbols, data, text.plus(self.call_thunks()));
        }
    }

    /// Return offsets within this chunk. The writable IAT and the
    /// pristine copy restored on unload both contain absolute pointers.
    /// Their null terminators do not need rebasing.
    pub(super) fn base_relocs(&self, chunk: ChunkId) -> impl Iterator<Item = u32> + '_ {
        let start = match chunk {
            ChunkId::DelayIat => Some(0),
            ChunkId::Delay if self.unload != 0 => Some(self.unload),
            _ => None,
        };
        start.into_iter().flat_map(|base| {
            self.tables.dlls.iter().flat_map(Dll::slots).map(move |slot| base + slot)
        })
    }

    /// The IAT and the unload table both hold pointers to the load thunks.
    fn write_iat<E: Target>(&self, ctx: &Context<E>, buf: &mut [u8]) {
        let base = ctx.image_base + u64::from(ctx.chunk_rva(ChunkId::DelayThunks));
        for slot in self.tables.dlls.iter().flat_map(Dll::slots) {
            write_ul64(&mut buf[slot as usize..], base + 2 * u64::from(slot));
        }
    }

    pub fn write<E: Target>(&self, ctx: &Context<E>, buf: &mut [u8]) {
        if self.size == 0 {
            return;
        }
        let ro = ctx.chunk_rva(ChunkId::Delay);
        let data = ctx.chunk_rva(ChunkId::DelayIat);
        let t = &self.tables;
        t.write_names(buf, ro);
        // The delay-load helper uses the slot's distance from the start
        // of this DLL's IAT as the index into the import name table.
        // The module handle lives next to the IAT so both are writable.
        let mut handle = data + t.table_size;
        for (dll, desc) in t.dlls.iter().zip(buf.chunks_mut(DESCRIPTOR_SIZE as usize)) {
            write_ul32(desc, 1); // dlattrRva
            write_ul32(&mut desc[4..], ro + dll.name_offset);
            write_ul32(&mut desc[8..], handle);
            write_ul32(&mut desc[12..], data + dll.first);
            write_ul32(&mut desc[16..], ro + t.lookup + dll.first);
            if self.unload != 0 {
                write_ul32(&mut desc[24..], ro + self.unload + dll.first);
            }
            handle += 8;
        }
        buf[t.size as usize..self.size as usize].fill(0);
        let u = self.unwind as usize;
        buf[u..u + UNWIND.len()].copy_from_slice(UNWIND);
        if self.unload != 0 {
            self.write_iat(ctx, &mut buf[self.unload as usize..]);
        }
    }

    pub fn write_data<E: Target>(&self, ctx: &Context<E>, buf: &mut [u8]) {
        debug_assert_eq!(E::MACHINE, IMAGE_FILE_MACHINE_AMD64);
        buf[..self.data_size as usize].fill(0);
        self.write_iat(ctx, buf);
    }

    pub fn write_thunks<E: Target>(&self, ctx: &Context<E>, buf: &mut [u8]) {
        debug_assert_eq!(E::MACHINE, IMAGE_FILE_MACHINE_AMD64);
        if self.size == 0 {
            return;
        }
        let stub = self.stub();
        let mut desc = ctx.chunk_rva(ChunkId::Delay);
        let text = ctx.chunk_rva(ChunkId::DelayThunks);
        let data = ctx.chunk_rva(ChunkId::DelayIat);
        for dll in &self.tables.dlls {
            let tail = 2 * dll.terminator();
            for slot in dll.slots() {
                // The per-function thunk puts &IAT[i] in r11.
                let off = 2 * slot;
                write_leaf(&mut buf[off as usize..], text + off, 0x1d, data + slot, text + tail);
            }
            // The per-DLL thunk puts the descriptor in r10.
            write_leaf(&mut buf[tail as usize..], text + tail, 0x15, desc, text + stub);
            desc += DESCRIPTOR_SIZE;
        }

        let call_thunks = self.call_thunks();
        let code = &mut buf[stub as usize..call_thunks as usize];
        code[..STUB.len()].copy_from_slice(STUB);
        code[STUB.len()..].fill(0xcc);
        // The shared stub has a single call, with its four-byte
        // displacement starting at byte 70.
        let helper = ctx.delay_helper.and_then(|id| ctx.symbol_addr(id)).map_or(0, |a| a.rva);
        rel32(code, 70, text + stub, helper);
        self.tables.write_thunks::<E>(&mut buf[call_thunks as usize..], text + call_thunks, data);
    }

    pub fn write_pdata<E: Target>(&self, ctx: &Context<E>, buf: &mut [u8]) {
        debug_assert_eq!(E::MACHINE, IMAGE_FILE_MACHINE_AMD64);
        if self.size == 0 {
            return;
        }
        let start = ctx.chunk_rva(ChunkId::DelayThunks) + self.stub();
        write_ul32(buf, start);
        write_ul32(&mut buf[4..], start + STUB.len() as u32);
        write_ul32(&mut buf[8..], ctx.chunk_rva(ChunkId::Delay) + self.unwind);
    }
}

fn rel32(buf: &mut [u8], off: u32, rva: u32, target: u32) {
    let disp = i64::from(target) - i64::from(rva + off + 4);
    let disp = i32::try_from(disp).unwrap_or_else(|_| fatal!("delay-load thunk out of range"));
    write_il32(&mut buf[off as usize..], disp);
}

// R10 and R11 are volatile on Windows x64 and carry no arguments.
// Both resolver thunks use the same two instructions. The ModR/M
// byte selects R10 (0x15) or R11 (0x1d) as the destination of LEA.
fn write_leaf(buf: &mut [u8], rva: u32, modrm: u8, addr: u32, next: u32) {
    // lea r10/r11, [rip + disp32]
    // jmp rel32
    buf[..3].copy_from_slice(&[0x4c, 0x8d, modrm]);
    rel32(buf, 3, rva, addr);
    buf[7] = 0xe9;
    rel32(buf, 8, rva, next);
    buf[12..16].fill(0xcc);
}

// All DLLs can use the same stub and the same RUNTIME_FUNCTION record.
// Save integer and vector arguments (including xmm4 and xmm5 for
// __vectorcall), reserve 32 bytes of shadow space and align the stack
// for the call to __delayLoadHelper2. It returns the callee in rax.
#[rustfmt::skip]
const STUB: &[u8] = &[
    0x48, 0x81, 0xec, 0xa8, 0, 0, 0,   // sub rsp, 168
    0x48, 0x89, 0x4c, 0x24, 0x20,       // mov [rsp+32], rcx
    0x48, 0x89, 0x54, 0x24, 0x28,       // mov [rsp+40], rdx
    0x4c, 0x89, 0x44, 0x24, 0x30,       // mov [rsp+48], r8
    0x4c, 0x89, 0x4c, 0x24, 0x38,       // mov [rsp+56], r9
    0x0f, 0x29, 0x44, 0x24, 0x40,       // movaps [rsp+64], xmm0
    0x0f, 0x29, 0x4c, 0x24, 0x50,       // movaps [rsp+80], xmm1
    0x0f, 0x29, 0x54, 0x24, 0x60,       // movaps [rsp+96], xmm2
    0x0f, 0x29, 0x5c, 0x24, 0x70,       // movaps [rsp+112], xmm3
    0x0f, 0x29, 0xa4, 0x24, 0x80, 0, 0, 0, // movaps [rsp+128], xmm4
    0x0f, 0x29, 0xac, 0x24, 0x90, 0, 0, 0, // movaps [rsp+144], xmm5
    0x4c, 0x89, 0xd1,                   // mov rcx, r10
    0x4c, 0x89, 0xda,                   // mov rdx, r11
    0xe8, 0, 0, 0, 0,                   // call __delayLoadHelper2
    0x0f, 0x28, 0xac, 0x24, 0x90, 0, 0, 0, // movaps xmm5, [rsp+144]
    0x0f, 0x28, 0xa4, 0x24, 0x80, 0, 0, 0, // movaps xmm4, [rsp+128]
    0x0f, 0x28, 0x5c, 0x24, 0x70,       // movaps xmm3, [rsp+112]
    0x0f, 0x28, 0x54, 0x24, 0x60,       // movaps xmm2, [rsp+96]
    0x0f, 0x28, 0x4c, 0x24, 0x50,       // movaps xmm1, [rsp+80]
    0x0f, 0x28, 0x44, 0x24, 0x40,       // movaps xmm0, [rsp+64]
    0x4c, 0x8b, 0x4c, 0x24, 0x38,       // mov r9, [rsp+56]
    0x4c, 0x8b, 0x44, 0x24, 0x30,       // mov r8, [rsp+48]
    0x48, 0x8b, 0x54, 0x24, 0x28,       // mov rdx, [rsp+40]
    0x48, 0x8b, 0x4c, 0x24, 0x20,       // mov rcx, [rsp+32]
    0x48, 0x81, 0xc4, 0xa8, 0, 0, 0,   // add rsp, 168
    0x48, 0xff, 0xe0,                   // jmp rax
];

// UNWIND_INFO version 1, prologue of seven bytes, UWOP_ALLOC_LARGE(168).
const UNWIND: &[u8] = &[1, 7, 2, 0, 7, 1, 21, 0];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arch::X86_64;
    use crate::coff::{IMPORT_CODE, IMPORT_NAME, ImportObject};
    use mold_common::bytes::cstr_at;
    use mold_common::endian::{read_il32, read_ul32, read_ul64};

    const TEXT: u32 = 0x1000;
    const HELPER: u32 = 0x1800;
    const RO: u32 = 0x2000;
    const DATA: u32 = 0x3000;

    fn fixture() -> Context<X86_64> {
        let mut ctx = Context::new(Default::default());
        ctx.chunk_location_mut(ChunkId::Delay).addr.rva = RO;
        ctx.chunk_location_mut(ChunkId::DelayIat).addr.rva = DATA;
        ctx.chunk_location_mut(ChunkId::DelayThunks).addr.rva = TEXT;
        let helper = ctx.symbols.intern(b"__delayLoadHelper2");
        ctx.delay_helper = Some(helper);
        ctx.symbols[helper].addr = Some(Address { rva: HELPER, ..Default::default() });
        ctx
    }

    fn import(dll: &'static [u8], name: &'static [u8]) -> ImportObject<'static> {
        ImportObject {
            machine: IMAGE_FILE_MACHINE_AMD64,
            name,
            dll,
            import_name: name,
            ty: IMPORT_CODE,
            name_type: IMPORT_NAME,
            hint: 0,
        }
    }

    #[test]
    fn load_thunks() {
        let mut ctx = fixture();
        let f = Import::test(&mut ctx.symbols, import(b"foo.dll", b"f"), false);
        let g = Import::test(&mut ctx.symbols, import(b"foo.dll", b"g"), true);
        let h = Import::test(&mut ctx.symbols, import(b"bar.dll", b"h"), false);
        let d = DelayImports::new(&[g, h, f], true);
        d.assign_addresses::<X86_64>(&mut ctx.symbols, Address::default(), Address::default());
        let mut ro = vec![0xff; d.size() as usize];
        let mut data = vec![0xff; d.data_size() as usize];
        let mut text = vec![0xff; d.thunk_size::<X86_64>() as usize];
        let mut pdata = vec![0xff; d.pdata_size() as usize];
        d.write(&ctx, &mut ro);
        d.write_data(&ctx, &mut data);
        d.write_thunks(&ctx, &mut text);
        d.write_pdata(&ctx, &mut pdata);
        let ro_offset = |i| (read_ul32(&ro[i..]) - RO) as usize;
        assert_eq!(d.directory(), (0, 96));
        assert_eq!(read_ul32(&ro), 1);
        assert_eq!(cstr_at(&ro, ro_offset(4)), b"foo.dll");
        assert_eq!(cstr_at(&ro, ro_offset(36)), b"bar.dll");
        assert_eq!(read_ul32(&ro[8..]), DATA + 40);
        assert_eq!(read_ul32(&ro[40..]), DATA + 48);
        assert_eq!(read_ul32(&ro[12..]), DATA);
        assert_eq!(read_ul32(&ro[44..]), DATA + 24);
        assert_eq!(ro_offset(16), 96);
        assert_eq!(ro_offset(48), 120);
        assert_eq!(cstr_at(&ro, ro_offset(96) + 2), b"f");
        assert_eq!(cstr_at(&ro, ro_offset(104) + 2), b"g");
        assert_eq!(cstr_at(&ro, ro_offset(120) + 2), b"h");
        assert_eq!(&ro[64..96], &[0; 32]);

        // Module handles and table terminators are null. Only the three
        // slots in each table with a real function require rebasing.
        let orig = ro_offset(24);
        assert_eq!(ro_offset(56), orig + 24);
        assert_eq!(&ro[orig..], &data[..40]);
        assert_eq!(read_ul64(&data[16..]), 0);
        assert_eq!(&data[32..], &[0; 24]);
        let base = orig as u32;
        assert_eq!(d.base_relocs(ChunkId::Delay).collect::<Vec<_>>(), [base, base + 8, base + 24]);
        assert_eq!(d.base_relocs(ChunkId::DelayIat).collect::<Vec<_>>(), [0, 8, 24]);

        // Decode the leaf thunks, then the shared call to the helper.
        let target = |off: u32| {
            let disp = read_il32(&text[off as usize..]);
            (TEXT + off + 4).wrapping_add_signed(disp)
        };
        let stub = read_ul32(&pdata) - TEXT;
        let mut loaders = d.loaders();
        for (import, slot, desc, tail) in [(f, 0, 0, 32), (g, 8, 0, 32), (h, 24, 32, 64)] {
            let id = import.iat;
            assert_eq!(ctx.symbols[id].addr.unwrap().offset, slot);
            let addr = read_ul64(&data[slot as usize..]);
            let leaf = (addr - ctx.image_base) as u32 - TEXT;
            assert_eq!(loaders.next(), Some((id, leaf)));
            assert_eq!(target(leaf + 3), DATA + slot);
            assert_eq!(target(leaf + 8), TEXT + tail);
            assert_eq!(target(tail + 3), RO + desc);
            assert_eq!(target(tail + 8), TEXT + stub);
        }
        assert_eq!(loaders.next(), None);
        assert_eq!(target(stub + 70), HELPER);
        let g_id = ctx.symbols.lookup(b"g").unwrap();
        assert_eq!(target(ctx.symbols[g_id].addr.unwrap().offset + 2), DATA + 8);
        assert_eq!(read_ul32(&pdata[4..]), TEXT + stub + STUB.len() as u32);
        let unwind = (read_ul32(&pdata[8..]) - RO) as usize;
        assert_eq!(&ro[unwind..unwind + 8], UNWIND);
    }

    #[test]
    fn no_unload_table() {
        let mut ctx = fixture();
        let f = Import::test(&mut ctx.symbols, import(b"foo.dll", b"f"), false);
        let d = DelayImports::new(&[f], false);
        let mut ro = vec![0xff; d.size() as usize];
        d.write(&ctx, &mut ro);
        assert_eq!(read_ul32(&ro[24..]), 0);
        assert_eq!(d.base_relocs(ChunkId::Delay).next(), None);
        assert_eq!(d.base_relocs(ChunkId::DelayIat).collect::<Vec<_>>(), [0]);
    }
}
