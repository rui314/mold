//! Link-time optimization for COFF.
//!
//! GCC and LLVM inputs participate in archive extraction and symbol
//! resolution like ordinary objects. Once we know which inputs are live,
//! we tell each compiler which symbols must remain visible. We then
//! resolve symbols again with the generated COFF objects in place of the IR.

use std::ops::Range;

use mold_common::bytes::display;
use mold_common::mem::leak_bytes;
use mold_common::{error, fatal};
use rayon::prelude::*;

use crate::arch::Target;
use crate::coff::{FileType, get_file_type};
use crate::context::Context;
use crate::input_files::Input;
use crate::symbol::{Kind, Origin, SymbolId};
use crate::{gcc_lto, llvm_lto, reader};

/// State retained across compilations. File and symbol IDs stay valid
/// when later rounds add more archives or replace the generated objects.
#[derive(Default)]
pub struct Lto {
    outputs: Range<usize>,
    preserve: Vec<&'static [u8]>,
}

impl Lto {
    // Decide whether a competing definition must remain visible to the
    // native linker. Diagnose conflicting definitions here before LTO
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
                Origin::LocalImport(target) => ctx.try_canonical(target)?,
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
                    // The compiler sees the IR reference, but not a fallback
                    // from /alternatename or a local dllimport pointer.
                    // Let GC diagnose a cycle if a live relocation reaches it.
                    let id = ctx.try_canonical(global)?;
                    if ir && id == global && !ctx.symbols[global].name.starts_with(b"__imp_") {
                        // Calls between GCC and LLVM modules cross the
                        // boundary of a single LTO compilation.
                        let owner = ctx.symbols[id].owner()?;
                        if f.is_gcc_lto() == ctx.files[owner.file.index()].is_gcc_lto() {
                            return None;
                        }
                    }
                    keep(id, generated)
                })
            })
            .collect();
        error::checkpoint();
        roots.extend(ctx.resolution_roots().filter_map(|id| keep(ctx.try_canonical(id)?, false)));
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

        if ctx.args.mingw {
            crate::mingw::prepare_lto_exports(
                &ctx.args,
                &ctx.files,
                &mut ctx.symbols,
                &mut self.preserve,
            );
        }

        let _t = ctx.timer("lto");
        // If a link uses both compilers, resolve LLVM bitcode against
        // GCC's output in the next round.
        if inputs.iter().any(|f| f.is_gcc_lto()) {
            let objs = gcc_lto::compile(ctx);
            read_outputs(ctx, objs.into_par_iter());
            return true;
        }

        let objs = llvm_lto::compile(&inputs, &self.preserve, &ctx.args, &ctx.symbols)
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
        read_outputs(ctx, objs.into_par_iter().map(leak_bytes));
        self.outputs = first..ctx.files.len();
        true
    }
}

fn read_outputs<E: Target>(
    ctx: &mut Context<E>,
    objs: impl IndexedParallelIterator<Item = &'static [u8]>,
) {
    let first = ctx.files.len();
    let jobs = objs.enumerate().map(|(i, obj)| {
        let name = leak_bytes(format!("lto.{i}.obj").into_bytes());
        if !matches!(get_file_type(obj), FileType::Object) {
            fatal!("{}: LTO did not produce a COFF object", display(name));
        }
        (Input { name, archive: None, data: obj }, true)
    });
    reader::parse_inputs(ctx, jobs);

    // ThinLTO can emit only the first of several tentative
    // definitions. COFF needs space for the largest one. While
    // the original symbol resolution is still available, carry
    // that size over to the generated COMMON.
    let (inputs, outputs) = ctx.files.split_at_mut(first);
    outputs.par_iter_mut().for_each(|file| {
        file.lto_output = true;
        if file.num_common_symbols == 0 {
            return;
        }
        for g in &mut file.globals {
            if let Kind::Common(size) = &mut g.kind
                && let Some(def) = ctx.symbols[file.symbols[g.raw as usize]].owner()
                && let Kind::Common(prev) = def.kind(inputs)
            {
                *size = (*size).max(prev);
            }
        }
    });
}
