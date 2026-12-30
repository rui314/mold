//! `.copyrel` and `.copyrel.rel.ro`, storage for copy relocations.

use mold_common::bits::align_to;
use mold_common::error;

use crate::arch::Target;
use crate::chunks::ChunkHeader;
use crate::context::Context;
use crate::elf::*;
use crate::input_files::FileId;
use crate::symbol::SymbolId;

// .copyrel and .copyrel.rel.ro represent memory regions to which the
// runtime copies symbols from other ELF files for copy relocations.
#[derive(Debug)]
pub struct CopyrelSection<E: Target> {
    pub hdr: ChunkHeader<E>,
    pub symbols: Vec<SymbolId>,
}

impl<E: Target> CopyrelSection<E> {
    pub fn new(is_relro: bool) -> Self {
        let name = if is_relro { ".copyrel.rel.ro" } else { ".copyrel" };
        let mut hdr = ChunkHeader::<E>::new(name, SHT_NOBITS, (SHF_ALLOC | SHF_WRITE) as u64);
        hdr.is_relro = is_relro;
        Self { hdr, symbols: Vec::new() }
    }
}

pub fn add_symbol<E: Target>(ctx: &mut Context<E>, id: SymbolId) {
    debug_assert!(!ctx.args.shared);
    let sym = &ctx.symbols[id];
    if sym.has_copyrel() {
        return;
    }
    let Some(FileId::Dso(dso_id)) = sym.file() else {
        debug_assert!(sym.is_undef_weak());
        let file = ctx.file_display(sym.file().unwrap());
        error!("{file}: cannot create a copy relocation for {sym}; recompile with -fPIE or -fPIC");
        return;
    };
    let dso = &ctx.dsos[dso_id.index()];
    if sym.esym(ctx).st_visibility() == STV_PROTECTED {
        error!(
            "{dso}: cannot create a copy relocation for protected symbol '{sym}'; recompile with -fPIC"
        );
        return;
    }
    if !ctx.args.z_copyreloc {
        error!(
            "-z nocopyreloc: {dso}: cannot create a copy relocation for symbol '{sym}'; recompile with -fPIC"
        );
        return;
    }
    // Even if this symbol isn't bound by offset, an alias of it may be.
    // Such references would keep pointing to the original definition.
    if ctx.args.bind_by_offset && dso.base_symbol(&ctx.symbols).is_some() {
        error!("cannot use --bind-by-offset for symbol {sym}; recompile with -fPIC");
    }

    let relro = ctx.args.z_relro && dso.is_readonly(sym);
    let alignment = dso.alignment(sym);
    let size = sym.size(ctx);
    // We need to create dynamic symbols not only for this particular symbol
    // but also for its aliases (i.e. other symbols at the same address)
    // because otherwise the aliases are broken apart at runtime.
    // For example, `environ`, `_environ` and `__environ` in libc.so are
    // aliases. If one of the symbols is copied by a copy relocation, other
    // symbols have to refer to the copied place as well.
    let aliases = dso.symbols_at(ctx, sym, dso_id);

    let sec = if relro { &mut ctx.copyrel_relro } else { &mut ctx.copyrel };
    sec.symbols.push(id);
    let offset = align_to(sec.hdr.shdr.sh_size.get(), alignment);
    sec.hdr.shdr.sh_size.set(offset + size);
    let align = sec.hdr.shdr.sh_addralign.get().max(alignment);
    sec.hdr.shdr.sh_addralign.set(align);

    for &alias in aliases {
        ctx.symbols.aux_mut(alias);
        let s = &mut ctx.symbols[alias];
        s.set_imported(true);
        s.set_exported(true);
        s.set_copyrel(true);
        s.set_copyrel_readonly(relro);
        s.value = offset;
        ctx.dynsym.add_symbol(&mut ctx.symbols, alias);
    }
}

pub fn write_dynrels<E: Target>(
    ctx: &Context<E>,
    sec: &CopyrelSection<E>,
    out: &mut [ElfDynRel<E>],
) {
    for (i, &id) in sec.symbols.iter().enumerate() {
        let sym = &ctx.symbols[id];
        out[i] = ElfDynRel::<E>::new(
            sym.addr(ctx),
            E::R_COPY,
            sym.dynsym_idx(&ctx.symbols).unwrap_or(0),
            0,
        );
    }
    debug_assert_eq!(sec.symbols.len(), out.len());
}
