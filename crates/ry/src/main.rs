use {
    clap::Parser,
    loader::package_cache_path,
    ry::{
        cli::{self, CommandError, Outcome},
        command_line::{Cli, Command, Debug, Keybindings, Migrate, Mode, Runtime, resolve_runtime},
        config::Config,
        debug_adapter, executable, load,
        preflight::{self, ConsoleFilter, Erase, Preflight, Verdict},
        repl_completer::AnalysisCompleter,
        server,
        stats::analysis_stats,
    },
    std::{
        env,
        ffi::c_int,
        fs,
        num::NonZero,
        path::{Path, PathBuf},
        process::ExitCode,
        sync::{Mutex, OnceLock, PoisonError},
        thread::{self, JoinHandle},
    },
    tracing_subscriber::prelude::*,
};

#[cfg(feature = "mimalloc")]
#[global_allocator]
static ALLOCATOR: Allocator = Allocator;

/// mimalloc, entered through its unaligned functions whenever they already give the alignment.
/// `mimalloc::MiMalloc` calls the aligned ones for every request, and a cold check makes about
/// twenty million allocations, each of which then pays two extra calls that `mi_malloc` inlines.
/// Like the system allocator's own shortcut, this relies on `mi_malloc` aligning every block of
/// at least 16 bytes to 16, so an alignment of at most 16 that is no larger than the size holds.
/// That is a property of mimalloc's 64-bit bin layout (even word counts and 16-aligned page
/// starts), not of its documented API, so a `libmimalloc-sys` upgrade must re-check it.
#[cfg(feature = "mimalloc")]
struct Allocator;

#[cfg(feature = "mimalloc")]
use std::alloc::{GlobalAlloc, Layout};

#[cfg(feature = "mimalloc")]
const MI_MAX_ALIGN_SIZE: usize = 16;

#[cfg(feature = "mimalloc")]
fn plain(align: usize, size: usize) -> bool {
    align <= MI_MAX_ALIGN_SIZE && align <= size
}

// SAFETY: every block comes from mimalloc and goes back to it, and `plain` only routes a layout
// to the unaligned functions when their blocks are aligned enough for it.
#[cfg(feature = "mimalloc")]
unsafe impl GlobalAlloc for Allocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded to mimalloc with the caller's layout.
        unsafe {
            if plain(layout.align(), layout.size()) {
                libmimalloc_sys::mi_malloc(layout.size()).cast()
            } else {
                libmimalloc_sys::mi_malloc_aligned(layout.size(), layout.align()).cast()
            }
        }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded to mimalloc with the caller's layout.
        unsafe {
            if plain(layout.align(), layout.size()) {
                libmimalloc_sys::mi_zalloc(layout.size()).cast()
            } else {
                libmimalloc_sys::mi_zalloc_aligned(layout.size(), layout.align()).cast()
            }
        }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, _layout: Layout) {
        // SAFETY: `pointer` came from one of the allocation functions above.
        unsafe { libmimalloc_sys::mi_free(pointer.cast()) }
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: `pointer` came from one of the allocation functions above, and the block
        // keeps the caller's alignment.
        unsafe {
            if plain(layout.align(), new_size) {
                libmimalloc_sys::mi_realloc(pointer.cast(), new_size).cast()
            } else {
                libmimalloc_sys::mi_realloc_aligned(pointer.cast(), new_size, layout.align()).cast()
            }
        }
    }
}

/// `mi_option_arena_eager_commit` in mimalloc v3's `mi_option_e`, which `libmimalloc-sys` does
/// not export as a constant.
#[cfg(all(feature = "mimalloc", target_os = "linux"))]
const MI_OPTION_ARENA_EAGER_COMMIT: libmimalloc_sys::mi_option_t = 4;

/// `mi_option_purge_delay` in mimalloc v3's `mi_option_e`, which `libmimalloc-sys` does not
/// export as a constant either.
#[cfg(all(feature = "mimalloc", target_os = "linux"))]
const MI_OPTION_PURGE_DELAY: libmimalloc_sys::mi_option_t = 15;

/// Eagerly committed arenas are backed by transparent huge pages, which the kernel zeroes in full
/// on first touch, and analysis frees and reallocates far more memory than it keeps, so on Linux
/// that zeroing cost a cold check more than parsing did. The first arena is reserved before `main`,
/// so the option is set from a constructor, as a default that `MIMALLOC_ARENA_EAGER_COMMIT`
/// overrides. `libR.so` has its own allocator and sets the same option in
/// `crates/libr/src/libr.rs`.
///
/// The purge delay drops from mimalloc v3's default of a second to v2's 10 ms (a workspace build
/// links v2, because `libr` asks for it): a cold check frees its parse trees file by file within
/// about a second, and with the longer delay none of that memory returned to the OS before the
/// peak, adding about 15 MiB to peak RSS on a 300,000-line project at no measurable time cost.
#[cfg(all(feature = "mimalloc", target_os = "linux"))]
#[used]
#[unsafe(link_section = ".init_array")]
static ALLOCATOR_OPTIONS: extern "C" fn() = {
    extern "C" fn allocator_options() {
        // SAFETY: setting an option has no preconditions, and no thread exists yet.
        unsafe {
            libmimalloc_sys::mi_option_set_default(MI_OPTION_ARENA_EAGER_COMMIT, 0);
            libmimalloc_sys::mi_option_set_default(MI_OPTION_PURGE_DELAY, 10);
        }
    }
    allocator_options
};

