//! Link-time optimization of LLVM bitcode for COFF.
//!
//! A bitcode file participates in archive extraction and symbol resolution
//! just like an object file. Most have an IR symbol table, which we read in
//! parallel with native symbol tables without loading LLVM or decoding IR.
//! Once we know which files are live, we ask libLTO to optimize them together
//! and return COFF objects, then resolve the symbols again with those objects
//! in place of the bitcode. All the linking of machine code is done by mold.
//!
//! Use the libLTO that belongs to the compiler. Set MOLD_LTO_LIBRARY to its
//! path if the default (LTO.dll on Windows) is missing or too old.

mod plugin;
mod symtab;

use std::ops::Range;

use mold_common::bytes::display;
use mold_common::endian::read_ul32;
use mold_common::mem::leak_bytes;
use mold_common::{error, fatal};
use rayon::prelude::*;

use crate::arch::Target;
use crate::coff::{FileType, get_file_type};
use crate::context::Context;
use crate::input_files::Input;
use crate::reader;
use crate::symbol::{Kind, Origin, ParsedSymbol, SymbolId};

pub struct Module {
    pub symbols: Vec<ParsedSymbol>,
    pub directives: &'static [u8],
}

const BITCODE: &[u8] = b"BC\xc0\xde";
const WRAPPER: &[u8] = b"\xde\xc0\x17\x0b";

/// LLVM also accepts a wrapper with an offset and size of the bitstream.
fn bitcode(mut data: &[u8]) -> Option<&[u8]> {
    if data.starts_with(WRAPPER) {
        let hdr = data.get(..20)?;
        let offset = read_ul32(&hdr[8..]) as usize;
        let size = read_ul32(&hdr[12..]) as usize;
        data = data.get(offset..)?.get(..size)?;
    }
    (data.starts_with(BITCODE) && data.len() > 4 && data.len().is_multiple_of(4)).then_some(data)
}

pub fn supports(triple: &[u8]) -> bool {
    triple.starts_with(b"x86_64-")
        && triple.split(|&b| b == b'-').any(|s| matches!(s, b"windows" | b"win32" | b"mingw32"))
}

pub fn check_target(triple: &[u8]) -> Result<(), String> {
    if supports(triple) {
        return Ok(());
    }
    let target = String::from_utf8_lossy(triple);
    Err(format!("expected x86-64 Windows bitcode, got '{target}'"))
}

/// Read external symbols and the equivalent of a native .drectve section.
pub fn parse(path: &str, data: &'static [u8]) -> Result<Module, String> {
    let (triple, module) = parse_lazy(path, data)?;
    check_target(triple)?;
    Ok(module)
}

/// Archive members may target another machine. Keep the triple with the
/// symbol table so we can check it only if the member is selected.
pub fn parse_lazy(path: &str, data: &'static [u8]) -> Result<(&'static [u8], Module), String> {
    let data = bitcode(data).ok_or_else(|| format!("{path}: invalid LLVM bitcode"))?;
    if let Some(info) = symtab::read(data) {
        return Ok(info);
    }
    // LLVM may omit the symbol table, and its on-disk format is versioned.
    // Let LLVM read the IR itself in these cases.
    plugin::read(path, data)
}

/// State retained across compilations. File and symbol IDs stay valid
/// when later rounds add more archives or replace the generated objects.
#[derive(Default)]
pub struct Lto {
    outputs: Range<usize>,
    preserve: Vec<&'static [u8]>,
}

impl Lto {
    // Decide whether a competing definition must remain visible to the
    // native linker. Diagnose conflicting definitions here before LLVM
    // can discard one of them. The COMDAT pass checks native duplicates.
    fn must_preserve<E: Target>(
        &self,
        ctx: &Context<E>,
        i: usize,
        id: SymbolId,
        kind: Kind,
    ) -> bool {
        let sym = &ctx.symbols[id];
        let Some(def) = sym.owner() else { return false };
        let j = def.file.index();
        let winner = &ctx.files[j];
        if i == j || self.outputs.contains(&j) || !(winner.alive || winner.replaced) {
            return false;
        }
        let other = def.kind(&ctx.files);
        if let (Kind::Bitcode, k) | (k, Kind::Bitcode) = (kind, other)
            && matches!(
                k,
                Kind::Bitcode | Kind::ComdatBitcode { .. } | Kind::Defined(..) | Kind::Absolute(_)
            )
        {
            sym.report_duplicate(winner, &ctx.files[i]);
        }

        // Keep preempted IR definitions visible to the native linker.
        // In particular a tentative definition may lose to an initializer
        // in another object. Otherwise LLVM can fold loads to zero.
        match (kind, other) {
            (Kind::Common(_), Kind::Common(_)) => !winner.is_lto_input(),
            (Kind::Common(_), _) => true,
            // /GR puts RTTI before the vftable and makes its symbol
            // an alias, whereas /GR- defines the table directly. If
            // ThinLTO internalizes the alias, another module can still
            // reference it, forcing a second compilation of every input.
            (Kind::ComdatBitcode { alias: a }, Kind::ComdatBitcode { alias: b }) => a != b,
            (a, b) => a.is_coalescible_bitcode() && !b.is_coalescible_bitcode(),
        }
    }

