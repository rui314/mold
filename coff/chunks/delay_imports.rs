//! Delay-loaded imports. Each IAT slot initially points to a resolver
//! thunk in the image. The first call passes the slot and DLL descriptor
//! to __delayLoadHelper2, which loads the DLL and patches the slot. Later
//! calls through that slot go straight to the resolved function.
//!
//! Three pieces of generated code participate in the first call. The
//! optional call thunk for foo jumps through __imp_foo as usual.
//! The resolvers pass the slot and descriptor on the stack on i386 and
//! in two scratch registers on x64 and ARM64. A shared stub saves the
//! caller's arguments, calls the helper, restores the arguments and jumps
//! to the returned address.
//!
//! ```text
//!     foo -> [__imp_foo] -> resolver for foo
//!                            -> resolver for DLL
//!                                -> shared stub -> real foo
//! ```
//!
//! On 64-bit targets only the stub modifies the stack, so one unwind
//! record suffices for all functions and DLLs.

use crate::arch::{Address, I386, Target};
use crate::coff::{DelayImportDescriptor, FileRecord, U32};
use crate::context::Context;
use crate::symbol::{SymbolId, SymbolTable};

use super::ChunkId;
use super::imports::{Dll, Import, Tables, checked_size};

const DESCRIPTOR_SIZE: u32 = size_of::<DelayImportDescriptor>() as u32;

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
    pub(super) fn new<E: Target>(files: &[Import], unload: bool) -> Self {
        if files.is_empty() {
            return Self::default();
        }

        let tables = Tables::new::<E>(files, &[], DESCRIPTOR_SIZE, true);
        // Append the unwind information and optional unload table to
        // the read-only import names and descriptors. On unload the
        // delay-load helper copies this original IAT over the live one,
        // so the next call starts at the resolver again.
        let word = u64::from(E::WORD_SIZE);
        let unwind = u64::from(tables.size).next_multiple_of(word);
        let mut size = unwind + E::DELAY_UNWIND.len() as u64;
        let mut unload_offset = 0;
        if unload {
            unload_offset = checked_size(size);
            size += u64::from(tables.table_size);
        }
        // The writable IAT is followed by a module handle for each DLL.
        let data_size =
            checked_size(u64::from(tables.table_size) + word * tables.dlls.len() as u64);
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

    pub fn pdata_size<E: Target>(&self) -> u32 {
        if self.size == 0 { 0 } else { E::RUNTIME_FUNCTION_SIZE as u32 }
    }

    /// Each IAT entry has one resolver thunk. The null entry at the end
    /// of each DLL's list corresponds to the thunk for that DLL.
    fn resolver_offset<E: Target>(slot: u32) -> u32 {
        checked_size(u64::from(slot / E::WORD_SIZE) * u64::from(E::DELAY_THUNK_SIZE))
    }

    fn stub<E: Target>(&self) -> u32 {
        Self::resolver_offset::<E>(self.tables.table_size)
    }

    /// Direct calls land in this final array of jumps through the IAT.
    fn call_thunks<E: Target>(&self) -> u32 {
        let end = u64::from(self.stub::<E>()) + u64::from(E::DELAY_STUB_SIZE);
        checked_size(end.next_multiple_of(16))
    }

    pub(super) fn align_thunks(&mut self) {
        self.tables.align_thunks = true;
    }

    /// Before the first call each IAT slot points to a resolver thunk.
    /// CFG needs these targets for address-taken imports in .giats$y.
    pub fn loaders<E: Target>(&self) -> impl Iterator<Item = (SymbolId, u32)> + '_ {
        self.tables
            .slots::<E>()
            .map(|(slot, import)| (import.iat, Self::resolver_offset::<E>(slot)))
    }

    pub fn thunk_size<E: Target>(&self) -> u32 {
        if self.size == 0 {
            return 0;
        }
        checked_size(u64::from(self.call_thunks::<E>()) + u64::from(self.tables.thunk_size::<E>()))
    }

    pub fn assign_data<E: Target>(&self, symbols: &mut SymbolTable, data: Address) {
        self.tables.assign_data::<E>(symbols, data);
    }

    pub fn assign_thunks<E: Target>(&self, symbols: &mut SymbolTable, text: Address) {
        self.tables.assign_thunks::<E>(symbols, text.plus(self.call_thunks::<E>()));
    }

    /// Return offsets within this chunk. The writable IAT and the
    /// pristine copy restored on unload both contain absolute pointers.
    /// Their null terminators do not need rebasing.
    pub(super) fn base_relocs<E: Target>(&self, chunk: ChunkId) -> impl Iterator<Item = u32> + '_ {
        let start = match chunk {
            ChunkId::DelayIat => Some(0),
            ChunkId::Delay if self.unload != 0 => Some(self.unload),
            _ => None,
        };
        start.into_iter().flat_map(|base| {
            self.tables.dlls.iter().flat_map(Dll::slots::<E>).map(move |slot| base + slot)
        })
    }

    // On i386 both the per-function and per-DLL resolvers start with
    // push imm32. The call thunks follow the shared stub.
    pub(super) fn i386_relocs(&self) -> impl Iterator<Item = u32> + '_ {
        let calls = self.call_thunks::<I386>();
        (1..self.stub::<I386>())
            .step_by(I386::DELAY_THUNK_SIZE as usize)
            .chain(self.tables.i386_relocs().map(move |off| calls + off))
    }

    /// The IAT and the unload table both hold pointers to the load thunks.
    fn write_iat<E: Target>(&self, ctx: &Context<E>, buf: &mut [u8]) {
        let base = ctx.image_base + u64::from(ctx.chunk_rva(ChunkId::DelayThunks));
        for slot in self.tables.dlls.iter().flat_map(Dll::slots::<E>) {
            E::write_word(
                &mut buf[slot as usize..],
                base + u64::from(Self::resolver_offset::<E>(slot)),
            );
        }
    }

    pub fn write<E: Target>(&self, ctx: &Context<E>, buf: &mut [u8]) {
        if self.size == 0 {
            return;
        }
        let ro = ctx.chunk_rva(ChunkId::Delay);
        let data = ctx.chunk_rva(ChunkId::DelayIat);
        let t = &self.tables;
        t.write_names::<E>(buf, ro);
        // The delay-load helper uses the slot's distance from the start
        // of this DLL's IAT as the index into the import name table.
        // The module handle lives next to the IAT so both are writable.
        let mut handle = data + t.table_size;
        for (dll, desc) in t.dlls.iter().zip(buf.chunks_mut(DESCRIPTOR_SIZE as usize)) {
            let unload = if self.unload == 0 { 0 } else { ro + self.unload + dll.first };
            DelayImportDescriptor {
                attributes: U32::new(1), // dlattrRva
                name: U32::new(ro + dll.name_offset),
                module_handle: U32::new(handle),
                iat: U32::new(data + dll.first),
                lookup: U32::new(ro + t.lookup + dll.first),
                unload_iat: U32::new(unload),
                ..Default::default()
            }
            .write(desc);
            handle += E::WORD_SIZE;
        }
        buf[t.size as usize..self.size as usize].fill(0);
        let u = self.unwind as usize;
        buf[u..u + E::DELAY_UNWIND.len()].copy_from_slice(E::DELAY_UNWIND);
        if self.unload != 0 {
            self.write_iat(ctx, &mut buf[self.unload as usize..]);
        }
    }

    pub fn write_data<E: Target>(&self, ctx: &Context<E>, buf: &mut [u8]) {
        buf[..self.data_size as usize].fill(0);
        self.write_iat(ctx, buf);
    }

    pub fn write_thunks<E: Target>(&self, ctx: &Context<E>, buf: &mut [u8]) {
        if self.size == 0 {
            return;
        }
        let stub = self.stub::<E>();
        let mut desc = ctx.chunk_rva(ChunkId::Delay);
        let text = ctx.chunk_rva(ChunkId::DelayThunks);
        let data = ctx.chunk_rva(ChunkId::DelayIat);
        for dll in &self.tables.dlls {
            let tail = Self::resolver_offset::<E>(dll.terminator::<E>());
            for slot in dll.slots::<E>() {
                let off = Self::resolver_offset::<E>(slot);
                E::write_delay_thunk(
                    ctx,
                    &mut buf[off as usize..],
                    text + off,
                    data + slot,
                    text + tail,
                );
            }
            E::write_delay_tail(ctx, &mut buf[tail as usize..], text + tail, desc, text + stub);
            desc += DESCRIPTOR_SIZE;
        }

        let call_thunks = self.call_thunks::<E>();
        let helper = ctx.delay_helper.and_then(|id| ctx.symbol_addr(id)).map_or(0, |a| a.rva);
        E::write_delay_stub(&mut buf[stub as usize..call_thunks as usize], text + stub, helper);
        self.tables.write_thunks(ctx, &mut buf[call_thunks as usize..], text + call_thunks, data);
    }

    pub fn write_pdata<E: Target>(&self, ctx: &Context<E>, buf: &mut [u8]) {
        if self.size == 0 {
            return;
        }
        let start = ctx.chunk_rva(ChunkId::DelayThunks) + self.stub::<E>();
        let unwind = ctx.chunk_rva(ChunkId::Delay) + self.unwind;
        E::write_delay_pdata(buf, start, unwind);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arch::X86_64;
    use crate::chunks::imports::test_import;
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

    #[test]
    fn load_thunks() {
        let mut ctx = fixture();
        let f = Import::test(&mut ctx.symbols, test_import(b"foo.dll", b"f", 0), false);
        let g = Import::test(&mut ctx.symbols, test_import(b"foo.dll", b"g", 0), true);
        let h = Import::test(&mut ctx.symbols, test_import(b"bar.dll", b"h", 0), false);
        let d = DelayImports::new::<X86_64>(&[g, h, f], true);
        d.assign_data::<X86_64>(&mut ctx.symbols, Address::default());
        d.assign_thunks::<X86_64>(&mut ctx.symbols, Address::default());
        let mut ro = vec![0xff; d.size() as usize];
        let mut data = vec![0xff; d.data_size() as usize];
        let mut text = vec![0xff; d.thunk_size::<X86_64>() as usize];
        let mut pdata = vec![0xff; d.pdata_size::<X86_64>() as usize];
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
        assert_eq!(
            d.base_relocs::<X86_64>(ChunkId::Delay).collect::<Vec<_>>(),
            [base, base + 8, base + 24]
        );
        assert_eq!(d.base_relocs::<X86_64>(ChunkId::DelayIat).collect::<Vec<_>>(), [0, 8, 24]);

        // Decode the leaf thunks, then the shared call to the helper.
        let target = |off: u32| {
            let disp = read_il32(&text[off as usize..]);
            (TEXT + off + 4).wrapping_add_signed(disp)
        };
        let stub = read_ul32(&pdata) - TEXT;
        let mut loaders = d.loaders::<X86_64>();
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
        assert_eq!(read_ul32(&pdata[4..]), TEXT + stub + X86_64::DELAY_STUB_SIZE);
        let unwind = (read_ul32(&pdata[8..]) - RO) as usize;
        assert_eq!(&ro[unwind..unwind + 8], X86_64::DELAY_UNWIND);
    }

    #[test]
    fn no_unload_table() {
        let mut ctx = fixture();
        let f = Import::test(&mut ctx.symbols, test_import(b"foo.dll", b"f", 0), false);
        let d = DelayImports::new::<X86_64>(&[f], false);
        let mut ro = vec![0xff; d.size() as usize];
        d.write(&ctx, &mut ro);
        assert_eq!(read_ul32(&ro[24..]), 0);
        assert_eq!(d.base_relocs::<X86_64>(ChunkId::Delay).next(), None);
        assert_eq!(d.base_relocs::<X86_64>(ChunkId::DelayIat).collect::<Vec<_>>(), [0]);
    }
}