fn main() -> ExitCode {
    // First, so that a crash anywhere later, including in a front end, leaves a report. Every
    // command that runs R goes through this function, and so do the worker processes that
    // `ry test --jobs` starts.
    crash::install(concat!("ry ", env!("RY_VERSION")));
    // Before the arguments are parsed, because an executable `ry build --aot --exe` wrote hands
    // every argument to its script, and before the front ends, because its name is the
    // script's and may be one of theirs.
    match executable::own() {
        Ok(None) => {}
        Ok(Some((path, payload))) => return run_executable(&path, payload),
        Err(error) => {
            cli::error(&error);
            return ExitCode::from(2);
        }
    }
    // An R home's front ends link to this binary, so a release needs no separate `ry-rcmd`.
    if rcmd::front_end::invoked_as_front_end() {
        return rcmd::front_end::main(env::args().skip(1).collect());
    }
    tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::from_default_env())
        .with(
            tracing_tree::HierarchicalLayer::new(2)
                .with_ansi(false)
                .with_targets(true)
                .with_writer(std::io::stderr),
        )
        .init();

    let cli = Cli::parse();
    cli::check_experimental_features(cli.experimental_features.as_deref().unwrap_or_default());
    #[cfg(target_os = "linux")]
    if cli
        .command
        .embedded_runtime(env::var("RY_RUNTIME").ok().as_deref())
        == Some(Runtime::GnuR)
        && let Err(error) = repl::libr::restart_with_r_library_path()
    {
        cli::error(&error.to_string());
        return ExitCode::from(2);
    }

    if let Command::Run {
        profile_summary: Some(path),
        ..
    }
    | Command::Load {
        profile_summary: Some(path),
        ..
    }
    | Command::Test {
        profile_summary: Some(path),
        ..
    } = &cli.command
    {
        // The runtime reads the variable when its session starts, which may be in a child
        // process; the absolute path keeps it right if the script changes directory.
        let path = std::path::absolute(path).unwrap_or_else(|_| path.clone());
        // The summary is written when the session ends, so an unwritable path fails up front
        // rather than after the whole run. Opening without truncating keeps an earlier summary
        // when the run fails before it writes a new one.
        if let Err(failure) = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&path)
        {
            eprintln!(
                "error: cannot write the profile summary to '{}': {failure}",
                path.display()
            );
            return ExitCode::from(2);
        }
        // SAFETY: no other thread exists yet to read the environment concurrently.
        unsafe { env::set_var("RY_PROFILE_SUMMARY", path) };
    }
    if let Some(session) = cli.command.session(env::var("RY_RUNTIME").ok().as_deref()) {
        // Embedded R assumes it owns the thread it initializes on, so sessions stay on `main`.
        return match session.mode {
            Mode::Script {
                file,
                arguments,
                ahead,
            } => run_script(
                session.runtime,
                &file,
                arguments,
                ahead,
                session.user_profile,
            ),
            Mode::Console {
                file,
                keybindings,
                load_package,
            } => run_console(
                session.runtime,
                file,
                keybindings,
                load_package,
                session.user_profile,
            ),
        };
    }

    if let Command::Load {
        path,
        expressions,
        file,
        runtime,
        startup,
        emit_plan: None,
        r_entry: false,
        ..
    } = &cli.command
    {
        return run_load(
            path,
            "",
            |_| expressions.clone(),
            file.as_deref(),
            *runtime,
            !startup.no_init_file,
        );
    }

    if let Command::Test {
        path,
        filter,
        jobs,
        reporter,
        watch,
        runtime,
        profile_summary,
        startup,
    } = &cli.command
    {
        // The summary describes one process, and a worker would overwrite it with its own.
        let jobs = match (jobs, profile_summary) {
            (Some(2..), Some(_)) => {
                cli::error(
                    "--profile-summary measures one process, so it cannot be combined with \
                     more than one job",
                );
                return ExitCode::from(2);
            }
            (_, Some(_)) => Some(1),
            (jobs, None) => *jobs,
        };
        return run_test(
            path,
            filter.as_deref(),
            jobs,
            reporter.as_deref(),
            *watch,
            *runtime,
            !startup.no_init_file,
        );
    }

    if let Command::Document {
        path,
        roclets,
        runtime,
        startup,
    } = &cli.command
    {
        return run_document(path, roclets, *runtime, !startup.no_init_file);
    }

    if let Command::Build {
        path,
        output,
        no_vignettes,
        plain_r,
        aot,
        exe,
        library,
        runtime,
    } = &cli.command
    {
        if *exe {
            return build_executable(path, output.as_deref(), *runtime);
        }
        if *aot && output.is_some() {
            cli::error(
                "`ry build --aot` installs the package into a library: name it with `--library`, \
                 or add `--exe` to build an executable from a script",
            );
            return ExitCode::from(2);
        }
        if *aot {
            // A script's typed functions compile ahead when it runs; only a package has a place
            // to keep their code.
            if path.is_file() && load::package_root(path).is_err() {
                cli::error(&format!(
                    "{} is a script, and `ry build --aot` compiles a package: build an \
                     executable from the script with `ry build --aot --exe {}`",
                    path.display(),
                    path.display()
                ));
                return ExitCode::from(2);
            }
            return run_install(path, library.as_deref(), None, *runtime);
        }
        return run_build(path, output.as_deref(), !*no_vignettes, *plain_r, *runtime);
    }

    if let Command::Install {
        path,
        library,
        train,
        runtime,
    } = &cli.command
    {
        return run_install(path, library.as_deref(), train.as_deref(), *runtime);
    }

    if let Command::DebugAdapter = &cli.command {
        return run_debug_adapter();
    }

    // Rust ignores SIGPIPE, so a write to a closed pipe returns an error and `println!` panics on
    // it: `ry check | head` would end in a panic message. The commands below only write a report,
    // so they take the default disposition back and end silently, as `cat` and `grep` do. The
    // language server keeps the error, because it shuts down through its own transport.
    #[cfg(unix)]
    if !matches!(cli.command, Command::Server { .. }) {
        // SAFETY: no other thread exists yet, and SIG_DFL is a valid disposition for SIGPIPE.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    }

    // Recursive tree walks can exceed a constrained `ulimit -s` main stack.
    let command = move || match cli.command {
        Command::Check {
            files,
            output,
            min_severity,
            fix,
            unsafe_fixes,
            annotate,
            no_cache,
        } => {
            let fix = match (fix, unsafe_fixes) {
                (false, _) => cli::FixMode::Off,
                (true, false) => cli::FixMode::Safe,
                (true, true) => cli::FixMode::All,
            };
            let cache = match no_cache {
                true => ry::check_cache::CacheUse::Off,
                false => ry::check_cache::CacheUse::ReadWrite,
            };
            exit_code(cli::check(
                files.as_deref(),
                output,
                min_severity,
                fix,
                annotate,
                cache,
            ))
        }
        Command::Fmt {
            files,
            check,
            diff,
            range,
            verbose,
        } => exit_code(cli::fmt(files.as_deref(), check, diff, range, verbose)),
        Command::Migrate(Migrate::DataTable { files, write }) => {
            exit_code(cli::migrate_data_table(files.as_deref(), write))
        }
        Command::Server {
            stdio: _,
            verbose: _,
            debug,
        } => {
            let debug = debug || matches!(env::var("RY_DEBUG").as_deref(), Ok("1"));
            server::run(debug);
            ExitCode::SUCCESS
        }
        Command::Debug(debug) => match debug {
            Debug::Ast { path } => exit_code(cli::ast(&path).map(|()| Outcome::Clean)),
            Debug::AnalysisStats { path } => {
                exit_code(analysis_stats(path.as_deref()).map(|()| Outcome::Clean))
            }
            Debug::Erase { paths } => exit_code(cli::erase(&paths).map(|()| Outcome::Clean)),
            Debug::Type { position } => exit_code(cli::type_at(&position).map(|()| Outcome::Clean)),
        },
        Command::Load {
            path,
            full,
            emit_plan: Some(plan_file),
            state,
            conditions,
            ..
        } => {
            let state = state.unwrap_or_else(|| plan_file.with_extension("state.json"));
            match load::emit_plan(&path, &plan_file, &state, conditions.as_deref(), full) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    cli::error(&error.to_string());
                    ExitCode::from(2)
                }
            }
        }
        Command::Load { r_entry: true, .. } => {
            println!("{}", load::process_runtime());
            ExitCode::SUCCESS
        }
        Command::Run { .. }
        | Command::R { .. }
        | Command::Repl { .. }
        | Command::Load { .. }
        | Command::Test { .. }
        | Command::Document { .. }
        | Command::Build { .. }
        | Command::Install { .. }
        | Command::DebugAdapter => {
            unreachable!("handled on the main thread above")
        }
    };
    std::thread::Builder::new()
        .name("ry-command".to_owned())
        .stack_size(ry::ANALYSIS_STACK_SIZE)
        .spawn(command)
        .expect("command thread should spawn")
        .join()
        .expect("command thread should not panic")
}

