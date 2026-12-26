//! The PE/COFF linker driver.

use std::borrow::Cow;
use std::ffi::{OsStr, OsString};

use mold_common::{error, fatal};

use crate::arch::Target;
use crate::chunks::{output_section, reloc};
use crate::cmdline::Args;
use crate::context::Context;
use crate::reader::Reader;
use crate::{cmdline, gc_sections, icf, mingw, mold_lib, passes, repro, writer};

pub(crate) fn default_thread_count() -> usize {
    // As in ELF, limit the default to 32 threads.
    std::thread::available_parallelism().map_or(1, |n| n.get()).min(32)
}

pub(crate) fn init(threads: usize) {
    mold_common::subprocess::install_signal_handler();
    error::install_panic_hook();
    mold_common::jobs::acquire_global_lock();

    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .use_current_thread()
        .build_global()
        .unwrap_or_else(|err| fatal!("failed to build thread pool: {err}"));
}

pub fn link<E: Target>(argv: &[OsString]) {
    // /lib can appear in a response file. Dispatch before reading LINK
    // and _LINK_, which apply only to the linker.
    let argv = cmdline::expand_args(&argv[1..]);
    if cmdline::has_flag(&argv, b"lib") {
        return mold_lib::run(&argv);
    }
    run::<E>(cmdline::parse_args(argv));
}

pub fn link_mingw<E: Target>(argv: Vec<Cow<'_, OsStr>>) {
    run::<E>(mingw::parse_args(argv));
}

fn run<E: Target>(args: Args) {
    error::checkpoint();
    let mut ctx = Context::<E>::new(args);
    let t_all = ctx.timer("all");
    let args = &ctx.args;
    init(args.thread_count.unwrap_or_else(default_thread_count));

    let image = if args.implib_only {
        let _t = ctx.timer("write_import_library");
        let path = args.implib.as_ref().unwrap();
        repro::start(args, path, std::iter::empty());
        writer::exports(args)
            .write_implib(path)
            .unwrap_or_else(|err| fatal!("{}: {err}", path.display()));
        None
    } else {
        Some(link_image(&mut ctx))
    };
    // Type server PDBs are opened while writing the output PDB.
    repro::flush();
    error::checkpoint();

    // Unmapping a large PDB can take hundreds of milliseconds on
    // Windows. The outputs no longer need the input file contents.
    rayon::join(
        || {
            if let Some(image) = image {
                image.close(&ctx);
            }
            mold_common::jobs::release_global_lock();
        },
        || {
            let _t = ctx.timer("drop_mappings");
            mold_common::mapped_file::drop_mappings();
        },
    );
    drop(t_all);
    if ctx.args.perf {
        ctx.timers.print(&mut std::io::stdout());
    }

    // Freeing each input section and symbol individually can take a
    // substantial fraction of the link time. Leave it to the OS.
    error::exit_after_cleanup(0)
}

fn link_image<E: Target>(ctx: &mut Context<E>) -> writer::Image {
    // /repro already reads every page of the inputs into the archive.
    #[cfg(windows)]
    if ctx.args.pdb.is_some() && ctx.args.repro.is_none() {
        crate::input_files::keep_files_open();
    }
    let mut reader = Reader::default();
    reader.read_inputs(ctx);

    let t_before_copy = ctx.timer("before_copy");

    // Discard unselected archive members and duplicate COMDATs before
    // following relocations. Only the remaining sections can keep other
    // sections alive or participate in identical code folding.
    passes::resolve_symbols(ctx, reader);
    passes::convert_common_symbols(ctx);
    // Automatic exports include common symbols and act as GC roots.
    if ctx.args.mingw {
        mingw::prepare_exports(ctx);
    }
    gc_sections::gc_sections(ctx);
    if ctx.args.icf {
        icf::fold_identical_sections(ctx);
    }
    if ctx.args.stats {
        passes::show_stats(ctx);
    }

    writer::create_synthetic_sections(ctx);
    // Imports and the guard tables are the last users of the per-file
    // globals. Live objects still need their symbol IDs for relocations.
    ctx.symbols.release_input_symbols(&mut ctx.files);
    output_section::create_output_sections(ctx);
    output_section::assign_addresses(ctx);
    writer::assign_symbol_addresses(ctx);
    ctx.relocs = reloc::collect(ctx);
    output_section::add_relocs(ctx);
    error::checkpoint();
    drop(t_before_copy);

    writer::write(ctx)
}
