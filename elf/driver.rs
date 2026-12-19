//! The linker driver: runs the passes in order.

use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::ops::Range;
use std::sync::Arc;

use mold_common::output_file::{OutputFile, split_ranges};
use mold_common::parallel::Background;
use mold_common::{error, fatal};
use rayon::prelude::*;

use crate::arch::{Family, Target};
use crate::chunks::{self, ChunkId};
use crate::cmdline::{self, Args, TargetTraits};
use crate::context::Context;
use crate::elf::*;
use crate::passes;

/// The fully expanded command line, shared with the parts of the linker
/// that report it.
pub type Cmdline = Arc<[Cow<'static, OsStr>]>;

/// Runs the linker with the given command line. A link that fails exits
/// in the middle (see mold_common::error::checkpoint).
///
/// `initial_target` is an enabled target used for the initial argument
/// parsing. `link_for_target` links for a named target, or returns the
/// target the inputs are actually for; the executable provides both, as
/// the targets are instantiated in crates of their own.
pub fn main(
    argv: Vec<OsString>,
    initial_target: &str,
    link_for_target: impl Fn(&str, Cmdline) -> Option<&'static str>,
) {
    // A parent's transparent huge page disable flag is inherited. Restore
    // the system's default policy so large links can use huge pages.
    #[cfg(any(target_os = "android", target_os = "linux"))]
    unsafe {
        // SAFETY: this changes only the current process's THP setting.
        libc::prctl(libc::PR_SET_THP_DISABLE, 0, 0, 0, 0);
    }

    // Process -run option first. process_run_subcommand() does not return.
    if argv.get(1).is_some_and(|a| a == "-run" || a == "--run") {
        crate::run::process_run_subcommand(&argv);
    }

    // parse_args() may chdir(2) for -C. If we end up starting over for
    // another target in the loop below, we need to re-enter from the
    // original directory so that relative paths still resolve.
    let orig_cwd = std::env::current_dir().ok();

    // Expand response files
    let cmdline: Arc<[_]> = mold_common::response_file::expand_response_files(argv, false).into();

    // Parse with an enabled target's defaults; if the target turns out to
    // be different, start over with the right one.
    let mut target = initial_target;
    loop {
        if let Some(cwd) = &orig_cwd {
            let _ = std::env::set_current_dir(cwd);
        }
        match link_for_target(target, Arc::clone(&cmdline)) {
            Some(actual) => target = actual,
            None => return,
        }
    }
}

fn target_traits<E: Target>() -> TargetTraits {
    TargetTraits { name: E::NAME, is_rela: E::IS_RELA, family: E::FAMILY, page_size: E::PAGE_SIZE }
}

fn thread_count(args: &Args) -> usize {
    // mold doesn't scale well with too many threads, so limit it to 32.
    args.thread_count
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()).min(32))
}

