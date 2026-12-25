//! Link-time optimization through the linker plugin interface.
//!
//! With `-flto`, compilers emit files holding their intermediate
//! representation instead of machine code: GCC wraps its IR in an ELF
//! file, LLVM writes bitcode. Such files can't be linked directly. The
//! compiler provides a linker plugin (`-plugin`) instead, and the link
//! goes like this:
//!
//! 1. Symbols are read from ELF objects as usual and from IR objects
//!    through the plugin, and resolved together.
//! 2. Once the set of input files is known, the plugin is told how every
//!    IR symbol was resolved and compiles all IR objects into a few ELF
//!    objects.
//! 3. The IR objects are dropped, the compiled objects take their place,
//!    and linking continues as usual.

use std::borrow::Cow;
#[cfg(windows)]
use std::ffi::{CString, c_char};
use std::ffi::{OsStr, OsString};
#[cfg(not(windows))]
use std::os::unix::process::CommandExt;
#[cfg(windows)]
use std::ptr;

use mold_common::error::strerror;
use mold_common::fatal;
use mold_common::mapped_file::MappedFile;
use mold_common::mem::leak_bytes;
use mold_common::plugin::{self, *};
use rayon::prelude::*;

use crate::arch::Target;
use crate::cmdline::VERSION;
use crate::context::Context;
use crate::elf::*;
use crate::input_files::{FileId, ObjectFile, ObjectOrigin};
use crate::symbol::SymbolId;

pub use mold_common::plugin::cleanup;

/// An IR symbol as an ELF symbol; definitions are absolute, since an
/// IR object has no sections.
fn to_elf_sym<E: Target>(sym: &ClaimedSymbol) -> ElfSym<E> {
    let mut esym = ElfSym::<E>::default();
    esym.set_st_size(sym.size);
    esym.set_st_shndx(match sym.def {
        LDPK_DEF | LDPK_WEAKDEF => SHN_ABS,
        LDPK_COMMON => SHN_COMMON,
        _ => SHN_UNDEF,
    });
    if matches!(sym.def, LDPK_WEAKDEF | LDPK_WEAKUNDEF) {
        esym.set_bind(STB_WEAK);
    }
    match sym.symbol_type {
        LDST_FUNCTION => esym.set_type(STT_FUNC),
        LDST_VARIABLE => esym.set_type(STT_OBJECT),
        _ => {}
    }
    match sym.visibility {
        LDPV_PROTECTED => esym.set_visibility(STV_PROTECTED),
        LDPV_INTERNAL => esym.set_visibility(STV_INTERNAL),
        LDPV_HIDDEN => esym.set_visibility(STV_HIDDEN),
        _ => {}
    }
    esym
}

fn load_plugin<E: Target>(ctx: &Context<E>) {
    let output = if ctx.args.relocatable {
        LDPO_REL
    } else if ctx.args.shared {
        LDPO_DYN
    } else if ctx.args.pie {
        LDPO_PIE
    } else {
        LDPO_EXEC
    };

    plugin::load(&ctx.args.plugin, &ctx.args.plugin_opt, &ctx.args.output, output, &VERSION);
}