/// Drops this executable's resident code pages once the script's check is done. The check runs
/// the analysis core, whose code is most of what the executable has resident (about 6 MB), and
/// the script then runs in `libR` without returning to it. The pages are file-backed and
/// unmodified, so dropping them loses nothing: the few the runtime's callbacks into the
/// executable touch, and the check of a strict package the script loads, fault back in from the
/// file. Under a debugger the pages may hold breakpoints written into private copies, which
/// dropping would erase, so a traced process keeps them.
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
fn release_executable_code() {
    let traced = fs::read_to_string("/proc/self/status").is_ok_and(|status| {
        status
            .lines()
            .find_map(|line| line.strip_prefix("TracerPid:"))
            .is_some_and(|pid| pid.trim() != "0")
    });
    if traced {
        return;
    }
    unsafe extern "C" fn release(
        info: *mut libc::dl_phdr_info,
        _size: libc::size_t,
        _data: *mut std::ffi::c_void,
    ) -> std::ffi::c_int {
        // SAFETY: the loader passes a valid description of one loaded object, and the first one
        // it passes is the executable.
        let info = unsafe { &*info };
        let headers = unsafe { std::slice::from_raw_parts(info.dlpi_phdr, info.dlpi_phnum.into()) };
        // SAFETY: sysconf has no preconditions.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
        for header in headers {
            if header.p_type != libc::PT_LOAD || header.p_flags & libc::PF_X == 0 {
                continue;
            }
            let start = (info.dlpi_addr + header.p_vaddr).next_multiple_of(page);
            let end = (info.dlpi_addr + header.p_vaddr + header.p_filesz) / page * page;
            if start < end {
                // A failure leaves the pages resident, which is only a missed saving.
                // SAFETY: the range is the executable's read-only, file-backed code.
                unsafe {
                    libc::madvise(
                        start as *mut std::ffi::c_void,
                        (end - start) as usize,
                        libc::MADV_DONTNEED,
                    )
                };
            }
        }
        1
    }
    // SAFETY: the callback only reads the loader's description and advises on its pages.
    unsafe { libc::dl_iterate_phdr(Some(release), std::ptr::null_mut()) };
}

/// Runs `file` and exits with its status: 1 for a top-level error or a script strict mode
/// refuses, 2 when the script cannot be read or the runtime cannot start.
fn run_script(
    runtime: Runtime,
    file: &Path,
    arguments: Vec<String>,
    ahead: bool,
    user_profile: bool,
) -> ExitCode {
    if ahead && runtime == Runtime::GnuR {
        cli::error("`--aot` compiles with ry's runtime, which `--runtime gnu-r` does not start");
        return ExitCode::from(2);
    }
    let CheckedScript {
        elaborated: program,
        flags,
        ..
    } = match checked_script(file) {
        Ok(checked) => checked,
        Err(status) => return status,
    };
    let flags = repl::RuntimeFlags {
        ahead,
        user_profile,
        ..flags
    };
    match runtime {
        Runtime::Ry => {
            #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
            release_executable_code();
            runtime_exit(checking_loads().and_then(|()| {
                repl::run_on_ry_runtime(
                    Some(file),
                    program.as_deref(),
                    None,
                    &arguments,
                    flags,
                    None,
                    None,
                )
            }))
        }
        Runtime::GnuR => gnu_r_exit(repl::run(repl::RunOptions {
            routines: load::call_routines(),
            startup: vec![load::embedded_runtime()],
            file: Some(file.to_path_buf()),
            arguments,
            batch: true,
            filter: Some(Box::new(Erase)),
            no_init_file: !user_profile,
            ..repl::RunOptions::default()
        })),
    }
}

