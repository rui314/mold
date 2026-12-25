//! GCC LTO for MinGW. GCC wraps its IR in ordinary COFF objects. Let
//! the plugin supply their symbol tables before archive extraction and
//! compile only the selected inputs once their definitions are known.

use mold_common::mem::leak_bytes;
use mold_common::plugin::{self, *};
use rayon::prelude::*;

use crate::arch::Target;
use crate::cmdline::Args;
use crate::context::Context;
use crate::input_files::{FileKind, InputFile};
use crate::symbol::{Kind, NamedSymbol, SymbolId};

pub fn claim_files(args: &Args, files: &mut [InputFile]) {
    // GCC passes -plugin even for links without LTO. Load the plugin
    // lazily and offer it only objects containing GCC IR, in input order.
    for file in files {
        let FileKind::Object { obj, has_gcc_ir: true } = file.kind else { continue };

        let kind = if args.dll { LDPO_DYN } else { LDPO_EXEC };
        plugin::load(&args.plugin, &args.plugin_opt, &args.output, kind, env!("CARGO_PKG_VERSION"));
        let input = &file.input;
        // lto-wrapper reopens an archive at the member's byte offset.
        // Thin archive members have their own files.
        let (path, offset) = match input.archive {
            Some(ar) if !ar.data.starts_with(b"!<thin>\n") => {
                let offset = input.data.as_ptr() as usize - ar.data.as_ptr() as usize;
                (ar.path(), offset as u64)
            }
            _ => (input.path(), 0),
        };
        if let Some(handle) = plugin::claim_file(path, offset, input.data) {
            file.kind = FileKind::GccLto(obj.machine, handle);
            // A fat object's directives are for its native code. The
            // plugin's output will have its own .drectve section.
            file.directives = &[];
        }
    }
}

pub fn symbols(input: &plugin::Input) -> Result<Vec<NamedSymbol>, String> {
    input
        .take_symbols()
        .into_iter()
        .map(|sym| {
            let kind = match sym.def {
                LDPK_DEF if sym.comdat_key.is_some() => Kind::ComdatBitcode { alias: false },
                LDPK_DEF => Kind::Bitcode,
                LDPK_WEAKDEF => Kind::WeakBitcode,
                LDPK_WEAKUNDEF => Kind::Optional,
                LDPK_COMMON => {
                    Kind::Common(sym.size.try_into().map_err(|_| "common symbol too large")?)
                }
                _ => Kind::Undefined,
            };
            Ok(NamedSymbol { name: leak_bytes(sym.name), kind })
        })
        .collect()
}

fn resolution<E: Target>(ctx: &Context<E>, i: usize, id: SymbolId, kind: Kind) -> i32 {
    let sym = &ctx.symbols[id];
    let Some(def) = sym.owner() else { return LDPR_UNDEF };
    let owner = &ctx.files[def.file.index()];
    if !owner.alive {
        return LDPR_UNDEF;
    }
    if i == def.file.index() {
        return if sym.lto_preserved {
            LDPR_PREVAILING_DEF
        } else if ctx.args.export_all.unwrap_or(ctx.args.dll) {
            // MinGW chooses automatic DLL exports after code generation.
            LDPR_PREVAILING_DEF_IRONLY_EXP
        } else {
            LDPR_PREVAILING_DEF_IRONLY
        };
    }
    // An import library supplies a thunk or an IAT slot in this
    // image. As in GNU ld, these count as regular definitions.
    match (owner.is_gcc_lto(), kind.is_definition()) {
        (true, true) => LDPR_PREEMPTED_IR,
        (true, false) => LDPR_RESOLVED_IR,
        (false, true) => LDPR_PREEMPTED_REG,
        (false, false) => LDPR_RESOLVED_EXEC,
    }
}

pub fn compile<E: Target>(ctx: &mut Context<E>) -> Vec<&'static [u8]> {
    ctx.files.par_iter().enumerate().for_each(|(i, file)| {
        if file.alive
            && let FileKind::GccLto(_, input) = file.kind
        {
            input.set_resolutions(
                file.global_symbols().map(|(id, kind)| resolution(ctx, i, id, kind)).collect(),
            );
        }
    });
    let objects = plugin::compile();
    plugin::cleanup();

    // The plugin has consumed all its inputs, including the list of
    // archive members to skip. It cannot be called a second time.
    for file in &mut ctx.files {
        if file.is_gcc_lto() {
            file.alive = false;
            file.replaced = true;
        }
    }
    objects.into_iter().map(|mf| mf.data()).collect()
}