fn claim_file(mf: &'static MappedFile) -> Option<&'static plugin::Input> {
    plugin::claim_file(&mf.parent.unwrap_or(mf).name, mf.offset() as u64, mf.data())
}

/// Reads the symbols of an IR object through the plugin. Returns `None`
/// for an archive member the plugin declines.
pub fn read_lto_object<E: Target>(
    ctx: &Context<E>,
    mf: &'static MappedFile,
    archive_name: &'static std::path::Path,
) -> Option<ObjectFile<E>> {
    if ctx.args.plugin.as_os_str().is_empty() {
        fatal!(
            "{}: unable to handle this LTO object file because the -plugin option was not provided. \
             Please make sure you added -flto not only when creating object files but also when linking \
             the final executable.",
            mf.name.display()
        );
    }
    load_plugin(ctx);
    let Some(input) = claim_file(mf) else {
        if mf.parent.is_none() && mf.thin_parent.is_none() {
            fatal!(
                "{}: not claimed by the LTO plugin; please make sure you are using the same compiler of the \
                 same version for all object files",
                mf.name.display()
            );
        }
        return None;
    };

    // Create a symbol strtab
    let mut strtab = vec![0u8];
    // Initialize esyms
    let mut elf_syms = vec![ElfSym::<E>::default()];
    let mut comdat_keys = vec![None];
    for sym in input.take_symbols() {
        let mut esym = to_elf_sym::<E>(&sym);
        esym.set_st_name(strtab.len() as u32);
        strtab.extend_from_slice(&sym.name);
        strtab.push(0);
        elf_syms.push(esym);
        // comdat_key is non-null if the symbol is defined in a comdat member
        // section. We handle such symbols differently than comdat symbols in
        // a regular file because, unlike regular object files, IR files don't
        // have input sections.
        comdat_keys.push(sym.comdat_key.map(leak_bytes));
    }
    // Create mold's object instance
    Some(ObjectFile::<E>::lto_input(
        input,
        mf,
        archive_name,
        elf_syms,
        leak_bytes(strtab),
        comdat_keys,
    ))
}

/// This function restarts mold itself with `--:lto-pass2` and
/// `--:ignore-ir-file` flags. We do this as a workaround for the old
/// linker plugins that do not support the get_symbols_v3 API.
///
/// get_symbols_v1 and get_symbols_v2 don't provide a way to ignore an
/// object file we previously passed to the linker plugin. So we can't
/// "unload" object files in archives that we ended up not choosing to
/// include in the final output.
///
/// As a workaround, we restart the linker with a list of object files
/// the linker has to ignore, so that it won't read the object files
/// from archives next time.
///
/// This is an ugly hack and should be removed once we drop support for
/// GCC versions older than 12.
///
/// We also restart if the plugin turned out to have compiled the bitcode for
/// big-endian PPC64 ELFv2, in which case `ctx.args.emulation` is updated.
pub fn restart_process<E: Target>(ctx: &Context<E>) -> ! {
    let mut args: Vec<Cow<'_, OsStr>> =
        ctx.cmdline_args.iter().map(|arg| Cow::Borrowed(arg.as_ref())).collect();
    for file in &ctx.objs {
        if file.is_lto_input() && !file.base.is_reachable() {
            let mut arg = OsString::from("--:ignore-ir-file=");
            arg.push(file.base.mf.unwrap().identifier());
            args.push(arg.into());
        }
    }
    args.push(OsStr::new("--:lto-pass2").into());
    if ctx.args.emulation == "ppc64v2be" {
        args.push(OsStr::new("--:ppc64v2be").into());
    }

    let _ = std::io::Write::flush(&mut std::io::stdout());
    let _ = std::io::Write::flush(&mut std::io::stderr());
    let path = std::env::current_exe().expect("cannot get current executable path");
    // The new process applies -C again, so it starts where this one did.
    if let Some(dir) = &ctx.args.orig_cwd {
        let _ = std::env::set_current_dir(dir);
    }
    #[cfg(not(windows))]
    let err = std::process::Command::new(path).args(&args[1..]).exec();
    #[cfg(windows)]
    let err = {
        let path = CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        let args: Vec<CString> =
            args.iter().map(|arg| CString::new(arg.as_encoded_bytes()).unwrap()).collect();
        let mut argv: Vec<*const c_char> = args.iter().map(|arg| arg.as_ptr()).collect();
        argv.push(ptr::null());
        // SAFETY: path and every argument are NUL-terminated and argv ends in null.
        unsafe { libc::execv(path.as_ptr(), argv.as_ptr()) };
        std::io::Error::last_os_error()
    };
    eprintln!("mold: execv failed: {}", strerror(&err));
    std::process::exit(1);
}

// Tell the plugin which definitions it can internalize and which
// must stay visible to native code.
fn set_resolutions<E: Target>(ctx: &Context<E>, file: &ObjectFile<E>, input: &plugin::Input) {
    let this = FileId::Obj(file.id());
    let mut resolutions = Vec::with_capacity(file.base.elf_syms.len() - 1);
    for (i, esym) in file.base.elf_syms.iter().enumerate().skip(1) {
        let sym = &ctx.symbols[file.base.symbols[i]];
        let resolution = match sym.file() {
            None => LDPR_UNDEF,
            Some(owner) if owner == this => {
                // A relocatable output is linked again, with files that
                // may refer to any of its symbols.
                if sym.referenced_by_regular_obj() {
                    LDPR_PREVAILING_DEF
                } else if sym.is_exported() || sym.is_imported() || ctx.args.relocatable {
                    LDPR_PREVAILING_DEF_IRONLY_EXP
                } else {
                    LDPR_PREVAILING_DEF_IRONLY
                }
            }
            Some(FileId::Dso(_)) => LDPR_RESOLVED_DYN,
            Some(FileId::Obj(owner)) => {
                let in_ir = ctx.objs[owner.index()].is_lto_input() && !sym.is_wrapped();
                match (in_ir, esym.is_undef()) {
                    (true, true) => LDPR_RESOLVED_IR,
                    (true, false) => LDPR_PREEMPTED_IR,
                    (false, true) => LDPR_RESOLVED_EXEC,
                    (false, false) => {
                        // If the compiler replaces its definition with a reference,
                        // we want it to resolve to the same archive member after LTO.
                        let obj = &ctx.objs[owner.index()];
                        if obj.base.as_needed && !obj.is_lto_input() && !sym.is_common() {
                            ctx.lto_archive_defs.lock().unwrap().push((owner, sym.sym_idx()));
                        }
                        LDPR_PREEMPTED_REG
                    }
                }
            }
        };

        resolutions.push(resolution);
    }
    input.set_resolutions(resolutions);
}

/// Has the plugin compile the IR objects. The resulting objects are added
/// to the context.
pub fn run_plugin<E: Target>(ctx: &mut Context<E>) {
    let _t = ctx.timer("run_lto_plugin");
    load_plugin(ctx);

    // LLVMgold and GCC 12 or newer can skip individual archive members.
    let llvm = memchr::memmem::find(ctx.args.plugin.as_os_str().as_encoded_bytes(), b"LLVMgold.")
        .is_some();
    if !ctx.args.lto_pass2 && !llvm && !plugin::supports_v3_api() {
        restart_process(ctx);
    }

    // Set `referenced_by_regular_obj` bit.
    let referenced: Vec<SymbolId> = ctx
        .objs
        .par_iter()
        .filter(|file| !file.is_lto_input())
        .flat_map_iter(|file| {
            file.base.global_symbols().iter().copied().filter(|&id| {
                matches!(ctx.symbols[id].file(), Some(FileId::Obj(owner)) if ctx.objs[owner.index()].is_lto_input())
            })
        })
        .collect();
    for id in referenced {
        ctx.symbols[id].set_referenced_by_regular_obj(true);
    }

    // Symbols specified by the --wrap option need to be visible from
    // regular object files.
    for name in &ctx.args.wrap {
        let id = ctx.symbols.get_or_intern(name);
        ctx.symbols[id].set_referenced_by_regular_obj(true);
        for prefix in [b"__wrap_", b"__real_"] {
            let id = ctx.symbols.get_or_intern(&[prefix, name.as_slice()].concat());
            ctx.symbols[id].set_referenced_by_regular_obj(true);
        }
    }
    // Keep some symbols
    for name in &ctx.args.undefined {
        let id = ctx.symbols.get_or_intern(name);
        ctx.symbols[id].set_referenced_by_regular_obj(true);
    }

    for file in &ctx.objs {
        if !file.base.is_reachable() {
            continue;
        }
        if let ObjectOrigin::LtoInput(input) = file.origin {
            set_resolutions(ctx, file, input);
        } else if file.is_gcc_offload_obj {
            // .gnu.offload_lto_.* sections contain code for peripherals.
            claim_file(file.base.mf.unwrap());
        }
    }

    for mf in plugin::compile() {
        let mut file = ObjectFile::<E>::new(mf, std::path::Path::new(""));
        file.origin = ObjectOrigin::LtoOutput;
        file.base.set_reachable(true);
        file.base.priority = ctx.lto_file_priority;
        ctx.lto_file_priority += 1;
        // ObjectFile::new only reads the symbol table. Record the file's
        // global symbols here; once the plugin returns, do_lto() redoes name
        // resolution, which creates their Symbols and resolves them.
        file.register_global_symbols(&ctx.args, &mut ctx.symbol_bin());
        ctx.objs.push(Box::new(file));
    }
}