/// A script as `ry run` reads and checks it before it runs it.
struct CheckedScript {
    /// The file's bytes.
    source: Vec<u8>,
    /// The program the checker elaborated from `source`, when it rewrote anything.
    elaborated: Option<Vec<u8>>,
    /// The flags the project's configuration sets; the user profile is off, since an
    /// executable built from the script does not read one.
    flags: repl::RuntimeFlags,
}

/// Reads and checks the script `file` as `ry run` does. The error is the status to exit with,
/// once reported.
fn checked_script(file: &Path) -> Result<CheckedScript, ExitCode> {
    // R reads a script in the session's encoding, so a Latin-1 script is valid R. The check
    // sees each invalid byte as `?`, which keeps every offset, and the elaborated program is
    // the file's own bytes with the checker's rewrites.
    let source = fs::read(file).map_err(|error| {
        cli::error(&format!("cannot read {}: {error}", file.display()));
        ExitCode::from(2)
    })?;
    let mut preflight = Preflight::discover(file, file.to_path_buf()).ok_or(ExitCode::from(2))?;
    let mut text = String::with_capacity(source.len());
    for chunk in source.utf8_chunks() {
        text.push_str(chunk.valid());
        text.extend(std::iter::repeat_n('?', chunk.invalid().len()));
    }
    let elaborations = preflight
        .check_elaborations(&text)
        .ok_or(ExitCode::from(1))?;
    let elaborated =
        (!elaborations.is_empty()).then(|| preflight::elaborate(&source, &elaborations));
    Ok(CheckedScript {
        source,
        elaborated,
        flags: runtime_flags(preflight.config(), false),
    })
}

/// `ry build --aot --exe`: checks the script `file` as `ry run` does, compiles its typed
/// top-level functions into a typed code file, and writes a copy of this executable that
/// carries the script and the code file (`executable`).
fn build_executable(file: &Path, output: Option<&Path>, runtime: Option<Runtime>) -> ExitCode {
    if runtime == Some(Runtime::GnuR) {
        cli::error("`--exe` compiles with ry's runtime, which `--runtime gnu-r` does not start");
        return ExitCode::from(2);
    }
    if !file.is_file() {
        cli::error(&format!(
            "{} is not a script: `ry build --aot --exe` builds an executable from one R script",
            file.display()
        ));
        return ExitCode::from(2);
    }
    let output = match output {
        Some(output) => output.to_path_buf(),
        None => {
            let stem = file.file_stem().unwrap_or(file.as_os_str());
            let mut name = stem.to_owned();
            name.push(env::consts::EXE_SUFFIX);
            PathBuf::from(name)
        }
    };
    if output.is_dir() {
        cli::error(&format!(
            "{} is a directory; name the executable to write with `-o`",
            output.display()
        ));
        return ExitCode::from(2);
    }
    if fs::canonicalize(&output)
        .is_ok_and(|output| fs::canonicalize(file).is_ok_and(|file| file == output))
    {
        cli::error(&format!(
            "the executable would replace the script {}; name another path with `-o`",
            file.display()
        ));
        return ExitCode::from(2);
    }
    let CheckedScript {
        source,
        elaborated,
        flags,
    } = match checked_script(file) {
        Ok(checked) => checked,
        Err(status) => return status,
    };
    let program = elaborated.unwrap_or(source);
    let flags = repl::RuntimeFlags {
        ahead: true,
        ..flags
    };
    if let Some(directory) = output
        .parent()
        .filter(|directory| !directory.as_os_str().is_empty())
        && let Err(error) = fs::create_dir_all(directory)
    {
        cli::error(&format!("cannot create {}: {error}", directory.display()));
        return ExitCode::from(1);
    }
    let mut code_path = output.as_os_str().to_owned();
    code_path.push(".ryt.partial");
    let code_path = PathBuf::from(code_path);
    let written = checking_loads()
        .and_then(|()| repl::write_script_code_on_ry_runtime(file, &program, &code_path, flags));
    match written {
        Ok(0) => {}
        Ok(status) => {
            remove_partial(&code_path);
            return ExitCode::from(status.clamp(1, 255) as u8);
        }
        Err(error) => {
            remove_partial(&code_path);
            cli::error(&error.to_string());
            return ExitCode::from(2);
        }
    }
    let built = fs::read(&code_path)
        .map_err(|error| format!("cannot read {}: {error}", code_path.display()))
        .and_then(|code| {
            remove_partial(&code_path);
            let (runtime, base) = repl::ry_runtime_files().map_err(|error| error.to_string())?;
            let metadata = executable::Metadata {
                flags: flags.bits(),
                script: file.to_string_lossy().into_owned(),
                source: program,
                runtime,
                base,
            };
            let ry = env::current_exe()
                .map_err(|error| format!("cannot locate the ry executable: {error}"))?;
            executable::write(&output, &ry, &code, &metadata)
                .map_err(|error| format!("cannot write {}: {error}", output.display()))
        })
        .and_then(|()| sign(&output));
    match built {
        Ok(()) => {
            println!("{}", output.display());
            ExitCode::SUCCESS
        }
        Err(error) => {
            cli::error(&error);
            ExitCode::from(1)
        }
    }
}

fn remove_partial(path: &Path) {
    if let Err(error) = fs::remove_file(path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        cli::error(&format!("cannot remove {}: {error}", path.display()));
    }
}

/// macOS refuses to run an executable whose signature no longer covers its bytes, and the
/// appended payload invalidates the one the linker made, so the copy is signed again ad hoc.
#[cfg(target_os = "macos")]
fn sign(output: &Path) -> Result<(), String> {
    let status = std::process::Command::new("codesign")
        .args(["--sign", "-", "--force"])
        .arg(output)
        .status()
        .map_err(|error| format!("cannot run codesign to sign {}: {error}", output.display()))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("codesign could not sign {}", output.display()))
    }
}

#[cfg(not(target_os = "macos"))]
fn sign(_: &Path) -> Result<(), String> {
    Ok(())
}