    // Find names visible outside the IR. The second component says
    // whether the current output needs to be regenerated. A reference
    // to an emitted definition only matters if we compile again anyway.
    fn roots<E: Target>(&self, ctx: &Context<E>) -> Vec<(SymbolId, bool)> {
        let keep = |id: SymbolId, generated: bool| {
            let id = match ctx.symbols[id].origin {
                Origin::LocalImport(target) => ctx.canonical(target),
                _ => id,
            };
            let i = ctx.symbols[id].owner()?.file.index();
            let owner = &ctx.files[i];
            // Calls between generated objects stay within the compilation.
            (owner.is_lto_input() || !generated && self.outputs.contains(&i))
                .then_some((id, owner.replaced))
        };

        let mut roots: Vec<_> = ctx
            .files
            .par_iter()
            .enumerate()
            .filter(|(_, f)| f.alive || f.replaced && f.is_lto_input())
            .flat_map_iter(|(i, f)| {
                let generated = self.outputs.contains(&i);
                let ir = f.is_lto_input();
                f.global_symbols().filter_map(move |(global, kind)| {
                    if kind.is_definition() {
                        if generated {
                            return None;
                        }
                        // A regular object's tentative definition may refer
                        // to an IR definition of the same name.
                        if !ir && matches!(kind, Kind::Common(_)) {
                            return keep(global, false);
                        }
                        return self.must_preserve(ctx, i, global, kind).then_some((global, true));
                    }
                    if f.replaced {
                        return None;
                    }
                    // LLVM sees the IR reference, but not a fallback
                    // from /alternatename or a local dllimport pointer.
                    // Let GC diagnose a cycle if a live relocation reaches it.
                    let id = ctx.try_canonical(global)?;
                    if ir && id == global && !ctx.symbols[global].name.starts_with(b"__imp_") {
                        return None;
                    }
                    keep(id, generated)
                })
            })
            .collect();
        error::checkpoint();
        roots.extend(ctx.resolution_roots().filter_map(|id| keep(ctx.canonical(id), false)));
        roots
    }

    /// Code generation can introduce a call to a runtime function (e.g.
    /// memset), selecting another library member. If that member needs a
    /// definition LLVM internalized, compile again with the extra reference.
    /// Each retry adds a new input or a new symbol to preserve.
    pub fn run<E: Target>(&mut self, ctx: &mut Context<E>) -> bool {
        let inputs: Vec<_> =
            ctx.files.iter().filter(|f| (f.alive || f.replaced) && f.is_lto_input()).collect();
        if inputs.is_empty() {
            return false;
        }
        let mut changed = inputs.iter().any(|f| f.alive);
        // As in ELF, mark each symbol once. libLTO treats these names
        // as a set. Only the order of modules affects symbol selection.
        for (id, retry) in self.roots(ctx) {
            let sym = &mut ctx.symbols[id];
            if !sym.lto_preserved {
                sym.lto_preserved = true;
                self.preserve.push(sym.name);
                changed |= retry;
            }
        }
        if !changed {
            return false;
        }

        let _t = ctx.timer("lto");
        let objs = plugin::compile(&inputs, &self.preserve, &ctx.args, &ctx.symbols)
            .unwrap_or_else(|e| fatal!("{e}"));

        // Keep the original IR definitions available for late references.
        // Superseded native outputs no longer participate in resolution.
        for (i, file) in ctx.files.iter_mut().enumerate() {
            if file.alive && (file.is_lto_input() || self.outputs.contains(&i)) {
                file.alive = false;
                file.replaced = true;
            }
        }
        let first = ctx.files.len();
        let jobs = objs.into_par_iter().enumerate().map(|(i, obj)| {
            let name = leak_bytes(format!("lto.{i}.obj").into_bytes());
            if !matches!(get_file_type(&obj), FileType::Object) {
                fatal!("{}: LTO did not produce a COFF object", display(name));
            }
            (Input { name, archive: None, data: leak_bytes(obj) }, true)
        });
        reader::parse_inputs(ctx, jobs);

        // ThinLTO can emit only the first of several tentative
        // definitions. COFF needs space for the largest one. While
        // the original symbol resolution is still available, carry
        // that size over to the generated COMMON.
        let (inputs, outputs) = ctx.files.split_at_mut(first);
        outputs.par_iter_mut().filter(|f| f.num_common_symbols != 0).for_each(|file| {
            for g in &mut file.globals {
                if let Kind::Common(size) = &mut g.kind
                    && let Some(def) = ctx.symbols[file.symbols[g.raw as usize]].owner()
                    && let Kind::Common(prev) = def.kind(inputs)
                {
                    *size = (*size).max(prev);
                }
            }
        });
        self.outputs = first..ctx.files.len();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitcode_wrapper() {
        let mut buf = Vec::from(WRAPPER);
        for n in [0u32, 20, 8, 0] {
            buf.extend(n.to_le_bytes());
        }
        buf.extend(BITCODE);
        buf.extend([0; 16]);
        assert_eq!(bitcode(&buf), Some(&buf[20..28]));
        assert!(bitcode(&buf[..27]).is_none());
        assert!(bitcode(&buf[..18]).is_none());
        buf[8..12].fill(0xff);
        assert!(bitcode(&buf).is_none());
        assert!(parse("bad.bc", BITCODE).is_err());
    }

    #[test]
    fn targets() {
        assert!(check_target(b"x86_64-pc-windows-msvc19.41.0").is_ok());
        assert!(check_target(b"aarch64-pc-windows-msvc").is_err());
        assert!(check_target(b"x86_64-unknown-linux-gnu").is_err());
    }
}