/// Links for the target `E`, or returns the target the inputs are
/// actually for.
pub fn link<E: Target>(cmdline: Cmdline) -> Option<&'static str> {
    let parsed = cmdline::parse_args(&target_traits::<E>(), &cmdline);
    let cmdline::ParsedArgs { args, jobs, .. } = parsed;
    let mut ctx = Context::<E>::new(args, cmdline);

    // If no -m option is given, deduce it from input files.
    if ctx.args.emulation.is_empty() {
        ctx.args.emulation = crate::reader::detect_machine_type(&ctx, &jobs);
    }

    // Redo if -m does not match our speculation.
    if ctx.args.emulation != E::NAME {
        return Some(ctx.args.emulation);
    }

    let t_all = ctx.timer("all");
    mold_common::subprocess::install_signal_handler();
    error::install_panic_hook();

    // Fork a subprocess unless --no-fork is given.
    if ctx.args.fork {
        mold_common::subprocess::fork_child();
    }

    mold_common::jobs::acquire_global_lock();

    let threads = thread_count(&ctx.args);
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .use_current_thread()
        .build_global()
        .unwrap_or_else(|err| fatal!("failed to build linker thread pool: {err}"));

    // Handle --wrap options if any.
    for name in &ctx.args.wrap {
        let id = ctx.symbols.get_or_intern(name);
        ctx.symbols[id].set_wrapped(true);
    }
    // Handle --retain-symbols-file options if any.
    if let Some(names) = &ctx.args.retain_symbols_file {
        for name in names {
            let id = ctx.symbols.get_or_intern(name);
            ctx.symbols[id].set_retained(true);
        }
    }
    for name in &ctx.args.trace_symbol {
        let id = ctx.symbols.get_or_intern(name);
        ctx.symbols[id].set_traced(true);
    }

    // Version scripts and dynamic lists given on the command line.
    for path in std::mem::take(&mut ctx.args.version_scripts) {
        let chroot = &ctx.args.chroot;
        let mf = mold_common::mapped_file::open_file(chroot, &path).or_else(|| {
            ctx.args.library_paths.iter().find_map(|dir| {
                let name = path.strip_prefix("/").unwrap_or(&path);
                mold_common::mapped_file::open_file(chroot, dir.join(name))
            })
        });
        let Some(mf) = mf else {
            fatal!("--version-script: file not found: {}", path.display());
        };
        let mut rctx = cmdline::ReaderContext::default();
        crate::linker_script::Script::new(&mut ctx, &mut rctx, mf).parse_version_script();
    }
    for source in std::mem::take(&mut ctx.args.dynamic_list) {
        match source {
            cmdline::DynamicListSource::File(mf) => {
                let patterns = crate::linker_script::parse_dynamic_list(&mut ctx, mf);
                ctx.dynamic_list_patterns.extend(patterns);
            }
            cmdline::DynamicListSource::Pattern(pattern) => {
                ctx.dynamic_list_patterns.push(crate::linker_script::DynamicPattern {
                    pattern: mold_common::mem::leak_bytes(pattern),
                    source: std::path::Path::new("<command line>"),
                    is_cpp: false,
                });
            }
        }
    }

    // Parse input files
    crate::reader::read_input_files(&mut ctx, jobs);

    // FileList retains discarded DSOs in its backing pool, keeping symbol
    // slots recorded during parsing valid until gather_symbols().
    ctx.dsos.retain(|file| ctx.dso_sonames.insert(file.soname));

    // Handle -repro
    if ctx.args.repro {
        passes::write_repro_file(&ctx);
    }

    let mut t_before_copy = ctx.timer("before_copy");

    // Apply -exclude-libs
    passes::apply_exclude_libs(&mut ctx);

    // Create a dummy file containing linker-synthesized symbols.
    if !ctx.args.relocatable || !ctx.args.defsyms.is_empty() {
        let t = ctx.timer("create_internal_file");
        passes::create_internal_file(&mut ctx);
        drop(t);
    }

    // Resolve symbols by choosing the most appropriate file for each
    // symbol. This pass also removes redundant comdat sections (e.g.
    // duplicate inline functions).
    passes::resolve_symbols(&mut ctx);

    // If there's an object file compiled with -flto, do link-time
    // optimization.
    if passes::has_lto_obj(&ctx) {
        passes::do_lto(&mut ctx);
    }

    // Now that we know which object files are to be included in the
    // final output, we can remove unnecessary files.
    let t = ctx.timer("remove_unreachable_files");
    passes::remove_unreachable_files(&mut ctx);
    drop(t);

    // Computing e_flags also checks ABI compatibility, even when
    // --oformat=binary suppresses the ELF header.
    ctx.e_flags = E::eflags(&ctx);
    if E::FAMILY == Family::Arm32 {
        passes::check_arm_vfp_args(&ctx);
    }

    // Building .gdb_index is split into three stages because the required data
    // becomes available at different points in the link. Compilation units and
    // public names depend only on input sections, so read them now in a
    // background task while foreground passes continue.
    let gdb_input_job = if ctx.args.gdb_index && !ctx.args.relocatable {
        let timer = t_before_copy.handle();
        let inputs = crate::gdb_index::prepare_inputs(&mut ctx);
        Some(Background::spawn(".gdb_index input", move || {
            let timer = timer.child("read_gdb_index_inputs");
            crate::gdb_index::read_inputs::<E>(timer, inputs)
        }))
    } else {
        None
    };

    // Parse .eh_frame section contents.
    passes::parse_eh_frame_sections(&mut ctx);

    // Parse .sframe section contents.
    passes::parse_sframe_sections(&mut ctx);

    // Split mergeable section contents into section fragments.
    passes::create_merged_sections(&mut ctx);

    // Handle --relocatable. Since the linker's behavior is quite different
    // from the normal one when the option is given, the logic is implemented
    // in a separate file.
    if ctx.args.relocatable {
        crate::relocatable::combine_objects(&mut ctx);
        return None;
    }

    // Create .bss sections for common symbols.
    passes::convert_common_symbols(&mut ctx);

    // Define symbols PROVIDE'd by linker scripts.
    passes::add_provided_symbols(&mut ctx);

    // Apply version scripts.
    passes::apply_version_script(&mut ctx);

    // Set is_imported and is_exported bits for each symbol.
    passes::compute_import_export(&mut ctx);

    // Make sure that there's no duplicate symbol
    if !ctx.args.allow_multiple_definition {
        passes::check_duplicate_symbols(&ctx);
    }
    // Handle --zero-to-bss, which converts data sections containing only
    // zeros into BSS.
    if ctx.args.zero_to_bss {
        let t = ctx.timer("convert_zero_to_bss");
        passes::convert_zero_to_bss(&mut ctx);
        drop(t);
    }
    // Set "address-taken" bits for input sections.
    if ctx.args.icf {
        let t = ctx.timer("compute_address_significance");
        passes::compute_address_significance(&ctx);
        drop(t);
    }
    // Handle PPC64-specific .opd sections.
    E::rewrite_input_sections(&mut ctx);

    // Garbage-collect unreachable sections.
    if ctx.args.gc_sections {
        crate::gc_sections::gc_sections(&mut ctx);
    }
    // Merge identical read-only sections.
    if ctx.args.icf {
        crate::icf::icf_sections(&mut ctx);
    }

    // Create linker-synthesized sections such as .got or .plt.
    let t = ctx.timer("create_synthetic_sections");
    passes::create_synthetic_sections(&mut ctx);
    drop(t);

    // Handle --no-allow-shlib-undefined
    if !ctx.args.allow_shlib_undefined {
        passes::check_shlib_undefined(&ctx);
    }

    // Now that no pass needs the DSOs other DSOs refer to, drop the
    // --as-needed DSOs that the output does not need.
    passes::remove_unneeded_dsos(&mut ctx);

    // Only the DSOs we keep contribute to .gnu.attributes.
    chunks::gnu_attributes::create(&mut ctx);

    // Warn if symbols with different types are defined under the same name.
    passes::check_symbol_types(&ctx);

    // Bin input sections into output sections.
    passes::create_output_sections(&mut ctx);

    // Convert an .ARM.exidx to a synthetic section.
    if E::FAMILY == Family::Arm32 {
        chunks::arm_exidx::create(&mut ctx);
    }

    // Handle --section-align options.
    if !ctx.args.section_align.is_empty() {
        passes::apply_section_align(&mut ctx);
    }
    // Add synthetic symbols such as __ehdr_start or __end.
    let t = ctx.timer("add_synthetic_symbols");
    passes::add_synthetic_symbols(&mut ctx);
    drop(t);

    // Beyond this point, no new files will be added to ctx.objs
    // or ctx.dsos.

    // Handle `-z cet-report`.
    if ctx.args.z_cet_report != cmdline::ReportKind::None {
        passes::check_cet_errors(&ctx);
    }
    // Handle `-z bti-report`, `-z gcs-report` and `-z gcs-report-dynamic`.
    if E::FAMILY == Family::Arm64
        && (ctx.args.z_bti_report != cmdline::ReportKind::None
            || ctx.args.z_gcs_report != cmdline::ReportKind::None
            || ctx.args.z_gcs_report_dynamic != cmdline::ReportKind::None)
    {
        passes::check_arm64_feature_errors(&ctx);
    }
    // Handle `-z execstack-if-needed`.
    if ctx.args.z_execstack_if_needed && ctx.objs.iter().any(|f| f.needs_executable_stack) {
        ctx.args.z_execstack = true;
    }
    // Merge .note.gnu.property contents of input files.
    if ctx.note_property.is_some() {
        chunks::note_property::construct(&mut ctx);
    }

    // If we are linking a .so file, remaining undefined symbols do
    // not cause a linker error. Instead, they are treated as if they
    // were imported symbols.
    //
    // If we are linking an executable, weak undefs are converted to
    // weakly imported symbols so that they'll have another chance to be
    // resolved.
    passes::claim_unresolved_symbols(&mut ctx);

    // Beyond this point, no new symbols will be added to the result.

    // Handle --print-dependencies
    if ctx.args.print_dependencies {
        passes::print_dependencies(&ctx);
    }
    // Handle --require-defined
    for name in &ctx.args.require_defined {
        let id = ctx.symbols.get_or_intern(name);
        if ctx.symbols[id].file().is_none() {
            error!("--require-defined: undefined symbol: {}", ctx.symbols[id]);
        }
    }

    // .init_array and .fini_array contents have to be sorted by
    // a special rule. Sort them.
    passes::sort_init_fini(&mut ctx);

    // Likewise, .ctors and .dtors have to be sorted. They are rare
    // because they are superseded by .init_array/.fini_array, though.
    passes::sort_ctor_dtor(&mut ctx);

    // If .ctors/.dtors are to be placed in .init_array/.fini_array,
    // we need to reverse their contents.
    passes::fixup_ctors_in_init_array(&mut ctx);

    // Handle --shuffle-sections
    if ctx.args.shuffle_sections != cmdline::ShuffleSections::None {
        passes::shuffle_sections(&mut ctx);
    }
    // Copy strings referred to by .dynamic to .dynstr.
    let t = ctx.timer("add_dynamic_strings");
    passes::add_dynamic_strings(&mut ctx);
    drop(t);
    E::scan_symbols(&mut ctx);

    // Scan relocations to find symbols that need entries in .got, .plt,
    // .got.plt, .dynsym, .dynstr, etc.
    passes::scan_relocations(&mut ctx);

    // Now that we know all exported symbols, make sure that no versioned
    // name is defined twice.
    passes::check_symbol_version_conflicts(&ctx);

    // Sort sections by section attributes so that we'll have to
    // create as few segments as possible.
    let t = ctx.timer("sort_output_sections");
    passes::sort_output_sections(&mut ctx);
    drop(t);

    // Handle --separate-debug-file.
    if ctx.gnu_debuglink.is_some() {
        passes::separate_debug_sections(&mut ctx);
    }
    // Compute sizes of output sections while assigning offsets
    // within an output section to input sections.
    passes::compute_section_sizes(&mut ctx);

    // RELR is encoded independently for each output chunk using offsets
    // relative to that chunk.
    if ctx.args.pack_dyn_relocs_relr {
        chunks::reldyn::construct_relr(&mut ctx);
    }
    // Reserve space for dynamic symbol strings in .dynstr and sort
    // .dynsym contents if necessary. Beyond this point, no symbol will
    // be added to .dynsym.
    passes::sort_dynsyms(&mut ctx);
    // sort_debug_info_sections may uncompress the .debug_info sections
    // that the .gdb_index reader reads.
    if let Some(job) = gdb_input_job {
        ctx.gdb_index_data = Some(job.join());
    }
    // Sort .debug_info contents so that DWARF32 debug info precedes that of
    // DWARF64. This is to mitigate the possibility of a relocation overflow.
    passes::sort_debug_info_sections(&mut ctx);

    // Group the inputs we cannot compact at the start of each debug
    // section. compact::run needs final symbol addresses and runs later.
    let debug = if ctx.args.compact_debug { crate::compact::prepare(&mut ctx) } else { None };

    // Type vectors identify compilation units by their order in the output
    // .debug_info section. That order is now fixed, so build the table while the
    // remaining layout passes continue. This stage stops scaling after about 12
    // workers, so limit its concurrency to avoid competing with foreground work.
    let gdb_table_workers = (threads * 3 / 8).clamp(1, 12);
    let mut gdb_table_job = if ctx.gdb_index.is_some() && ctx.gnu_debuglink.is_none() {
        let timer = t_all.handle();
        let mut data = ctx.gdb_index_data.take().expect("missing .gdb_index input data");
        crate::gdb_index::prepare_tables(&ctx, &mut data);
        Some(Background::spawn(".gdb_index table", move || {
            let timer = timer.child("build_gdb_index_tables");
            crate::gdb_index::build_tables(timer, data, gdb_table_workers)
        }))
    } else {
        None
    };

    // Print reports about undefined symbols, if needed.
    if ctx.args.unresolved_symbols == cmdline::UnresolvedKind::Error {
        passes::report_undef_errors(&ctx);
    }

    // Fill .gnu.version_d section contents.
    if ctx.verdef.is_some() {
        chunks::verdef::construct(&mut ctx);
    }
    // Fill .gnu.version_r section contents.
    chunks::verneed::construct(&mut ctx);

    // .eh_frame is a special section from the linker's point of view,
    // as its contents are parsed and reconstructed by the linker,
    // unlike other sections that are regarded as opaque bytes.
    // Here, we construct output .eh_frame contents.
    chunks::eh_frame::construct(&mut ctx);

    // .sframe is likewise parsed and reconstructed by the linker. Build
    // the merged, PC-sorted output .sframe.
    chunks::sframe::construct(&mut ctx);

    // If --emit-relocs is given, we'll copy relocation sections from input
    // files to an output file.
    if ctx.args.emit_relocs {
        passes::create_reloc_sections(&mut ctx);
    }
    // Compute .symtab and .strtab sizes for each file.
    if !ctx.args.strip_all {
        passes::create_output_symtab(&mut ctx);
    }
    // Compute the section header values for all sections.
    let t = ctx.timer("compute_section_headers");
    passes::compute_section_headers(&mut ctx);
    drop(t);

    // Assign offsets to output sections
    let mut filesize = passes::set_osec_offsets(&mut ctx);

    // On RISC-V, branches are encoded using multiple instructions so
    // that they can jump to anywhere in ±2 GiB by default. They may
    // be replaced with shorter instruction sequences if destinations
    // are close enough. Do this optimization.
    if E::IS_RISCV || E::IS_LOONGARCH {
        crate::shrink_sections::shrink_sections(&mut ctx);
        filesize = passes::set_osec_offsets(&mut ctx);
    }

    // We've created range extension thunks with the pessimistic assumption
    // that all out-of-section references are out of range. Now that we know
    // the addresses of all sections, we can eliminate unnecessary thunks.
    if E::NEEDS_THUNK {
        crate::thunks::remove_redundant_thunks(&mut ctx);
        filesize = passes::set_osec_offsets(&mut ctx);
    }
    if ctx.arm_exidx.is_some() {
        chunks::arm_exidx::remove_duplicate_entries(&mut ctx);
        filesize = passes::set_osec_offsets(&mut ctx);
    }

    // At this point, memory layout is fixed.

    // Assign actual addresses to linker-synthesized symbols.
    let t = ctx.timer("fix_synthetic_symbols");
    passes::fix_synthetic_symbols(&mut ctx);
    drop(t);
    chunks::sframe::sort(&mut ctx);

    // Beyond this point, you can assume that symbol addresses, including
    // their GOT or PLT addresses, have correct final values.

    // Re-encode the relocated DWARF before any optional compression.
    // Only non-allocated sections change size, so we can update file
    // offsets without invalidating the symbol addresses we just used.
    let compacted = debug.and_then(|mut s| crate::compact::run(&mut ctx, &mut s));
    if compacted.is_some() {
        filesize = passes::set_osec_offsets(&mut ctx);
    }

    // If --compress-debug-sections is given, compress .debug_* sections
    // using zlib or zstd.
    if ctx.args.compress_debug_sections != crate::cmdline::DebugCompression::None {
        passes::compress_debug_sections(&mut ctx);
        filesize = passes::set_osec_offsets(&mut ctx);
    }
    // Gather thunk addresses and attach them to their symbols.
    if E::NEEDS_THUNK {
        crate::thunks::gather_thunk_addresses(&mut ctx);
    }
    // Re-finalize layout. fix_synthetic_symbols above may have changed
    // addends for dynamic relocations referencing synthetic symbols, which
    // can change the encoded size of .rela.dyn under --pack-dyn-relocs=android
    // because Android's packed format encodes addends in variable-length
    // SLEB128. Other modes, including ordinary RELR, encode nothing whose
    // size depends on addends, so they do not need this pass.
    if ctx.args.pack_dyn_relocs_android {
        filesize = passes::set_osec_offsets(&mut ctx);
    }

    // At this point, both memory and file layouts are fixed.
    passes::check_section_overlaps(&ctx);
    passes::check_rwx_segments(&ctx);
    error::checkpoint();

    let t = ctx.timer("update_reldyn");
    chunks::reldyn::update_shdr(&mut ctx);
    drop(t);
    t_before_copy.stop();

    // Create an output file.
    let t_open = ctx.timer("open_file");
    let mut output = open_output_file(&ctx.args, filesize, 0o777, ctx.args.overwrite_output_file);
    drop(t_open);
    {
        let mut t_copy = ctx.timer("copy");
        let buf = output.buf();

        // Copy input sections to the output file and apply relocations.
        copy_chunks(&ctx, buf);

        E::finish_output(&ctx, buf);

        if ctx.args.z_rewrite_endbr {
            passes::rewrite_endbr(&ctx, buf);
        }

        // The dynamic linker works better with a sorted .rela.dyn section,
        // so we sort it. Sorting counts the relative relocations, whose
        // number .dynamic contains, so we write .dynamic again.
        let reldyn = ctx.reldyn.hdr.shdr;
        if ctx.chunks.contains(&ChunkId::RelDyn) && reldyn.sh_size.get() != 0 {
            let start = reldyn.sh_offset.get() as usize;
            let end = (reldyn.sh_offset.get() + reldyn.sh_size.get()) as usize;
            ctx.reldyn.num_relative = chunks::reldyn::sort(&ctx, &mut buf[start..end]);

            if let Some(dynamic) = &ctx.dynamic {
                let start = dynamic.shdr.sh_offset.get() as usize;
                let end = start + dynamic.shdr.sh_size.get() as usize;
                chunks::dynamic::copy_buf(&ctx, &mut buf[start..end]);
            }
        }

        // The final stage reads address ranges, which requires relocated debug
        // sections. We have applied the relocations now, so finish the index.
        if ctx.gdb_index.is_some() && ctx.gnu_debuglink.is_none() {
            if let Some(job) = gdb_table_job.take() {
                let mut data = job.join();
                // The background job used the original CU offsets. The CU
                // numbers it put in the name table are still valid.
                if let Some(offsets) = compacted {
                    crate::gdb_index::update_offsets(&mut data, &offsets);
                }
                ctx.gdb_index_data = Some(data);
            }
            crate::gdb_index::write(&mut ctx, &mut output);
        }

        // The .note.gnu.build-id section contains a cryptographic hash of the
        // entire output file. Now that we have written everything except the
        // build ID, we can compute it.
        passes::write_build_id(&mut ctx, &mut output);
        if ctx.gnu_debuglink.is_some() {
            passes::write_gnu_debuglink(&mut ctx, output.buf());
        }
        t_copy.stop();
    }
    error::checkpoint();

    // Close the output file. This is the end of the linker's main job.
    let t_close = ctx.timer("close_file");
    output.close();
    drop(t_close);

    // Handle --dependency-file
    if !ctx.args.dependency_file.as_os_str().is_empty() {
        passes::write_dependency_file(&ctx);
    }
    if !ctx.args.plugin.as_os_str().is_empty() {
        crate::lto::cleanup();
    }
    drop(t_all);

    if let Some(output) = &ctx.args.map {
        crate::mapfile::print_map(&ctx, output);
    }
    if ctx.gnu_debuglink.is_some() {
        passes::write_separate_debug_file(&mut ctx);
    }
    // Show stats numbers
    if ctx.args.stats {
        passes::show_stats(&ctx);
    }
    if ctx.args.perf {
        ctx.timers.print(&mut std::io::stdout());
    }

    let _ = std::io::Write::flush(&mut std::io::stdout());
    let _ = std::io::Write::flush(&mut std::io::stderr());
    mold_common::subprocess::notify_parent();
    mold_common::jobs::release_global_lock();

    // Dropping page table entries here in parallel makes process exit
    // faster, as the kernel otherwise reclaims them in a single thread
    // on exit. File contents stay in the page cache.
    mold_common::mapped_file::drop_mappings();

    if ctx.args.quick_exit {
        error::exit_after_cleanup(0);
    }
    error::checkpoint();
    None
}