/// Runs the script an executable `ry build --aot --exe` wrote carries, as `ry run --aot` would,
/// with every argument passed to the script and its typed functions attached from the
/// executable's code file instead of compiled. The script was checked when it was built.
fn run_executable(executable: &Path, payload: executable::Payload) -> ExitCode {
    let arguments: Vec<String> = env::args_os()
        .skip(1)
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect();
    let metadata = payload.metadata;
    repl::use_runtime_files(metadata.runtime, metadata.base);
    let flags = repl::RuntimeFlags::from_bits(metadata.flags);
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    release_executable_code();
    runtime_exit(
        checking_loads()
            .and_then(|()| {
                repl::set_script_code_on_ry_runtime(
                    executable,
                    payload.code_offset,
                    payload.code_length,
                )
            })
            .and_then(|()| {
                repl::run_on_ry_runtime(
                    Some(Path::new(&metadata.script)),
                    Some(&metadata.source),
                    None,
                    &arguments,
                    flags,
                    None,
                    None,
                )
            }),
    )
}

fn run_console(
    runtime: Runtime,
    file: Option<PathBuf>,
    keybindings: Keybindings,
    load_package: bool,
    user_profile: bool,
) -> ExitCode {
    let script = match &file {
        Some(file) => match fs::read_to_string(file) {
            Ok(source) => Some(source),
            Err(error) => {
                cli::error(&format!("cannot read {}: {error}", file.display()));
                return ExitCode::from(2);
            }
        },
        None => None,
    };
    let working_directory = match env::current_dir() {
        Ok(directory) => directory,
        Err(error) => {
            cli::error(&format!("cannot read the working directory: {error}"));
            return ExitCode::from(2);
        }
    };
    let console = PathBuf::from("<console>");
    let Some(mut preflight) =
        Preflight::discover(&working_directory, file.clone().unwrap_or(console.clone()))
    else {
        return ExitCode::from(2);
    };
    // The script is checked under its own name and then fed as console input, so the console's
    // filter does not check it a second time, and later commands see its definitions.
    let input = match script {
        Some(script) => {
            let Some(program) = preflight.check(&script) else {
                return ExitCode::from(1);
            };
            preflight.rename(console);
            match runtime {
                Runtime::GnuR => preflight::erase(&script),
                Runtime::Ry => program,
            }
        }
        None => String::new(),
    };
    let console_config = &preflight.config().console;
    // NO_COLOR (no-color.org) turns color off when it is set to anything but the empty string.
    let no_color = env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty());
    let palette = (console_config.highlight && !no_color).then(|| console_config.colors.0.clone());
    let flags = runtime_flags(preflight.config(), user_profile);
    let keybindings = match keybindings {
        Keybindings::Emacs => repl::Keybindings::Emacs,
        Keybindings::Vi => repl::Keybindings::Vi,
    };
    let filter: Box<dyn repl::InputFilter> =
        Box::new(ConsoleFilter::new(preflight, runtime == Runtime::GnuR));
    let completer = Some(Box::new(AnalysisCompleter::new()) as Box<dyn repl::SessionCompleter>);
    let package = load_package.then(load::current_package).flatten();
    let load = package
        .as_ref()
        .map(|root| load::load_statement(root, true));
    match runtime {
        // ry's runtime carries its own loader, so it needs only the load statement.
        Runtime::Ry => runtime_exit(checking_loads().and_then(|()| {
            repl::run_console_on_ry_runtime(
                repl::RunOptions {
                    keybindings,
                    startup: load.into_iter().collect(),
                    input,
                    filter: Some(filter),
                    completer,
                    package,
                    palette,
                    ..repl::RunOptions::default()
                },
                flags,
            )
        })),
        Runtime::GnuR => {
            if let Some(root) = package {
                load::prepare(root);
            }
            let mut startup = vec![load::embedded_runtime()];
            startup.extend(load);
            gnu_r_exit(repl::run(repl::RunOptions {
                keybindings,
                routines: load::call_routines(),
                startup,
                input,
                completer,
                hooks: Some(Box::new(load::ReloadWatcher)),
                filter: Some(filter),
                palette,
                no_init_file: !user_profile,
                ..repl::RunOptions::default()
            }))
        }
    }
}

/// The debugged program runs with the flags of the project the working directory belongs to,
/// which is the workspace an editor starts the adapter in.
fn run_debug_adapter() -> ExitCode {
    let working_directory = match env::current_dir() {
        Ok(directory) => directory,
        Err(error) => {
            cli::error(&format!("cannot read the working directory: {error}"));
            return ExitCode::from(2);
        }
    };
    let Some(preflight) = Preflight::discover(&working_directory, working_directory.clone()) else {
        return ExitCode::from(2);
    };
    runtime_exit(debug_adapter::run(runtime_flags(preflight.config(), true)))
}

/// `ry load` with the code that runs the tests, which quits with status 1 when one failed.
/// `jobs` is the number of worker processes the user asked for, and without it the package's
/// own testthat configuration decides whether there are any.
fn run_test(
    path: &Path,
    filter: Option<&str>,
    jobs: Option<u32>,
    reporter: Option<&str>,
    watch: bool,
    runtime: Option<Runtime>,
    user_profile: bool,
) -> ExitCode {
    let root = match load::package_root(path) {
        Ok(root) => root,
        Err(error) => {
            cli::error(&error.to_string());
            return ExitCode::from(2);
        }
    };
    let argument = |value: Option<&str>| value.map_or_else(|| "NULL".to_owned(), load::r_string);
    let cores = thread::available_parallelism().map_or(1, NonZero::get);
    let run = |flags: repl::RuntimeFlags| {
        vec![format!(
            "if (!({driver})({root}, {filter}, {reporter}, {watch}, {jobs}, {cores}L, \
             {switches}L)) quit(status = 1L)",
            driver = include_str!("test.R").trim_end(),
            root = load::r_string(&root.to_string_lossy()),
            filter = argument(filter),
            reporter = argument(reporter),
            watch = if watch { "TRUE" } else { "FALSE" },
            jobs = jobs.map_or_else(|| "NULL".to_owned(), |jobs| format!("{jobs}L")),
            switches = flags.bits(),
        )]
    };
    run_load(path, "", run, None, runtime, user_profile)
}

