//! The PE/COFF linker driver.

use std::borrow::Cow;
use std::ffi::{OsStr, OsString};

use mold_common::perf::{Timer, Timers};
use mold_common::{error, fatal};

use crate::arch::Target;
use crate::chunks::output_section;
use crate::cmdline::Args;
use crate::coff::{
    IMAGE_FILE_MACHINE_AMD64, IMAGE_FILE_MACHINE_ARM64, IMAGE_FILE_MACHINE_I386,
    IMAGE_FILE_MACHINE_UNKNOWN,
};
use crate::context::Context;
use crate::input_files::InputFile;
use crate::reader::{self, Reader};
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

/// The command line and the inputs whose headers we read to select a target.
pub struct LinkInput {
    args: Args,
    files: Vec<InputFile>,
    reader: Reader,
    timers: Timers,
    all: Timer,
}

pub fn main(argv: &[OsString], link_for_target: impl Fn(&str, LinkInput)) {
    // /lib can appear in a response file. Dispatch before reading LINK
    // and _LINK_, which apply only to the linker.
    let argv = cmdline::expand_args(&argv[1..]);
    if cmdline::has_flag(&argv, b"lib") {
        return mold_lib::run(&argv);
    }
    run(cmdline::parse_args(argv), link_for_target);
}

pub use crate::mingw::{mingw_emulation, mingw_linker};

pub fn main_mingw(
    argv: Vec<Cow<'_, OsStr>>,
    machine: u16,
    link_for_target: impl Fn(&str, LinkInput),
) {
    run(mingw::parse_args(argv, machine), link_for_target);
}

fn run(mut args: Args, link_for_target: impl Fn(&str, LinkInput)) {
    error::checkpoint();
    let timers = if args.perf { Timers::new() } else { Timers::disabled() };
    let all = timers.start("all");
    init(args.thread_count.unwrap_or_else(default_thread_count));

    // Type merging can read large sections directly from the input handles.
    #[cfg(windows)]
    if args.pdb.is_some() && args.repro.is_none() {
        crate::input_files::keep_files_open();
    }
    let mut reader = Reader::default();
    let files = if args.implib_only {
        vec![]
    } else {
        let _t = timers.start("read_input_files");
        reader.read_inputs(&mut args)
    };

    // Only standalone objects determine the target. A library can
    // contain members for several machines, or none that we will use.
    if args.machine == IMAGE_FILE_MACHINE_UNKNOWN {
        args.machine = files
            .iter()
            .filter(|f| f.input.archive.is_none())
            .map(InputFile::machine)
            .find(|&m| m != IMAGE_FILE_MACHINE_UNKNOWN)
            .unwrap_or_else(|| fatal!("cannot infer target machine, specify /machine"));
    }
    let target = match args.machine {
        IMAGE_FILE_MACHINE_I386 => "i386",
        IMAGE_FILE_MACHINE_AMD64 => "x86_64",
        IMAGE_FILE_MACHINE_ARM64 => "arm64",
        m => fatal!("unsupported machine type {m:#x}"),
    };
    link_for_target(target, LinkInput { args, files, reader, timers, all });
}

pub fn link<E: Target>(input: LinkInput) {
    let LinkInput { mut args, files, reader, timers, all } = input;
    if E::MACHINE == IMAGE_FILE_MACHINE_I386 {
        crate::i386::decorate_exports(&mut args.directives.exports, args.mingw);
    }
    let mut ctx = Context::<E>::from_inputs(args, files, timers);
    let args = &ctx.args;
    let image = if args.implib_only {
        let _t = ctx.timer("write_import_library");
        let path = args.implib.as_ref().unwrap();
        repro::start(args, path, std::iter::empty());
        writer::exports(args)
            .write_implib::<E>(path)
            .unwrap_or_else(|err| fatal!("{}: {err}", path.display()));
        None
    } else {
        Some(link_image(&mut ctx, reader))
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
    drop(all);
    if ctx.args.perf {
        ctx.timers.print(&mut std::io::stdout());
    }

    // Freeing each input section and symbol individually can take a
    // substantial fraction of the link time. Leave it to the OS.
    error::exit_after_cleanup(0)
}

fn link_image<E: Target>(ctx: &mut Context<E>, reader: Reader) -> writer::Image {
    E::check_options(&mut ctx.args);
    reader::gather_symbols(ctx, 0);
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
    let sections = output_section::create_output_sections(ctx);
    output_section::assign_addresses(ctx, sections);
    writer::assign_symbol_addresses(ctx);
    error::checkpoint();
    drop(t_before_copy);

    writer::write(ctx)
}