/// Opens the output file that the command line names.
pub(crate) fn open_output_file(
    args: &Args,
    size: u64,
    perm: u32,
    overwrite_in_place: bool,
) -> OutputFile {
    let path = mold_common::mapped_file::apply_chroot(&args.chroot, &args.output);
    let mut output = OutputFile::open(&path, size, perm, overwrite_in_place, args.mmap_output_file);
    if let Some(filler) = args.filler {
        output.buf().fill(filler);
    }
    output
}

fn file_range<E: Target>(ctx: &Context<E>, id: ChunkId) -> Range<u64> {
    let hdr = ctx.chunk_header(id);
    let size = if hdr.shdr.sh_type.get() == SHT_NOBITS { 0 } else { hdr.shdr.sh_size.get() };
    let offset = hdr.shdr.sh_offset.get();
    offset..offset + size
}

/// A chunk together with the other chunks whose bytes it writes.
struct Task {
    chunk: ChunkId,
    extra: [Option<ChunkId>; 2],
}

// Copy chunks to an output file
//
// Each chunk owns its own byte range, and a few also write into another
// chunk's range (`.eh_frame` fills the `.eh_frame_hdr` table, `.symtab`
// writes `.strtab`, and relocation sections may patch addends into their
// target sections). The buffer is split into the disjoint ranges each
// task needs so that all tasks can run in parallel safely.
pub(crate) fn copy_chunks<E: Target>(ctx: &Context<E>, buf: &mut [u8]) {
    let t = ctx.timer("copy_chunks");

    let mut first: Vec<Task> = Vec::new();
    let mut last: Vec<Task> = Vec::new();
    let is_reloc_sec = |id: ChunkId| {
        let ty = ctx.chunk_header(id).shdr.sh_type.get();
        matches!(id, ChunkId::Reloc(_) | ChunkId::EhFrameReloc | ChunkId::SFrameReloc)
            || ty == SHT_REL
            || (E::FAMILY == Family::Sh4 && ty == SHT_RELA)
    };

    for &id in &ctx.chunks {
        match id {
            ChunkId::EhFrameHdr | ChunkId::Strtab | ChunkId::SymtabShndx => {}
            ChunkId::EhFrame => {
                let extra = [ctx.eh_frame_hdr.as_ref().map(|_| ChunkId::EhFrameHdr), None];
                first.push(Task { chunk: id, extra });
            }
            ChunkId::Symtab => {
                let extra = [
                    Some(ChunkId::Strtab),
                    ctx.symtab_shndx.as_ref().map(|_| ChunkId::SymtabShndx),
                ];
                first.push(Task { chunk: id, extra });
            }
            ChunkId::Reloc(i) => {
                let osec = ctx.reloc_sections[i as usize].output_section;
                last.push(Task { chunk: id, extra: [Some(ChunkId::Output(osec)), None] });
            }
            ChunkId::EhFrameReloc => {
                last.push(Task { chunk: id, extra: [Some(ChunkId::EhFrame), None] })
            }
            _ if is_reloc_sec(id) => last.push(Task { chunk: id, extra: [None; 2] }),
            _ => first.push(Task { chunk: id, extra: [None; 2] }),
        }
    }

    // For --relocatable and --emit-relocs, we want to copy non-relocation
    // sections first, for two reasons. First, REL-type relocation sections (as
    // opposed to RELA-type) store relocation addends in target sections, so the
    // targets must be written first. Second, relaxation may retype an emitted
    // relocation in place while applying relocations (e.g. AArch64 GOT/TLS
    // relaxations), and RelocSection has to observe the updated type, so it
    // must run after the target sections.
    //
    // We also do that for SH4 because, although SH4 uses RELA, we always
    // need to write addends to relocated places for it.
    run_tasks(ctx, buf, &first, &t);
    run_tasks(ctx, buf, &last, &t);

    // Undefined symbols in SHF_ALLOC sections are found by scan_relocations(),
    // but those in non-SHF_ALLOC sections cannot be found until we copy section
    // contents. So we need to call this function again to report possible
    // undefined errors.
    passes::report_undef_errors(ctx);

    // Zero-clear padding between chunks
    let mut ranges: Vec<Range<u64>> =
        ctx.chunks.iter().map(|&id| file_range(ctx, id)).filter(|r| !r.is_empty()).collect();
    ranges.sort_by_key(|r| r.start);
    let mut pos = 0usize;
    for r in ranges {
        let start = r.start as usize;
        if start > pos {
            buf[pos..start].fill(0);
        }
        pos = pos.max(r.end as usize);
    }
    buf[pos..].fill(0);
}