/// `ry load` with the code that runs roxygen2 against the lazily loaded namespace.
fn run_document(
    path: &Path,
    roclets: &[String],
    runtime: Option<Runtime>,
    user_profile: bool,
) -> ExitCode {
    let root = match load::package_root(path) {
        Ok(root) => root,
        Err(error) => {
            cli::error(&error.to_string());
            return ExitCode::from(2);
        }
    };
    let roclets = if roclets.is_empty() {
        "NULL".to_owned()
    } else {
        let quoted: Vec<String> = roclets
            .iter()
            .map(|roclet| load::r_string(roclet))
            .collect();
        format!("c({})", quoted.join(", "))
    };
    let cache = package_cache_path(&root, "roxygen").map_or_else(
        || "NULL".to_owned(),
        |path| load::r_string(&path.with_extension("rds").to_string_lossy()),
    );
    let run = format!(
        "({driver})({root}, {roclets}, {cache})",
        driver = include_str!("document.R").trim_end(),
        root = load::r_string(&root.to_string_lossy()),
    );
    // roxygen2 reads R6 methods' source references, so the load keeps source, as pkgload's does.
    run_load(
        path,
        "options(keep.source = TRUE)",
        |_| vec![run],
        None,
        runtime,
        user_profile,
    )
}

/// `ry build`: writes the package's source tarball to `output`, or beside the package.
fn run_build(
    path: &Path,
    output: Option<&Path>,
    vignettes: bool,
    plain_r: bool,
    runtime: Option<Runtime>,
) -> ExitCode {
    let built = load::package_root(path)
        .map_err(|error| error.to_string())
        .and_then(|root| {
            let (runtime, home) = r_home(runtime)?;
            let output = match output {
                Some(output) => std::path::absolute(output)
                    .map_err(|error| format!("cannot resolve {}: {error}", output.display()))?,
                None => root
                    .parent()
                    .ok_or_else(|| format!("{} has no parent directory", root.display()))?
                    .to_path_buf(),
            };
            build_tarball(runtime, &home, &root, &output, vignettes, plain_r)
        });
    match built {
        Ok(tarball) => {
            println!("{}", tarball.display());
            ExitCode::SUCCESS
        }
        Err(error) => {
            cli::error(&error);
            ExitCode::from(1)
        }
    }
}

/// `ry install`: builds the package into a private directory without rebuilding its vignettes,
/// as `devtools::install()` does, and installs the tarball with the home's `R CMD INSTALL`.
fn run_install(
    path: &Path,
    library: Option<&Path>,
    train: Option<&str>,
    runtime: Option<Runtime>,
) -> ExitCode {
    let installed = load::package_root(path)
        .map_err(|error| error.to_string())
        .and_then(|root| {
            let (runtime, home) = r_home(runtime)?;
            let staging = env::temp_dir().join(format!("ry-install-{}", std::process::id()));
            fs::create_dir_all(&staging)
                .map_err(|error| format!("cannot create {}: {error}", staging.display()))?;
            let result =
                build_tarball(runtime, &home, &root, &staging, false, false).and_then(|tarball| {
                    let mut command = std::process::Command::new(home.join("bin").join("R"));
                    command.args(["CMD", "INSTALL"]);
                    if let Some(library) = library {
                        fs::create_dir_all(library).map_err(|error| {
                            format!("cannot create {}: {error}", library.display())
                        })?;
                        command.arg("-l").arg(library);
                    }
                    if let Some(train) = train {
                        let workload = match train {
                            "tests" | "examples" | "none" => train.to_owned(),
                            script => std::path::absolute(script)
                                .map_err(|error| format!("cannot resolve {script}: {error}"))?
                                .display()
                                .to_string(),
                        };
                        command.arg(format!("--ry-train={workload}"));
                    }
                    let status = command
                        .arg(&tarball)
                        .status()
                        .map_err(|error| format!("cannot run {command:?}: {error}"))?;
                    if status.success() {
                        Ok(())
                    } else {
                        Err(format!("installing {} failed", root.display()))
                    }
                });
            // The tarball is a by-product; a leftover in the temporary directory harms nothing.
            if let Err(error) = fs::remove_dir_all(&staging) {
                tracing::debug!("cannot remove {}: {error}", staging.display());
            }
            result
        });
    match installed {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            cli::error(&error);
            ExitCode::from(1)
        }
    }
}

/// The chosen runtime, and the R home whose `bin/R` runs it: ry's own home, or GNU R's.
fn r_home(runtime: Option<Runtime>) -> Result<(Runtime, PathBuf), String> {
    let runtime_variable = env::var("RY_RUNTIME").ok();
    let runtime = resolve_runtime(runtime, runtime_variable.as_deref(), Runtime::Ry);
    let home = match runtime {
        Runtime::Ry => repl::ry_r_home(),
        Runtime::GnuR => repl::libr::discover_r_home(),
    };
    home.map(|home| (runtime, home))
        .map_err(|error| error.to_string())
}

