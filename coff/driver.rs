//! The PE/COFF linker driver.

use std::ffi::OsString;

use mold_common::{error, fatal};

use crate::arch::Target;
use crate::cmdline::OutputKind;
use crate::context::Context;
use crate::{archive, cmdline, gc_sections, icf, passes, writer};

pub fn link<E: Target>(argv: Vec<OsString>) {
    let args = cmdline::parse_args(&argv);
    mold_common::subprocess::install_signal_handler();
    error::install_panic_hook();

    // A .def file on its own describes an import library. This is enough
    // to link a client even before we have the objects that define the DLL.
    if args.output_kind == OutputKind::ImportLibrary {
        let path = args.implib.as_ref().unwrap();
        writer::exports(&args)
            .write_implib(path)
            .unwrap_or_else(|err| fatal!("{}: {err}", path.display()));
        return;
    }

    // Build systems often start many librarians in parallel, each
    // making a thin archive of just a handful of object files.
    let threads = match args.output_kind {
        OutputKind::Archive { thin: true } => args.thread_count.min(args.inputs.len().max(1)),
        _ => args.thread_count,
    };
    mold_common::jobs::acquire_global_lock();
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .use_current_thread()
        .build_global()
        .unwrap_or_else(|err| fatal!("failed to build linker thread pool: {err}"));

    if let OutputKind::Archive { thin } = args.output_kind {
        archive::write(&args, thin).unwrap_or_else(|e| fatal!("{e}"));
        return;
    }

    let mut ctx = Context::<E>::new(args);
    let total = ctx.timers.start("all");

    // Discard unselected archive members and duplicate COMDATs before
    // following relocations. Only the remaining sections can keep other
    // sections alive or participate in identical code folding.
    passes::resolve_symbols(&mut ctx);
    gc_sections::gc_sections(&ctx);
    if ctx.args.icf {
        icf::fold_identical_sections(&mut ctx);
    }
    if ctx.args.stats {
        passes::show_stats(&ctx);
    }
    writer::write(&mut ctx);
    error::checkpoint();

    {
        let _t = ctx.timers.start("drop_mappings");
        mold_common::mapped_file::drop_mappings();
    }
    drop(total);
    if ctx.args.perf {
        ctx.timers.print(&mut std::io::stdout());
    }

    // Freeing each input section and symbol individually can take a
    // substantial fraction of the link time. Leave it to the OS.
    std::process::exit(0)
}