fn run_tasks<E: Target>(
    ctx: &Context<E>,
    buf: &mut [u8],
    tasks: &[Task],
    timer: &mold_common::perf::Timer,
) {
    let ranges: Vec<_> = tasks
        .iter()
        .flat_map(|task| {
            std::iter::once(task.chunk)
                .chain(task.extra.iter().flatten().copied())
                .map(|id| file_range(ctx, id))
        })
        .collect();
    let mut slices = split_ranges(buf, &ranges).into_iter();
    let work: Vec<_> = tasks
        .iter()
        .map(|task| {
            let own = slices.next().unwrap();
            let extra = task.extra.map(|id| id.map(|_| slices.next().unwrap()));
            (task, own, extra)
        })
        .collect();

    work.into_par_iter().for_each(|(task, own, [extra1, extra2])| {
        let name = ctx.chunk_header(task.chunk).name;
        let name = if name.is_empty() { bstr::BStr::new("(header)") } else { name };
        let _t = timer.child(name);
        match task.chunk {
            ChunkId::EhFrame => chunks::eh_frame::copy_buf(ctx, own, extra1),
            ChunkId::Symtab => {
                let strtab = extra1.unwrap();
                chunks::symtab::copy_buf(ctx, own, strtab, extra2);
            }
            ChunkId::Reloc(i) => chunks::reloc::copy_buf(ctx, i, own, extra1),
            ChunkId::EhFrameReloc => chunks::eh_frame_reloc::copy_buf(ctx, own, extra1),
            id => chunks::copy_buf(ctx, id, own),
        }
    });

    // Write the header of .eh_frame_hdr, whose table .eh_frame wrote.
    if tasks.iter().any(|t| t.chunk == ChunkId::EhFrame) && ctx.eh_frame_hdr.is_some() {
        let r = file_range(ctx, ChunkId::EhFrameHdr);
        chunks::eh_frame_hdr::write_header(ctx, &mut buf[r.start as usize..r.end as usize]);
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;

    // Finished ELF files should have no filler left. Check initialization
    // here so the end-to-end filler test cannot pass by ignoring the flag.
    #[test]
    fn fills_output_file() {
        let path = std::env::temp_dir().join(format!("mold-filler-{}", std::process::id()));
        for output in [PathBuf::from("-"), path.clone()] {
            for filler in [0xfe, 0x00] {
                let args =
                    Args { output: output.clone(), filler: Some(filler), ..Default::default() };
                let mut file = open_output_file(&args, 8192, 0o600, true);
                assert!(file.buf().iter().all(|&byte| byte == filler));
                if output != Path::new("-") {
                    file.close();
                }
            }
        }
        std::fs::remove_file(path).unwrap();
    }
}