/// Runs the home's `R CMD build` on `root` in `output` with `devtools::build()`'s options, and
/// returns the tarball it wrote. On ry's runtime a typed package is checked first, and its R
/// files go in as the preflight elaborates them (`preflight::elaborate_package`), so the
/// installed code runs as the checker read it; the build then reads a copy of the package with
/// those files rewritten.
fn build_tarball(
    runtime: Runtime,
    home: &Path,
    root: &Path,
    output: &Path,
    vignettes: bool,
    plain_r: bool,
) -> Result<PathBuf, String> {
    let description_path = root.join("DESCRIPTION");
    let description = rcmd::Description::parse(
        &fs::read_to_string(&description_path)
            .map_err(|error| format!("cannot read {}: {error}", description_path.display()))?,
    );
    let field = |name: &str| {
        description
            .get(name)
            .map(str::to_owned)
            .ok_or_else(|| format!("{} has no {name} field", description_path.display()))
    };
    let tarball = output.join(format!(
        "{}_{}.tar.gz",
        field("Package")?,
        field("Version")?
    ));
    fs::create_dir_all(output)
        .map_err(|error| format!("cannot create {}: {error}", output.display()))?;
    let elaborated = match runtime {
        Runtime::Ry => {
            let config = Config::discover(root).map_err(|error| error.to_string())?;
            let elaborated = preflight::elaborate_package(root, &config)
                .map_err(|_| format!("{} was not built", root.display()))?;
            // Plain R carries no rewrites for ry's runtime, but strict mode still refuses it.
            if plain_r { Vec::new() } else { elaborated }
        }
        Runtime::GnuR => Vec::new(),
    };
    // The copy lives in a fresh temporary directory, which goes away with `staging` on every
    // path out of this function.
    let staging = (plain_r || !elaborated.is_empty())
        .then(|| {
            tempfile::Builder::new()
                .prefix("ry-build-")
                .tempdir()
                .map_err(|error| format!("cannot create a temporary directory: {error}"))
        })
        .transpose()?;
    let copy = match &staging {
        Some(staging) => {
            let name = root
                .file_name()
                .ok_or_else(|| format!("{} has no directory name", root.display()))?;
            let copy = staging.path().join(name);
            copy_package(root, &copy)?;
            for (path, program) in &elaborated {
                let relative = path
                    .strip_prefix(root)
                    .map_err(|_| format!("{} is outside {}", path.display(), root.display()))?;
                let target = copy.join(relative);
                // `.Rbuildignore` left this file out, so the build does not read it.
                if !target.is_file() {
                    continue;
                }
                fs::write(&target, program)
                    .map_err(|error| format!("cannot write {}: {error}", target.display()))?;
            }
            if plain_r {
                preflight::write_plain_r(&copy, root)?;
            }
            Some(copy)
        }
        None => None,
    };
    let mut command = std::process::Command::new(home.join("bin").join("R"));
    command.args(["CMD", "build", "--no-resave-data", "--no-manual"]);
    if !vignettes {
        command.arg("--no-build-vignettes");
    }
    let status = command
        .arg(copy.as_deref().unwrap_or(root))
        .current_dir(output)
        .status()
        .map_err(|error| format!("cannot run {command:?}: {error}"));
    if let Some(staging) = staging {
        let path = staging.path().to_path_buf();
        if let Err(error) = staging.close() {
            cli::warn(&format!("cannot remove {}: {error}", path.display()));
        }
    }
    if !status?.success() {
        return Err(format!("building {} failed", root.display()));
    }
    if !tarball.is_file() {
        return Err(format!("R CMD build did not write {}", tarball.display()));
    }
    Ok(tarball)
}

/// Copies the package at `root` to `copy` for `R CMD build`, leaving out version control and
/// what `.Rbuildignore` names. The build applies `.Rbuildignore` again to the copy, so a
/// pattern this reader cannot compile (R reads them as Perl) only costs copying. A link is
/// copied as what it names, and one that names nothing, or names something other than a file
/// or a directory, is left out.
fn copy_package(root: &Path, copy: &Path) -> Result<(), String> {
    let ignore_file = root.join(".Rbuildignore");
    let ignore_patterns = match fs::read_to_string(&ignore_file) {
        Ok(patterns) => patterns,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(format!("cannot read {}: {error}", ignore_file.display())),
    };
    let ignored: Vec<regex::Regex> = ignore_patterns
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .filter_map(|pattern| regex::Regex::new(&format!("(?i){pattern}")).ok())
        .collect();
    let canonical = |path: &Path| {
        fs::canonicalize(path)
            .map_err(|error| format!("cannot resolve {}: {error}", path.display()))
    };
    let mut ancestors = vec![canonical(root)?];
    copy_directory(
        root,
        copy,
        Path::new(""),
        &ignored,
        &mut ancestors,
        &canonical,
    )
}

/// Copies the directory `relative` below `root` into `copy`. `ancestors` holds the directories
/// the walk is inside, so a link back up the tree is left out rather than copied forever,
/// while two links to one directory elsewhere are both copied.
fn copy_directory(
    root: &Path,
    copy: &Path,
    relative: &Path,
    ignored: &[regex::Regex],
    ancestors: &mut Vec<PathBuf>,
    canonical: &impl Fn(&Path) -> Result<PathBuf, String>,
) -> Result<(), String> {
    let source = root.join(relative);
    let target = copy.join(relative);
    fs::create_dir_all(&target)
        .map_err(|error| format!("cannot create {}: {error}", target.display()))?;
    let entries = fs::read_dir(&source)
        .map_err(|error| format!("cannot read {}: {error}", source.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("cannot read {}: {error}", source.display()))?;
        let name = entry.file_name();
        let path = relative.join(&name);
        let shown = path.to_string_lossy().replace('\\', "/");
        if name == ".git" || ignored.iter().any(|pattern| pattern.is_match(&shown)) {
            continue;
        }
        let metadata = match fs::metadata(entry.path()) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(format!("cannot read {}: {error}", entry.path().display()));
            }
        };
        if metadata.is_dir() {
            let directory = canonical(&entry.path())?;
            if ancestors.contains(&directory) {
                continue;
            }
            ancestors.push(directory);
            copy_directory(root, copy, &path, ignored, ancestors, canonical)?;
            ancestors.pop();
        } else if metadata.is_file() {
            let target = copy.join(&path);
            fs::copy(entry.path(), &target).map_err(|error| {
                format!(
                    "cannot copy {} to {}: {error}",
                    entry.path().display(),
                    target.display()
                )
            })?;
        }
    }
    Ok(())
}

/// Runs `prelude`, loads the package at `path` into a fresh session, runs `expressions` and then
/// `file` against it, and exits with the session's status. `expressions` gets the switches the
/// project's configuration sets for the session.
fn run_load(
    path: &Path,
    prelude: &str,
    expressions: impl FnOnce(repl::RuntimeFlags) -> Vec<String>,
    file: Option<&Path>,
    runtime: Option<Runtime>,
    user_profile: bool,
) -> ExitCode {
    let root = match load::package_root(path) {
        Ok(root) => root,
        Err(error) => {
            cli::error(&error.to_string());
            return ExitCode::from(2);
        }
    };
    let Some(preflight) = Preflight::discover(&root, root.clone()) else {
        return ExitCode::from(2);
    };
    // A new session has nothing loaded, so its first load is always a full one.
    let mut input = format!("{prelude}\n{}", load::load_statement(&root, false));
    let flags = runtime_flags(preflight.config(), user_profile);
    for expression in expressions(flags) {
        input.push('\n');
        input.push_str(&expression);
    }
    let runtime_variable = env::var("RY_RUNTIME").ok();
    match resolve_runtime(runtime, runtime_variable.as_deref(), Runtime::Ry) {
        Runtime::Ry => {
            // The strict check runs while the runtime starts and the package's definitions
            // bind; the loader waits for it before anything with an effect.
            let config = preflight.config().clone();
            let check_root = root.clone();
            let check = thread::Builder::new()
                .name("ry-strict-check".to_owned())
                .spawn(move || {
                    lower_priority();
                    preflight::check_package(&check_root, &config, true)
                });
            match check {
                Ok(check) => {
                    *PACKAGE_CHECK.lock().unwrap_or_else(PoisonError::into_inner) = Some(check);
                }
                Err(error) => panic!("the strict check's thread should spawn: {error}"),
            }
            let status = checking_loads().and_then(|()| {
                repl::run_on_ry_runtime(
                    file,
                    None,
                    Some(&input),
                    &[],
                    flags,
                    Some(&root),
                    Some(package_verdict),
                )
            });
            // A load that failed before it asked still reports the check, and a refusal
            // decides the status.
            match package_verdict() {
                0 => runtime_exit(status),
                refused => ExitCode::from(refused as u8),
            }
        }
        Runtime::GnuR => {
            match preflight::check_package(&root, preflight.config(), false) {
                Ok(Verdict::Run) => {}
                Ok(Verdict::Refuse) => return ExitCode::from(1),
                Err(CommandError) => return ExitCode::from(2),
            }
            gnu_r_exit(repl::run(repl::RunOptions {
                routines: load::call_routines(),
                startup: vec![load::embedded_runtime()],
                input,
                file: file.map(Path::to_path_buf),
                batch: true,
                no_init_file: !user_profile,
                ..repl::RunOptions::default()
            }))
        }
    }
}

/// Lowers the calling thread's CPU priority, so the strict check yields to the runtime start it
/// overlaps with. The analysis workers it spawns inherit the priority.
#[cfg(target_os = "linux")]
fn lower_priority() {
    // SAFETY: gettid has no preconditions, and setpriority on the calling thread only changes
    // its scheduling. A failure leaves the priority as it was, which is still correct.
    unsafe {
        let thread = libc::syscall(libc::SYS_gettid) as libc::id_t;
        libc::setpriority(libc::PRIO_PROCESS, thread, 10);
    }
}

#[cfg(not(target_os = "linux"))]
fn lower_priority() {}

/// The strict check of the package `ry load` is loading, which [`package_verdict`] joins.
static PACKAGE_CHECK: Mutex<Option<JoinHandle<Result<Verdict, CommandError>>>> = Mutex::new(None);

/// [`repl::PackageVerdict`] for `ry load`: waits for the strict check, which has printed any
/// errors by then, and answers 0 to run, 1 to refuse and 2 when the check could not run. A
/// panic in the check ends the process with status 101. The answer is kept, so asking again
/// returns at once.
extern "C" fn package_verdict() -> c_int {
    static STATUS: OnceLock<c_int> = OnceLock::new();
    *STATUS.get_or_init(|| {
        let check = PACKAGE_CHECK
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Some(check) = check else {
            return 0;
        };
        // Unwinding out of an `extern "C"` function aborts, so a panic in the check, whose
        // message the panic hook has printed, ends the process with a panic's usual status.
        let Ok(verdict) = check.join() else {
            std::process::exit(101);
        };
        match verdict {
            Ok(Verdict::Run) => 0,
            Ok(Verdict::Refuse) => 1,
            Err(CommandError) => 2,
        }
    })
}

/// With inline annotations turned off they are erased and nothing checks them, at run time
/// as in analysis. With object systems turned off, user code cannot define S4, R6 or Reference
/// Classes. In strict mode, `ry load` binds a package's pure constants lazily. With the prelude
/// off, the standard library is reachable only as `std::List.map`. `user_profile` comes from
/// the command line (`--no-init-file`), not the project.
fn runtime_flags(config: &Config, user_profile: bool) -> repl::RuntimeFlags {
    repl::RuntimeFlags {
        annotation_checks: config.check.inline_annotations,
        object_systems: config.check.object_systems,
        strict: config.check.strict,
        prelude: config.check.prelude,
        ahead: false,
        user_profile,
    }
}

/// Makes ry's runtime run strict mode's check before every load of a strict package, as GNU
/// R's loader in `ry R` does, and run a typed package as the checker elaborates it:
/// `load_all()`, a console's reload, and a script's own loads. A file `source()` reads runs
/// elaborated too.
fn checking_loads() -> Result<(), repl::ReplError> {
    repl::set_package_check_on_ry_runtime(
        load::strict_config_on_ry_runtime,
        load::strict_check_on_ry_runtime,
        load::elaborate_on_ry_runtime,
        load::elaborate_source_on_ry_runtime,
    )
}

/// ry's runtime returns the script's status; failing to start it is ry's failure, so 2.
fn runtime_exit(result: Result<i32, repl::ReplError>) -> ExitCode {
    match result {
        Ok(status) => ExitCode::from(status.clamp(0, 255) as u8),
        Err(error) => {
            cli::error(&error.to_string());
            ExitCode::from(2)
        }
    }
}

/// GNU R quits the process itself with the script's status, so returning means success.
fn gnu_r_exit(result: Result<(), repl::ReplError>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            cli::error(&error.to_string());
            ExitCode::from(2)
        }
    }
}

/// Documented contract: 0 clean, 1 findings, 2 usage/configuration/IO errors
/// (clap's own usage errors also exit 2).
fn exit_code(result: Result<Outcome, CommandError>) -> ExitCode {
    match result {
        Ok(Outcome::Clean) => ExitCode::SUCCESS,
        Ok(Outcome::Findings) => ExitCode::from(1),
        Err(CommandError) => ExitCode::from(2),
    }
}
