//! The operating system as R sees it: environment variables, files and directories, time and
//! dates, the process, and the session constants (`.Machine`, `.Platform`, `R.version`).

pub use numeric::{NEWEST_EMULATED_R, r_at_least, r_at_least_release};
use {
    crate::{
        builtins::{BuiltinDef, Call, builtin, internal, special},
        coerce::parse_real,
        handles::{
            self, Args, Chars, Cx, Gc, Integer, List, Local, Logical, Owned, Real, Str, Vector,
            safe,
        },
        http::FetchError,
        interp,
        platform::{Iconv, IconvStop, convert_all},
        strings::NamePattern,
        unwind::{R, error},
        values::{
            self, alloc, get_attr, length, nil, scalar_bool, scalar_integer, scalar_real,
            scalar_string, string_vector, symbols,
        },
    },
    heap::{
        GcStress,
        object::{NA_INTEGER, NA_LOGICAL, NA_REAL, Sexp, SexpType, gp, is_na_real},
        strings::Encoding,
    },
    smallvec::SmallVec,
    std::{
        borrow::Cow,
        io::{Read, Write},
        num::NonZeroU32,
        path::{Path, PathBuf},
        sync::atomic::{AtomicBool, Ordering},
        time::{Duration, Instant},
    },
};

/// The builtin `$function`, which reads its strings as text, so it refuses one declared as bytes
/// in any argument before it runs.
macro_rules! translated {
    ($function:path) => {{
        unsafe fn entry(call: &Call<'_>) -> R<Sexp> {
            for index in 0..call.args.len() {
                values::refuse_bytes(call.arg(index))?;
            }
            $function(call)
        }
        entry
    }};
}

pub const BUILTINS: &[BuiltinDef] = &[
    internal("ryThreadPoolStarted", 0, safe!(do_thread_pool_started)),
    builtin(".ry_view", 2, do_ry_view).invisible(),
    internal("internalsID", 0, |_| unsafe { scalar_string(INTERNALS_ID) }),
    internal("eSoftVersion", 0, do_esoft_version),
    internal("pcre_config", 0, |_| unsafe {
        // PCRE2 from 10.30 on matches without recursion, so it never needs the C stack.
        let result = values::logical_vector(&[1, 1, 1, 0])?;
        let names = string_vector(&["UTF-8", "Unicode properties", "JIT", "stack"])?;
        values::set_attr(result, symbols().names, names)?;
        Ok(result)
    }),
    internal("setNumMathThreads", 1, |_| unsafe { scalar_integer(1) }),
    internal("setMaxNumMathThreads", 1, |_| unsafe { scalar_integer(1) }),
    internal("isatty", 1, |call| unsafe {
        let descriptor = values::as_integer_scalar_warning(call.arg(0))?;
        scalar_bool(descriptor >= 0 && libc::isatty(descriptor) == 1)
    }),
    internal("readRenviron", 1, do_read_renviron).invisible(),
    internal("debug", 3, |call| unsafe {
        let function = debugged_function(call)?;
        function.set_gp_bits(gp::CLOSURE_DEBUG, true);
        crate::bytecode::drop_fast_path(function);
        Ok(nil())
    })
    .invisible(),
    internal("undebug", 1, |call| unsafe {
        let function = debugged_function(call)?;
        if !function.has_gp(gp::CLOSURE_DEBUG) {
            crate::conditions::warning_call(call.call, "argument is not being debugged")?;
        }
        function.set_gp_bits(gp::CLOSURE_DEBUG, false);
        crate::bytecode::drop_fast_path(function);
        Ok(nil())
    })
    .invisible(),
    internal("debugonce", 3, |call| unsafe {
        let function = debugged_function(call)?;
        function.set_gp_bits(gp::CLOSURE_STEP, true);
        crate::bytecode::drop_fast_path(function);
        Ok(nil())
    })
    .invisible(),
    internal("isdebugged", 1, |call| unsafe {
        scalar_bool(debugged_function(call)?.has_gp(gp::CLOSURE_DEBUG))
    }),
    internal("debugOnOff", 1, safe!(do_debug_on_off)),
    internal("traceOnOff", 1, safe!(do_trace_on_off)),
    internal("browserText", 1, |call| {
        Err(call.error("no browser context to query"))
    }),
    internal("browserCondition", 1, |call| {
        Err(call.error("no browser context to query"))
    }),
    internal("browserSetDebug", 1, |_| Ok(nil())).invisible(),
    internal("memory.profile", 0, |_| unsafe {
        values::integer_vector(&[])
    }),
    internal("file.symlink", 2, |call| unsafe {
        link_paths(call, "symlink", |from, to| {
            crate::platform::symlink(Path::new(from), Path::new(to))
        })
    }),
    internal("file.link", 2, |call| unsafe {
        link_paths(call, "link", |from, to| std::fs::hard_link(from, to))
    }),
    internal("setFileTime", 2, translated!(do_sys_set_file_time)).invisible(),
    // GNU R's `R_ShowFiles` sends each header, a blank line, the file and a newline through the
    // pager; ry's console is the pager, so the same text goes to the console.
    internal("file.show", 5, |call| unsafe {
        let delete = values::as_logical_scalar(call.arg(3)) == 1;
        let mut text = Vec::new();
        for index in 0..length(call.arg(0)) {
            let Some(path) = values::string_at(call.arg(0), index) else {
                continue;
            };
            if let Some(header) = values::string_at(call.arg(1), index)
                && !header.is_empty()
            {
                text.extend_from_slice(format!("{header}\n\n").as_bytes());
            }
            let expanded = crate::connections::expand_path(&path);
            match std::fs::read(&expanded) {
                Ok(contents) => {
                    text.extend_from_slice(&contents);
                    text.push(b'\n');
                    if delete {
                        // GNU R's pager ignores a failed removal too.
                        std::fs::remove_file(&expanded).ok();
                    }
                }
                Err(failure) => text.extend_from_slice(
                    format!(
                        "Cannot open file '{path}': {}\n\n",
                        crate::connections::os_message(&failure)
                    )
                    .as_bytes(),
                ),
            }
        }
        crate::write_console(&text, false);
        Ok(nil())
    })
    .invisible(),
    internal("file.choose", 1, |call| {
        Err(call.error("file.choose() needs an interactive session"))
    }),
    internal("curlVersion", 0, |_| unsafe { curl_version() }),
    internal("curlGetHeaders", 5, do_curl_get_headers),
    internal("curlDownload", 6, do_curl_download),
    internal("machine", 0, |_| unsafe { scalar_string("Unix") }),
    internal("R.home", 0, |_| unsafe { scalar_string(&r_home()) }),
    internal("Sys.getenv", 2, do_sys_getenv),
    internal("Sys.setenv", 2, do_sys_setenv).invisible(),
    internal("Sys.unsetenv", 1, translated!(do_sys_unsetenv)).invisible(),
    internal("commandArgs", 0, |_| unsafe {
        string_vector(&interp().command_args)
    }),
    builtin("proc.time", 0, do_proc_time),
    internal("Sys.time", 0, do_sys_time),
    internal("date", 0, |_| unsafe {
        let now = now_seconds();
        let local = resolve_zone("");
        let (offset, _, zone) = local.offset_at(now);
        let mut text = String::new();
        format_broken_down(
            &broken_down(now + offset as f64),
            "%a %b %d %H:%M:%S %Y",
            zone.as_str(),
            offset,
            &mut text,
        );
        scalar_string(&text)
    }),
    internal("file.exists", 1, |call| unsafe {
        map_paths(call, "invalid 'file' argument", |path| {
            Path::new(path).exists()
        })
    }),
    internal("dir.exists", 1, |call| unsafe {
        map_paths(call, "invalid filename argument", |path| {
            Path::new(path).is_dir()
        })
    }),
    internal("file.info", 2, translated!(do_file_info)),
    internal("list.files", -1, translated!(do_list_files)),
    internal("list.dirs", 3, translated!(do_list_dirs)),
    internal("normalizePath", 3, translated!(do_normalize_path)),
    internal("path.expand", 1, |call| unsafe {
        if call.arg(0).kind() != SexpType::String {
            return Err(error("invalid 'path' argument"));
        }
        map_strings(call, crate::connections::expand_path)
    }),
    internal("basename", 1, |call| unsafe {
        map_strings(call, |path| base_name(path, cfg!(windows)))
    }),
    internal("dirname", 1, |call| unsafe {
        map_strings(call, |path| {
            dir_name(&crate::connections::expand_path(path), cfg!(windows))
        })
    }),
    internal("file.path", 2, safe!(do_file_path)),
    internal("tempfile", 3, do_tempfile),
    internal("tempdir", 1, do_tempdir),
    internal("unlink", 4, translated!(do_unlink)).invisible(),
    internal("file.remove", 1, |call| unsafe {
        map_files(call, "invalid first filename", true, "remove", |path| {
            // As C's `remove()`, which also removes an empty directory.
            if std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir()) {
                std::fs::remove_dir(path)
            } else {
                std::fs::remove_file(path)
            }
        })
    }),
    internal("file.rename", 2, translated!(do_file_rename)),
    internal("file.create", 2, |call| unsafe {
        let show_warnings = values::as_logical_scalar(call.arg(1)) == 1;
        map_files(
            call,
            "invalid filename argument",
            show_warnings,
            "create",
            |path| std::fs::write(path, b""),
        )
    }),
    internal("file.append", 2, translated!(do_file_append)),
    internal("file.copy", 6, translated!(do_file_copy)),
    internal("dir.create", 4, translated!(do_dir_create)).invisible(),
    internal("file.access", 2, translated!(do_file_access)),
    internal("getwd", 0, |_| unsafe {
        scalar_string(&working_directory())
    }),
    internal("setwd", 1, translated!(do_setwd)).invisible(),
    internal("Sys.glob", 2, translated!(do_sys_glob)),
    internal("Sys.readlink", 1, translated!(do_sys_readlink)),
    internal("Sys.which", 1, do_sys_which),
    internal("ryOsVersion", 0, do_os_version),
    internal("Sys.chmod", 3, translated!(do_sys_chmod)).invisible(),
    internal("Sys.umask", 1, do_sys_umask).keep_visibility(),
    internal("Sys.getpid", 0, |_| unsafe {
        scalar_integer(std::process::id() as i32)
    }),
    internal("Sys.info", 0, do_sys_info),
    // `R_compiled_by()`: GNU R reports the C and Fortran compilers that built it, and "" for
    // one it does not know. ry's runtime is Rust, built by neither.
    internal("compilerVersion", 0, safe!(do_compiler_version)),
    internal("Sys.setlocale", 2, do_sys_setlocale),
    internal("Sys.getlocale", 1, do_sys_getlocale),
    internal("l10n_info", 0, do_l10n_info),
    internal("Sys.localeconv", 0, do_sys_localeconv),
    internal("Sys.sleep", 1, |call| unsafe {
        {
            let seconds = values::as_real_scalar_warning(call.arg(0))?;
            if seconds.is_nan() || seconds < 0.0 {
                return Err(error("invalid 'time' value"));
            }
            if seconds.is_finite() && seconds > 0.0 {
                let total = Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX);
                // Slept in slices, so Ctrl-C stops the wait within one slice.
                let slice = Duration::from_millis(20);
                let start = Instant::now();
                while let Some(left) = total
                    .checked_sub(start.elapsed())
                    .filter(|left| !left.is_zero())
                {
                    crate::unwind::check_interrupt_while_waiting()?;
                    // GNU R answers help server requests while it sleeps.
                    crate::help_server::wait_and_serve(left.min(slice))?;
                }
            }
            crate::unwind::check_user_interrupt()?;
            Ok(nil())
        }
    })
    .invisible(),
    internal("Version", 0, do_version),
    internal("capabilities", 0, do_capabilities),
    internal("capabilitiesX11", 0, |_| unsafe { scalar_bool(false) }),
    internal("gc", 3, do_gc),
    internal("gcinfo", 1, do_gcinfo).invisible(),
    internal("gctorture", 1, do_gctorture).invisible(),
    internal("gctorture2", 3, do_gctorture2).invisible(),
    builtin("gc.time", -1, do_gc_time),
    internal("mem.maxVSize", 1, |_| unsafe { scalar_real(f64::INFINITY) }),
    internal("mem.maxNSize", 1, |_| unsafe { scalar_real(f64::INFINITY) }),
    internal("quit", 3, do_quit),
    internal("system", -1, translated!(do_system)).keep_visibility(),
    internal("Cstack_info", 0, |_| unsafe { cstack_info() }),
    internal("setTimeLimit", 3, |call| unsafe {
        crate::time_limits::set_time_limit(
            values::as_real_scalar_warning(call.arg(0))?,
            values::as_real_scalar_warning(call.arg(1))?,
            values::as_logical_scalar(call.arg(2)) == 1,
        );
        Ok(nil())
    })
    .invisible(),
    internal("setSessionTimeLimit", 2, |call| unsafe {
        crate::time_limits::set_session_time_limit(
            values::as_real_scalar_warning(call.arg(0))?,
            values::as_real_scalar_warning(call.arg(1))?,
        );
        Ok(nil())
    })
    .invisible(),
    internal("reg.finalizer", 3, do_reg_finalizer),
    internal("traceback", 1, |call| unsafe {
        crate::conditions::traceback_calls(
            values::as_integer_scalar_warning(call.arg(0))?.max(0) as usize
        )
    }),
    internal(".traceback", 1, |_| Ok(nil())),
    internal("Sys.setFileTime", 2, |_| unsafe { scalar_bool(true) }).invisible(),
    internal("Encoding", 1, do_encoding),
    internal("setEncoding", 2, do_set_encoding),
    builtin("enc2native", 1, do_enc2native),
    builtin("enc2utf8", 1, do_enc2utf8),
    internal("iconv", 6, do_iconv),
    internal("validUTF8", 1, valid_strings::<0>),
    internal(
        "validEnc",
        1,
        valid_strings::<{ heap::object::gp::LATIN1 | heap::object::gp::BYTES }>,
    ),
    internal("as.POSIXlt", 2, do_as_posixlt),
    internal("as.POSIXct", 2, safe!(do_as_posixct)),
    internal("format.POSIXlt", -1, safe!(do_format_posixlt)),
    internal("strptime", 3, translated!(do_strptime)),
    internal("Date2POSIXlt", 2, do_date_to_posixlt),
    internal("POSIXlt2Date", 1, safe!(do_posixlt_to_date)),
    internal("balancePOSIXlt", 3, |call| unsafe {
        let flag = |index: usize, name: &str| match values::as_logical_scalar(call.arg(index)) {
            NA_LOGICAL => Err(error(format!("invalid '{name}' argument"))),
            flag => Ok(flag != 0),
        };
        let fill_only = flag(1, "fill.only")?;
        let classed = flag(2, "classed")?;
        balance_posixlt(call.arg(0), fill_only, classed)
    }),
    builtin("unCfillPOSIXlt", 1, |call| unsafe {
        // The result is unclassed, which lets `lapply` iterate over the fields.
        balance_posixlt(call.arg(0), true, false)
    }),
    // Without an attached debug adapter, `browser()` continues as it does in a non-interactive
    // GNU R session, which `R CMD check` and testthat turn into an error.
    special("browser", -1, |call| unsafe {
        crate::debugger::browser()?;
        let checked = std::env::var("_R_CHECK_BROWSER_NONINTERACTIVE_")
            .is_ok_and(|value| matches!(value.as_str(), "true" | "TRUE" | "True" | "T"));
        if !crate::interp().interactive && checked {
            return Err(call.error("non-interactive browser() -- left over from debugging?"));
        }
        Ok(nil())
    })
    .seen_as(SexpType::Builtin)
    .invisible(),
    builtin("tracemem", 1, |call| unsafe {
        scalar_string(&format!("<{:p}>", call.arg(0).as_ptr()))
    }),
    builtin("untracemem", 1, |_| Ok(nil())).invisible(),
    builtin("retracemem", -1, |_| Ok(nil())).invisible(),
    builtin(".primTrace", 1, |call| Ok(call.arg(0))).invisible(),
    builtin(".primUntrace", 1, |call| Ok(call.arg(0))).invisible(),
    internal("tzone_name", 0, |_| unsafe {
        scalar_string(&session_zone_name())
    }),
    internal("bindtextdomain", 2, do_bindtextdomain),
    internal("gettext", 3, |call| {
        check_domain(call.arg(0))?;
        Ok(call.arg(1))
    }),
    internal("ngettext", 4, do_ngettext),
    internal("enc2native", 1, do_enc2native),
    internal("crc64", 1, |call| unsafe {
        scalar_string(&crc64_hex(
            values::first_string(call.arg(0))
                .unwrap_or_default()
                .as_bytes(),
        ))
    }),
    internal("mkjunction", 2, |_| unsafe { scalar_bool(false) }),
    internal("pkgload", -1, |_| Ok(nil())),
];

/// GNU R's identifier for its internals interface, which `loadNamespace` compares against the one a
/// package with compiled code recorded when it was installed. Matching it lets packages installed by
/// GNU R 4.3 load unchanged.
const INTERNALS_ID: &str = "2fdf6c18-697a-4ba7-b8ef-11c0d92f1327";

/// The R home whose base packages the session loads: the one `R_HOME` names, else ry's own base
/// R tree (`rcmd::base::installed`). A host that carries the tree inside its executable
/// extracts it and sets `R_HOME` before the session starts. When neither exists this is GNU
/// R's usual home, so `R.home()` still answers; [`missing_r_home`] says why.
pub fn r_home() -> String {
    located_r_home()
        .clone()
        .unwrap_or_else(|_| FALLBACK_R_HOME.to_owned())
}

/// The message a host prints, before starting a session, when no base R was found: what ry
/// looked for and how to fix it.
pub fn missing_r_home() -> Option<String> {
    located_r_home().as_ref().err().cloned()
}

/// GNU R's usual home on the platform, which `R.home()` reports when no base R was found.
#[cfg(target_os = "macos")]
const FALLBACK_R_HOME: &str = "/Library/Frameworks/R.framework/Resources";
#[cfg(not(target_os = "macos"))]
const FALLBACK_R_HOME: &str = "/usr/lib/R";

fn located_r_home() -> &'static Result<String, String> {
    static HOME: std::sync::OnceLock<Result<String, String>> = std::sync::OnceLock::new();
    HOME.get_or_init(find_r_home)
}

/// An R home is usable when it holds base R's R code, which the session sources first. A set
/// `R_HOME` is authoritative, as it is for GNU R, so an unusable one is not searched past. A
/// GNU R installation is used only when `R_HOME` names it, which is how a session emulates an
/// older R.
fn find_r_home() -> Result<String, String> {
    let usable = |home: &Path| rcmd::base::holds_base_r(home);
    // An exported but empty R_HOME, as some env files leave it, names no directory.
    if let Some(home) = std::env::var("R_HOME").ok().filter(|home| !home.is_empty()) {
        if usable(Path::new(&home)) {
            return Ok(home);
        }
        return Err(format!(
            "ry: R_HOME is {home}, which holds no base R (no library/base/R/base)\n  \
             fix: unset R_HOME to use ry's own base R, or set it to the directory a GNU R's \
             `R RHOME` prints\n"
        ));
    }
    match rcmd::base::installed() {
        Some(base) if usable(&base) => Ok(base.to_string_lossy().into_owned()),
        Some(base) => Err(format!(
            "ry: ry's base R at {} is incomplete (no library/base/R/base)\n  fix: rebuild it \
             with `just base-r`\n",
            base.display()
        )),
        None => Err(
            "ry: ry's base R was not found: R_HOME and RY_BASE_R are not set, and no \
             base-r directory is beside the executable\n  fix: build it with `just base-r`, \
             or set R_HOME to a GNU R installation\n"
                .to_owned(),
        ),
    }
}

/// The session's temporary directory, which `tempdir()` returns and native code reads as
/// `R_TempDir`. As in GNU R it is a fresh `RtmpXXXXXX` under the first of `R_TMPDIR`, `TMPDIR`,
/// `TMP` and `TEMP` that names a writable directory, created on first use and removed when the
/// session ends.
pub fn session_temp_dir() -> Result<&'static str, String> {
    if let Some(Ok(renewed)) = RENEWED_SESSION_TEMP.get() {
        return Ok(renewed.path.as_str());
    }
    SESSION_TEMP
        .get_or_init(create_session_temp_dir)
        .as_ref()
        .map(|temp| temp.path.as_str())
        .map_err(Clone::clone)
}

/// Gives a forked process a session temporary directory of its own, which it then owns and
/// removes, so that a worker's files cannot collide with its siblings'. The directory it
/// inherited stays its parent's. A process renews it once; a second call returns the same one.
pub fn renew_session_temp_dir() -> Result<&'static str, String> {
    RENEWED_SESSION_TEMP
        .get_or_init(create_session_temp_dir)
        .as_ref()
        .map(|temp| temp.path.as_str())
        .map_err(Clone::clone)
}

static THREAD_POOL: AtomicBool = AtomicBool::new(false);

/// Records that this process may have started a thread pool, such as the one Polars runs table
/// queries on, so that `.Internal(ryThreadPoolStarted())` tells a caller a forked child cannot
/// use it.
pub fn note_thread_pool() {
    THREAD_POOL.store(true, Ordering::Relaxed);
}

/// `.Internal(ryThreadPoolStarted())`: whether this process may have started a thread pool,
/// which a forked child inherits only as memory, without its threads.
fn do_thread_pool_started<'s>(context: &mut Cx<'s>, _arguments: &Args<'_, 's>) -> R<Local<'s>> {
    handles::logical_constant(context, i32::from(THREAD_POOL.load(Ordering::Relaxed)))
}

/// Removes the session's temporary directory. Only the process that created it does: a forked
/// child shares the path but must leave the directory to its parent.
pub fn remove_session_temp_dir() {
    let renewed = RENEWED_SESSION_TEMP
        .get()
        .and_then(|temp| temp.as_ref().ok());
    let Some(temp) = renewed.or_else(|| SESSION_TEMP.get()?.as_ref().ok()) else {
        return;
    };
    if temp.owner != std::process::id() {
        return;
    }
    // Windows cannot remove a directory that is some process's working directory, and a session
    // can end inside its temporary directory (`R CMD build` exits from there when it fails).
    if let Ok(current) = std::env::current_dir()
        && let Some(outside) = directory_outside(&current, Path::new(&temp.path))
        && let Err(failure) = std::env::set_current_dir(&outside)
    {
        eprintln!(
            "ry: cannot leave the temporary directory for '{}': {failure}",
            outside.display()
        );
    }
    match std::fs::remove_dir_all(&temp.path) {
        Err(failure) if failure.kind() != std::io::ErrorKind::NotFound => {
            eprintln!(
                "ry: cannot remove the temporary directory '{}': {failure}",
                temp.path
            );
        }
        Ok(()) | Err(_) => {}
    }
}

/// Where to move a working directory `current` that lies inside `directory`, so that
/// `directory` can be removed: its parent. Both are canonicalized first, because the same
/// Windows directory has several spellings (`RUNNER~1` and `runneradmin`, with or without the
/// `\\?\` prefix).
fn directory_outside(current: &Path, directory: &Path) -> Option<std::path::PathBuf> {
    let canonical = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.into());
    let directory = canonical(directory);
    if !canonical(current).starts_with(&directory) {
        return None;
    }
    directory.parent().map(Path::to_path_buf)
}

struct SessionTemp {
    path: String,
    owner: u32,
}

static SESSION_TEMP: std::sync::OnceLock<Result<SessionTemp, String>> = std::sync::OnceLock::new();
static RENEWED_SESSION_TEMP: std::sync::OnceLock<Result<SessionTemp, String>> =
    std::sync::OnceLock::new();

fn create_session_temp_dir() -> Result<SessionTemp, String> {
    let root = ["R_TMPDIR", "TMPDIR", "TMP", "TEMP"]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|candidate| {
            !candidate.is_empty() && crate::platform::writable_directory(candidate.as_ref())
        })
        .unwrap_or_else(|| {
            // Windows has no `/tmp`; its own temporary directory comes from the same variables
            // and then the user's profile.
            if cfg!(windows) {
                std::env::temp_dir().to_string_lossy().into_owned()
            } else {
                "/tmp".to_owned()
            }
        });
    let separator = std::path::MAIN_SEPARATOR;
    let path = crate::platform::make_temp_dir(&format!("{root}{separator}RtmpXXXXXX"))
        .map_err(|_| "cannot create 'R_TempDir'".to_owned())?;
    Ok(SessionTemp {
        path,
        owner: std::process::id(),
    })
}

/// `tempdir(check)`: with `check`, a session directory something deleted is created again at
/// the same path, because native code already holds that path as `R_TempDir`. GNU R picks a
/// fresh name instead; keeping the name is safe only because the directory is created
/// private and a directory that already exists must belong to this user.
unsafe fn do_tempdir(call: &Call<'_>) -> R<Sexp> {
    let path = session_temp_dir().map_err(|message| call.error(message))?;
    if values::as_logical_scalar(call.arg(0)) == 1
        && !crate::platform::ensure_private_dir(path.as_ref())
    {
        return Err(call.error("cannot create 'R_TempDir'"));
    }
    scalar_string(path)
}

/// `.ry_view(x, title)`, behind ry's `View()`: opens a lazy view of `x` in the editors connected
/// to the console. Only the rows an editor scrolls to are ever formatted.
unsafe fn do_ry_view(call: &Call<'_>) -> R<Sexp> {
    let title = values::as_string_scalar(call.arg(1))?.unwrap_or_default();
    crate::console_server::show(call.arg(0), &title).map_err(error)?;
    Ok(call.arg(0))
}

/// `Sys.which` as base R's Windows code calls it: each name's program on `PATH`, with `PATHEXT`
/// suffixes tried when the name has none, as a forward-slash path named by the name, or "".
/// Unix base R finds programs with `command -v` in R code instead.
unsafe fn do_sys_which(call: &Call<'_>) -> R<Sexp> {
    let names = call.arg(0);
    let result = map_strings(call, |name| {
        find_program(name)
            .map(|path| path.display().to_string().replace('\\', "/"))
            .unwrap_or_default()
    })?;
    if names != nil() {
        values::set_attr(result, symbols().names, names)?;
    }
    Ok(result)
}

/// `utils:::.osVersion()` on Linux, read from `/etc/os-release` without the two shells the R
/// code starts (`Sys.which("uname")` and `uname -a`, of whose output it reads only the kernel
/// name). NULL where the R code has to run: another system, no `uname` on `PATH`, or an
/// `os-release` that is missing, not UTF-8, or names the system only in an unusual way.
unsafe fn do_os_version(_call: &Call<'_>) -> R<Sexp> {
    if !cfg!(target_os = "linux") || find_program("uname").is_none() {
        return Ok(nil());
    }
    // `readLines()` warns on an incomplete last line or a NUL, splits at a lone carriage return,
    // and leaves a non-ASCII name unmarked, so such a file takes GNU R's own code.
    let Ok(text) = std::fs::read_to_string("/etc/os-release") else {
        return Ok(nil());
    };
    if !text.is_ascii() || !text.ends_with('\n') || text.contains(['\r', '\0']) {
        return Ok(nil());
    }
    let named = |prefix: &str| text.lines().find_map(|line| line.strip_prefix(prefix));
    let name = if let Some(name) = named("PRETTY_NAME=") {
        name
    } else if text.lines().any(|line| line.starts_with("NAME")) {
        let Some(name) = named("NAME=") else {
            return Ok(nil());
        };
        name
    } else {
        "Linux (unknown distro)"
    };
    // `sub("\"(.*)\"", "\\1", name)`: the text between the first and the last quote.
    match (name.find('"'), name.rfind('"')) {
        (Some(first), Some(last)) if first < last => scalar_string(&format!(
            "{}{}{}",
            &name[..first],
            &name[first + 1..last],
            &name[last + 1..]
        )),
        _ => scalar_string(name),
    }
}

fn find_program(name: &str) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    let candidate = Path::new(name);
    let extensions: Vec<String> = if candidate.extension().is_some() || !cfg!(windows) {
        vec![String::new()]
    } else {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_owned())
            .split(';')
            .filter(|extension| !extension.is_empty())
            .map(|extension| extension.to_ascii_lowercase())
            .chain([String::new()])
            .collect()
    };
    let directories: Vec<PathBuf> = if candidate.components().count() > 1 {
        vec![PathBuf::new()]
    } else {
        std::env::var_os("PATH")
            .map(|path| std::env::split_paths(&path).collect())
            .unwrap_or_default()
    };
    first_program_file(&directories, name, &extensions)
}

/// The program a Unix `which` finds for `name`: `name` itself when it holds a slash, otherwise
/// the first executable file of that name in a `PATH` directory, where an empty entry is the
/// working directory, reported as `./name`. `None` for an empty name or where nothing executable
/// matches.
#[cfg(unix)]
pub(crate) fn which(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let executable = |path: &Path| {
        path.metadata()
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    };
    if name.is_empty() {
        return None;
    }
    if name.contains('/') {
        let path = PathBuf::from(name);
        return executable(&path).then_some(path);
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).find_map(|directory| {
        let candidate = if directory.as_os_str().is_empty() {
            Path::new(".").join(name)
        } else {
            directory.join(name)
        };
        executable(&candidate).then_some(candidate)
    })
}

/// The first file `name` with one of `extensions` added names in one of `directories`, trying
/// every extension in a directory before the next directory.
fn first_program_file(
    directories: &[PathBuf],
    name: &str,
    extensions: &[impl AsRef<str>],
) -> Option<PathBuf> {
    directories.iter().find_map(|directory| {
        extensions.iter().find_map(|extension| {
            let path = directory.join(format!("{name}{}", extension.as_ref()));
            path.is_file().then_some(path)
        })
    })
}

unsafe fn map_strings(call: &Call<'_>, function: impl Fn(&str) -> String) -> R<Sexp> {
    let paths = call.arg(0);
    if paths.kind() != SexpType::String {
        return Err(error("a character vector argument expected"));
    }
    values::refuse_bytes(paths)?;
    let count = length(paths);
    let result = alloc(SexpType::String, count)?;
    for index in 0..count {
        let charsxp = match values::string_at(paths, index) {
            Some(path) => values::mkchar(&function(&path))?,
            None => values::na_string(),
        };
        values::set_elt(result, index, charsxp);
    }
    Ok(result)
}

/// `Sys.readlink`: "" for a path that is not a symbolic link, and `NA` when it cannot be read
/// at all (a missing path, or "" itself), as GNU R maps `readlink`'s errors. GNU R on Windows
/// answers "" for every path.
unsafe fn do_sys_readlink(call: &Call<'_>) -> R<Sexp> {
    let paths = call.arg(0);
    if paths.kind() != SexpType::String {
        return Err(error("invalid 'paths' argument"));
    }
    let count = length(paths);
    let result = alloc(SexpType::String, count)?;
    for index in 0..count {
        let path =
            values::string_at(paths, index).map(|path| crate::connections::expand_path(&path));
        let target = match path.as_deref().map(std::fs::read_link) {
            Some(_) if cfg!(windows) => Some(String::new()),
            Some(Ok(target)) => Some(target.display().to_string()),
            Some(Err(error)) if error.raw_os_error() == Some(libc::EINVAL) => Some(String::new()),
            Some(Err(_)) | None => None,
        };
        let charsxp = match target {
            Some(target) => values::mkchar(&target)?,
            None => values::na_string(),
        };
        values::set_elt(result, index, charsxp);
    }
    Ok(result)
}

/// One logical per path of the first argument; `refusal` is the error for one that holds none.
unsafe fn map_paths(call: &Call<'_>, refusal: &str, function: impl Fn(&str) -> bool) -> R<Sexp> {
    let paths = call.arg(0);
    if paths.kind() != SexpType::String {
        return Err(error(refusal));
    }
    values::refuse_bytes(paths)?;
    let count = length(paths);
    let result = alloc(SexpType::Logical, count)?;
    for index in 0..count {
        values::ints_mut(result)[index] = match values::string_at(paths, index) {
            Some(path) => function(&crate::connections::expand_path(&path)) as i32,
            None => 0,
        };
    }
    Ok(result)
}

/// [`map_paths`] for a change to each file, warning of the ones that fail with what the change
/// is called.
unsafe fn map_files(
    call: &Call<'_>,
    refusal: &str,
    show_warnings: bool,
    verb: &str,
    change: impl Fn(&str) -> std::io::Result<()>,
) -> R<Sexp> {
    let paths = call.arg(0);
    if paths.kind() != SexpType::String {
        return Err(error(refusal));
    }
    values::refuse_bytes(paths)?;
    let result = alloc(SexpType::Logical, length(paths))?;
    for index in 0..length(paths) {
        let Some(path) = values::string_at(paths, index) else {
            values::ints_mut(result)[index] = 0;
            continue;
        };
        let changed = change(&crate::connections::expand_path(&path));
        values::ints_mut(result)[index] = changed.is_ok() as i32;
        if let Err(failure) = changed
            && show_warnings
        {
            crate::conditions::warning(format!(
                "cannot {verb} file '{path}', reason '{}'",
                crate::connections::os_message(&failure)
            ))?;
        }
    }
    Ok(result)
}

/// `file.append(file1, file2)`: appends each `file2` to the recycled `file1`, reporting per pair
/// whether it succeeded. A missing or unreadable `file2` is a failure, not an error.
unsafe fn do_file_append(call: &Call<'_>) -> R<Sexp> {
    let (targets, sources) = (call.arg(0), call.arg(1));
    for (paths, name) in [(targets, "file1"), (sources, "file2")] {
        if paths.kind() != SexpType::String {
            return Err(error(format!("invalid '{name}' argument")));
        }
    }
    if length(targets) == 0 {
        return Err(error("nothing to append to"));
    }
    let count = if length(sources) == 0 {
        0
    } else {
        length(targets).max(length(sources))
    };
    let result = alloc(SexpType::Logical, count)?;
    for index in 0..count {
        let target = values::string_at(targets, index % length(targets));
        let source = values::string_at(sources, index % length(sources));
        let appended = match (target, source) {
            (Some(target), Some(source)) => append_file(
                &crate::connections::expand_path(&target),
                &crate::connections::expand_path(&source),
            )
            .is_ok(),
            _ => false,
        };
        values::ints_mut(result)[index] = appended as i32;
    }
    Ok(result)
}

/// `file.copy(from, to, overwrite, recursive, copy.mode, copy.date)`. The R closure handles copies
/// to file names itself and calls this only when `to` is one existing directory, so each `from`
/// lands at `to/basename(from)`. A directory is copied only when `recursive` is TRUE.
unsafe fn do_file_copy(call: &Call<'_>) -> R<Sexp> {
    let (sources, target) = (call.arg(0), call.arg(1));
    if sources.kind() != SexpType::String {
        return Err(error("invalid 'from' argument"));
    }
    let Some(target) = values::first_string(target) else {
        return Err(error("invalid 'to' argument"));
    };
    let options = CopyOptions {
        overwrite: values::as_logical_scalar(call.arg(2)) == 1,
        recursive: values::as_logical_scalar(call.arg(3)) == 1,
        mode: values::as_logical_scalar(call.arg(4)) == 1,
        date: values::as_logical_scalar(call.arg(5)) == 1,
    };
    let directory = Path::new(&crate::connections::expand_path(&target)).to_path_buf();
    let result = alloc(SexpType::Logical, length(sources))?;
    for index in 0..length(sources) {
        let mut copied = false;
        if let Some(source) = values::string_at(sources, index) {
            let source = Path::new(&crate::connections::expand_path(&source)).to_path_buf();
            if let Some(name) = source.file_name() {
                let destination = directory.join(name);
                match copy_entry(&source, &destination, &options) {
                    Ok(outcome) => copied = outcome,
                    Err(failure) => crate::conditions::warning(format!(
                        "problem copying {} to {}: {}",
                        source.display(),
                        destination.display(),
                        crate::connections::os_message(&failure)
                    ))?,
                }
            }
        }
        values::ints_mut(result)[index] = copied as i32;
    }
    Ok(result)
}

struct CopyOptions {
    overwrite: bool,
    recursive: bool,
    mode: bool,
    date: bool,
}

/// Copies one file or directory tree, reporting FALSE for anything skipped: a directory without
/// `recursive`, or an existing file without `overwrite`.
fn copy_entry(source: &Path, target: &Path, options: &CopyOptions) -> std::io::Result<bool> {
    let metadata = std::fs::metadata(source)?;
    if metadata.is_dir() {
        if !options.recursive {
            return Ok(false);
        }
        if !target.is_dir() {
            std::fs::create_dir(target)?;
        }
        let mut copied = true;
        for entry in std::fs::read_dir(source)? {
            let entry = entry?;
            copied &= copy_entry(&entry.path(), &target.join(entry.file_name()), options)?;
        }
        if options.mode {
            std::fs::set_permissions(target, metadata.permissions())?;
        }
        return Ok(copied);
    }
    if target.exists() && !options.overwrite {
        return Ok(false);
    }
    std::fs::copy(source, target)?;
    if options.mode {
        std::fs::set_permissions(target, metadata.permissions())?;
    }
    if options.date {
        std::fs::File::options()
            .write(true)
            .open(target)?
            .set_modified(metadata.modified()?)?;
    }
    Ok(true)
}

fn append_file(target: &str, source: &str) -> std::io::Result<()> {
    let bytes = std::fs::read(source)?;
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(target)?;
    file.write_all(&bytes)
}

pub(crate) unsafe fn do_sys_getenv(call: &Call<'_>) -> R<Sexp> {
    values::refuse_bytes(call.arg(0))?;
    values::refuse_bytes(call.arg(1))?;
    let names = call.arg(0);
    let unset = call.arg(1);
    if names.kind() != SexpType::String || unset.kind() != SexpType::String || length(unset) != 1 {
        return Err(error("wrong type for argument"));
    }
    if length(names) == 0 {
        // `vars()` panics on a variable that is not UTF-8.
        let mut entries: Vec<String> = std::env::vars_os()
            .map(|(name, value)| format!("{}={}", name.to_string_lossy(), value.to_string_lossy()))
            .collect();
        entries.sort();
        return string_vector(&entries);
    }
    let unset = call.arg(1).element(0);
    let count = length(names);
    let result = alloc(SexpType::String, count)?;
    crate::heap().root(result);
    let texts: SmallVec<[Cow<'_, str>; 4]> = (0..count)
        .map(|index| values::char_str(names.element(index)))
        .collect();
    let keys: SmallVec<[&[u8]; 4]> = texts.iter().map(|text| text.as_bytes()).collect();
    let mut found: SmallVec<[bool; 4]> = smallvec::smallvec![false; count];
    let mut failure = None;
    scan_environment(&keys, |index, value| {
        if failure.is_some() {
            return;
        }
        found[index] = true;
        match environment_charsxp(value) {
            Ok(charsxp) => values::set_elt(result, index, charsxp),
            Err(unwind) => failure = Some(unwind),
        }
    });
    if let Some(unwind) = failure {
        return Err(unwind);
    }
    for (index, &present) in found.iter().enumerate() {
        if !present {
            values::set_elt(result, index, unset);
        }
    }
    Ok(result)
}

/// A variable's value as a CHARSXP: UTF-8 when it is valid UTF-8, and the native bytes otherwise.
unsafe fn environment_charsxp(value: &[u8]) -> R<Sexp> {
    match std::str::from_utf8(value) {
        Ok(text) => values::mkchar(text),
        Err(_) => values::mkchar_bytes(value, Encoding::Native),
    }
}

pub(crate) unsafe fn do_sys_setenv(call: &Call<'_>) -> R<Sexp> {
    values::refuse_bytes(call.arg(0))?;
    values::refuse_bytes(call.arg(1))?;
    let names = call.arg(0);
    let new_values = call.arg(1);
    if names.kind() != SexpType::String || new_values.kind() != SexpType::String {
        return Err(error("wrong type for argument"));
    }
    if length(new_values) != length(names) {
        return Err(error(if r_at_least(4, 4) {
            "'names' and 'val' are of different lengths"
        } else {
            "wrong length for argument"
        }));
    }
    let count = length(names);
    let result = alloc(SexpType::Logical, count)?;
    // GNU R translates an `NA` element to the text "NA".
    let texts: SmallVec<[Cow<'_, str>; 4]> = (0..count)
        .map(|index| values::char_str(names.element(index)))
        .collect();
    let keys: SmallVec<[&[u8]; 4]> = texts.iter().map(|text| text.as_bytes()).collect();
    let replacements: SmallVec<[Cow<'_, str>; 4]> = (0..count)
        .map(|index| values::char_str(new_values.element(index)))
        .collect();
    // A variable that already holds its new value is left alone: `setenv()` would scan the
    // environment again and allocate a fresh `NAME=value` entry to change nothing.
    let mut unchanged: SmallVec<[bool; 4]> = smallvec::smallvec![false; count];
    scan_environment(&keys, |index, value| {
        unchanged[index] = value == replacements[index].as_bytes();
    });
    for index in 0..count {
        let name = texts[index].as_ref();
        let value = replacements[index].as_ref();
        // `setenv()` refuses a name that is empty or holds `=`, where Rust's `set_var` panics.
        let accepted = valid_variable_name(name) && !value.contains('\0');
        // A name repeated in the call was written by an earlier element after the scan.
        let repeated = texts[..index].iter().any(|earlier| earlier == name);
        if accepted && (repeated || !unchanged[index]) {
            // SAFETY: the interpreter is single-threaded.
            std::env::set_var(name, value);
        }
        values::ints_mut(result)[index] = i32::from(accepted);
    }
    Ok(result)
}

/// A name `setenv()` and `unsetenv()` accept.
fn valid_variable_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(['=', '\0'])
}

pub(crate) unsafe fn do_sys_unsetenv(call: &Call<'_>) -> R<Sexp> {
    let names = call.arg(0);
    if names.kind() != SexpType::String {
        return Err(error("wrong type for argument"));
    }
    let count = length(names);
    let result = alloc(SexpType::Logical, count)?;
    // GNU R translates an `NA` element to the text "NA", and reports whether each variable is
    // unset afterwards, which `unsetenv()` guarantees for every name it accepts.
    let texts: SmallVec<[Cow<'_, str>; 4]> = (0..count)
        .map(|index| values::char_str(names.element(index)))
        .collect();
    let keys: SmallVec<[&[u8]; 4]> = texts.iter().map(|text| text.as_bytes()).collect();
    let mut present: SmallVec<[bool; 4]> = smallvec::smallvec![false; count];
    scan_environment(&keys, |index, _| present[index] = true);
    for (index, name) in texts.iter().enumerate() {
        if present[index] && valid_variable_name(name) {
            // SAFETY: the interpreter is single-threaded.
            std::env::remove_var(name.as_ref());
        }
        values::ints_mut(result)[index] = 1;
    }
    Ok(result)
}

/// Calls `visit(index, value)` for each name in `names` that the process environment defines,
/// with the value `getenv(names[index])` returns, reading the environment once for all names.
/// A name repeated in `names` is visited at each of its positions. An empty name, or one
/// holding a NUL byte, is never defined.
fn scan_environment(names: &[&[u8]], mut visit: impl FnMut(usize, &[u8])) {
    #[cfg(unix)]
    {
        // Most calls name one variable, which needs none of the bookkeeping below.
        if let [name] = names {
            if let Some(value) = find_variable(name) {
                visit(0, value);
            }
            return;
        }
        // Each name still to find is keyed by its first two bytes as `getenv()` does, with 0 for
        // a name that is found or can never be defined: no entry's key is 0, because an entry's
        // first byte is not NUL. A bitset of the names' first bytes rejects most entries after
        // one byte load, before any key is built.
        let mut first_bytes = [0u64; 4];
        let mut keys: SmallVec<[u16; 8]> = SmallVec::with_capacity(names.len());
        let mut remaining = 0;
        for name in names {
            let key = match variable_key(name) {
                Some(key) => {
                    let [first, _] = key.to_le_bytes();
                    first_bytes[usize::from(first >> 6)] |= 1 << (first & 63);
                    remaining += 1;
                    key
                }
                None => 0,
            };
            keys.push(key);
        }
        if remaining == 0 {
            return;
        }
        // SAFETY: the interpreter thread is the only one that changes the environment, so the
        // array and its strings stay valid and unchanged for the duration of the scan.
        let mut entry = unsafe { environment_entries() };
        if entry.is_null() {
            return;
        }
        loop {
            // SAFETY: the array ends with a null pointer, which ends the loop.
            let start = unsafe { *entry }.cast::<u8>();
            if start.is_null() {
                return;
            }
            // SAFETY: an entry is a NUL-terminated string, so its first byte is readable, and its
            // second is readable when the first is in the bitset, which never holds NUL.
            let first = unsafe { *start };
            if first_bytes[usize::from(first >> 6)] & (1 << (first & 63)) != 0 {
                let key = u16::from_le_bytes([first, unsafe { *start.add(1) }]);
                for (position, (slot, name)) in keys.iter_mut().zip(names).enumerate() {
                    // SAFETY: the entry's first two bytes equal the name's key.
                    if *slot != key || !unsafe { entry_matches(start, name) } {
                        continue;
                    }
                    *slot = 0;
                    // SAFETY: the entry matched the name.
                    visit(position, unsafe { entry_value(start, name) });
                    remaining -= 1;
                    if remaining == 0 {
                        return;
                    }
                }
            }
            // SAFETY: the entry was not the array's null terminator.
            entry = unsafe { entry.add(1) };
        }
    }
    #[cfg(not(unix))]
    for (index, name) in names.iter().enumerate() {
        let Ok(name) = std::str::from_utf8(name) else {
            continue;
        };
        if name.is_empty() || name.contains('\0') {
            continue;
        }
        if let Some(value) = std::env::var_os(name) {
            visit(index, value.to_string_lossy().as_bytes());
        }
    }
}

/// The value `getenv(name)` returns, found the way glibc finds it: an entry is rejected after one
/// byte load unless its first byte matches, which keeps the scan as cheap per entry as glibc's.
#[cfg(unix)]
fn find_variable<'environment>(name: &[u8]) -> Option<&'environment [u8]> {
    let [first, second] = variable_key(name)?.to_le_bytes();
    // SAFETY: as in `scan_environment`.
    let mut entry = unsafe { environment_entries() };
    if entry.is_null() {
        return None;
    }
    loop {
        // SAFETY: the array ends with a null pointer, which ends the loop. An entry's second
        // byte is readable once its first matched `first`, which is not NUL.
        let start = unsafe { *entry }.cast::<u8>();
        if start.is_null() {
            return None;
        }
        if unsafe { *start == first && *start.add(1) == second && entry_matches(start, name) } {
            // SAFETY: the entry matched the name.
            return Some(unsafe { entry_value(start, name) });
        }
        // SAFETY: the entry was not the array's null terminator.
        entry = unsafe { entry.add(1) };
    }
}

/// A name's first two bytes as one key, the way `getenv()` compares them: the `=` that ends a
/// one-byte name stands in for its second byte. `None` for a name no entry can define.
#[cfg(unix)]
fn variable_key(name: &[u8]) -> Option<u16> {
    let (&first, rest) = name.split_first()?;
    if name.contains(&0) {
        return None;
    }
    Some(u16::from_le_bytes([
        first,
        rest.first().copied().unwrap_or(b'='),
    ]))
}

/// Whether the entry at `start` defines `name`.
///
/// # Safety
/// `start` is a NUL-terminated `NAME=value` entry whose first two bytes equal `name`'s key. The
/// comparison stops at the first byte that differs, so it never reads past the terminator,
/// which no name byte equals.
#[cfg(unix)]
unsafe fn entry_matches(start: *const u8, name: &[u8]) -> bool {
    name.len() == 1
        || (name[2..].iter().enumerate())
            .all(|(offset, &byte)| unsafe { *start.add(offset + 2) } == byte)
            && unsafe { *start.add(name.len()) } == b'='
}

/// The value of the entry at `start`, which defines `name`.
///
/// # Safety
/// `entry_matches(start, name)` holds, so the value runs from after the `=` to the entry's NUL
/// terminator.
#[cfg(unix)]
unsafe fn entry_value<'environment>(start: *const u8, name: &[u8]) -> &'environment [u8] {
    unsafe { std::ffi::CStr::from_ptr(start.add(name.len() + 1).cast()) }.to_bytes()
}

/// The process environment as the C library keeps it: a null-terminated array of `NAME=value`
/// strings.
#[cfg(all(unix, not(target_os = "macos")))]
unsafe fn environment_entries() -> *const *const libc::c_char {
    unsafe extern "C" {
        static environ: *const *const libc::c_char;
    }
    // SAFETY: reading the pointer itself; see the caller for the array's validity.
    unsafe { environ }
}

/// The process environment as the C library keeps it. A shared library on macOS cannot link
/// against `environ` directly, so it asks for its address.
#[cfg(target_os = "macos")]
unsafe fn environment_entries() -> *const *const libc::c_char {
    // SAFETY: `_NSGetEnviron` has no preconditions and returns the address of `environ`.
    unsafe { *libc::_NSGetEnviron() as *const *const libc::c_char }
}

unsafe fn do_proc_time(_call: &Call<'_>) -> R<Sexp> {
    // GNU R reports whole milliseconds, which is what keeps printed timings short.
    let milliseconds = |seconds: f64| (seconds * 1000.0).round() / 1000.0;
    let times = crate::platform::cpu_times();
    let (user, system) = (milliseconds(times.user), milliseconds(times.system));
    let (child_user, child_system) = times.children.map_or((NA_REAL, NA_REAL), |(user, system)| {
        (milliseconds(user), milliseconds(system))
    });
    let elapsed = milliseconds(interp().started.elapsed().as_secs_f64());
    let result = values::real_vector(&[user, system, elapsed, child_user, child_system])?;
    let names = string_vector(&[
        "user.self",
        "sys.self",
        "elapsed",
        "user.child",
        "sys.child",
    ])?;
    values::set_attr(result, symbols().names, names)?;
    let class = scalar_string("proc_time")?;
    values::set_attr(result, symbols().class, class)?;
    Ok(result)
}

fn now_seconds() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |duration| duration.as_secs_f64())
}

unsafe fn posixct(value: f64, tz: &str) -> R<Sexp> {
    let result = scalar_real(value)?;
    let class = string_vector(&["POSIXct", "POSIXt"])?;
    values::set_attr(result, symbols().class, class)?;
    if !tz.is_empty() {
        let tzone = values::install("tzone")?;
        values::set_attr(result, tzone, scalar_string(tz)?)?;
    }
    Ok(result)
}

unsafe fn do_sys_time(_call: &Call<'_>) -> R<Sexp> {
    posixct(now_seconds(), "")
}

// Time zones.

/// A time zone as R names it, with its rules from the system's tz database.
struct Zone {
    rules: jiff::tz::TimeZone,
    /// The abbreviation of a name the database does not know. GNU R, through the C library,
    /// treats such a zone as UTC under an abbreviation taken from the name's leading letters.
    unknown: Option<String>,
}

/// A zone's abbreviation at one instant, borrowed from the zone or held inline by jiff, so
/// converting a vector of times allocates no text per element.
enum Abbreviation<'a> {
    Unknown(&'a str),
    Known(jiff::tz::TimeZoneOffsetInfo<'a>),
}

impl Abbreviation<'_> {
    fn as_str(&self) -> &str {
        match self {
            Abbreviation::Unknown(text) => text,
            Abbreviation::Known(info) => info.abbreviation(),
        }
    }
}

impl Zone {
    /// The UTC offset in seconds, whether daylight saving time is in effect, and the zone
    /// abbreviation at `seconds` since the epoch.
    fn offset_at(&self, seconds: f64) -> (i32, bool, Abbreviation<'_>) {
        if let Some(abbreviation) = &self.unknown {
            return (0, false, Abbreviation::Unknown(abbreviation));
        }
        let info = self.rules.to_offset_info(timestamp(seconds));
        (
            info.offset().seconds(),
            info.dst().is_dst(),
            Abbreviation::Known(info),
        )
    }

    /// The instant a wall-clock time names, given as seconds since the epoch read as UTC.
    /// A time skipped by a forward transition reads with the offset after it, and a repeated
    /// time reads as its first occurrence, as the C library's `mktime` does; a known `isdst`
    /// picks the matching side instead.
    fn local_to_utc(&self, local: f64, isdst: i32) -> f64 {
        if !local.is_finite() {
            return local;
        }
        if self.unknown.is_some() {
            return if isdst == 1 { local - 3600.0 } else { local };
        }
        let shift = cycles_into_range(local) * GREGORIAN_CYCLE;
        let local = local + shift;
        let time = broken_down(local);
        let fraction = local - local.floor();
        let datetime = jiff::civil::DateTime::new(
            time.year as i16,
            time.month as i8,
            time.day as i8,
            time.hour as i8,
            time.minute as i8,
            time.second.floor() as i8,
            0,
        );
        let Ok(datetime) = datetime else {
            return local - shift;
        };
        use jiff::tz::AmbiguousOffset;
        let offset = match self.rules.to_ambiguous_timestamp(datetime).offset() {
            AmbiguousOffset::Unambiguous { offset } => {
                // Like C's `mktime`, an `isdst` that contradicts the zone's rule at that wall
                // time reads the clock as the other kind of time, an hour apart.
                let seconds = offset.seconds() as f64;
                let instant = local.floor() - seconds;
                let dst = self.rules.to_offset_info(timestamp(instant)).dst().is_dst();
                // glibc applies this even in a zone that never observes daylight saving time.
                let correction = match (isdst, dst) {
                    (0, true) => -3600.0,
                    (1, false) => 3600.0,
                    _ => 0.0,
                };
                return instant - correction + fraction - shift;
            }
            // In a spring-forward gap glibc's `mktime` reads the clock with the offset before
            // the gap unless told the time is daylight time, so an unknown DST flag lands
            // after the gap: New York's 02:30 becomes 03:30 EDT.
            AmbiguousOffset::Gap { before, after } => {
                if isdst == 1 {
                    after
                } else {
                    before
                }
            }
            // glibc's `mktime` resolves a repeated time with the offset in force at the wall
            // clock read as UTC, so Berlin's 02:30 reads as CET and New York's 01:30 as EDT.
            AmbiguousOffset::Fold { before, after } => match isdst {
                0 => after,
                1 => before,
                _ => self.rules.to_offset(timestamp(local)),
            },
        };
        local.floor() - offset.seconds() as f64 + fraction - shift
    }

    /// The standard and daylight-saving abbreviations GNU R stores after the zone's name in
    /// a POSIXlt's `tzone`: the most recent of each kind the zone has used.
    fn abbreviations(&self) -> (String, String) {
        if let Some(abbreviation) = &self.unknown {
            return (abbreviation.clone(), String::new());
        }
        let now = jiff::Timestamp::now();
        let current = self.rules.to_offset_info(now);
        let mut standard = (!current.dst().is_dst()).then(|| current.abbreviation().to_owned());
        let mut daylight = current
            .dst()
            .is_dst()
            .then(|| current.abbreviation().to_owned());
        for transition in self.rules.preceding(now) {
            if standard.is_some() && daylight.is_some() {
                break;
            }
            let slot = if transition.dst().is_dst() {
                &mut daylight
            } else {
                &mut standard
            };
            if slot.is_none() {
                *slot = Some(transition.abbreviation().to_owned());
            }
        }
        let standard = standard.unwrap_or_else(|| current.abbreviation().to_owned());
        let daylight = daylight.unwrap_or_else(|| standard.clone());
        (standard, daylight)
    }
}

/// Reads a zone for many instants. A zone's offset, daylight flag and abbreviation hold from one
/// transition to the next, and the times of a vector mostly fall between the same two, so the
/// clock keeps the span it last read and searches the rules only outside it.
struct ZoneClock<'z> {
    zone: &'z Zone,
    /// The span is `from..until`, empty before the first reading and for an instant outside
    /// jiff's range.
    from: f64,
    until: f64,
    offset: i32,
    dst: bool,
    abbreviation: String,
    /// The abbreviation as a `CHARSXP`, once asked for.
    label: Option<Sexp>,
    /// Finding a span's ends costs more than one reading, so the first instant is read alone.
    read_before: bool,
}

impl<'z> ZoneClock<'z> {
    fn new(zone: &'z Zone) -> ZoneClock<'z> {
        ZoneClock {
            zone,
            from: 0.0,
            until: 0.0,
            offset: 0,
            dst: false,
            abbreviation: String::new(),
            label: None,
            read_before: false,
        }
    }

    /// Moves the clock to `seconds` since the epoch.
    fn set(&mut self, seconds: f64) {
        if seconds >= self.from && seconds < self.until {
            if syntax::testing::invariants_enabled() {
                let (offset, dst, abbreviation) = self.zone.offset_at(seconds);
                assert!(
                    (offset, dst, abbreviation.as_str())
                        == (self.offset, self.dst, self.abbreviation.as_str()),
                    "a zone's span holds one offset"
                );
            }
            return;
        }
        let (offset, dst, abbreviation) = self.zone.offset_at(seconds);
        self.offset = offset;
        self.dst = dst;
        if self.abbreviation != abbreviation.as_str() {
            self.abbreviation.clear();
            self.abbreviation.push_str(abbreviation.as_str());
            self.label = None;
        }
        (self.from, self.until) = (0.0, 0.0);
        if self.zone.unknown.is_some() {
            (self.from, self.until) = (f64::NEG_INFINITY, f64::INFINITY);
        } else if self.read_before && cycles_into_range(seconds) == 0.0 {
            let rules = &self.zone.rules;
            let last = rules.preceding(timestamp(seconds.floor() + 1.0)).next();
            let next = rules.following(timestamp(seconds)).next();
            let (lower, upper) = readable_range();
            self.from = last.map_or(lower, |last| last.timestamp().as_second() as f64);
            self.until = next.map_or(upper, |next| next.timestamp().as_second() as f64);
        }
        self.read_before = true;
    }

    /// [`Zone::local_to_utc`].
    fn local_to_utc(&mut self, local: f64, isdst: i32) -> f64 {
        // No zone shifts its clock by more than a day, so a wall-clock time this far inside the
        // span names one instant.
        const MARGIN: f64 = 2.0 * 86_400.0;
        let instant = local - self.offset as f64;
        if isdst == -1 && instant >= self.from + MARGIN && instant < self.until - MARGIN {
            if syntax::testing::invariants_enabled() {
                assert_eq!(instant, self.zone.local_to_utc(local, isdst));
            }
            return instant;
        }
        let instant = self.zone.local_to_utc(local, isdst);
        if instant.is_finite() {
            self.set(instant);
        }
        instant
    }
}

/// The zone `tz` names, where the empty name is the session's zone: `TZ`, or else the system's.
fn resolve_zone(tz: &str) -> Zone {
    let name = if tz.is_empty() {
        session_zone_name()
    } else {
        tz.to_owned()
    };
    // glibc reads `TZ=":Europe/Berlin"` as the zone file name after the colon.
    let name = name.strip_prefix(':').map_or(name.clone(), str::to_owned);
    if name.is_empty() {
        return Zone {
            rules: jiff::tz::TimeZone::system(),
            unknown: None,
        };
    }
    // A POSIX zone that names a daylight time without its rules follows the United States', as
    // glibc reads it.
    let found = jiff::tz::TimeZone::get(&name)
        .or_else(|_| jiff::tz::TimeZone::posix(&name))
        .or_else(|_| jiff::tz::TimeZone::posix(&format!("{name},M3.2.0,M11.1.0")));
    match found {
        Ok(rules) => Zone {
            rules,
            unknown: None,
        },
        Err(_) => {
            let letters: String = name.chars().take_while(char::is_ascii_alphabetic).collect();
            let abbreviation = if letters.len() >= 3 {
                letters
            } else {
                String::new()
            };
            Zone {
                rules: jiff::tz::TimeZone::UTC,
                unknown: Some(abbreviation),
            }
        }
    }
}

/// The session's zone name as GNU R reports it: the value of `TZ`, or the empty name when
/// `TZ` is unset and the system's zone applies.
fn session_zone_name() -> String {
    std::env::var("TZ").unwrap_or_default()
}

/// The instant `seconds` names, moved by whole 400-year cycles into the range jiff covers.
fn timestamp(seconds: f64) -> jiff::Timestamp {
    let whole = seconds.floor() + cycles_into_range(seconds) * GREGORIAN_CYCLE;
    jiff::Timestamp::from_second(whole as i64).unwrap_or(jiff::Timestamp::UNIX_EPOCH)
}

/// The seconds in 400 Gregorian years, after which the calendar and the weekdays repeat.
const GREGORIAN_CYCLE: f64 = 146_097.0 * 86_400.0;

/// The instants read with jiff's own rules. The range ends a cycle short of jiff's, so a shifted
/// wall-clock time stays representable too.
fn readable_range() -> (f64, f64) {
    (
        jiff::Timestamp::MIN.as_second() as f64 + GREGORIAN_CYCLE,
        jiff::Timestamp::MAX.as_second() as f64 - GREGORIAN_CYCLE,
    )
}

/// The number of 400-year cycles to add to `seconds` to land inside jiff's range (a year
/// within -9999..=9999), so dates far outside it read with the rules of an equivalent year.
fn cycles_into_range(seconds: f64) -> f64 {
    let (lower, upper) = readable_range();
    if seconds > upper {
        -((seconds - upper) / GREGORIAN_CYCLE).ceil()
    } else if seconds < lower {
        ((lower - seconds) / GREGORIAN_CYCLE).ceil()
    } else {
        0.0
    }
}

// Calendar arithmetic, in UTC.

/// Days since 1970-01-01 for a civil date.
pub fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_index = (month + 9) % 12;
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146097 + day_of_era - 719468
}

/// The civil date of a day count since 1970-01-01: year, month (1-12), day.
pub fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let shifted = days + 719468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146096
    } / 146097;
    let day_of_era = shifted - era * 146097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36524 - day_of_era / 146096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    (if month <= 2 { year + 1 } else { year }, month, day)
}

fn is_leap(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

#[derive(Clone, Copy)]
struct BrokenDown {
    second: f64,
    minute: i64,
    hour: i64,
    day: i64,
    month: i64,
    year: i64,
    weekday: i64,
    yearday: i64,
}

fn broken_down(seconds: f64) -> BrokenDown {
    let whole = seconds.floor();
    let fraction = seconds - whole;
    let whole = whole as i64;
    let days = whole.div_euclid(86400);
    let rest = whole.rem_euclid(86400);
    let (year, month, day) = civil_from_days(days);
    let hour = rest / 3600;
    let minute = rest / 60 % 60;
    let second = (rest % 60) as f64 + fraction;
    let weekday = (days + 4).rem_euclid(7);
    let yearday = days - days_from_civil(year, 1, 1);
    BrokenDown {
        second,
        minute,
        hour,
        day,
        month,
        year,
        weekday,
        yearday,
    }
}

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
const WEEKDAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

/// Appends `time` written by the `strftime` conversion `format` to `output`.
fn format_broken_down(
    time: &BrokenDown,
    format: &str,
    zone: &str,
    offset: i32,
    output: &mut String,
) {
    let midnight = days_from_civil(time.year, time.month, time.day) * 86400;
    let clock = time.hour * 3600 + time.minute * 60 + time.second.floor() as i64;
    let label = ZoneLabel {
        name: Cow::from(zone),
        offset: Some(offset),
        instant: midnight + clock - i64::from(offset),
    };
    write_pieces(time, format, &compile_format(format), &label, output);
}

/// What the zone conversions of a time print: `%Z`, `%z` (nothing when it is not known whether
/// the time is daylight time) and `%s`.
#[derive(Default)]
struct ZoneLabel<'t> {
    name: Cow<'t, str>,
    offset: Option<i32>,
    instant: i64,
}

/// One piece of a `strftime` format: text copied as it is (a range of the format), or a
/// conversion with the GNU padding flag (`_` spaces, `0` zeros, `-` none) and field width.
#[derive(Clone)]
enum Piece {
    Text(std::ops::Range<usize>),
    /// A conversion the format ends inside, which prints as written, padded to its width.
    Unfinished {
        range: std::ops::Range<usize>,
        width: usize,
        fill: char,
    },
    Conversion {
        spec: char,
        pad: Option<char>,
        width: Option<usize>,
    },
}

type Pieces = SmallVec<[Piece; 8]>;

/// Splits a `strftime` format into its pieces, so a vector of times reads the format once.
fn compile_format(format: &str) -> Pieces {
    let bytes = format.as_bytes();
    let mut pieces = Pieces::new();
    let mut position = 0;
    while position < bytes.len() {
        // `%` is ASCII, so each run of text ends on a character boundary.
        let run = bytes[position..]
            .iter()
            .position(|&byte| byte == b'%')
            .unwrap_or(bytes.len() - position);
        if run > 0 {
            pieces.push(Piece::Text(position..position + run));
        }
        let percent = position + run;
        position = percent + 1;
        if position > bytes.len() {
            break;
        }
        let mut pad = None;
        while let Some(&flag @ (b'_' | b'0' | b'-')) = bytes.get(position) {
            position += 1;
            pad = Some(char::from(flag));
        }
        let mut width = None;
        while let Some(&digit @ b'0'..=b'9') = bytes.get(position) {
            position += 1;
            width = Some(width.unwrap_or(0) * 10 + usize::from(digit - b'0'));
        }
        let unfinished = |end: usize| Piece::Unfinished {
            range: percent..end,
            width: width.unwrap_or(0),
            fill: if pad == Some('0') { '0' } else { ' ' },
        };
        let Some(mut spec) = format[position..].chars().next() else {
            pieces.push(unfinished(position));
            break;
        };
        position += spec.len_utf8();
        // The POSIX `E` and `O` modifiers ask for a locale's alternative forms, which the C
        // locale does not have, so they print the plain field. The caller has already written
        // the `%OS` that means fractional seconds.
        if spec == 'E' || spec == 'O' {
            match format[position..].chars().next() {
                Some(base) => {
                    position += base.len_utf8();
                    spec = base;
                }
                None => {
                    pieces.push(unfinished(position));
                    break;
                }
            }
        }
        pieces.push(Piece::Conversion { spec, pad, width });
    }
    pieces
}

/// Appends `time` written by the compiled `pieces` of `format` to `output`.
fn write_pieces(
    time: &BrokenDown,
    format: &str,
    pieces: &[Piece],
    zone: &ZoneLabel<'_>,
    output: &mut String,
) {
    let weekday = usize::try_from(time.weekday)
        .ok()
        .and_then(|weekday| WEEKDAYS.get(weekday));
    let short_weekday = weekday.map_or("?", |name| &name[..3]);
    for piece in pieces {
        let (spec, pad, width) = match piece {
            Piece::Text(range) => {
                output.push_str(&format[range.clone()]);
                continue;
            }
            Piece::Unfinished { range, width, fill } => {
                let text = &format[range.clone()];
                output.extend(std::iter::repeat_n(*fill, width.saturating_sub(text.len())));
                output.push_str(text);
                continue;
            }
            &Piece::Conversion { spec, pad, width } => (spec, pad, width),
        };
        let start = output.len();
        match spec {
            'Y' => push_number(output, time.year, 0, b'0'),
            'y' => push_number(output, time.year.rem_euclid(100), 2, b'0'),
            'm' => push_number(output, time.month, 2, b'0'),
            'd' => push_number(output, time.day, 2, b'0'),
            'e' => push_number(output, time.day, 2, b' '),
            'H' => push_number(output, time.hour, 2, b'0'),
            'I' => push_number(output, twelve_hour(time.hour), 2, b'0'),
            'M' => push_number(output, time.minute, 2, b'0'),
            'S' => push_number(output, time.second.floor() as i64, 2, b'0'),
            'p' => output.push_str(if time.hour < 12 { "AM" } else { "PM" }),
            'P' => output.push_str(if time.hour < 12 { "am" } else { "pm" }),
            's' => push_number(output, zone.instant, 0, b'0'),
            'j' => push_number(output, time.yearday + 1, 3, b'0'),
            'B' => output.push_str(MONTHS[(time.month - 1) as usize]),
            'b' | 'h' => output.push_str(&MONTHS[(time.month - 1) as usize][..3]),
            'A' => output.push_str(weekday.unwrap_or(&"?")),
            'a' => output.push_str(short_weekday),
            'u' => push_number(output, (time.weekday + 6) % 7 + 1, 0, b'0'),
            'w' => push_number(output, time.weekday, 0, b'0'),
            'U' => push_number(output, (time.yearday + 7 - time.weekday) / 7, 2, b'0'),
            'W' => push_number(
                output,
                (time.yearday + 7 - (time.weekday + 6) % 7) / 7,
                2,
                b'0',
            ),
            'V' => push_number(output, iso_week(time).1, 2, b'0'),
            'G' => push_number(output, iso_week(time).0, 0, b'0'),
            'g' => push_number(output, iso_week(time).0.rem_euclid(100), 2, b'0'),
            'C' => push_number(output, time.year.div_euclid(100), 0, b'0'),
            'k' => push_number(output, time.hour, 2, b' '),
            'l' => push_number(output, twelve_hour(time.hour), 2, b' '),
            'r' => output.push_str(&format!(
                "{:02}:{:02}:{:02} {}",
                if time.hour % 12 == 0 {
                    12
                } else {
                    time.hour % 12
                },
                time.minute,
                time.second.floor() as i64,
                if time.hour < 12 { "AM" } else { "PM" }
            )),
            'c' => output.push_str(&format!(
                "{} {} {:2} {:02}:{:02}:{:02} {}",
                short_weekday,
                &MONTHS[(time.month - 1) as usize][..3],
                time.day,
                time.hour,
                time.minute,
                time.second.floor() as i64,
                time.year
            )),
            'Z' => output.push_str(&zone.name),
            'z' => {
                let Some(offset) = zone.offset else { continue };
                let sign = if offset < 0 { '-' } else { '+' };
                let minutes = offset.unsigned_abs() / 60;
                output.push_str(&format!("{sign}{:02}{:02}", minutes / 60, minutes % 60));
            }
            'F' => push_numbers(
                output,
                &[(time.year, 0), (time.month, 2), (time.day, 2)],
                '-',
            ),
            'T' | 'X' => push_numbers(
                output,
                &[
                    (time.hour, 2),
                    (time.minute, 2),
                    (time.second.floor() as i64, 2),
                ],
                ':',
            ),
            'D' | 'x' => push_numbers(
                output,
                &[
                    (time.month, 2),
                    (time.day, 2),
                    (time.year.rem_euclid(100), 2),
                ],
                '/',
            ),
            'R' => push_numbers(output, &[(time.hour, 2), (time.minute, 2)], ':'),
            'n' => output.push('\n'),
            't' => output.push('\t'),
            '%' => output.push('%'),
            other => {
                output.push('%');
                output.push(other);
            }
        }
        if (pad.is_some() || width.is_some()) && "YymdeHIMSjCGgUWVuwkls".contains(spec) {
            let piece = output.split_off(start);
            let trimmed = piece.trim_start();
            let (sign, digits) = match trimmed.strip_prefix('-') {
                Some(rest) => ("-", rest),
                None => ("", trimmed),
            };
            let digits = if pad.is_some() {
                let stripped = digits.trim_start_matches('0');
                if stripped.is_empty() { "0" } else { stripped }
            } else {
                digits
            };
            let natural = format!("{sign}{digits}");
            let width = match (pad, width) {
                (Some('-'), _) => 0,
                (_, Some(width)) => width,
                // A flag alone keeps the conversion's usual width.
                _ => piece.len(),
            };
            let fill = width.saturating_sub(natural.len());
            if pad == Some('_') || (pad.is_none() && piece.starts_with(' ')) {
                output.push_str(&" ".repeat(fill));
                output.push_str(&natural);
            } else {
                output.push_str(sign);
                output.push_str(&"0".repeat(fill));
                output.push_str(digits);
            }
        }
    }
}

/// Appends `value` in decimal, padded on the left with `fill` to at least `width` bytes; zeros
/// go after the sign, as `{:0width$}` puts them, and spaces before it.
fn push_number(output: &mut String, value: i64, width: usize, fill: u8) {
    if width == 2 && (0..100).contains(&value) {
        let tens = (value / 10) as u8;
        output.push(match tens {
            0 => char::from(fill),
            _ => char::from(b'0' + tens),
        });
        output.push(char::from(b'0' + (value % 10) as u8));
        return;
    }
    // The text is built backwards in one buffer, so it reaches `output` in a single append.
    // Callers ask for widths of at most 3, far below the buffer's spare room.
    let mut buffer = [0u8; 32];
    let mut start = buffer.len();
    let mut rest = value.unsigned_abs();
    loop {
        start -= 1;
        buffer[start] = b'0' + (rest % 10) as u8;
        rest /= 10;
        if rest == 0 {
            break;
        }
    }
    let negative = value < 0;
    let length = buffer.len() - start + usize::from(negative);
    let padding = width.saturating_sub(length).min(start - 1);
    if fill == b'0' {
        start -= padding;
        buffer[start..start + padding].fill(b'0');
    }
    if negative {
        start -= 1;
        buffer[start] = b'-';
    }
    if fill != b'0' {
        start -= padding;
        buffer[start..start + padding].fill(fill);
    }
    // The text is ASCII.
    output.push_str(std::str::from_utf8(&buffer[start..]).unwrap_or_default());
}

/// Appends `fields`, each zero-padded to its width, between `separator`s.
fn push_numbers(output: &mut String, fields: &[(i64, usize)], separator: char) {
    for (index, &(value, width)) in fields.iter().enumerate() {
        if index > 0 {
            output.push(separator);
        }
        push_number(output, value, width, b'0');
    }
}

fn twelve_hour(hour: i64) -> i64 {
    if hour % 12 == 0 { 12 } else { hour % 12 }
}

/// The ISO 8601 week-numbering year and week: weeks start on Monday, and week 1 is the one
/// that holds the year's first Thursday.
fn iso_week(time: &BrokenDown) -> (i64, i64) {
    let weeks_in = |year: i64| {
        let starts = |year: i64| {
            (year + year.div_euclid(4) - year.div_euclid(100) + year.div_euclid(400)).rem_euclid(7)
        };
        if starts(year) == 4 || starts(year - 1) == 3 {
            53
        } else {
            52
        }
    };
    let iso_weekday = if time.weekday == 0 { 7 } else { time.weekday };
    let week = (time.yearday + 1 - iso_weekday + 10).div_euclid(7);
    if week < 1 {
        (time.year - 1, weeks_in(time.year - 1))
    } else if week > weeks_in(time.year) {
        (time.year + 1, 1)
    } else {
        (time.year, week)
    }
}

const POSIXLT_NAMES: [&str; 11] = [
    "sec", "min", "hour", "mday", "mon", "year", "wday", "yday", "isdst", "zone", "gmtoff",
];

/// A POSIXlt list for `seconds` since the epoch.
unsafe fn posixlt_from_seconds(seconds: &[f64], tz: &str) -> R<Sexp> {
    let count = seconds.len();
    let fields: Vec<Sexp> = (0..11)
        .map(|field| match field {
            0 => alloc(SexpType::Real, count),
            9 => alloc(SexpType::String, count),
            _ => alloc(SexpType::Integer, count),
        })
        .collect::<R<_>>()?;
    let zone = resolve_zone(tz);
    let name = if tz.is_empty() {
        session_zone_name()
    } else {
        tz.to_owned()
    };
    let utc = name == "UTC" || name == "GMT";
    let mut clock = ZoneClock::new(&zone);
    let second = values::reals_mut(fields[0]);
    let [minute, hour, day, month, year, weekday, yearday, isdst] =
        std::array::from_fn(|field| values::ints_mut(fields[field + 1]));
    let offsets = values::ints_mut(fields[10]);
    for (index, &value) in seconds.iter().enumerate() {
        // A year beyond the integer range cannot be broken down either, so it is kept like a
        // non-finite time.
        if beyond_broken_down_range(value) {
            // GNU R keeps a non-finite time, including NA versus NaN, in `sec`.
            second[index] = value;
            for field in [
                &mut *minute,
                &mut *hour,
                &mut *day,
                &mut *month,
                &mut *year,
                &mut *weekday,
                &mut *yearday,
            ] {
                field[index] = NA_INTEGER;
            }
            isdst[index] = -1;
            // UTC and GMT name themselves and have a known offset even for a missing time.
            let (zone_name, offset) = if utc {
                (name.as_str(), 0)
            } else {
                ("", NA_INTEGER)
            };
            values::set_elt(fields[9], index, values::mkchar(zone_name)?);
            offsets[index] = offset;
            continue;
        }
        clock.set(value);
        let time = broken_down(value + clock.offset as f64);
        second[index] = time.second;
        minute[index] = time.minute as i32;
        hour[index] = time.hour as i32;
        day[index] = time.day as i32;
        month[index] = time.month as i32 - 1;
        year[index] = time.year as i32 - 1900;
        weekday[index] = time.weekday as i32;
        yearday[index] = time.yearday as i32;
        isdst[index] = clock.dst as i32;
        let label = match clock.label {
            Some(label) => label,
            None => *clock.label.insert(values::mkchar(&clock.abbreviation)?),
        };
        values::set_elt(fields[9], index, label);
        offsets[index] = clock.offset;
    }
    let list = values::list_vector(&fields)?;
    let field_names = string_vector(&POSIXLT_NAMES)?;
    values::set_attr(list, symbols().names, field_names)?;
    let class = string_vector(&["POSIXlt", "POSIXt"])?;
    values::set_attr(list, symbols().class, class)?;
    // UTC and GMT keep their bare name; every other zone, the session's included, adds its
    // standard and daylight-saving abbreviations.
    let tzone = values::install("tzone")?;
    let names = if utc {
        scalar_string(&name)?
    } else {
        let (standard, daylight) = zone.abbreviations();
        string_vector(&[name.as_str(), standard.as_str(), daylight.as_str()])?
    };
    values::set_attr(list, tzone, names)?;
    let balanced = values::install("balanced")?;
    values::set_attr(list, balanced, scalar_bool(true)?)?;
    Ok(list)
}

/// The `tz` argument of the date-time internals: one string, where GNU R reads `NA` as the zone
/// named "NA".
fn zone_name(context: &mut Cx<'_>, argument: Local<'_>) -> R<String> {
    if argument.r_type() != SexpType::String || handles::length(context, argument) != 1 {
        return Err(error("invalid 'tz' value"));
    }
    Ok(handles::first_string(context, argument)
        .map_or_else(|| "NA".to_owned(), |text| text.into_owned()))
}

unsafe fn do_as_posixlt(call: &Call<'_>) -> R<Sexp> {
    let times = crate::coerce::coerce_vector(call.arg(0), SexpType::Real)?;
    let tz = handles::with(|context| {
        let argument = handles::adopt(context, call.arg(1));
        zone_name(context, argument)
    })?;
    let seconds: Vec<f64> = values::reals(times).to_vec();
    let result = posixlt_from_seconds(&seconds, &tz)?;
    set_year_names(result, values::names(call.arg(0)))?;
    Ok(result)
}

/// GNU R rejects a POSIXlt in which some times exist but one of `components` is empty.
fn require_nonempty_components(
    context: &mut Cx<'_>,
    list: Local<'_, List>,
    components: impl Iterator<Item = usize> + Clone,
) -> R<()> {
    let empty = |context: &mut Cx<'_>, index: usize| {
        let component = context.root(list.get(context, index));
        handles::length(context, component) == 0
    };
    let fields = list.len();
    if (0..fields).all(|index| empty(context, index)) {
        return Ok(());
    }
    for index in components.filter(|&index| index < fields) {
        if empty(context, index) {
            return Err(error(format!(
                "zero-length component [[{}]] in non-empty \"POSIXlt\" structure",
                index + 1
            )));
        }
    }
    Ok(())
}

/// What a reader of a POSIXlt requires of it: the names of its first `named` components, numbers
/// in its first `numeric` ones, and text in `zone` when `zoned`.
#[derive(Clone, Copy)]
struct PosixltChecks {
    named: usize,
    numeric: usize,
    zoned: bool,
}

/// The checks of `format` and `balancePOSIXlt`, which read every component.
const WHOLE_POSIXLT: PosixltChecks = PosixltChecks {
    named: 11,
    numeric: 9,
    zoned: true,
};

/// `value` as the list of a POSIXlt's components, of which GNU R requires at least 9. A checked
/// component other than `sec` that holds doubles is truncated to integers.
fn posixlt_list<'s>(
    context: &mut Cx<'s>,
    value: Local<'s>,
    checks: PosixltChecks,
) -> R<Local<'s, List>> {
    let mut list = handles::dense::<List>(context, value)?
        .filter(|list| list.len() >= 9)
        .ok_or_else(|| error("a valid \"POSIXlt\" object is a list of at least 9 elements"))?;
    let names = handles::names_of(context, list.value())?;
    let names = handles::dense::<Str>(context, names)?
        .ok_or_else(|| error("a valid \"POSIXlt\" object has names"))?;
    for (index, &expected) in POSIXLT_NAMES
        .iter()
        .enumerate()
        .take(checks.named.min(list.len()))
    {
        let name = handles::text(names.get(context, index));
        if name != expected {
            return Err(error(format!(
                "a valid \"POSIXlt\" object has element {} with name '{name}' which should be '{expected}'",
                index + 1
            )));
        }
    }
    for (index, name) in POSIXLT_NAMES.iter().enumerate().take(list.len()) {
        let kind = list.get(context, index).r_type();
        if index < checks.numeric {
            if !matches!(kind, SexpType::Integer | SexpType::Real) {
                return Err(error(format!(
                    "a valid \"POSIXlt\" object has a numeric element {name}"
                )));
            }
        } else if !checks.zoned {
            break;
        } else if index == 9 {
            if kind != SexpType::String {
                return Err(error(
                    "a valid \"POSIXlt\" object has a character element zone",
                ));
            }
            continue;
        }
        if index > 0 && kind != SexpType::Integer {
            let field = context.root(list.get(context, index));
            let whole = handles::coerce(context, field, SexpType::Integer)?;
            let mut copy = handles::shallow_duplicate(context, list)?;
            copy.set(context, index, whole);
            list = copy.finish();
        }
    }
    // `balancePOSIXlt` returns a value marked balanced without reading its components.
    if checks.numeric == 0 {
        return Ok(list);
    }
    let name = handles::install_bytes(context, b"tzone")?;
    let tzone = context.root(handles::get_attribute(context, list, name));
    if tzone.r_type() != SexpType::Nil {
        if tzone.r_type() != SexpType::String {
            return Err(error("invalid 'attr(x, \"tzone\")'"));
        }
        if !matches!(handles::length(context, tzone), 1 | 3) {
            return Err(error("attr(x, \"tzone\") should have length 1 or 3"));
        }
    }
    Ok(list)
}

/// [`posixlt_list`] for a raw caller, which reads the list itself once it passes.
///
/// # Safety
///
/// `value` is a live object.
unsafe fn require_posixlt(value: Sexp, checks: PosixltChecks) -> R<Sexp> {
    // SAFETY: the caller's contract, and the result is rooted before anything allocates.
    unsafe {
        let list = handles::with(|context| {
            let value = handles::adopt(context, value);
            let list = posixlt_list(context, value, checks)?;
            if checks.zoned {
                require_nonempty_components(context, list, 0..list.len())?;
            }
            Ok(list.value().raw())
        })?;
        crate::heap().root(list);
        Ok(list)
    }
}

/// The instants a POSIXlt's wall-clock fields name in the zone `tz`.
fn posixlt_instants<'s>(context: &mut Cx<'s>, list: Local<'s, List>, tz: &str) -> R<Vec<f64>> {
    let wall = wall_clock(context, list)?;
    let mut seconds = wall.whole;
    let zone = resolve_zone(tz);
    // GNU R converts UTC and GMT itself rather than through `mktime`, which ignores `isdst`.
    let name = if tz.is_empty() {
        session_zone_name()
    } else {
        tz.to_owned()
    };
    let honors_isdst = name != "UTC" && name != "GMT";
    let isdst = Column::of(context, list, 8)?;
    let mut clock = ZoneClock::new(&zone);
    for (position, value) in seconds.iter_mut().enumerate() {
        let flag = if !honors_isdst {
            -1
        } else {
            let flag = isdst.at(context, position);
            if flag.is_nan() { -1 } else { flag as i32 }
        };
        *value = clock.local_to_utc(*value, flag) + wall.fraction[position];
    }
    Ok(seconds)
}

/// One numeric POSIXlt component, read as doubles with recycling; a missing or empty component
/// reads as `NA`.
#[derive(Clone, Copy)]
enum Column<'s> {
    Integers(Local<'s, Integer>),
    Logicals(Local<'s, Logical>),
    Reals(Local<'s, Real>),
    Missing,
}

impl<'s> Column<'s> {
    /// Component `index` of `list`. An ALTREP component is read from the vector its class keeps
    /// its elements in.
    fn of(context: &mut Cx<'s>, list: Local<'s, List>, index: usize) -> R<Self> {
        if index >= list.len() {
            return Ok(Column::Missing);
        }
        let component = context.root(list.get(context, index));
        let column = match component.r_type() {
            SexpType::Integer => {
                handles::elements_of::<Integer>(context, component)?.map(Column::Integers)
            }
            SexpType::Logical => {
                handles::elements_of::<Logical>(context, component)?.map(Column::Logicals)
            }
            SexpType::Real => handles::elements_of::<Real>(context, component)?.map(Column::Reals),
            _ => None,
        };
        Ok(column
            .filter(|column| column.length() > 0)
            .unwrap_or(Column::Missing))
    }

    fn length(self) -> usize {
        match self {
            Column::Integers(values) => values.len(),
            Column::Logicals(values) => values.len(),
            Column::Reals(values) => values.len(),
            Column::Missing => 0,
        }
    }

    #[inline]
    fn at(self, context: &Cx<'_>, position: usize) -> f64 {
        // Components of a balanced POSIXlt all have the same length, so the division of
        // recycling is rare.
        let recycle = |length: usize| {
            if position < length {
                position
            } else {
                position % length
            }
        };
        let integer = |values: &[i32]| match values[recycle(values.len())] {
            NA_INTEGER => NA_REAL,
            value => f64::from(value),
        };
        match self {
            Column::Integers(values) => integer(values.as_slice(context)),
            Column::Logicals(values) => integer(values.as_slice(context)),
            Column::Reals(values) => {
                let values = values.as_slice(context);
                values[recycle(values.len())]
            }
            Column::Missing => NA_REAL,
        }
    }
}

/// A POSIXlt's wall-clock fields as seconds since the epoch read as UTC.
struct WallClock {
    /// Whole seconds, or the non-finite value of a time without an instant.
    whole: Vec<f64>,
    /// The rest of each second. It is apart because an instant since 1970 holds a fraction to only
    /// about 2e-7, and rounds 59.99999999 up to the next minute.
    fraction: Vec<f64>,
}

/// The [`WallClock`] of a POSIXlt, its fields recycled to the longest.
fn wall_clock<'s>(context: &mut Cx<'s>, list: Local<'s, List>) -> R<WallClock> {
    // `wday` and `yday` are derived, so only formatting needs them present.
    require_nonempty_components(context, list, [0, 1, 2, 3, 4, 5, 8].into_iter())?;
    let mut columns = [Column::Missing; 6];
    for (index, column) in columns.iter_mut().enumerate() {
        *column = Column::of(context, list, index)?;
    }
    let count = columns
        .iter()
        .map(|column| column.length())
        .max()
        .unwrap_or(0);
    let [second, minute, hour, day, month, year] = columns;
    let mut whole = Vec::with_capacity(count);
    let mut fraction = Vec::with_capacity(count);
    for position in 0..count {
        let second = second.at(context, position);
        let minute = minute.at(context, position);
        let hour = hour.at(context, position);
        let day = day.at(context, position);
        let month = month.at(context, position);
        let year = year.at(context, position);
        if !second.is_finite() {
            whole.push(second);
            fraction.push(0.0);
            continue;
        }
        if [minute, hour, day, month, year]
            .iter()
            .any(|value| value.is_nan())
        {
            whole.push(NA_REAL);
            fraction.push(0.0);
            continue;
        }
        let total_months = year as i64 * 12 + month as i64;
        let year = 1900 + total_months.div_euclid(12);
        let month = total_months.rem_euclid(12) + 1;
        let days = days_from_civil(year, month, 1) + day as i64 - 1;
        whole.push(days as f64 * 86400.0 + hour * 3600.0 + minute * 60.0 + second.floor());
        fraction.push(second - second.floor());
    }
    Ok(WallClock { whole, fraction })
}

/// Normalizes out-of-range POSIXlt fields, or with `fill_only` recycles every field to the
/// longest one and marks the result `balanced = NA`, as GNU R's `balancePOSIXlt` does.
unsafe fn balance_posixlt(list: Sexp, fill_only: bool, classed: bool) -> R<Sexp> {
    let balanced_symbol = values::install("balanced")?;
    let mark = get_attr(list, balanced_symbol);
    // `balanced = TRUE` covers both requests, and `NA` (filled only) satisfies a fill.
    let already = mark.kind() == SexpType::Logical
        && length(mark) == 1
        && match values::ints(mark)[0] {
            NA_LOGICAL => fill_only,
            0 => false,
            _ => true,
        };
    let list = require_posixlt(
        list,
        if already {
            PosixltChecks {
                named: 11,
                numeric: 0,
                zoned: false,
            }
        } else {
            WHOLE_POSIXLT
        },
    )?;
    if !already && !fill_only && !values::inherits(list, "POSIXlt") {
        return Err(error("'x' is not a \"POSIXlt\""));
    }
    let result = if already {
        let result = values::shallow_duplicate(list)?;
        crate::heap().root(result);
        result
    } else if fill_only {
        let count = (0..length(list))
            .map(|index| length(list.element(index)))
            .max()
            .unwrap_or(0);
        let result = values::shallow_duplicate(list)?;
        crate::heap().root(result);
        for index in 0..length(list) {
            let field = list.element(index);
            let size = length(field);
            if size == count || size == 0 {
                continue;
            }
            let filled = alloc(field.kind(), count)?;
            for position in 0..count {
                crate::subset::copy_element(field, position % size, filled, position)?;
            }
            values::set_elt(result, index, filled);
        }
        values::set_attr(result, balanced_symbol, values::scalar_logical(NA_LOGICAL)?)?;
        result
    } else {
        // GNU R normalizes the wall clock as plain calendar arithmetic, without the zone's rules:
        // `isdst`, `zone` and `gmtoff` are the given ones, and those of a time that does not
        // exist are missing. Second 60 is a leap second, which does not carry.
        let mut wall = handles::with(|context| {
            let list = handles::adopt(context, list);
            let list = posixlt_list(context, list, WHOLE_POSIXLT)?;
            wall_clock(context, list)
        })?;
        let seconds = list.element(0);
        for (position, instant) in wall.whole.iter_mut().enumerate() {
            let second = crate::arith::real_at(seconds, position % length(seconds));
            if (60.0..61.0).contains(&second) && instant.is_finite() {
                *instant -= 1.0;
                wall.fraction[position] += 1.0;
            }
        }
        let full = posixlt_from_seconds(&wall.whole, "UTC")?;
        crate::heap().root(full);
        for (second, fraction) in values::reals_mut(full.element(0))
            .iter_mut()
            .zip(&wall.fraction)
        {
            *second += fraction;
        }
        let exists = |position: usize| values::ints(full.element(1))[position] != NA_INTEGER;
        for (field, missing) in [(8, -1), (10, NA_INTEGER)] {
            if field < length(list) {
                let given = values::ints(list.element(field));
                for (position, value) in
                    values::ints_mut(full.element(field)).iter_mut().enumerate()
                {
                    *value = if exists(position) {
                        given[position % given.len()]
                    } else {
                        missing
                    };
                }
            }
        }
        if length(list) > 9 {
            let given = list.element(9);
            for position in 0..wall.whole.len() {
                let known = exists(position) && values::ints(full.element(8))[position] >= 0;
                let zone = if known {
                    given.element(position % length(given))
                } else {
                    values::mkchar("")?
                };
                values::set_elt(full.element(9), position, zone);
            }
        }
        let fields = length(list).min(POSIXLT_NAMES.len());
        let result = alloc(SexpType::List, fields)?;
        crate::heap().root(result);
        for index in 0..fields {
            values::set_elt(result, index, full.element(index));
        }
        values::set_attr(
            result,
            symbols().names,
            string_vector(&POSIXLT_NAMES[..fields])?,
        )?;
        values::set_attr(
            result,
            symbols().class,
            string_vector(&["POSIXlt", "POSIXt"])?,
        )?;
        let tzone_symbol = values::install("tzone")?;
        let tzone = get_attr(list, tzone_symbol);
        if tzone != nil() {
            values::set_attr(result, tzone_symbol, tzone)?;
        }
        values::set_attr(result, balanced_symbol, scalar_bool(true)?)?;
        result
    };
    if !already && length(list) > 5 && length(result) > 5 {
        // The year's names recycle with the fields, as GNU R balances them.
        let names = values::names(list.element(5));
        let count = length(result.element(5));
        if names != nil() && length(names) > 0 && length(names) != count {
            let recycled = alloc(SexpType::String, count)?;
            for position in 0..count {
                values::set_elt(recycled, position, names.element(position % length(names)));
            }
            set_year_names(result, recycled)?;
        } else {
            set_year_names(result, names)?;
        }
    }
    if !classed {
        values::remove_attr(result, symbols().class);
    }
    Ok(result)
}

/// `as.POSIXct(x, tz)`: the instants a POSIXlt names in the zone `tz`.
fn do_as_posixct<'s>(context: &mut Cx<'s>, arguments: &Args<'_, 's>) -> R<Local<'s>> {
    let checks = PosixltChecks {
        named: 9,
        numeric: 9,
        zoned: false,
    };
    let list = posixlt_list(context, arguments.value(0), checks)?;
    let tz = zone_name(context, arguments.value(1))?;
    let seconds = posixlt_instants(context, list, &tz)?;
    let mut result = context.alloc::<Real>(seconds.len())?;
    result.as_mut_slice().copy_from_slice(&seconds);
    let mut result = result.owned();
    set_names_from_year(context, list, &mut result)?;
    Ok(result.finish().value())
}

/// A POSIXlt keeps its element names on the `year` field.
unsafe fn set_year_names(list: Sexp, names: Sexp) -> R<()> {
    if names != nil() && length(list) > 5 && length(list.element(5)) == length(names) {
        values::set_attr(list.element(5), symbols().names, names)?;
    }
    Ok(())
}

/// Names `result` after the POSIXlt's year names. A ragged POSIXlt's year names can be shorter
/// than the result, and GNU R pads them with NA.
fn set_names_from_year<'s, T: Vector>(
    context: &mut Cx<'s>,
    list: Local<'s, List>,
    result: &mut Owned<'s, T>,
) -> R<()> {
    let year = context.root(list.get(context, 5));
    let names = handles::names_of(context, year)?;
    let Some(names) = handles::dense::<Str>(context, names)? else {
        return Ok(());
    };
    let count = result.get().len();
    let padded = if names.len() == count {
        names
    } else {
        let mut padded = context.alloc::<Str>(count)?;
        for position in 0..count.min(names.len()) {
            padded.set(context, position, names.get(context, position));
        }
        for position in names.len()..count {
            padded.set(context, position, handles::na());
        }
        padded.finish()
    };
    handles::set_attribute(
        context,
        result,
        handles::symbol(|symbols| symbols.names),
        padded.value(),
    )
}

/// `Cstack_info()`: the size GNU R reports for an 8 MiB stack, the bytes in use (estimated from
/// what is left of the current stack segment, which is the main stack until recursion grows
/// past it), a stack that grows downwards, and the closure call depth.
unsafe fn cstack_info() -> R<Sexp> {
    const MAIN_STACK: usize = 8 * 1024 * 1024;
    let current = stacker::remaining_stack().map_or(NA_INTEGER, |remaining| {
        MAIN_STACK.saturating_sub(remaining) as i32
    });
    let depth = crate::interp().frames.len() as i32;
    let result = values::integer_vector(&[7969177, current, 1, depth])?;
    let names = ["size", "current", "direction", "eval_depth"];
    values::set_attr(result, symbols().names, values::string_vector(&names)?)?;
    Ok(result)
}

/// `format.POSIXlt(x, format, usetz)`, plus R 4.4's `digits`. A bare `%OS` prints that many
/// decimals; before R 4.4 the C code read them from `options("digits.secs")` itself.
fn do_format_posixlt<'s>(context: &mut Cx<'s>, arguments: &Args<'_, 's>) -> R<Local<'s>> {
    let formats = arguments.value(1);
    let list = posixlt_list(context, arguments.value(0), WHOLE_POSIXLT)?;
    require_nonempty_components(context, list, 0..list.len())?;
    let seconds = wall_clock(context, list)?.whole;
    let format_count = handles::length(context, formats);
    let Some(formats) = handles::dense::<Str>(context, formats)?.filter(|_| format_count > 0)
    else {
        return Err(error("invalid 'format' argument"));
    };
    let use_tz = match handles::logical_scalar(context, arguments.value(2)) {
        NA_LOGICAL => return Err(error("invalid 'usetz' argument")),
        flag => flag != 0,
    };
    let digits = if arguments.len() > 3 {
        arguments.value(3)
    } else {
        handles::option(context, "digits.secs")
    };
    let second_digits = if digits.r_type() == SexpType::Nil {
        0
    } else {
        handles::integer_scalar_warning(context, digits)?.clamp(0, 6)
    };
    // A longer `format` recycles the times, as in GNU R.
    let count = if seconds.is_empty() {
        0
    } else {
        seconds.len().max(format_count)
    };
    let mut result = context.alloc::<Str>(count)?;
    let tzone_symbol = handles::install_bytes(context, b"tzone")?;
    let tzone = context.root(handles::get_attribute(context, list, tzone_symbol));
    let tzone = handles::dense::<Str>(context, tzone)?;
    // The components of a POSIXlt with `gmtoff` name the zone of each time; any other takes the
    // zone's own abbreviations.
    let zones = if list.len() > 10 {
        let zones = context.root(list.get(context, 9));
        handles::dense::<Str>(context, zones)?
    } else {
        None
    };
    let (isdst, offsets) = (
        Column::of(context, list, 8)?,
        Column::of(context, list, 10)?,
    );
    let (weekdays, yeardays) = (Column::of(context, list, 6)?, Column::of(context, list, 7)?);
    let second_column = Column::of(context, list, 0)?;
    let rules = resolve_zone(
        tzone
            .filter(|tzone| !tzone.is_empty())
            .and_then(|tzone| string_text(tzone.get(context, 0)))
            .as_deref()
            .unwrap_or(""),
    );
    let abbreviations = zones.is_none().then(|| rules.abbreviations());
    // The format of element `index`, `None` for `NA`.
    let format_at = |context: &Cx<'_>, index: usize| -> Option<String> {
        let chars = formats.get(context, index % formats.len());
        (!handles::is_na(chars)).then(|| handles::text(chars).into_owned())
    };
    let single_format = (format_count == 1).then(|| format_at(context, 0));
    // A single format without `%OS` is the same for every element, so it compiles once.
    let single_pieces = single_format.as_ref().and_then(|written| {
        let written = written.as_deref().unwrap_or("%Y-%m-%d %H:%M:%S");
        (!written.contains("%OS")).then(|| compile_format(written))
    });
    let mut text = String::new();
    let mut format = String::new();
    for index in 0..count {
        let value = seconds[index % seconds.len()];
        if is_na_real(value) {
            result.set(context, index, handles::na());
            continue;
        }
        if !value.is_finite() {
            let text = if value.is_nan() {
                "NaN"
            } else if value > 0.0 {
                "Inf"
            } else {
                "-Inf"
            };
            handles::set_text(context, &mut result, index, text)?;
            continue;
        }
        let element_format;
        let compiled;
        let (format, pieces) = match (&single_format, &single_pieces) {
            (Some(written), Some(pieces)) => {
                (written.as_deref().unwrap_or("%Y-%m-%d %H:%M:%S"), pieces)
            }
            _ => {
                let written = match &single_format {
                    Some(written) => written,
                    None => {
                        element_format = format_at(context, index % format_count);
                        &element_format
                    }
                };
                let written = written.as_deref().unwrap_or("%Y-%m-%d %H:%M:%S");
                // GNU R writes the seconds of the first `%OS` itself, with the digits that
                // follow it or else `second_digits`, at most 6, truncated so that a second never
                // prints as 60. With no digits it becomes `%S`. Any later `%OS` is left to
                // `strftime`, which reads it as `%S`, so `"%OS3 %OS2"` prints `07.123 072`.
                let format = match written.find("%OS") {
                    None => written,
                    Some(at) => {
                        let digit = written[at + 3..]
                            .chars()
                            .next()
                            .and_then(|character| character.to_digit(10));
                        let (digits, used) = match digit {
                            Some(digit) => (digit as i32, 4),
                            None => (second_digits, 3),
                        };
                        let digits = digits.min(6);
                        let replacement = if digits > 0 {
                            let mut second = second_column.at(context, index);
                            // Whole seconds beyond a leap second carry into the minute.
                            if !(0.0..61.0).contains(&second) {
                                second =
                                    second.floor().rem_euclid(60.0) + (second - second.floor());
                            }
                            let scale = 10f64.powi(digits);
                            let truncated = (second * scale).trunc() / scale;
                            format!(
                                "{truncated:0width$.digits$}",
                                width = digits as usize + 3,
                                digits = digits as usize
                            )
                        } else {
                            "%S".to_owned()
                        };
                        format.clear();
                        format.push_str(written);
                        format.replace_range(at..at + used, &replacement);
                        format.as_str()
                    }
                };
                compiled = compile_format(format);
                (format, &compiled)
            }
        };
        // Only `%Z`, `%z`, `%s` and `usetz` read the zone or the offset, and finding an unknown
        // offset costs a zone lookup, so a format without any of them skips both.
        let needs_zone = use_tz
            || pieces.iter().any(|piece| {
                matches!(
                    piece,
                    Piece::Conversion {
                        spec: 'Z' | 'z' | 's',
                        ..
                    }
                )
            });
        let integer = |value: f64| {
            if value.is_nan() {
                NA_INTEGER
            } else {
                value as i32
            }
        };
        let flag = integer(isdst.at(context, index));
        let mut label = ZoneLabel::default();
        // What `usetz` appends.
        let mut suffix = None;
        if needs_zone {
            let instant = rules.local_to_utc(value, flag);
            label.instant = instant.floor() as i64;
            if let Some(zones) = zones {
                label.name = handles::text(zones.get(context, index % zones.len()));
                suffix = Some(label.name.clone());
            } else if let Some((standard, daylight)) = &abbreviations {
                if flag >= 0 {
                    label.name = Cow::from(if flag > 0 { daylight } else { standard });
                }
                suffix = tzone.filter(|tzone| !tzone.is_empty()).map(|tzone| {
                    let slot = match flag {
                        1.. => 2,
                        0 => 1,
                        _ => 0,
                    };
                    let slot = if slot < tzone.len() { slot } else { 0 };
                    handles::text(tzone.get(context, slot))
                });
            }
            if flag >= 0 {
                // An unknown offset (strptime leaves it NA outside UTC) comes from the zone's
                // rules at that wall-clock time, as C's `mktime` fills it in for GNU R.
                label.offset = Some(match offsets {
                    Column::Missing => 0,
                    column => match integer(column.at(context, index)) {
                        NA_INTEGER => (value - instant) as i32,
                        offset => offset,
                    },
                });
            }
        }
        let mut time = broken_down(value);
        if (60.0..61.0).contains(&second_column.at(context, index)) {
            // A leap second prints as second 60 of its minute.
            time = broken_down(value - 1.0);
            time.second += 1.0;
        }
        // GNU R prints the weekday and the day of the year that the POSIXlt gives.
        time.weekday = i64::from(integer(weekdays.at(context, index)));
        time.yearday = i64::from(integer(yeardays.at(context, index)));
        text.clear();
        write_pieces(&time, format, pieces, &label, &mut text);
        if let Some(suffix) = suffix.filter(|suffix| use_tz && !suffix.is_empty()) {
            text.push(' ');
            text.push_str(&suffix);
        }
        handles::set_text(context, &mut result, index, &text)?;
    }
    let mut result = result.owned();
    let year = context.root(list.get(context, 5));
    let year_names = handles::names_of(context, year)?;
    let year_names = handles::dense::<Str>(context, year_names)?;
    match year_names {
        Some(year_names) if count > seconds.len() => {
            // The names are padded with NA to the number of times, then recycled with the
            // times.
            let mut recycled = context.alloc::<Str>(count)?;
            for position in 0..count {
                let time = position % seconds.len();
                if time < year_names.len() {
                    recycled.set(context, position, year_names.get(context, time));
                } else {
                    recycled.set(context, position, handles::na());
                }
            }
            let names = handles::symbol(|symbols| symbols.names);
            handles::set_attribute(context, &mut result, names, recycled.finish().value())?;
        }
        _ => set_names_from_year(context, list, &mut result)?,
    }
    Ok(result.finish().value())
}

/// The text of `chars`, `None` for `NA`.
fn string_text(chars: Gc<'_, Chars>) -> Option<Cow<'_, str>> {
    (!handles::is_na(chars)).then(|| handles::text(chars))
}

/// A parsed time: whole wall-clock seconds since the epoch read as UTC, the fraction of a second
/// apart so that it keeps every digit the text gave, and the UTC offset a `%z` gave.
struct ParsedTime {
    whole: f64,
    fraction: f64,
    offset: Option<i64>,
    /// A `%s` filled the fields from an instant, so its UTC offset is known.
    from_instant: bool,
    /// The text names second 60 of a minute, which the fields keep without rolling over.
    leap_second: bool,
}

/// Parses `text` with a `strptime` format, where `tz` is the zone a `%s` breaks its instant down
/// in.
fn parse_time(
    text: &str,
    format: &str,
    tz: &str,
    warnings: &mut Vec<String>,
) -> R<Option<ParsedTime>> {
    let mut fields = Parsed::default();
    let mut input = text;
    let matched = parse_with(&mut fields, &mut input, format, tz);
    // Like GNU R, a `%Z` is an error only once parsing reaches it, and an out-of-range `%z`
    // warns, so a text that fails earlier stays a quiet NA.
    if fields.zone_requested {
        return Err(error("use of %Z for input is not supported"));
    }
    if fields.offset_out_of_range {
        warnings.push("values for %z outside +/-1400 are an error".to_owned());
    }
    Ok(matched.and_then(|()| resolve_fields(fields, warnings)))
}

fn resolve_fields(mut fields: Parsed, warnings: &mut Vec<String>) -> Option<ParsedTime> {
    if let (Some((week, monday_first)), Some(weekday), None) =
        (fields.week, fields.weekday, fields.yearday)
        && (fields.month.is_none() || fields.day.is_none())
        && let Some(year) = fields.year
    {
        // GNU R's formula from the weekday of 1 January. Through R 4.6.1 it puts the Sunday
        // of a Monday-first week before that week's Monday; from R 4.6.2 on, Sunday closes it.
        let first = (days_from_civil(year, 1, 1) + 4).rem_euclid(7);
        let shift = i64::from(monday_first);
        let from_monday = weekday - shift;
        let weeks_before = if r_at_least_release(4, 6, 2) && from_monday < 0 {
            week
        } else {
            week - 1
        };
        fields.yearday = Some((7 - (first - shift)) % 7 + weeks_before * 7 + from_monday + 1);
    }
    // GNU R fills an unspecified year, month or day from today's date, except that a month
    // without a day is invalid, since today's day need not exist in that month.
    if fields.month.is_some() && fields.day.is_none() && fields.yearday.is_none() {
        return None;
    }
    let (this_year, this_month, this_day) =
        if fields.year.is_some() && fields.month.is_some() && fields.day.is_some() {
            (0, 0, 0)
        } else {
            let now = now_seconds().floor();
            let (offset, _, _) = resolve_zone("").offset_at(now);
            civil_from_days((now as i64 + offset as i64).div_euclid(86400))
        };
    let year = match (fields.century, fields.year) {
        (Some(century), Some(year)) => century * 100 + year.rem_euclid(100),
        (Some(century), None) => century * 100,
        (None, year) => year.unwrap_or(this_year),
    };
    let mut hour = fields.hour;
    if let (Some(afternoon), true) = (fields.afternoon, fields.twelve_hour) {
        hour = hour % 12 + if afternoon { 12 } else { 0 };
    }
    let (mut month, mut day) = (
        fields.month.unwrap_or(this_month),
        fields.day.unwrap_or(this_day),
    );
    if let Some(yearday) = fields.yearday {
        if !(1..=if is_leap(year) { 366 } else { 365 }).contains(&yearday) {
            if yearday == 366 {
                warnings.push(format!("day-of-year 366 in year {year} is invalid"));
            }
            return None;
        }
        month = 1;
        day = yearday;
    } else {
        if !(1..=12).contains(&month) {
            return None;
        }
        let month_days = [
            31,
            if is_leap(year) { 29 } else { 28 },
            31,
            30,
            31,
            30,
            31,
            31,
            30,
            31,
            30,
            31,
        ];
        if day < 1 || day > month_days[(month - 1) as usize] {
            return None;
        }
    }
    // As in GNU R's `validate_tm`, whole seconds may reach 60 (a leap second) but not 61, and
    // `24:00:00` may carry a fraction of a second.
    let whole_second = fields.second.floor();
    if hour > 24
        || fields.minute > 59
        || whole_second > 60.0
        || hour == 24 && (fields.minute > 0 || whole_second > 0.0)
    {
        return None;
    }
    let days = days_from_civil(year, month, 1) + day - 1;
    Some(ParsedTime {
        whole: days as f64 * 86400.0
            + hour as f64 * 3600.0
            + fields.minute as f64 * 60.0
            + whole_second,
        fraction: fields.second - whole_second,
        offset: fields.offset,
        from_instant: fields.from_instant,
        leap_second: whole_second == 60.0,
    })
}

#[derive(Default)]
struct Parsed {
    year: Option<i64>,
    century: Option<i64>,
    month: Option<i64>,
    day: Option<i64>,
    hour: i64,
    minute: i64,
    second: f64,
    yearday: Option<i64>,
    afternoon: Option<bool>,
    /// `%p` adjusts only an hour read with `%I` or `%l`.
    twelve_hour: bool,
    offset: Option<i64>,
    /// Sunday is 0; `%u` reads Sunday as 7, which GNU R keeps as 0.
    weekday: Option<i64>,
    /// A `%U` or `%W` week number, and whether weeks start on Monday (`%W`).
    week: Option<(i64, bool)>,
    zone_requested: bool,
    offset_out_of_range: bool,
    from_instant: bool,
}

/// Matches `input` against `format`, advancing `input` past what matched. Whitespace in the
/// format matches any run of whitespace, including none, while numeric fields and `%z` skip
/// only leading spaces, as in GNU R's own `strptime`.
fn parse_with(fields: &mut Parsed, input: &mut &str, format: &str, tz: &str) -> Option<()> {
    let mut characters = format.chars();
    while let Some(character) = characters.next() {
        if character.is_whitespace() {
            *input = input.trim_start();
            continue;
        }
        if character != '%' {
            *input = input.strip_prefix(character)?;
            continue;
        }
        let mut spec = characters.next()?;
        if spec == 'E' || spec == 'O' {
            let base = characters.next()?;
            // GNU R's strptime fails on a modifier POSIX does not allow, such as `%Ob`, and
            // lubridate relies on that to rank the formats it guesses.
            let allowed = if spec == 'E' {
                "cCyYxX"
            } else {
                "deHImMSUVWwy"
            };
            if !allowed.contains(base) {
                return None;
            }
            if spec == 'O' && base == 'S' {
                // GNU R reads `%OS` with `R_strtod`, so it takes the longest number there (`1e1`
                // and `0x10` included) and keeps it only between 0 and 61; anything else, or no
                // number at all, leaves the seconds as they were without failing. `%OSn` is for
                // output only, so on input its digit is a literal the text must contain. From
                // R 4.6.2 on, that digit is skipped instead, and a number out of range makes the
                // time `NA`.
                let current = r_at_least_release(4, 6, 2);
                if current
                    && characters
                        .as_str()
                        .starts_with(|digit: char| digit.is_ascii_digit())
                {
                    characters.next();
                }
                let skipped = input.len() - input.trim_start().len();
                let candidate = &input[skipped..];
                let run = candidate
                    .find(|character: char| character.is_whitespace())
                    .unwrap_or(candidate.len());
                let number = candidate[..run]
                    .char_indices()
                    .map(|(offset, character)| offset + character.len_utf8())
                    .rev()
                    .find_map(|end| parse_real(&candidate[..end]).map(|value| (value, end)));
                if let Some((value, end)) = number {
                    if (0.0..=61.0).contains(&value) {
                        fields.second = value;
                    } else if current && value.is_finite() {
                        return None;
                    }
                    *input = &candidate[end..];
                }
                continue;
            }
            spec = base;
        }
        match spec {
            'Y' => {
                fields.year = Some(number(input, 4)?);
                fields.century = None;
            }
            'y' => {
                let value = number(input, 2)?;
                fields.year = Some(if value < 69 {
                    2000 + value
                } else {
                    1900 + value
                });
            }
            'C' => fields.century = Some(number(input, 2)?),
            'm' => fields.month = Some(number(input, 2)?),
            'd' | 'e' => fields.day = Some(number(input, 2)?),
            'H' | 'k' => {
                fields.hour = number(input, 2)?;
                fields.twelve_hour = false;
            }
            'I' | 'l' => {
                fields.hour = number(input, 2)?;
                fields.twelve_hour = true;
                if !(1..=12).contains(&fields.hour) {
                    return None;
                }
            }
            'M' => fields.minute = number(input, 2)?,
            'S' => fields.second = number(input, 2)? as f64,
            'j' => fields.yearday = Some(number(input, 3)?),
            'p' | 'P' => {
                fields.afternoon = Some(match input.get(..2).map(str::to_ascii_lowercase) {
                    Some(text) if text == "am" => false,
                    Some(text) if text == "pm" => true,
                    _ => return None,
                });
                *input = &input[2..];
            }
            'B' | 'b' | 'h' => {
                let found = match_name(input, &MONTHS)?;
                fields.month = Some(found as i64 + 1);
            }
            'A' | 'a' => {
                match_name(input, &WEEKDAYS)?;
            }
            'w' => fields.weekday = Some(Some(number(input, 1)?).filter(|day| *day <= 6)?),
            'u' => {
                fields.weekday =
                    Some(Some(number(input, 1)?).filter(|day| (1..=7).contains(day))? % 7)
            }
            'U' | 'W' => fields.week = Some((number(input, 2)?, spec == 'W')),
            'V' => {
                number(input, 2)?;
            }
            'z' => match parse_offset(input) {
                Ok(offset) => fields.offset = Some(offset),
                Err(out_of_range) => {
                    fields.offset_out_of_range = out_of_range;
                    return None;
                }
            },
            'Z' => {
                fields.zone_requested = true;
                return None;
            }
            's' => {
                let digits = input.bytes().take_while(u8::is_ascii_digit).count();
                if digits == 0 {
                    return None;
                }
                let seconds = input[..digits].parse::<i64>().ok()?;
                *input = &input[digits..];
                let instant = seconds as f64;
                let (offset, _, _) = resolve_zone(tz).offset_at(instant);
                let wall = broken_down(instant + f64::from(offset));
                // GNU R's `localtime` fails once the year leaves the range of a C `int`.
                i32::try_from(wall.year - 1900).ok()?;
                *fields = Parsed {
                    year: Some(wall.year),
                    month: Some(wall.month),
                    day: Some(wall.day),
                    hour: wall.hour,
                    minute: wall.minute,
                    second: wall.second,
                    from_instant: true,
                    ..Parsed::default()
                };
            }
            'n' | 't' => *input = input.trim_start(),
            '%' => *input = input.strip_prefix('%')?,
            'F' => parse_with(fields, input, "%Y-%m-%d", tz)?,
            'T' | 'X' => parse_with(fields, input, "%H:%M:%S", tz)?,
            // GNU R's `strptime` reads `%D` as `%y/%m/%d`, not the `%m/%d/%y` of POSIX.
            'D' | 'x' => parse_with(fields, input, "%y/%m/%d", tz)?,
            'R' => parse_with(fields, input, "%H:%M", tz)?,
            'r' => parse_with(fields, input, "%I:%M:%S %p", tz)?,
            'c' => parse_with(fields, input, "%a %b %e %H:%M:%S %Y", tz)?,
            _ => return None,
        }
    }
    Some(())
}

/// A month or weekday name, in full or abbreviated to three letters, ignoring case. Returns its
/// position in `names`.
fn match_name(input: &mut &str, names: &[&str]) -> Option<usize> {
    let trimmed = *input;
    let lower = trimmed.to_ascii_lowercase();
    let full = names
        .iter()
        .position(|name| lower.starts_with(&name.to_ascii_lowercase()));
    let (position, consumed) = match full {
        Some(position) => (position, names[position].len()),
        None => (
            names
                .iter()
                .position(|name| lower.starts_with(&name[..3].to_ascii_lowercase()))?,
            3,
        ),
    };
    *input = &trimmed[consumed..];
    Some(position)
}

/// A field of at most `max_digits` digits, after leading spaces.
fn number(input: &mut &str, max_digits: usize) -> Option<i64> {
    let trimmed = input.trim_start_matches(' ');
    let mut value = 0;
    let mut digits = 0;
    for byte in trimmed.bytes().take(max_digits) {
        if !byte.is_ascii_digit() {
            break;
        }
        value = value * 10 + i64::from(byte - b'0');
        digits += 1;
    }
    if digits == 0 {
        return None;
    }
    *input = &trimmed[digits..];
    Some(value)
}

/// A `%z` offset in seconds. The error is true when the offset is well formed but beyond
/// +/-1400, which GNU R warns about.
fn parse_offset(input: &mut &str) -> Result<i64, bool> {
    let trimmed = input.trim_start_matches(' ');
    let sign = match trimmed.chars().next() {
        Some('+') => 1,
        Some('-') => -1,
        _ => return Err(false),
    };
    let value = trimmed
        .get(1..5)
        .filter(|digits| digits.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|digits| digits.parse::<i64>().ok())
        .ok_or(false)?;
    let (hours, minutes) = (value / 100, value % 100);
    if minutes > 59 {
        return Err(false);
    }
    if value > 1400 {
        return Err(true);
    }
    *input = &trimmed[5..];
    Ok(sign * (hours * 3600 + minutes * 60))
}

unsafe fn do_strptime(call: &Call<'_>) -> R<Sexp> {
    let check_time_text = |charsxp: Sexp, role: &str| -> R<()> {
        values::refuse_bytes_in(charsxp)?;
        if !charsxp.is_valid_utf8()
            && !charsxp.has_gp(gp::LATIN1)
            && std::str::from_utf8(charsxp.bytes()).is_err()
        {
            return Err(error(format!("invalid multibyte {role} string")));
        }
        if charsxp.bytes().len() > 1000 && values::char_str(charsxp).chars().count() > 1000 {
            return Err(error(format!("{role} string is too long")));
        }
        Ok(())
    };
    let texts = call.arg(0);
    let formats = call.arg(1);
    if texts.kind() != SexpType::String {
        return Err(error("invalid 'x' argument"));
    }
    if formats.kind() != SexpType::String || length(formats) == 0 {
        return Err(error("invalid 'format' argument"));
    }
    let tz = handles::with(|context| {
        let argument = handles::adopt(context, call.arg(2));
        zone_name(context, argument)
    })?;
    // GNU R recycles `x` and `format` to the longer of the two, unless `x` is empty.
    let count = match length(texts) {
        0 => 0,
        texts => texts.max(length(formats)),
    };
    let zone = resolve_zone(&tz);
    let name = if tz.is_empty() {
        session_zone_name()
    } else {
        tz.clone()
    };
    let utc = name == "UTC" || name == "GMT";
    let mut parsed = Vec::with_capacity(count);
    let mut warnings = Vec::new();
    for index in 0..count {
        let text = texts.element(index % length(texts));
        if text == values::na_string() {
            parsed.push(None);
            continue;
        }
        let format = formats.element(index % length(formats));
        check_time_text(text, "input")?;
        // GNU R reads an NA format as the text "NA".
        check_time_text(format, "format")?;
        parsed.push(parse_time(
            &values::char_str(text),
            &values::char_str(format),
            &tz,
            &mut warnings,
        )?);
    }
    let mut clock = ZoneClock::new(&zone);
    let seconds: Vec<f64> = parsed
        .iter()
        .map(|time| match time {
            None => NA_REAL,
            Some(time) => match time.offset {
                Some(offset) => time.whole - offset as f64,
                None => clock.local_to_utc(time.whole, -1),
            },
        })
        .collect();
    let result = posixlt_from_seconds(&seconds, &tz)?;
    let fields: Vec<Sexp> = (0..11)
        .map(|field| values::list_elt(result, field))
        .collect();
    for (index, time) in parsed.iter().enumerate() {
        let Some(time) = time else { continue };
        values::reals_mut(fields[0])[index] += time.fraction;
        // GNU R builds the fields from the parsed text unless an offset made it convert through
        // an instant, so a leap second keeps second 60 of its own minute. Outside UTC, `mktime`
        // normalizes it into the next minute, so the weekday and day of the year are the next
        // minute's, and the DST flag and zone are unknown because the minute changed.
        let leap_second = time.leap_second && time.offset.is_none() && !time.from_instant;
        if leap_second {
            let wall = broken_down(time.whole - 1.0);
            values::reals_mut(fields[0])[index] = 60.0 + time.fraction;
            values::ints_mut(fields[1])[index] = wall.minute as i32;
            values::ints_mut(fields[2])[index] = wall.hour as i32;
            values::ints_mut(fields[3])[index] = wall.day as i32;
            values::ints_mut(fields[4])[index] = wall.month as i32 - 1;
            values::ints_mut(fields[5])[index] = wall.year as i32 - 1900;
            if utc {
                values::ints_mut(fields[6])[index] = wall.weekday as i32;
                values::ints_mut(fields[7])[index] = wall.yearday as i32;
            }
        }
        if utc {
            continue;
        }
        // GNU R's strptime fills the fields from the text rather than from an instant, so the
        // UTC offset stays unknown outside UTC unless a `%s` gave the instant, and a time with an
        // explicit offset carries no abbreviation either.
        if time.from_instant {
            continue;
        }
        values::ints_mut(fields[10])[index] = NA_INTEGER;
        if time.offset.is_some() {
            values::set_elt(fields[9], index, values::mkchar("")?);
            continue;
        }
        if leap_second {
            values::ints_mut(fields[8])[index] = -1;
            values::set_elt(fields[9], index, values::mkchar("")?);
            continue;
        }
        clock.set(seconds[index]);
        if seconds[index] + clock.offset as f64 != time.whole {
            // A time in a spring-forward gap keeps its wall-clock fields. Through R 4.3 it
            // reports the zone in force after the gap, where the wall clock read with the
            // earlier offset lands; from R 4.4 on its DST flag is unknown and its zone empty.
            let (dst, abbreviation) = if r_at_least(4, 4) {
                (-1, Abbreviation::Unknown(""))
            } else {
                (clock.dst as i32, Abbreviation::Unknown(&clock.abbreviation))
            };
            let wall = broken_down(time.whole);
            values::ints_mut(fields[1])[index] = wall.minute as i32;
            values::ints_mut(fields[2])[index] = wall.hour as i32;
            values::ints_mut(fields[3])[index] = wall.day as i32;
            values::ints_mut(fields[4])[index] = wall.month as i32 - 1;
            values::ints_mut(fields[5])[index] = wall.year as i32 - 1900;
            values::ints_mut(fields[6])[index] = wall.weekday as i32;
            values::ints_mut(fields[7])[index] = wall.yearday as i32;
            values::ints_mut(fields[8])[index] = dst;
            values::set_elt(fields[9], index, values::mkchar(abbreviation.as_str())?);
        }
    }
    let mut names = values::names(texts);
    if names != nil() && count > length(texts) {
        // The names recycle with `x` under a longer `format`.
        let recycled = alloc(SexpType::String, count)?;
        for index in 0..count {
            values::set_elt(recycled, index, names.element(index % length(texts)));
        }
        names = recycled;
    }
    set_year_names(result, names)?;
    for message in warnings {
        crate::conditions::warning(message)?;
    }
    Ok(result)
}

unsafe fn do_date_to_posixlt(call: &Call<'_>) -> R<Sexp> {
    let dates = crate::coerce::coerce_vector(call.arg(0), SexpType::Real)?;
    if call.arg(1).kind() != SexpType::String || length(call.arg(1)) != 1 {
        return Err(error("invalid 'tz' value"));
    }
    crate::heap().root(dates);
    let seconds: Vec<f64> = values::reals(dates)
        .iter()
        .map(|&days| {
            if days.is_finite() {
                days.floor() * 86400.0
            } else {
                days
            }
        })
        .collect();
    let result = posixlt_from_seconds(&seconds, "UTC")?;
    // GNU R breaks a date down as midnight UTC whatever `tz` is, then labels every field and the
    // `tzone` attribute with `tz`, so `as.POSIXct` later reads that wall clock in `tz`.
    let tz = values::first_string(call.arg(1))
        .map(|text| text.into_owned())
        .unwrap_or_else(|| "NA".to_owned());
    let label = values::mkchar(&tz)?;
    let zones = result.element(9);
    for (index, &value) in seconds.iter().enumerate() {
        if value.is_finite() {
            values::set_elt(zones, index, label);
        }
    }
    // A date whose year is beyond the integer range keeps its day count in `sec`.
    for (index, &days) in values::reals(dates).iter().enumerate() {
        if days.is_finite() && values::ints(result.element(5))[index] == NA_INTEGER {
            values::reals_mut(result.element(0))[index] = days;
        }
    }
    values::set_attr(result, values::install("tzone")?, scalar_string(&tz)?)?;
    set_year_names(result, values::names(call.arg(0)))?;
    Ok(result)
}

fn do_posixlt_to_date<'s>(context: &mut Cx<'s>, arguments: &Args<'_, 's>) -> R<Local<'s>> {
    let checks = PosixltChecks {
        named: 6,
        numeric: 6,
        zoned: false,
    };
    let list = posixlt_list(context, arguments.value(0), checks)?;
    let seconds = wall_clock(context, list)?.whole;
    let second_column = Column::of(context, list, 0)?;
    let mut result = context.alloc::<Real>(seconds.len())?;
    for (index, &value) in seconds.iter().enumerate() {
        // GNU R's `validate_tm` carries whole seconds past 60 into the minute but keeps a leap
        // second, so second 60 belongs to its own minute's date.
        let leap = (60.0..61.0).contains(&second_column.at(context, index));
        result.as_mut_slice()[index] = if value.is_finite() {
            ((value - f64::from(u8::from(leap))) / 86400.0).floor()
        } else {
            value
        };
    }
    let mut result = result.owned();
    set_names_from_year(context, list, &mut result)?;
    let mut class = context.alloc::<Str>(1)?;
    handles::set_text(context, &mut class, 0, "Date")?;
    handles::set_class(context, &mut result, class.finish().value())?;
    Ok(result.finish().value())
}

/// What `as.Date(strptime(text, format, tz))` makes of one string, worked out without the
/// POSIXlt in between, for `as.Date.character`'s fast path.
pub(crate) enum DateFromText {
    /// The day number since 1970-01-01.
    Day(f64),
    /// The text does not match the format: `strptime` gives NA.
    Unmatched,
    /// `strptime` would warn or raise an error, or the date depends on the session's time
    /// zone or on a year too large to break down; the R code must decide.
    Unsupported,
}

/// The date `as.Date(strptime(text, format, tz))` gives, with `tz = "GMT"` when `gmt` holds and
/// `tz = ""` otherwise. `POSIXlt2Date` reads only the wall-clock fields, and `strptime` fills them
/// with the parsed text's own wall clock, except that a parsed `%z` offset moves the time to the
/// zone `tz`: GMT is known here, the session's zone is left to the R code.
pub(crate) fn date_from_text(text: &str, format: &str, gmt: bool) -> DateFromText {
    let mut warnings = Vec::new();
    let tz = if gmt { "GMT" } else { "" };
    let Ok(parsed) = parse_time(text, format, tz, &mut warnings) else {
        return DateFromText::Unsupported;
    };
    if !warnings.is_empty() {
        return DateFromText::Unsupported;
    }
    let Some(time) = parsed else {
        return DateFromText::Unmatched;
    };
    let wall = match time.offset {
        // A leap second keeps its own date in the fields `POSIXlt2Date` reads.
        None if time.leap_second => time.whole - 1.0,
        None => time.whole,
        Some(offset) if gmt => time.whole - offset as f64,
        Some(_) => return DateFromText::Unsupported,
    };
    if beyond_broken_down_range(wall) {
        return DateFromText::Unsupported;
    }
    DateFromText::Day(((wall + time.fraction) / 86400.0).floor())
}

/// Whether a time `seconds` from the epoch has a year beyond the integer range, which a POSIXlt
/// cannot hold in its fields.
fn beyond_broken_down_range(seconds: f64) -> bool {
    let years_since_1970 = seconds / (365.2425 * 86400.0);
    !seconds.is_finite() || (years_since_1970 + 70.0).abs() > i32::MAX as f64
}

unsafe fn do_file_info(call: &Call<'_>) -> R<Sexp> {
    let paths = call.arg(0);
    if paths.kind() != SexpType::String {
        return Err(error("invalid filename argument"));
    }
    let extra_columns = match values::as_integer_scalar_warning(call.arg(1))? {
        NA_INTEGER => return Err(error("invalid 'extra_cols' argument")),
        extra => extra != 0,
    };
    let count = length(paths);
    let size = alloc(SexpType::Real, count)?;
    let is_dir = alloc(SexpType::Logical, count)?;
    let mode = alloc(SexpType::Integer, count)?;
    let times = [
        alloc(SexpType::Real, count)?,
        alloc(SexpType::Real, count)?,
        alloc(SexpType::Real, count)?,
    ];
    let mut owners = Vec::with_capacity(if extra_columns { count } else { 0 });
    let seconds = |time: std::io::Result<std::time::SystemTime>| {
        time.ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(NA_REAL, |duration| duration.as_secs_f64())
    };
    for index in 0..count {
        let path = values::string_at(paths, index)
            .map(|text| crate::connections::expand_path(&text))
            .unwrap_or_default();
        let metadata = std::fs::metadata(&path).ok();
        let metadata = metadata.as_ref();
        values::reals_mut(size)[index] = metadata.map_or(NA_REAL, |file| file.len() as f64);
        values::ints_mut(is_dir)[index] = metadata.map_or(NA_LOGICAL, |file| file.is_dir() as i32);
        values::ints_mut(mode)[index] = metadata.map_or(NA_INTEGER, |file| {
            (crate::platform::file_mode(Path::new(&path), file) & 0o7777) as i32
        });
        let stamps = metadata.map_or([NA_REAL; 3], |file| {
            [
                seconds(file.modified()),
                crate::platform::status_change_time(file),
                seconds(file.accessed()),
            ]
        });
        for (column, stamp) in times.iter().zip(stamps) {
            values::reals_mut(*column)[index] = stamp;
        }
        if extra_columns {
            owners.push(metadata.and_then(crate::platform::file_owner));
        }
    }
    let octmode = scalar_string("octmode")?;
    values::set_attr(mode, symbols().class, octmode)?;
    let [mtime, ctime, atime] = times;
    let mut columns = vec![
        ("size", size),
        ("isdir", is_dir),
        ("mode", mode),
        ("mtime", mtime),
        ("ctime", ctime),
        ("atime", atime),
    ];
    // Windows has no numeric owners, and GNU R gives none there either.
    if extra_columns && cfg!(unix) {
        let user = alloc(SexpType::Integer, owners.len())?;
        let group = alloc(SexpType::Integer, owners.len())?;
        let user_name = alloc(SexpType::String, owners.len())?;
        let group_name = alloc(SexpType::String, owners.len())?;
        // Asking the system for an owner's names reads its user and group databases, so files of
        // one owner share the first one's.
        let mut named: SmallVec<[(Option<(u32, u32)>, usize); 4]> = SmallVec::new();
        for (index, &owner) in owners.iter().enumerate() {
            values::ints_mut(user)[index] = owner.map_or(NA_INTEGER, |(user, _)| user as i32);
            values::ints_mut(group)[index] = owner.map_or(NA_INTEGER, |(_, group)| group as i32);
            if let Some(&(_, first)) = named.iter().find(|(known, _)| *known == owner) {
                for column in [user_name, group_name] {
                    values::set_elt(column, index, values::string_elt(column, first));
                }
                continue;
            }
            named.push((owner, index));
            let names = owner.map_or((None, None), |(user, group)| {
                crate::platform::owner_names(user, group)
            });
            for (column, name) in [(user_name, names.0), (group_name, names.1)] {
                let name = match name {
                    Some(name) => values::mkchar(&name)?,
                    None => values::na_string(),
                };
                values::set_elt(column, index, name);
            }
        }
        columns.extend([
            ("uid", user),
            ("gid", group),
            ("uname", user_name),
            ("grname", group_name),
        ]);
    }
    values::named_list(&columns)
}

/// The entries below `directory`, in the order the system lists them. A directory is listed
/// itself only on request, and is descended into when `recursive`. `false` when `directory` cannot
/// be read.
fn walk(
    directory: &Path,
    recursive: bool,
    include_dirs: bool,
    output: &mut Vec<PathBuf>,
    all: bool,
) -> bool {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return false;
    };
    for entry in entries.flatten() {
        if !all && entry.file_name().as_encoded_bytes().starts_with(b".") {
            continue;
        }
        let path = entry.path();
        // The entry carries its type, which saves a `stat` per file. A link is followed, as GNU R
        // follows it.
        let is_directory = recursive
            && match entry.file_type() {
                Ok(kind) if !kind.is_symlink() => kind.is_dir(),
                _ => path.is_dir(),
            };
        if is_directory {
            if include_dirs {
                output.push(path.clone());
            }
            walk(&path, recursive, include_dirs, output, all);
        } else {
            output.push(path);
        }
    }
    true
}

/// `path`, which [`walk`] found in `directory`, as a listing shows it.
fn listed(directory: &str, path: &Path, full: bool) -> String {
    let relative = slashed(path.strip_prefix(directory).unwrap_or(path));
    listed_name(directory, relative, full)
}

/// The entry `relative` of `directory` as a listing shows it: as it is, or in full with the
/// directory as the caller wrote it, a trailing separator included. Only Windows adds no second
/// one.
fn listed_name(directory: &str, relative: String, full: bool) -> String {
    let ends =
        directory.ends_with(['/', '\\']) || (directory.len() == 2 && directory.ends_with(':'));
    match full {
        false => relative,
        true if cfg!(windows) && ends => format!("{directory}{relative}"),
        true => format!("{directory}/{relative}"),
    }
}

unsafe fn do_list_files(call: &Call<'_>) -> R<Sexp> {
    let directories = call.arg(0);
    if directories.kind() != SexpType::String {
        return Err(error("invalid 'path' argument"));
    }
    let pattern = match call.arg(1) {
        pattern if pattern == nil() => None,
        pattern if pattern.kind() == SexpType::String && length(pattern) == 0 => None,
        // `None` for `NA_character_`, which matches no name rather than every one.
        pattern
            if pattern.kind() == SexpType::String && values::string_at(pattern, 0).is_some() =>
        {
            values::first_string(pattern)
        }
        _ => return Err(error("invalid 'pattern' argument")),
    };
    let all = values::strict_flag(call.arg(2), call.call)?;
    let full = values::require_flag(call.arg(3), "full.names")?;
    let recursive = values::strict_flag(call.arg(4), call.call)?;
    let ignore_case = values::require_flag(call.arg(5), "ignore.case")?;
    let include_dirs = values::strict_flag(call.arg(6), call.call)?;
    let no_dots = values::require_flag(call.arg(7), "no..")?;
    // R 4.5 added `fixed`, which matches the pattern as a literal string.
    let fixed = values::require_flag(call.arg(8), "fixed")?;
    let pattern = match &pattern {
        Some(pattern) => Some(NamePattern::compile(pattern, ignore_case, fixed)?),
        None => None,
    };
    let mut names = Vec::new();
    for index in 0..length(directories) {
        let Some(directory) = values::string_at(directories, index) else {
            continue;
        };
        let directory = crate::connections::expand_path(&directory);
        let mut paths = Vec::new();
        let readable = walk(
            Path::new(&directory),
            recursive,
            include_dirs,
            &mut paths,
            all,
        );
        if readable && all && !recursive && !no_dots {
            for dots in [".", ".."] {
                if let Some(pattern) = &pattern
                    && !pattern.matches(dots)?
                {
                    continue;
                }
                names.push(listed_name(&directory, dots.to_owned(), full));
            }
        }
        for path in paths {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy())
                .unwrap_or_default();
            if let Some(pattern) = &pattern
                && !pattern.matches(&name)?
            {
                continue;
            }
            names.push(listed(&directory, &path, full));
        }
    }
    crate::sort::sort_strings(&mut names);
    string_vector(&names)
}

fn slashed(path: &Path) -> String {
    let text = path.to_string_lossy();
    if cfg!(windows) {
        text.replace('\\', "/")
    } else {
        text.into_owned()
    }
}

unsafe fn do_list_dirs(call: &Call<'_>) -> R<Sexp> {
    let directories = call.arg(0);
    if directories.kind() != SexpType::String {
        return Err(error("invalid 'directory' argument"));
    }
    let full = values::require_flag(call.arg(1), "full.names")?;
    let recursive = values::strict_flag(call.arg(2), call.call)?;
    let mut names = Vec::new();
    for index in 0..length(directories) {
        let Some(directory) = values::string_at(directories, index) else {
            continue;
        };
        let directory = crate::connections::expand_path(&directory);
        // Only a recursive listing names the directory itself, and only when it exists.
        if recursive && Path::new(&directory).is_dir() {
            names.push(if full {
                directory.clone()
            } else {
                String::new()
            });
        }
        let mut paths = Vec::new();
        walk(Path::new(&directory), recursive, true, &mut paths, true);
        for path in paths.into_iter().filter(|path| path.is_dir()) {
            names.push(listed(&directory, &path, full));
        }
    }
    crate::sort::sort_strings(&mut names);
    string_vector(&names)
}

unsafe fn do_normalize_path(call: &Call<'_>) -> R<Sexp> {
    let paths = call.arg(0);
    let must_work = values::as_logical_scalar(call.arg(2));
    // Only Windows has a second separator to choose; elsewhere `winslash` is ignored, as in GNU R.
    let separator = if cfg!(windows) {
        let slash = call.arg(1);
        if slash.kind() != SexpType::String || length(slash) != 1 {
            return Err(error("'winslash' must be a character string"));
        }
        match values::string_at(slash, 0).as_deref() {
            Some(text @ ("/" | "\\")) => text.to_owned(),
            _ => return Err(error("'winslash' must be '/' or '\\\\'")),
        }
    } else {
        String::new()
    };
    // GNU R reports the Windows system message for a path that does not exist.
    let missing = if cfg!(windows) {
        "The system cannot find the file specified"
    } else {
        "No such file or directory"
    };
    let count = length(paths);
    let result = alloc(SexpType::String, count)?;
    for index in 0..count {
        let Some(path) = values::string_at(paths, index) else {
            // NA names no file, so it fails like a missing one.
            let message = format!("path[{}]=NA", index + 1);
            if must_work == 1 {
                return Err(error(message));
            }
            if must_work == NA_INTEGER {
                crate::conditions::warning(message)?;
            }
            values::set_elt(result, index, values::na_string());
            continue;
        };
        let expanded = crate::connections::expand_path(&path);
        let normalized = match std::fs::canonicalize(&expanded) {
            Ok(canonical) if cfg!(windows) => {
                crate::platform::path_text(&canonical).replace('\\', &separator)
            }
            Ok(canonical) => crate::platform::path_text(&canonical),
            Err(_) => {
                if must_work == 1 {
                    return Err(error(format!("path[{}]=\"{path}\": {missing}", index + 1)));
                }
                if must_work == NA_INTEGER {
                    crate::conditions::warning(format!(
                        "path[{}]=\"{path}\": {missing}",
                        index + 1
                    ))?;
                }
                // Windows makes a path that does not exist absolute, as GetFullPathName does;
                // elsewhere it comes back as given, after tilde expansion.
                match std::path::absolute(&expanded) {
                    Ok(absolute) if cfg!(windows) => {
                        crate::platform::path_text(&absolute).replace('\\', &separator)
                    }
                    _ => expanded,
                }
            }
        };
        values::set_elt(result, index, values::mkchar(&normalized)?);
    }
    Ok(result)
}

fn do_file_path<'s>(context: &mut Cx<'s>, arguments: &Args<'_, 's>) -> R<Local<'s>> {
    let Some(parts) = handles::dense::<List>(context, arguments.value(0))? else {
        return Err(error("invalid first argument, must be a list"));
    };
    let separator = match handles::dense::<Str>(context, arguments.value(1))? {
        Some(separator) if !separator.is_empty() && !handles::is_na(separator.get(context, 0)) => {
            handles::text(separator.get(context, 0)).into_owned()
        }
        _ => return Err(error("invalid separator")),
    };
    let mut pieces: SmallVec<[Local<'s, Str>; 4]> = SmallVec::with_capacity(parts.len());
    for index in 0..parts.len() {
        let part = context.root(parts.get(context, index));
        let piece = if handles::is_object(part) && part.r_type() != SexpType::String {
            let environment = arguments.environment(context)?;
            let argument = handles::quoted_value(context, part)?;
            let converted =
                handles::call_function(context, "as.character", &[argument], environment)?;
            handles::dense::<Str>(context, converted)?
                .ok_or_else(|| error("non-string argument to .Internal(file.path)"))?
        } else {
            handles::character_vector(context, part)?
        };
        if piece
            .iter(context)
            .any(|chars| handles::is_bytes(chars) && !chars.bytes().is_ascii())
        {
            return Err(error("strings with \"bytes\" encoding are not allowed"));
        }
        pieces.push(piece);
    }
    if pieces.iter().any(|piece| piece.is_empty()) {
        return Ok(context.alloc::<Str>(0)?.finish().value());
    }
    let longest = pieces.iter().map(|piece| piece.len()).max().unwrap_or(0);
    let mut result = context.alloc::<Str>(longest)?;
    let mut path = String::new();
    for index in 0..longest {
        path.clear();
        for (position, piece) in pieces.iter().enumerate() {
            if position > 0 {
                path.push_str(&separator);
            }
            let text = piece.get(context, index % piece.len());
            if handles::is_na(text) {
                path.push_str("NA");
            } else {
                path.push_str(&handles::text(text));
            }
        }
        handles::set_text(context, &mut result, index, &path)?;
    }
    Ok(result.finish().value())
}

/// ry translates no messages, so binding a domain to a directory changes nothing and keeps no
/// state, and the result is `NULL`.
pub(crate) fn do_bindtextdomain(_: &Call<'_>) -> R<Sexp> {
    Ok(nil())
}

pub(crate) unsafe fn do_tempfile(call: &Call<'_>) -> R<Sexp> {
    let patterns = call.arg(0);
    let directories = call.arg(1);
    let extensions = call.arg(2);
    for (strings, invalid, name) in [
        (patterns, "invalid filename pattern", "pattern"),
        (directories, "invalid 'tempdir' value", "tempdir"),
        (extensions, "invalid file extension", "fileext"),
    ] {
        if strings.kind() != SexpType::String {
            return Err(error(invalid));
        }
        if length(strings) == 0 {
            return Err(error(format!("no '{name}'")));
        }
    }
    let count = length(patterns)
        .max(length(directories))
        .max(length(extensions));
    let mut paths = Vec::new();
    static mut COUNTER: u64 = 0;
    for index in 0..count {
        let text = |strings: Sexp| {
            values::string_at(strings, index % length(strings))
                .map_or_else(|| "NA".to_owned(), Cow::into_owned)
        };
        let (pattern, directory, extension) = (text(patterns), text(directories), text(extensions));
        COUNTER += 1;
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.subsec_nanos() as u64)
            ^ COUNTER.wrapping_mul(0x9e3779b97f4a7c15);
        paths.push(format!("{directory}/{pattern}{unique:x}{extension}"));
    }
    string_vector(&paths)
}

/// `unlink(x, recursive, force, expand)`, as GNU R's `do_unlink`: an `NA` path is a failure, `~`
/// alone is skipped, and with `expand` each path is a `glob(3)` pattern that stands for itself
/// when it matches nothing. The removal itself is [`crate::file_removal::unlink`].
unsafe fn do_unlink(call: &Call<'_>) -> R<Sexp> {
    let paths = call.arg(0);
    let count = length(paths);
    if count == 0 {
        return scalar_integer(0);
    }
    if paths.kind() != SexpType::String {
        return Err(error("invalid 'x' argument"));
    }
    let flag = |index: usize, name: &str| -> R<bool> {
        match values::as_logical_scalar(call.arg(index)) {
            NA_LOGICAL => Err(error(format!("invalid '{name}' argument"))),
            value => Ok(value != 0),
        }
    };
    let recursive = flag(1, "recursive")?;
    let force = flag(2, "force")?;
    let expand = flag(3, "expand")?;
    let mut failures = 0;
    for index in 0..count {
        let Some(path) = values::string_at(paths, index) else {
            failures += 1;
            continue;
        };
        if path == "~" {
            continue;
        }
        if !expand {
            failures += crate::file_removal::unlink(&path, recursive, force)?;
            continue;
        }
        let path = crate::connections::expand_path(&path);
        // A path without wildcards or escapes is its own only match, so it skips the directory
        // reads `glob` would do.
        if !path.contains(['*', '?', '[', '\\']) {
            failures += crate::file_removal::unlink(&path, recursive, force)?;
            continue;
        }
        let matches = crate::platform::glob(std::slice::from_ref(&path), false, true)
            .ok_or_else(|| error("internal out-of-memory condition"))?;
        if matches.read_error {
            crate::conditions::warning(format!("read error on '{path}'"))?;
        }
        for matched in &matches.paths {
            failures += crate::file_removal::unlink(matched, recursive, force)?;
        }
    }
    scalar_integer(i32::from(failures != 0))
}

/// `file.rename(from, to)`: FALSE for an `NA` path, and a warning that names the reason for each
/// rename that fails, as GNU R gives.
unsafe fn do_file_rename(call: &Call<'_>) -> R<Sexp> {
    let from = call.arg(0);
    let to = call.arg(1);
    if from.kind() != SexpType::String {
        return Err(error("invalid 'from' argument"));
    }
    if to.kind() != SexpType::String {
        return Err(error("invalid 'to' argument"));
    }
    let count = length(from);
    if length(to) != count {
        return Err(error("'from' and 'to' are of different lengths"));
    }
    let result = alloc(SexpType::Logical, count)?;
    for index in 0..count {
        values::ints_mut(result)[index] = 0;
        let (Some(source), Some(target)) =
            (values::string_at(from, index), values::string_at(to, index))
        else {
            continue;
        };
        let source = crate::connections::expand_path(&source);
        let target = crate::connections::expand_path(&target);
        match rename_path(Path::new(&source), Path::new(&target)) {
            Ok(()) => values::ints_mut(result)[index] = 1,
            Err(failure) => crate::conditions::warning(format!(
                "cannot rename file '{source}' to '{target}', reason '{}'",
                crate::connections::os_message(&failure)
            ))?,
        }
    }
    Ok(result)
}

/// Renames a file or directory. GNU R on Windows renames with `MoveFileEx` and
/// `MOVEFILE_COPY_ALLOWED`, which moves a file to another volume by copying it; a directory
/// cannot move between volumes there either.
fn rename_path(source: &Path, target: &Path) -> std::io::Result<()> {
    const ERROR_NOT_SAME_DEVICE: i32 = 17;
    match std::fs::rename(source, target) {
        Err(failure)
            if cfg!(windows)
                && failure.raw_os_error() == Some(ERROR_NOT_SAME_DEVICE)
                && source.is_file() =>
        {
            std::fs::copy(source, target)?;
            std::fs::remove_file(source)
        }
        outcome => outcome,
    }
}

unsafe fn do_dir_create(call: &Call<'_>) -> R<Sexp> {
    let path = call.arg(0);
    if path.kind() != SexpType::String || length(path) != 1 {
        return Err(error("invalid 'path' argument"));
    }
    let Some(path) = values::string_at(path, 0) else {
        return scalar_bool(false);
    };
    if path.is_empty() {
        return Err(error("zero-length 'path' argument"));
    }
    let show_warnings = values::as_logical_scalar(call.arg(1)) == 1;
    let recursive = values::as_logical_scalar(call.arg(2)) == 1;
    let expanded = crate::connections::expand_path(&path);
    let path = match expanded.trim_end_matches('/') {
        "" => expanded.as_str(),
        trimmed => trimmed,
    };
    let cannot_create = |directory: &str, failure: std::io::Error| -> R<Sexp> {
        if show_warnings {
            crate::conditions::warning(format!(
                "cannot create dir '{directory}', reason '{}'",
                crate::connections::os_message(&failure)
            ))?;
        }
        scalar_bool(false)
    };
    // GNU R makes each missing parent in turn and then the path itself, so `dir.create("a/.",
    // recursive = TRUE)` makes `a` and still reports that `a/.` exists. A parent that is already
    // a directory is not made again: callers such as openxlsx's `saveWorkbook` create deep paths
    // whose ancestors exist, and one `stat` of the nearest parent settles them all.
    let separator = |character: char| character == '/' || (cfg!(windows) && character == '\\');
    let parent_exists = || {
        path.rfind(separator)
            .filter(|&index| index > 0)
            .is_none_or(|index| {
                std::fs::metadata(&path[..index]).is_ok_and(|metadata| metadata.is_dir())
            })
    };
    if recursive && !parent_exists() {
        for (index, _) in path
            .match_indices(separator)
            .filter(|(index, _)| *index > 0)
        {
            let parent = &path[..index];
            match std::fs::metadata(parent) {
                Ok(metadata) if metadata.is_dir() => continue,
                Ok(_) => return cannot_create(parent, not_a_directory()),
                Err(failure) if failure.kind() != std::io::ErrorKind::NotFound => {
                    return cannot_create(parent, failure);
                }
                Err(_) => {}
            }
            match std::fs::create_dir(parent) {
                Err(failure) if failure.kind() != std::io::ErrorKind::AlreadyExists => {
                    return cannot_create(parent, failure);
                }
                _ => {}
            }
        }
    }
    match std::fs::create_dir(path) {
        Ok(()) => scalar_bool(true),
        Err(failure) if failure.kind() == std::io::ErrorKind::AlreadyExists => {
            if show_warnings {
                crate::conditions::warning(format!("'{path}' already exists"))?;
            }
            scalar_bool(false)
        }
        Err(failure) => cannot_create(path, failure),
    }
}

/// The error `stat` reports for a path component that is a file: what GNU R's `dir.create`
/// warns with when a parent it would make is one.
fn not_a_directory() -> std::io::Error {
    #[cfg(not(windows))]
    return std::io::Error::from_raw_os_error(libc::ENOTDIR);
    #[cfg(windows)]
    return std::io::Error::from(std::io::ErrorKind::NotADirectory);
}

unsafe fn do_setwd(call: &Call<'_>) -> R<Sexp> {
    let path = call.arg(0);
    if path.kind() != SexpType::String || length(path) == 0 {
        return Err(error("character argument expected"));
    }
    let path = values::string_at(path, 0).ok_or_else(|| error("missing value is invalid"))?;
    let previous = working_directory();
    std::env::set_current_dir(crate::connections::expand_path(&path))
        .map_err(|_| error("cannot change working directory"))?;
    scalar_string(&previous)
}

/// The working directory as `getwd()` reports it. GNU R on Windows answers with `/`, and R code
/// relies on that: `tools:::.build_packages` takes `basename(getwd())` as the package's
/// directory name.
fn working_directory() -> String {
    let Ok(directory) = std::env::current_dir() else {
        return String::new();
    };
    let text = crate::platform::path_text(&directory);
    if cfg!(windows) {
        text.replace('\\', "/")
    } else {
        text
    }
}

/// GNU R's `basename`: drop trailing separators, then keep what follows the last one. Windows
/// also takes `\` as a separator.
fn base_name(path: &str, windows: bool) -> String {
    let path = if windows {
        path.replace('\\', "/")
    } else {
        path.to_owned()
    };
    let trimmed = path.trim_end_matches('/');
    trimmed.rsplit('/').next().unwrap_or("").to_owned()
}

/// GNU R's `R_dirname` on a path whose `~` is already expanded: drop one trailing separator
/// unless it is the whole path (its loop never shortens the string, so only one goes), then cut
/// at the last separator along with the separators just before it. Windows also takes `\` as a
/// separator, answers with `/`, and keeps the separator after a drive (`dirname("C:\\a")` is
/// `"C:/"`).
fn dir_name(path: &str, windows: bool) -> String {
    if path.is_empty() {
        return String::new();
    }
    // From R 4.4 on, GNU R's Unix `dirname` drops every trailing separator, not only one.
    if !windows && r_at_least(4, 4) {
        let without_separators = path.trim_end_matches('/');
        if without_separators.is_empty() {
            return "/".to_owned();
        }
        return match without_separators.rfind('/') {
            None => ".".to_owned(),
            Some(position) => match without_separators[..position].trim_end_matches('/') {
                "" => "/".to_owned(),
                head => head.to_owned(),
            },
        };
    }
    let path = if windows {
        path.replace('\\', "/")
    } else {
        path.to_owned()
    };
    let is_drive = |text: &str| windows && text.len() == 2 && text.ends_with(':');
    let trimmed = match path.strip_suffix('/') {
        Some(rest) if !rest.is_empty() && !is_drive(rest) => rest,
        _ => path.as_str(),
    };
    match trimmed.rfind('/') {
        None => ".".to_owned(),
        Some(position) => {
            let head = trimmed[..position].trim_end_matches('/');
            if head.is_empty() {
                "/".to_owned()
            } else if is_drive(head) {
                format!("{head}/")
            } else {
                head.to_owned()
            }
        }
    }
}

unsafe fn do_sys_info(_call: &Call<'_>) -> R<Sexp> {
    let name = crate::platform::system_name();
    let values_list = [
        name.sysname,
        name.release,
        name.version,
        name.nodename,
        name.machine,
        name.login,
        name.user,
        name.effective_user,
    ];
    let result = string_vector(&values_list)?;
    let names = string_vector(&[
        "sysname",
        "release",
        "version",
        "nodename",
        "machine",
        "login",
        "user",
        "effective_user",
    ])?;
    values::set_attr(result, symbols().names, names)?;
    Ok(result)
}

unsafe fn do_l10n_info(_call: &Call<'_>) -> R<Sexp> {
    let name = crate::platform::native_codeset();
    let upper = name.to_ascii_uppercase();
    let is_utf8 = matches!(upper.as_str(), "UTF-8" | "UTF8");
    let utf8 = scalar_bool(is_utf8)?;
    let latin1 = scalar_bool(matches!(
        upper.as_str(),
        "ISO-8859-1" | "ISO8859-1" | "LATIN1"
    ))?;
    // UTF-8 is the only multibyte codeset ry supports as a native encoding.
    let mbcs = scalar_bool(is_utf8)?;
    // GNU R on Windows reports code pages instead of a codeset name, and `tools` reads
    // `codepage` while it loads.
    #[cfg(windows)]
    {
        let codepage = scalar_integer(65001)?;
        let system =
            scalar_integer(i32::try_from(crate::platform::system_codepage()).unwrap_or(0))?;
        values::named_list(&[
            ("MBCS", mbcs),
            ("UTF-8", utf8),
            ("Latin-1", latin1),
            ("codepage", codepage),
            ("system.codepage", system),
        ])
    }
    #[cfg(not(windows))]
    {
        let codeset = scalar_string(&name)?;
        values::named_list(&[
            ("MBCS", mbcs),
            ("UTF-8", utf8),
            ("Latin-1", latin1),
            ("codeset", codeset),
        ])
    }
}

unsafe fn do_version(_call: &Call<'_>) -> R<Sexp> {
    let (arch, _, os) = platform_parts();
    let platform = platform_triple();
    let version = r_version();
    let (year, month, day) = (
        version.date.get(0..4).unwrap_or(""),
        version.date.get(5..7).unwrap_or(""),
        version.date.get(8..10).unwrap_or(""),
    );
    let fields: Vec<(&str, String)> = vec![
        ("platform", platform.clone()),
        ("arch", arch.to_owned()),
        ("os", os.to_owned()),
        ("system", format!("{arch}, {os}")),
        ("status", String::new()),
        ("major", version.major.to_string()),
        ("minor", format!("{}.{}", version.minor, version.patch)),
        ("year", year.to_owned()),
        ("month", month.to_owned()),
        ("day", day.to_owned()),
        ("svn rev", version.revision.to_string()),
        ("language", "R".to_owned()),
        (
            "version.string",
            format!(
                "R version {}.{}.{} ({})",
                version.major, version.minor, version.patch, version.date
            ),
        ),
        ("nickname", version.nickname.clone()),
    ];
    let items: Vec<(&str, Sexp)> = fields
        .iter()
        .map(|(name, value)| Ok((*name, scalar_string(value)?)))
        .collect::<R<_>>()?;
    values::named_list(&items)
}

/// The version of the GNU R whose base packages the session loads, which is the version the
/// session presents (`R.version`, `getRversion()`, the `Built:` field it writes). Presenting
/// that version, rather than a fixed one, is what keeps base R's own version checks honest:
/// `library()` warns about a package built under a newer R by comparing its `Built:` field
/// with `R.version`, and the default packages were built by exactly the R in `R_HOME`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
    /// The release date, `YYYY-MM-DD`.
    pub date: String,
    /// The Subversion revision, at least [`MINIMUM_SVN_REVISION`].
    pub revision: u32,
    pub nickname: String,
}

impl RVersion {
    /// GNU R's `R_Version(major, minor, patch)`, as `R_VERSION` and the serialization header
    /// encode a version.
    pub fn code(&self) -> i32 {
        ((self.major << 16) + (self.minor << 8) + self.patch) as i32
    }

    pub fn number(&self) -> String {
        format!("{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// GNU R's platform triple, `R.version$platform`.
pub fn platform_triple() -> String {
    let (arch, vendor, os) = platform_parts();
    format!("{arch}-{vendor}-{os}")
}

/// GNU R's own architecture, vendor and OS strings, which packages match on
/// (`grepl("darwin", R.version$os)`). CRAN's macOS builds target Darwin 20, the first release
/// with Apple silicon.
fn platform_parts() -> (&'static str, &'static str, &'static str) {
    let (vendor, os) = if cfg!(target_os = "macos") {
        ("apple", "darwin20")
    } else if cfg!(windows) {
        ("w64", "mingw32")
    } else {
        ("pc", "linux-gnu")
    };
    (std::env::consts::ARCH, vendor, os)
}

/// ry implements `R_mapAttrib` and the resizable vectors whatever base it runs, and data.table's
/// guard for them also checks the revision, so ry reports at least this one
/// (`rcmd::MINIMUM_SVN_REVISION` writes the same floor into `Rversion.h`).
pub const MINIMUM_SVN_REVISION: u32 = 89194;

/// The oldest GNU R whose base packages ry's runtime loads. Older releases call internals
/// with argument lists ry does not implement.
pub const OLDEST_SUPPORTED_R: (u32, u32) = (4, 3);

/// Tells the numeric kernels whose results GNU R changed between releases where to read the
/// release of the R in [`r_home`]. The interpreter does it when it is installed, and a host that
/// exports the kernels does it before each call, because C code may call one before anything
/// has installed the interpreter.
#[inline]
pub fn provide_emulated_r() {
    numeric::set_emulated_r_provider(|| {
        let version = r_version();
        (version.major, version.minor, version.patch)
    });
}

/// The version of the R in [`r_home`], read once. With no base R found no session can start, so
/// only code that runs outside a session, such as a unit test, sees the fallback: the newest
/// release ry emulates.
pub fn r_version() -> &'static RVersion {
    static VERSION: std::sync::OnceLock<RVersion> = std::sync::OnceLock::new();
    VERSION.get_or_init(|| match located_r_home() {
        Ok(home) => read_r_version(home),
        Err(_) => {
            let (major, minor, patch) = NEWEST_EMULATED_R;
            RVersion {
                major,
                minor,
                patch,
                date: String::new(),
                revision: MINIMUM_SVN_REVISION,
                nickname: String::new(),
            }
        }
    })
}

/// Reads the version from the installation itself: the base package's `DESCRIPTION` holds
/// the version that `library()`'s checks compare against, and `SVN-REVISION` in the base R tree
/// that base really lives in (ry's own or a GNU R home) holds the revision and release date.
/// ry's assembled R home links `library/base` from that tree, so the link is resolved first. The session cannot start
/// without a base package ([`missing_r_home`]), so a missing one is a broken installation.
pub fn read_r_version(home: &str) -> RVersion {
    let base = Path::new(home).join("library/base");
    let path = base.join("DESCRIPTION");
    let description = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!("cannot read the base package's {}: {error}", path.display())
    });
    let field = |text: &str, name: &str| {
        text.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            (key.trim() == name).then(|| value.trim().to_owned())
        })
    };
    let version = field(&description, "Version")
        .unwrap_or_else(|| panic!("{} has no Version field", path.display()));
    let mut parts = version
        .split('.')
        .map(|part| part.parse::<u32>().unwrap_or(0));
    let (major, minor, patch) = (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    );
    let gnu_home = std::fs::canonicalize(&base)
        .ok()
        .and_then(|base| Some(base.parent()?.parent()?.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from(home));
    let svn = std::fs::read_to_string(gnu_home.join("SVN-REVISION")).unwrap_or_default();
    let built_date = field(&description, "Built")
        .and_then(|built| built.split(';').nth(2).map(|date| date.trim().to_owned()))
        .and_then(|date| date.get(0..10).map(str::to_owned));
    let date = field(&svn, "Last Changed Date")
        .or(built_date)
        .unwrap_or_default();
    let revision = field(&svn, "Revision")
        .and_then(|revision| revision.parse().ok())
        .unwrap_or(0);
    // Debian keeps the headers outside R_HOME and names them in the `R_INCLUDE_DIR` that
    // `bin/R` exports.
    let shared_include = std::env::var_os("R_INCLUDE_DIR").map(PathBuf::from);
    // ry's base R tree records the nickname as the source release does, in `VERSION-NICK`.
    let nickname = std::fs::read_to_string(gnu_home.join("VERSION-NICK"))
        .ok()
        .map(|nickname| nickname.trim().to_owned())
        .filter(|nickname| !nickname.is_empty())
        .or_else(|| {
            [gnu_home.join("include"), Path::new(home).join("include")]
                .into_iter()
                .chain(shared_include)
                .find_map(|include| {
                    let header = std::fs::read_to_string(include.join("Rversion.h")).ok()?;
                    header.lines().find_map(|line| {
                        let rest = line.trim().strip_prefix("#define R_NICK")?;
                        Some(rest.trim().trim_matches('"').to_owned())
                    })
                })
        })
        .unwrap_or_default();
    RVersion {
        major,
        minor,
        patch,
        date,
        revision: revision.max(MINIMUM_SVN_REVISION),
        nickname,
    }
}

unsafe fn do_capabilities(_call: &Call<'_>) -> R<Sexp> {
    let names = [
        "jpeg",
        "png",
        "tiff",
        "tcltk",
        "X11",
        "aqua",
        "http/ftp",
        "sockets",
        "libxml",
        "fifo",
        "cledit",
        "iconv",
        "NLS",
        "Rprof",
        "profmem",
        "cairo",
        "ICU",
        "long.double",
        "libcurl",
    ];
    let flags = [1, 1, 1, 0, 0, 0, 1, 1, 0, 1, 0, 1, 0, 0, 0, 1, 1, 1, 1];
    let result = values::logical_vector(&flags)?;
    let names = string_vector(&names)?;
    values::set_attr(result, symbols().names, names)?;
    Ok(result)
}

/// `libcurlVersion()`'s internal. ry's transfers do not use libcurl, so the version is the
/// libcurl release whose behavior they follow, which keeps version checks in packages
/// passing, and the attributes describe what ry really uses: rustls, no SSH, and the
/// protocols `url()` and `download.file()` handle.
unsafe fn curl_version() -> R<Sexp> {
    let version = scalar_string("8.5.0")?;
    values::set_attr(
        version,
        values::install("ssl_version")?,
        scalar_string("rustls")?,
    )?;
    values::set_attr(
        version,
        values::install("libssh_version")?,
        scalar_string("")?,
    )?;
    values::set_attr(
        version,
        values::install("protocols")?,
        string_vector(&["file", "http", "https"])?,
    )?;
    Ok(version)
}

/// `curlDownload(url, destfile, quiet, mode, cacheOK, headers)`: fetches each URL into its
/// destination file. A single URL reports its progress the way GNU R's libcurl method does and
/// errors when the transfer fails; several URLs only announce themselves, warn per failure and
/// error when none arrived. Several URLs give `0` with attribute `retvals`, one status per URL
/// (`0` or `1`), which `download.packages` reads to tell which packages it has: without it,
/// `install.packages` of several packages downloads them and installs none.
unsafe fn do_curl_download(call: &Call<'_>) -> R<Sexp> {
    let urls = call.arg(0);
    let destinations = call.arg(1);
    let quiet = values::as_logical_scalar(call.arg(2)) == 1;
    let append = values::require_str(call.arg(3), "mode")?.starts_with('a');
    let headers = crate::connections::header_lines(call.arg(5));
    let count = length(urls);
    if count == 0 {
        return Err(error("no URL supplied"));
    }
    if length(destinations) != count {
        return Err(error("lengths of 'url' and 'destfile' must match"));
    }
    let mut statuses = vec![0; count];
    for index in 0..count {
        let (Some(url), Some(destination)) = (
            values::string_at(urls, index),
            values::string_at(destinations, index),
        ) else {
            return Err(error("invalid 'url' argument"));
        };
        if !quiet {
            crate::write_console(format!("trying URL '{url}'\n").as_bytes(), true);
        }
        // GNU R opens every destination before it starts a transfer.
        let path = crate::connections::expand_path(&destination);
        let opened_file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .append(append)
            .truncate(!append)
            .open(&path);
        let mut file = match opened_file {
            Ok(file) => file,
            Err(failure) => {
                crate::conditions::warning(format!(
                    "URL {url}: cannot open destfile '{destination}', reason '{}'",
                    crate::connections::os_message(&failure)
                ))?;
                if count == 1 {
                    return Err(error(format!("cannot open URL '{url}'")));
                }
                statuses[index] = 1;
                continue;
            }
        };
        let mut opened = match crate::http::open(&url, &headers) {
            Ok(opened) => opened,
            Err(failure) => {
                drop(file);
                // GNU R deletes a destination that received nothing from a failed transfer,
                // and the transfer's own failure is what it reports, not a failed deletion.
                drop(std::fs::remove_file(&path));
                let message = match failure {
                    FetchError::Status(status) => format!(
                        "cannot open URL '{url}': HTTP status was '{}'",
                        crate::http::status_text(status)
                    ),
                    FetchError::Transport { message, .. } => format!(
                        "URL '{}': status was '{message}'",
                        crate::http::normalized(&url)
                    ),
                };
                crate::conditions::warning(message)?;
                if count == 1 {
                    return Err(error(format!("cannot open URL '{url}'")));
                }
                statuses[index] = 1;
                continue;
            }
        };
        if !quiet && count == 1 {
            let length = match opened.content_length {
                Some(length) => {
                    let scaled = transfer_size(length);
                    if scaled.ends_with("bytes") {
                        format!("length {scaled}")
                    } else {
                        format!("length {length} bytes ({scaled})")
                    }
                }
                None => "length unknown".to_owned(),
            };
            let report = format!(
                "Content type '{}' {length}\n",
                opened.content_type.as_deref().unwrap_or("unknown"),
            );
            crate::write_console(report.as_bytes(), true);
        }
        let mut chunk = vec![0; 64 * 1024];
        let mut size = 0u64;
        let broken = loop {
            match opened.body.read(&mut chunk) {
                Ok(0) => break None,
                Ok(read) => {
                    file.write_all(&chunk[..read]).map_err(|failure| {
                        error(format!(
                            "cannot write destfile '{destination}', reason '{}'",
                            crate::connections::os_message(&failure)
                        ))
                    })?;
                    size += read as u64;
                }
                Err(failure) => break Some(failure.to_string()),
            }
        };
        drop(file);
        if !quiet && count == 1 {
            let report = format!("{}\ndownloaded {}\n\n", "=".repeat(50), transfer_size(size));
            crate::write_console(report.as_bytes(), true);
        }
        if count == 1
            && let Some(length) = opened.content_length.filter(|&length| length != size)
        {
            crate::conditions::warning(format!(
                "downloaded length {size} != reported length {length}"
            ))?;
        }
        if let Some(message) = broken {
            crate::conditions::warning(format!(
                "URL '{}': status was '{message}'",
                crate::http::normalized(&url)
            ))?;
            if count == 1 {
                return Err(error(format!("download from '{url}' failed")));
            }
            statuses[index] = 1;
        }
    }
    if count == 1 {
        return scalar_integer(0);
    }
    if statuses.iter().all(|&status| status != 0) {
        return Err(error("cannot download any files"));
    }
    if statuses.contains(&1) {
        crate::conditions::warning("some files were not downloaded")?;
    }
    let result = scalar_integer(0)?;
    values::set_attr(
        result,
        values::install("retvals")?,
        values::integer_vector(&statuses)?,
    )?;
    Ok(result)
}

/// A transfer size the way GNU R's download progress prints it.
fn transfer_size(bytes: u64) -> String {
    if bytes > 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes > 10 * 1024 {
        format!("{} KB", bytes / 1024)
    } else {
        format!("{bytes} bytes")
    }
}

/// `curlGetHeaders(url, redirect, verify, timeout, TLS)`: the response header lines, with the
/// final HTTP status as attribute `status`.
unsafe fn do_curl_get_headers(call: &Call<'_>) -> R<Sexp> {
    let url = values::require_str(call.arg(0), "url")?;
    let follow = values::as_logical_scalar(call.arg(1)) != 0;
    let seconds = values::as_real_scalar_warning(call.arg(3))?;
    let timeout =
        (seconds > 0.0 && seconds.is_finite()).then(|| std::time::Duration::from_secs_f64(seconds));
    match crate::http::header_lines(&url, follow, timeout) {
        Ok((lines, status)) => {
            let result = string_vector(&lines)?;
            values::set_attr(
                result,
                values::install("status")?,
                scalar_integer(i32::from(status))?,
            )?;
            Ok(result)
        }
        Err(FetchError::Status(status)) => Err(call.error(format!(
            "libcurl error code 22:\n\tThe requested URL returned error: {}\n",
            status.as_u16()
        ))),
        Err(FetchError::Transport { code, detail, .. }) => {
            let detail = if code == 6 {
                let host = crate::http::host(&url).unwrap_or_default();
                format!("Could not resolve host: {host}")
            } else {
                detail
            };
            Err(call.error(format!("libcurl error code {code}:\n\t{detail}\n")))
        }
    }
}

/// `gc(verbose, reset, full)`: runs a collection, a major one unless `full` is false, and
/// returns GNU R's fourteen numbers: objects (`Ncells`) and vector cells (`Vcells`) in use, the
/// same in megabytes, the trigger of the next major collection in both units and in megabytes,
/// the limits (none, so `NA`), and the peak usage in both units and in megabytes.
unsafe fn do_gc(call: &Call<'_>) -> R<Sexp> {
    let verbose = values::as_logical_scalar(call.arg(0)) == 1;
    let reset = values::as_logical_scalar(call.arg(1)) == 1;
    let full = values::as_logical_scalar(call.arg(2)) != 0;
    let kind = if full {
        heap::Collection::Major
    } else {
        heap::Collection::Minor
    };
    // A finalizer an earlier collection queued is a root until it runs, and so is everything its
    // environment reaches: a finalizer made in a frame keeps that frame's other bindings alive,
    // and with them objects that are otherwise dead. Running the queue first lets this
    // collection free them, so `gc()` finalizes every object dead when it is called, however the
    // collections before it fell.
    crate::handles::with(|context| {
        (interp().hooks.run_finalizers)(context);
        Ok(())
    })?;
    // As in GNU R, `verbose` alone decides whether this collection is reported, whatever
    // `gcinfo()` set for the collections that allocation triggers.
    let heap = crate::heap();
    let reporter = heap.policy().reporter;
    heap.update_policy(|policy| policy.reporter = None);
    heap.collect(kind);
    heap.update_policy(|policy| policy.reporter = reporter);
    if verbose {
        write_collection_report(&heap.report(kind));
    }
    crate::handles::with(|context| {
        (interp().hooks.run_finalizers)(context);
        Ok(())
    })?;
    (interp().extensions.tables.release_worker_memory)();
    let heap = crate::heap();
    if reset {
        heap.reset_max_usage();
    }
    let usage = heap.usage();
    let result = values::real_vector(&[
        usage.objects as f64,
        usage.vector_cells as f64,
        usage.object_megabytes,
        usage.vector_megabytes,
        usage.object_trigger as f64,
        usage.vector_trigger as f64,
        usage.object_trigger_megabytes,
        usage.vector_trigger_megabytes,
        NA_REAL,
        NA_REAL,
        usage.max_objects as f64,
        usage.max_vector_cells as f64,
        usage.max_object_megabytes,
        usage.max_vector_megabytes,
    ])?;
    Ok(result)
}

/// `gcinfo(verbose)`: whether each collection prints a report to the console. Returns the
/// previous setting.
unsafe fn do_gcinfo(call: &Call<'_>) -> R<Sexp> {
    let heap = crate::heap();
    let previous = heap.policy().reporter.is_some();
    let verbose = values::as_logical_scalar(call.arg(0));
    if verbose != NA_LOGICAL {
        heap.update_policy(|policy| {
            policy.reporter = (verbose == 1).then_some(write_collection_report as unsafe fn(&str));
        });
    }
    scalar_bool(previous)
}

unsafe fn write_collection_report(text: &str) {
    (interp().hooks.write_console)(text.as_bytes(), true);
}

/// `gc.time(on = TRUE)`: the user, system and elapsed seconds spent collecting while timing
/// was on, then two zeros where GNU R reports child processes' collection time, which ry has
/// none of. Timing starts with the first call, as GNU R's does.
unsafe fn do_gc_time(call: &Call<'_>) -> R<Sexp> {
    let on = if call.is_empty() {
        true
    } else {
        match values::as_logical_scalar(call.arg(0)) {
            NA_LOGICAL => return Err(error("invalid 'on' argument")),
            on => on == 1,
        }
    };
    let heap = crate::heap();
    heap.update_policy(|policy| policy.timing = on);
    let stats = heap.stats();
    values::real_vector(&[
        stats.user_time.as_secs_f64(),
        stats.system_time.as_secs_f64(),
        stats.elapsed_time.as_secs_f64(),
        0.0,
        0.0,
    ])
}

/// `gctorture(on)`: with `on`, every allocation collects first, which turns a missing root into
/// a crash where it happens. Returns whether stress was on.
unsafe fn do_gctorture(call: &Call<'_>) -> R<Sexp> {
    let argument = call.arg(0);
    let gap = if argument.kind() == SexpType::Logical {
        values::strict_flag(argument, call.call)? as i32
    } else {
        values::as_integer_scalar_warning(argument)?
    };
    let previous = set_gc_stress(gap, NA_INTEGER);
    scalar_bool(previous > 0)
}

/// `gctorture2(step, wait, inhibit_release)`: collect before every `step`-th allocation, the
/// first after `wait` allocations. Returns the previous step.
unsafe fn do_gctorture2(call: &Call<'_>) -> R<Sexp> {
    let gap = values::as_integer_scalar_warning(call.arg(0))?;
    let wait = values::as_integer_scalar_warning(call.arg(1))?;
    // ry's stress collections never hold back a freed object, so the flag is only checked.
    values::strict_flag(call.arg(2), call.call)?;
    scalar_integer(set_gc_stress(gap, wait))
}

/// GNU R's `R_gc_torture`: a negative or missing gap leaves the setting alone, and zero turns
/// stress off. Returns the previous gap.
unsafe fn set_gc_stress(gap: i32, wait: i32) -> i32 {
    let heap = crate::heap();
    let policy = heap.policy();
    let previous = match policy.stress {
        GcStress::Off => 0,
        _ => i32::try_from(policy.stress_gap.get()).unwrap_or(i32::MAX),
    };
    if gap == NA_INTEGER || gap < 0 {
        return previous;
    }
    let Some(gap) = u32::try_from(gap).ok().and_then(NonZeroU32::new) else {
        heap.update_policy(|policy| policy.stress = GcStress::Off);
        return previous;
    };
    heap.update_policy(|policy| {
        if policy.stress == GcStress::Off {
            policy.stress = GcStress::EveryAllocation;
        }
        policy.stress_gap = gap;
    });
    let wait = u32::try_from(wait)
        .ok()
        .and_then(NonZeroU32::new)
        .unwrap_or(gap);
    heap.delay_stress(wait);
    previous
}

unsafe fn do_reg_finalizer(call: &Call<'_>) -> R<Sexp> {
    let key = call.arg(0);
    let finalizer = call.arg(1);
    if !matches!(key.kind(), SexpType::Environment | SexpType::ExternalPtr) {
        return Err(error(
            "first argument must be environment or external pointer",
        ));
    }
    if !matches!(
        finalizer.kind(),
        SexpType::Closure | SexpType::Builtin | SexpType::Special
    ) {
        return Err(error("second argument must be a function"));
    }
    let on_exit = values::as_logical_scalar(call.arg(2));
    if on_exit == NA_LOGICAL {
        return Err(error("third argument must be 'TRUE' or 'FALSE'"));
    }
    crate::heap().alloc_weak_ref(key, nil(), finalizer, 0, on_exit != 0)?;
    Ok(nil())
}

unsafe fn do_quit(call: &Call<'_>) -> R<Sexp> {
    let save = call.arg(0);
    if save.kind() != SexpType::String || length(save) == 0 {
        return Err(error(
            "one of \"yes\", \"no\", \"ask\" or \"default\" expected.",
        ));
    }
    match &*values::string_at(save, 0).unwrap_or_default() {
        "yes" | "no" | "default" => {}
        "ask" => crate::conditions::warning(
            "save=\"ask\" in non-interactive use: command-line default will be used",
        )?,
        _ => return Err(error("unrecognized value of 'save'")),
    }
    let status = match values::as_integer_scalar_warning(call.arg(1))? {
        NA_INTEGER => {
            crate::conditions::warning("invalid 'status', 0 assumed")?;
            0
        }
        status => status,
    };
    let run_last = match values::as_logical_scalar(call.arg(2)) {
        NA_LOGICAL => {
            crate::conditions::warning("invalid 'runLast', FALSE assumed")?;
            false
        }
        run_last => run_last != 0,
    };
    if run_last {
        crate::session::run_last()?;
    }
    // GNU R prints the warnings still deferred when it quits, such as a failed `require()`'s
    // in `if (!require(pkg)) q()`.
    crate::conditions::print_warnings("")?;
    crate::console_server::finish();
    crate::session::finish();
    use std::io::Write;
    drop(std::io::stdout().flush());
    std::process::exit(status);
}

/// `.Internal(system())`. Base R calls it differently per platform: Unix base R passes
/// `(command, intern, timeout, receive.console.signals)` and expects a shell to run the command
/// line, while Windows base R passes seven arguments and expects no shell at all, so the argument
/// count picks the contract.
unsafe fn do_system(call: &Call<'_>) -> R<Sexp> {
    /// The status of a shell that did not find its command.
    const NOT_FOUND: i32 = 127;
    if call.len() == 7 {
        return do_windows_system(call);
    }
    let command = call.arg(0);
    let command = (command.kind() == SexpType::String && length(command) > 0)
        .then(|| values::string_at(command, 0).map_or_else(|| "NA".to_owned(), Cow::into_owned))
        .filter(|command| !command.is_empty())
        .ok_or_else(|| error("non-empty character argument expected"))?;
    let intern = values::as_logical_scalar(call.arg(1));
    if intern == NA_LOGICAL {
        return Err(error("'intern' must be logical and not NA"));
    }
    let intern = intern != 0;
    let timeout = values::as_integer_scalar_warning(call.arg(2))?;
    if timeout == NA_INTEGER || timeout < 0 {
        return Err(error("invalid 'timeout' argument"));
    }
    // The child writes straight to the terminal, as GNU R's does, so earlier output must be out
    // first to keep the order.
    use std::io::Write;
    std::io::stdout()
        .flush()
        .map_err(|failure| error(format!("cannot flush stdout: {failure}")))?;
    let finished = run_shell(&command, intern, timeout as u64)
        .map_err(|failure| error(format!("error in running command: {failure}")))?;
    if finished.timed_out {
        crate::conditions::warning(format!("command '{command}' timed out after {timeout}s"))?;
    }
    if !intern {
        if finished.status == NOT_FOUND {
            crate::conditions::warning("error in running command")?;
        }
        interp().visible = false;
        return scalar_integer(finished.status);
    }
    if finished.status == NOT_FOUND {
        return Err(error("error in running command"));
    }
    let text = values::escape_invalid_bytes(&finished.output);
    let lines: Vec<&str> = text.lines().collect();
    let result = string_vector(&lines)?;
    if finished.status != 0 && !finished.signalled {
        if !finished.timed_out {
            crate::conditions::warning(format!(
                "running command '{command}' had status {}",
                finished.status
            ))?;
        }
        let status = scalar_integer(finished.status)?;
        values::set_attr(result, values::install("status")?, status)?;
    }
    interp().visible = true;
    Ok(result)
}

struct FinishedCommand {
    /// What a captured command wrote to its standard output.
    output: Vec<u8>,
    /// The exit status, the signal that ended the command, or 124 when the time ran out.
    status: i32,
    timed_out: bool,
    /// Whether a signal other than the one for running out of time ended the command, which a
    /// captured command does not report.
    signalled: bool,
}

/// Runs a command line in the shell. A `timeout` in seconds that is not 0 ends the command and
/// everything it started.
fn run_shell(command: &str, capture: bool, timeout: u64) -> std::io::Result<FinishedCommand> {
    /// The signals to stop a process group with, and how long one that ignores the first gets.
    const TERMINATE: i32 = 15;
    const KILL: i32 = 9;
    const GRACE: Duration = Duration::from_secs(20);
    const POLL: Duration = Duration::from_millis(5);
    let mut process = std::process::Command::new("/bin/sh");
    crate::platform::program_name(&mut process, "sh");
    process.arg("-c").arg(command);
    if capture {
        process.stdout(std::process::Stdio::piped());
    }
    if timeout > 0 {
        crate::platform::own_process_group(&mut process);
    }
    let mut child = process.spawn()?;
    let reader = child.stdout.take().map(|mut stream| {
        std::thread::spawn(move || {
            let mut output = Vec::new();
            std::io::Read::read_to_end(&mut stream, &mut output).map(|_| output)
        })
    });
    let mut timed_out = false;
    let status = if timeout == 0 {
        child.wait()?
    } else {
        let group = -(child.id() as i32);
        let mut deadline = std::time::Instant::now() + Duration::from_secs(timeout);
        loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if std::time::Instant::now() >= deadline {
                crate::platform::kill(group, if timed_out { KILL } else { TERMINATE });
                timed_out = true;
                deadline = std::time::Instant::now() + GRACE;
            }
            std::thread::sleep(POLL);
        }
    };
    let output = match reader.map(std::thread::JoinHandle::join) {
        None => Vec::new(),
        Some(Ok(output)) => output?,
        Some(Err(panic)) => std::panic::resume_unwind(panic),
    };
    Ok(FinishedCommand {
        output,
        status: if timed_out {
            124
        } else {
            crate::platform::exit_status(status)
        },
        timed_out,
        signalled: !timed_out && status.code().is_none(),
    })
}

/// `.Internal(system(command, flag, stdin, stdout, stderr, timeout, receive.console.signals))`
/// as base R's Windows `system()` and `system2()` call it, following GNU R's `do_system` in
/// `src/gnuwin32/sys-win32.c` for a console session.
///
/// `flag` is 0 to start the command without waiting, 1 or 2 to wait for it, and 3 to return what
/// it printed (`intern = TRUE`); 10 or 20 is added to ask for a minimized or hidden window, which
/// a console program does not have. `stdin` is a file to read input from, or "" for the
/// session's own. `stdout` and `stderr` are each a file name to write to, "" for the session's
/// own stream, `FALSE` to discard, or `TRUE` to capture into the result when `flag` is 3, where
/// both captured streams share one pipe, as in GNU R. `tools:::.system_with_capture`, which
/// `R CMD build` uses, reads back the files it names here.
unsafe fn do_windows_system(call: &Call<'_>) -> R<Sexp> {
    let command_value = call.arg(0);
    if command_value.kind() != SexpType::String || length(command_value) != 1 {
        return Err(error("character string expected as first argument"));
    }
    let command =
        values::string_at(command_value, 0).map_or_else(|| "NA".to_owned(), Cow::into_owned);
    let mut flag = values::as_integer_scalar_warning(call.arg(1))?;
    if flag >= 20 {
        flag -= 20;
    } else if flag >= 10 {
        flag -= 10;
    }
    let input = call.arg(2);
    if input.kind() != SexpType::String {
        return Err(error("character string expected as third argument"));
    }
    let input = values::string_at(input, 0).map_or_else(|| "NA".to_owned(), Cow::into_owned);
    let timeout = values::as_integer_scalar_warning(call.arg(5))?;
    if timeout == NA_INTEGER || !(0..=2_000_000).contains(&timeout) {
        return Err(error("invalid 'timeout' argument"));
    }
    if timeout > 0 && flag == 0 {
        return Err(error(
            "Timeout with background running processes is not supported.",
        ));
    }
    if values::as_logical_scalar(call.arg(6)) == NA_LOGICAL {
        return Err(error("invalid 'receive.console.signals' argument"));
    }
    let intern = flag == 3;
    let mut stdout = system_output(call.arg(3));
    let mut stderr = system_output(call.arg(4));
    if intern {
        if stdout != SystemOutput::Capture && stderr != SystemOutput::Capture {
            return Err(error("invalid flag argument"));
        }
    } else {
        // Only `intern = TRUE` captures; otherwise a `TRUE` stream is the session's own.
        for stream in [&mut stdout, &mut stderr] {
            if *stream == SystemOutput::Capture {
                *stream = SystemOutput::Inherit;
            }
        }
    }
    let request = SystemRequest {
        stdin: (!input.is_empty()).then(|| PathBuf::from(&*input)),
        stdout,
        stderr,
        wait: flag != 0,
        timeout: (timeout > 0).then(|| Duration::from_secs(timeout as u64)),
    };
    if request.stdout == SystemOutput::Inherit || request.stderr == SystemOutput::Inherit {
        // The child writes straight to the terminal, so earlier output must be out first.
        use std::io::Write;
        std::io::stdout()
            .flush()
            .map_err(|failure| call.error(format!("cannot flush stdout: {failure}")))?;
    }
    let outcome = match windows_command(&command) {
        Ok(process) => run_system(process, &request),
        Err(message) => SystemOutcome::NotLaunched(message),
    };
    let (status, timed_out, captured) = match outcome {
        SystemOutcome::Finished {
            status,
            timed_out,
            captured,
        } => (status, timed_out, captured),
        SystemOutcome::NotLaunched(message) if intern => return Err(error(message)),
        SystemOutcome::NotLaunched(message) => {
            crate::conditions::warning_call(call.call, message)?;
            (SYSTEM_NOT_LAUNCHED, false, Vec::new())
        }
        // GNU R gives up on a file it cannot open before starting anything, with status 1.
        SystemOutcome::NotRedirected(message) if intern => return Err(error(message)),
        SystemOutcome::NotRedirected(_) => (1, false, Vec::new()),
    };
    let status = if timed_out {
        crate::conditions::warning_call(
            call.call,
            format!("command '{command}' timed out after {timeout}s"),
        )?;
        SYSTEM_TIMED_OUT
    } else {
        if intern && status != 0 {
            crate::conditions::warning_call(
                call.call,
                format!("running command '{command}' had status {status}"),
            )?;
        }
        status
    };
    if !intern {
        interp().visible = false;
        return scalar_integer(status);
    }
    let text = values::escape_invalid_bytes(&captured);
    let result = string_vector(&captured_lines(&text))?;
    if status != 0 {
        crate::heap().root(result);
        values::set_attr(result, values::install("status")?, scalar_integer(status)?)?;
    }
    interp().visible = true;
    Ok(result)
}

/// GNU R's `NOLAUNCH`: the status of a command that could not be started.
const SYSTEM_NOT_LAUNCHED: i32 = 127;

/// The status of a command stopped at its timeout, as GNU R and the `timeout` utility report it.
const SYSTEM_TIMED_OUT: i32 = 124;

/// Where a command started by [`run_system`] writes one of its output streams.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SystemOutput {
    /// The session's own stream.
    Inherit,
    Discard,
    /// Created, or truncated, before the command starts.
    File(PathBuf),
    /// Into the bytes [`run_system`] returns.
    Capture,
}

/// How [`run_system`] runs a command.
#[derive(Debug)]
struct SystemRequest {
    /// A file to read input from, or `None` for the session's own.
    stdin: Option<PathBuf>,
    stdout: SystemOutput,
    stderr: SystemOutput,
    wait: bool,
    /// How long to wait before stopping the command.
    timeout: Option<Duration>,
}

#[derive(Debug)]
enum SystemOutcome {
    /// The command ran, or started when the request does not wait (status 0).
    Finished {
        status: i32,
        timed_out: bool,
        captured: Vec<u8>,
    },
    /// The command could not be found or started; the message says why.
    NotLaunched(String),
    /// An input or output file could not be opened, so nothing started.
    NotRedirected(String),
}

/// A `stdout` or `stderr` argument of the Windows `.Internal(system())`, read as GNU R's
/// `do_system` reads it: a file name ("" is the session's own stream), `FALSE` to discard, or a
/// logical `TRUE` to capture.
unsafe fn system_output(value: Sexp) -> SystemOutput {
    if value.kind() == SexpType::String {
        return match values::string_at(value, 0) {
            Some(name) if name.is_empty() => SystemOutput::Inherit,
            Some(name) => SystemOutput::File(PathBuf::from(&*name)),
            None => SystemOutput::File(PathBuf::from("NA")),
        };
    }
    match values::as_logical_scalar(value) {
        0 => SystemOutput::Discard,
        1 if value.kind() == SexpType::Logical => SystemOutput::Capture,
        _ => SystemOutput::Inherit,
    }
}

/// The process a Windows command line starts, found as GNU R's `expandcmd` in
/// `src/gnuwin32/run.c` finds it. Windows runs a command line without a shell: its first word,
/// which may be double-quoted, names the program, and the rest goes to the program unparsed.
/// A program named without an extension is looked for with `.exe`, `.com`, `.cmd` and `.bat`
/// added, as `SearchPath` does: in the directory of this executable, then the working
/// directory, then `PATH`.
fn windows_command(line: &str) -> Result<std::process::Command, String> {
    let (program, arguments) = split_command_line(line)?;
    let extensions: &[&str] = if cfg!(windows) {
        &[".exe", ".com", ".cmd", ".bat"]
    } else {
        // Elsewhere a program file has no extension to add.
        &[""]
    };
    let unquoted = program.replace('"', "");
    let has_extension = unquoted
        .rsplit(['/', '\\'])
        .next()
        .is_some_and(|name| name.contains('.'));
    let extensions = if has_extension { &[""] } else { extensions };
    let directories: Vec<PathBuf> = if unquoted.contains(['/', '\\']) {
        vec![PathBuf::new()]
    } else {
        let executable = std::env::current_exe()
            .ok()
            .and_then(|path| path.parent().map(Path::to_path_buf));
        executable
            .into_iter()
            .chain([PathBuf::from(".")])
            .chain(
                std::env::var_os("PATH")
                    .map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
                    .unwrap_or_default(),
            )
            .collect()
    };
    let path = first_program_file(&directories, &unquoted, extensions)
        .ok_or_else(|| format!("'{program}' not found"))?;
    let mut command = std::process::Command::new(path);
    if !arguments.is_empty() {
        append_command_line(&mut command, arguments);
    }
    Ok(command)
}

/// Splits a Windows command line into its program, as written (quotes kept), and the rest, with
/// the spaces between them removed.
fn split_command_line(line: &str) -> Result<(&str, &str), String> {
    let line = line.trim_start();
    let mut quoted = false;
    let end = line
        .char_indices()
        .find(|&(_, character)| {
            if character == '"' {
                quoted = !quoted;
            }
            !quoted && character.is_whitespace()
        })
        .map_or(line.len(), |(index, _)| index);
    if quoted {
        return Err("A \" is missing (expandcmd)".to_owned());
    }
    let (program, arguments) = line.split_at(end);
    Ok((program, arguments.trim_start()))
}

/// Hands the arguments part of a command line to the program exactly as written, since a Windows
/// program parses its own command line.
#[cfg(windows)]
fn append_command_line(command: &mut std::process::Command, arguments: &str) {
    use std::os::windows::process::CommandExt;
    command.raw_arg(arguments);
}

/// Other platforms pass a program a list of words, not a line, so only the Windows calling
/// convention reaches this; the line is split at whitespace without any quoting rules.
#[cfg(not(windows))]
fn append_command_line(command: &mut std::process::Command, arguments: &str) {
    command.args(arguments.split_whitespace());
}

/// Runs `command` with the streams and waiting `request` asks for. Captured stdout and stderr
/// share one pipe, which a separate thread drains so that a command printing more than the pipe
/// holds cannot block while it is waited for.
fn run_system(mut command: std::process::Command, request: &SystemRequest) -> SystemOutcome {
    use std::{fs::File, io::Read, process::Stdio};
    if let Some(input) = &request.stdin {
        let Ok(file) = File::open(input) else {
            return SystemOutcome::NotRedirected(format!(
                "unable to redirect input from '{}'",
                input.display()
            ));
        };
        command.stdin(file);
    }
    let captures = [&request.stdout, &request.stderr].contains(&&SystemOutput::Capture);
    let pipe = match captures.then(std::io::pipe).transpose() {
        Ok(pipe) => pipe,
        Err(failure) => return SystemOutcome::NotLaunched(format!("CreatePipe failed: {failure}")),
    };
    let not_redirected = |path: &Path| {
        SystemOutcome::NotRedirected(format!("unable to redirect output to '{}'", path.display()))
    };
    let mut stdout_file = None;
    let stdout = match &request.stdout {
        SystemOutput::File(path) => match File::create(path) {
            Ok(file) => {
                stdout_file = file.try_clone().ok();
                Stdio::from(file)
            }
            Err(_) => return not_redirected(path),
        },
        output => stream_stdio(output, pipe.as_ref().map(|(_, writer)| writer)),
    };
    let stderr = match &request.stderr {
        // GNU R gives both streams one handle when they name the same file, so that neither
        // overwrites what the other wrote.
        SystemOutput::File(path) if request.stdout == request.stderr => match stdout_file.take() {
            Some(file) => Stdio::from(file),
            None => return not_redirected(path),
        },
        SystemOutput::File(path) => match File::create(path) {
            Ok(file) => Stdio::from(file),
            Err(_) => return not_redirected(path),
        },
        output => stream_stdio(output, pipe.as_ref().map(|(_, writer)| writer)),
    };
    command.stdout(stdout).stderr(stderr);
    let spawned = command.spawn();
    // The reader sees the end of the output only once every copy of the pipe's write end
    // outside the child is closed, and the command holds copies too.
    drop(command);
    let reader = pipe.map(|(reader, writer)| {
        drop(writer);
        reader
    });
    let mut child = match spawned {
        Ok(child) => child,
        Err(failure) => return SystemOutcome::NotLaunched(failure.to_string()),
    };
    if !request.wait {
        return SystemOutcome::Finished {
            status: 0,
            timed_out: false,
            captured: Vec::new(),
        };
    }
    let reading = reader.map(|mut reader| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes).map(|_| bytes)
        })
    });
    let (status, timed_out) = match wait_for(&mut child, request.timeout) {
        Ok(waited) => waited,
        Err(failure) => return SystemOutcome::NotLaunched(failure.to_string()),
    };
    let captured = match reading.map(std::thread::JoinHandle::join) {
        None => Vec::new(),
        Some(Ok(Ok(bytes))) => bytes,
        Some(Ok(Err(failure))) => {
            return SystemOutcome::NotLaunched(format!("cannot read the output: {failure}"));
        }
        Some(Err(_)) => return SystemOutcome::NotLaunched("cannot read the output".to_owned()),
    };
    SystemOutcome::Finished {
        // GNU R keeps the low 16 bits of a Windows exit code.
        status: status
            .code()
            .map_or(SYSTEM_NOT_LAUNCHED, |code| code & 0xffff),
        timed_out,
        captured,
    }
}

/// A stream that is not a file: the session's own, nothing, or the write end of the capturing
/// `pipe`, which exists whenever a stream is captured.
fn stream_stdio(output: &SystemOutput, pipe: Option<&std::io::PipeWriter>) -> std::process::Stdio {
    use std::process::Stdio;
    match (output, pipe.map(std::io::PipeWriter::try_clone)) {
        (SystemOutput::Capture, Some(Ok(writer))) => Stdio::from(writer),
        (SystemOutput::Inherit, _) => Stdio::inherit(),
        _ => Stdio::null(),
    }
}

/// Waits for `child`, stopping it once `timeout` has passed. Says whether it was stopped.
fn wait_for(
    child: &mut std::process::Child,
    timeout: Option<Duration>,
) -> std::io::Result<(std::process::ExitStatus, bool)> {
    let Some(timeout) = timeout else {
        return Ok((child.wait()?, false));
    };
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok((status, false));
        }
        if Instant::now() >= deadline {
            child.kill()?;
            return Ok((child.wait()?, true));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The lines of a command's captured output, as GNU R's `rpipeGets` reads them: each without its
/// `\n` or `\r\n`, and a last line without a newline kept.
fn captured_lines(text: &str) -> Vec<&str> {
    text.split_inclusive('\n')
        .map(|line| {
            line.strip_suffix('\n')
                .map_or(line, |line| line.strip_suffix('\r').unwrap_or(line))
        })
        .collect()
}

/// `enc2native`: the session's native encoding is UTF-8, so it translates latin1 strings to
/// UTF-8 and leaves every other string, bytes included, as it is.
unsafe fn do_enc2native(call: &Call<'_>) -> R<Sexp> {
    let value = call.arg(0);
    if value.kind() != SexpType::String {
        return Err(call.error("argument is not a character vector"));
    }
    let count = length(value);
    let latin1 = |index: usize| value.element(index).has_gp(heap::object::gp::LATIN1);
    if !(0..count).any(latin1) {
        return Ok(value);
    }
    let result = values::duplicate(value)?;
    crate::heap().root(result);
    for index in (0..count).filter(|&index| latin1(index)) {
        let text = values::char_str(value.element(index));
        values::set_elt(result, index, values::mkchar(&text)?);
    }
    Ok(result)
}

unsafe fn do_encoding(call: &Call<'_>) -> R<Sexp> {
    let strings = call.arg(0);
    if strings.kind() != SexpType::String {
        return Err(error("a character vector argument expected"));
    }
    let count = length(strings);
    let result = alloc(SexpType::String, count)?;
    for index in 0..count {
        let charsxp = strings.element(index);
        let name = if charsxp.has_gp(heap::object::gp::UTF8) {
            "UTF-8"
        } else if charsxp.has_gp(heap::object::gp::LATIN1) {
            "latin1"
        } else if charsxp.has_gp(heap::object::gp::BYTES) {
            "bytes"
        } else {
            "unknown"
        };
        values::set_elt(result, index, values::mkchar(name)?);
    }
    Ok(result)
}

/// `enc2utf8`: re-encodes latin1 strings as UTF-8 and marks native non-ASCII strings as UTF-8,
/// which is what GNU R does in a UTF-8 locale. The vector is copied only when a string changes.
unsafe fn do_enc2utf8(call: &Call<'_>) -> R<Sexp> {
    let strings = call.arg(0);
    if strings.kind() != SexpType::String {
        return Err(call.error("argument is not a character vector"));
    }
    let mut result = strings;
    for index in 0..length(strings) {
        let charsxp = strings.element(index);
        if charsxp == values::na_string()
            || charsxp.has_gp(heap::object::gp::UTF8)
            || charsxp.has_gp(heap::object::gp::BYTES)
            || charsxp.bytes().is_ascii()
        {
            continue;
        }
        let converted = if charsxp.has_gp(heap::object::gp::LATIN1) {
            values::char_str(charsxp).into_owned().into_bytes()
        } else if std::str::from_utf8(charsxp.bytes()).is_ok() {
            charsxp.bytes().to_vec()
        } else {
            continue;
        };
        if result == strings {
            result = values::shallow_duplicate(strings)?;
            crate::heap().root(result);
        }
        values::set_elt(
            result,
            index,
            values::mkchar_bytes(&converted, Encoding::Utf8)?,
        );
    }
    Ok(result)
}

/// `Encoding<-`: re-declares each string's encoding without touching its bytes. ASCII strings
/// never carry a mark.
unsafe fn do_set_encoding(call: &Call<'_>) -> R<Sexp> {
    let strings = call.arg(0);
    let names = call.arg(1);
    if strings.kind() != SexpType::String {
        return Err(error("a character vector argument expected"));
    }
    if names.kind() != SexpType::String || length(names) == 0 {
        return Err(error("a character vector 'value' expected"));
    }
    let result = values::shallow_duplicate(strings)?;
    for index in 0..length(result) {
        let charsxp = result.element(index);
        if charsxp == values::na_string() {
            continue;
        }
        let name = values::string_at(names, index % length(names)).unwrap_or_default();
        let encoding = match &*name {
            "latin1" => Encoding::Latin1,
            "UTF-8" => Encoding::Utf8,
            "bytes" => Encoding::Bytes,
            _ => Encoding::Native,
        };
        values::set_elt(
            result,
            index,
            values::mkchar_bytes(charsxp.bytes(), encoding)?,
        );
    }
    Ok(result)
}

/// `iconv(x, from, to, sub, mark, toRaw)` through the C library's `iconv(3)` as GNU R does, so
/// the encoding names and conversions are the system's; Windows has ry's own conversion.
unsafe fn do_iconv(call: &Call<'_>) -> R<Sexp> {
    let input = call.arg(0);
    // `iconvlist()` asks for the converter's encoding names with a NULL `x`. glibc cannot list
    // them, so GNU R answers NULL there and `iconvlist()` reads utils' `iconvlist` file instead.
    if input == nil() {
        return Ok(nil());
    }
    let single = |index: usize, name: &str| match call.arg(index) {
        value if value.kind() == SexpType::String && length(value) == 1 => Ok(value),
        _ => Err(error(format!("invalid '{name}' argument"))),
    };
    let from = values::string_at(single(1, "from")?, 0)
        .unwrap_or("NA".into())
        .into_owned();
    let to = values::string_at(single(2, "to")?, 0)
        .unwrap_or("NA".into())
        .into_owned();
    let substitute = values::string_at(single(3, "sub")?, 0).map(|text| text.into_owned());
    let mark = values::require_flag(call.arg(4), "mark")?;
    let to_raw = values::require_flag(call.arg(5), "toRaw")?;
    let from_list = input.kind() == SexpType::List;
    let convertible = if from_list {
        (0..length(input))
            .all(|index| matches!(input.element(index).kind(), SexpType::Nil | SexpType::Raw))
    } else {
        input.kind() == SexpType::String
    };
    if !convertible {
        return Err(error(
            "'x' must be a character vector or a list of NULL or raw vectors",
        ));
    }
    // As in GNU R, "" names the codeset of the current LC_CTYPE, so text that a C locale
    // cannot represent converts to NA; packages such as utf8 probe the locale this way.
    let system_name = |name: &str| -> String {
        match name {
            "" => crate::platform::native_codeset(),
            other => other.to_string(),
        }
    };
    let (from_name, to_name) = (system_name(&from), system_name(&to));
    let from_utf8 = matches!(from_name.to_ascii_uppercase().as_str(), "UTF-8" | "UTF8");
    let mut converter = Converter::open(&from_name, &to_name)
        .ok_or_else(|| error(format!("unsupported conversion from '{from}' to '{to}'")))?;
    let target = to_name.to_ascii_uppercase();
    let encoding = if !mark {
        Encoding::Native
    } else if matches!(target.as_str(), "UTF-8" | "UTF8") {
        Encoding::Utf8
    } else if matches!(
        target.as_str(),
        "LATIN1" | "ISO-8859-1" | "ISO8859-1" | "ISO_8859-1"
    ) {
        Encoding::Latin1
    } else {
        Encoding::Native
    };
    let count = length(input);
    let result = alloc(
        if to_raw {
            SexpType::List
        } else {
            SexpType::String
        },
        count,
    )?;
    for index in 0..count {
        let element = input.element(index);
        let bytes: &[u8] = if from_list {
            if element.kind() != SexpType::Raw {
                if !to_raw {
                    values::set_elt(result, index, values::na_string());
                }
                continue;
            }
            values::raws(element)
        } else {
            if element == values::na_string() {
                if !to_raw {
                    values::set_elt(result, index, values::na_string());
                }
                continue;
            }
            element.bytes()
        };
        match converter.convert(bytes, substitute.as_deref(), from_utf8) {
            Some(converted) if to_raw => {
                let vector = alloc(SexpType::Raw, converted.len())?;
                values::raws_mut(vector).copy_from_slice(&converted);
                values::set_elt(result, index, vector);
            }
            Some(converted) => {
                values::set_elt(result, index, values::mkchar_bytes(&converted, encoding)?);
            }
            None if to_raw => {}
            None => values::set_elt(result, index, values::na_string()),
        }
    }
    values::copy_attributes(input, result)?;
    Ok(result)
}

/// A conversion for `iconv()`, with R's handling of the bytes it cannot convert.
struct Converter(Iconv);

/// `bytes` converted from `from` to UTF-8 up to the first sequence that is invalid in `from`,
/// and whether the conversion reached the end. `None` means the encoding is unknown. A
/// connection reads its re-encoded text this way, stopping where GNU R does.
pub fn convert_to_utf8_prefix(from: &str, bytes: &[u8]) -> Option<(Vec<u8>, bool)> {
    let mut converter = Converter::open(from, "UTF-8")?;
    let mut output = Vec::with_capacity(bytes.len() + 16);
    let mut buffer = vec![0u8; bytes.len() * 4 + 16];
    let mut rest = bytes;
    loop {
        let (written, stop) = converter.0.convert(&mut rest, &mut buffer);
        output.extend_from_slice(&buffer[..written]);
        match stop {
            Ok(_) => return Some((output, true)),
            Err(IconvStop::OutputFull) => {}
            // GNU R waits for the rest of a character the input ends inside of, and drops it.
            Err(IconvStop::Incomplete) => return Some((output, true)),
            Err(IconvStop::Invalid) => return Some((output, false)),
        }
    }
}

impl Converter {
    fn open(from: &str, to: &str) -> Option<Converter> {
        Iconv::open(from, to).map(Converter)
    }

    /// `bytes` converted, or `None` when they hold a sequence the target cannot represent and
    /// there is no substitute. A substitute of "byte" writes `<xx>` for each offending byte,
    /// "Unicode" and "c99" write the code point of an offending UTF-8 character, and any other
    /// text, or one of these two in another encoding, replaces each offending byte.
    fn convert(
        &mut self,
        bytes: &[u8],
        substitute: Option<&str>,
        from_utf8: bool,
    ) -> Option<Vec<u8>> {
        let mut output = Vec::with_capacity(bytes.len() + 16);
        let mut rest = bytes;
        self.0.reset();
        while let Err(_stop) = convert_all(&mut self.0, &mut rest, &mut output) {
            let substitute = substitute?;
            let skipped = match substitute {
                "Unicode" | "c99" if from_utf8 => {
                    let length = utf8_sequence_length(rest);
                    match std::str::from_utf8(&rest[..length])
                        .ok()
                        .and_then(|text| text.chars().next())
                    {
                        Some(character) => {
                            let code = u32::from(character);
                            let text = match (substitute, code > 0xFFFF) {
                                ("Unicode", _) => format!("<U+{code:04X}>"),
                                (_, false) => format!("\\u{code:04x}"),
                                (_, true) => format!("\\U{code:08x}"),
                            };
                            output.extend_from_slice(text.as_bytes());
                            length
                        }
                        None => {
                            output.extend_from_slice(format!("<{:02x}>", rest[0]).as_bytes());
                            1
                        }
                    }
                }
                "byte" => {
                    output.extend_from_slice(format!("<{:02x}>", rest.first()?).as_bytes());
                    1
                }
                text => {
                    output.extend_from_slice(text.as_bytes());
                    1
                }
            };
            rest = rest.get(skipped..)?;
        }
        // Flush any shift sequence a stateful target needs at the end.
        let mut buffer = [0u8; 64];
        let (written, _) = self.0.finish(&mut buffer);
        output.extend_from_slice(&buffer[..written]);
        Some(output)
    }
}

/// How many bytes the UTF-8 sequence at the start of `bytes` claims, at least one.
fn utf8_sequence_length(bytes: &[u8]) -> usize {
    let length = match bytes.first() {
        Some(byte) if *byte >= 0xF0 => 4,
        Some(byte) if *byte >= 0xE0 => 3,
        Some(byte) if *byte >= 0xC0 => 2,
        _ => 1,
    };
    length.min(bytes.len()).max(1)
}

unsafe fn do_ngettext(call: &Call<'_>) -> R<Sexp> {
    let count = values::as_integer_scalar_warning(call.arg(0))?;
    check_domain(call.arg(3))?;
    Ok(if count == 1 { call.arg(1) } else { call.arg(2) })
}

/// Refuses a translation domain that is neither `NULL`, a string nor the logical `NA`.
fn check_domain(domain: Sexp) -> R<()> {
    // SAFETY: the domain is an argument of the running call, which roots it.
    let valid = unsafe {
        match domain.kind() {
            SexpType::Nil | SexpType::String => true,
            SexpType::Logical => values::as_logical_scalar(domain) == NA_LOGICAL,
            _ => false,
        }
    };
    if valid {
        Ok(())
    } else {
        Err(error("invalid 'domain' value"))
    }
}

/// The CRC-64 (ECMA-182, reflected) of `bytes` in lower-case hexadecimal without leading
/// zeros, as `crc64()` reports it.
pub fn crc64_hex(bytes: &[u8]) -> String {
    format!("{:x}", crc64(bytes))
}

fn crc64(bytes: &[u8]) -> u64 {
    let mut crc: u64 = !0;
    for &byte in bytes {
        crc ^= byte as u64;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xC96C5795D7870F42
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// `.Machine`, as GNU R computes it on a 64-bit IEEE platform.
pub unsafe fn machine() -> R<Sexp> {
    let double = |value: f64| scalar_real(value);
    let integer = |value: i32| scalar_integer(value);
    values::named_list(&[
        ("double.eps", double(f64::EPSILON)?),
        ("double.neg.eps", double(f64::EPSILON / 2.0)?),
        ("double.xmin", double(f64::MIN_POSITIVE)?),
        ("double.xmax", double(f64::MAX)?),
        ("double.base", integer(2)?),
        ("double.digits", integer(53)?),
        ("double.rounding", integer(5)?),
        ("double.guard", integer(0)?),
        ("double.ulp.digits", integer(-52)?),
        ("double.neg.ulp.digits", integer(-53)?),
        ("double.exponent", integer(11)?),
        ("double.min.exp", integer(-1022)?),
        ("double.max.exp", integer(1024)?),
        ("integer.max", integer(i32::MAX)?),
        ("sizeof.long", integer(8)?),
        ("sizeof.longlong", integer(8)?),
        ("sizeof.longdouble", integer(16)?),
        ("sizeof.pointer", integer(8)?),
        ("sizeof.time_t", integer(8)?),
        ("longdouble.eps", double(1.0842021724855044e-19)?),
        ("longdouble.neg.eps", double(5.421010862427522e-20)?),
        ("longdouble.digits", integer(64)?),
        ("longdouble.rounding", integer(5)?),
        ("longdouble.guard", integer(0)?),
        ("longdouble.ulp.digits", integer(-63)?),
        ("longdouble.neg.ulp.digits", integer(-64)?),
        ("longdouble.exponent", integer(15)?),
        ("longdouble.min.exp", integer(-16382)?),
        ("longdouble.max.exp", integer(16384)?),
    ])
}

/// `.Platform`.
pub unsafe fn platform() -> R<Sexp> {
    let string = |text: &str| scalar_string(text);
    values::named_list(&[
        (
            "OS.type",
            string(if cfg!(windows) { "windows" } else { "unix" })?,
        ),
        ("file.sep", string("/")?),
        (
            "dynlib.ext",
            string(if cfg!(windows) { ".dll" } else { ".so" })?,
        ),
        ("GUI", string(if cfg!(windows) { "RTerm" } else { "X11" })?),
        ("endian", string("little")?),
        (
            "pkgType",
            string(if cfg!(windows) {
                "win.binary"
            } else {
                "source"
            })?,
        ),
        ("path.sep", string(if cfg!(windows) { ";" } else { ":" })?),
        // GNU R for Windows keeps its 64-bit build under `bin/x64` and package DLLs under
        // `libs/x64`, and `library.dynam` finds them through this.
        ("r_arch", string(if cfg!(windows) { "x64" } else { "" })?),
    ])
}

unsafe fn do_esoft_version(_: &Call<'_>) -> R<Sexp> {
    // GNU R reports the file its BLAS routines came from.
    let blas = crate::linalg::blas_library_path().unwrap_or_default();
    let entries = [
        ("zlib", "1.3"),
        ("bzlib", ""),
        ("xz", ""),
        ("PCRE", "10.42 2022-12-11"),
        // The ICU release whose collation data ICU4X's compiled data was exported from.
        ("ICU", "77.1"),
        ("TRE", ""),
        ("iconv", "glibc"),
        ("readline", ""),
        ("BLAS", blas.as_str()),
    ];
    let result = string_vector(
        &entries
            .iter()
            .map(|(_, version)| *version)
            .collect::<Vec<_>>(),
    )?;
    let names = string_vector(&entries.iter().map(|(name, _)| *name).collect::<Vec<_>>())?;
    values::set_attr(result, symbols().names, names)?;
    Ok(result)
}

unsafe fn do_read_renviron(call: &Call<'_>) -> R<Sexp> {
    let path = values::require_str(call.arg(0), "x")?;
    let path = crate::connections::expand_path(&path);
    let Ok(text) = std::fs::read_to_string(&path) else {
        crate::conditions::warning_call(
            call.call,
            format!("file '{path}' cannot be opened for reading"),
        )?;
        return scalar_bool(false);
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        let value = value
            .trim()
            .trim_matches(|quote| quote == '"' || quote == '\'');
        let value = expand_renviron_value(value);
        // SAFETY: the interpreter is single-threaded.
        std::env::set_var(name.trim(), value);
    }
    scalar_bool(true)
}

/// Expands `${NAME}` and `${NAME-default}` references, the forms `.Renviron` files use.
fn expand_renviron_value(value: &str) -> String {
    let mut result = String::new();
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        result.push_str(&rest[..start]);
        let Some(end) = rest[start..].find('}') else {
            result.push_str(&rest[start..]);
            return result;
        };
        let reference = &rest[start + 2..start + end];
        let (name, default) = reference.split_once('-').unwrap_or((reference, ""));
        match std::env::var(name) {
            Ok(found) if !found.is_empty() => result.push_str(&found),
            _ => result.push_str(&expand_renviron_value(default)),
        }
        rest = &rest[start + end + 1..];
    }
    result.push_str(rest);
    result
}

unsafe fn link_paths(
    call: &Call<'_>,
    verb: &str,
    function: impl Fn(&str, &str) -> std::io::Result<()>,
) -> R<Sexp> {
    let from = call.arg(0);
    let to = call.arg(1);
    for (paths, which) in [(from, "first"), (to, "second")] {
        if paths.kind() != SexpType::String {
            return Err(error(format!("invalid {which} filename")));
        }
        values::refuse_bytes(paths)?;
    }
    let count = length(from).max(length(to));
    let result = alloc(SexpType::Logical, count)?;
    for index in 0..count {
        let source = values::string_at(from, index % length(from).max(1));
        let target = values::string_at(to, index % length(to).max(1));
        values::ints_mut(result)[index] = match (source, target) {
            (Some(source), Some(target)) => match function(&source, &target) {
                Ok(()) => 1,
                Err(failure) => {
                    crate::conditions::warning(format!(
                        "cannot {verb} '{source}' to '{target}', reason '{}'",
                        crate::connections::os_message(&failure)
                    ))?;
                    0
                }
            },
            _ => 0,
        };
    }
    Ok(result)
}

thread_local! {
    /// Whether `trace()`'s inserted calls run. `.doTrace` turns it off while a tracer runs,
    /// so a tracer that calls the traced function does not recurse.
    static TRACING: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
    /// Whether a function `debug()` flagged stops at its entry: `debuggingState()`.
    static DEBUGGING: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

pub(crate) fn debugging_enabled() -> bool {
    DEBUGGING.with(|debugging| debugging.get())
}

/// The function `debug()` and its relatives flag: their first argument, or the function a
/// string names. The flags only take effect on closures, but GNU R accepts any function.
unsafe fn debugged_function(call: &Call<'_>) -> R<Sexp> {
    let mut function = call.arg(0);
    if function.kind() == SexpType::String && length(function) == 1 {
        let name = values::as_string_scalar(function)?.unwrap_or_default();
        function = crate::eval::find_fun(values::install(&name)?, call.env()?)?;
    }
    match function.kind() {
        SexpType::Closure | SexpType::Builtin | SexpType::Special => Ok(function),
        _ => Err(call.error("argument must be a function")),
    }
}

/// `.Internal(debugOnOff(state))`: whether a function `debug()` flagged stops at its entry.
fn do_debug_on_off<'s>(context: &mut Cx<'s>, arguments: &Args<'_, 's>) -> R<Local<'s>> {
    toggle_state(context, arguments, &DEBUGGING, "debuggingState")
}

/// `.Internal(traceOnOff(state))`: whether `trace()`'s inserted calls run.
fn do_trace_on_off<'s>(context: &mut Cx<'s>, arguments: &Args<'_, 's>) -> R<Local<'s>> {
    toggle_state(context, arguments, &TRACING, "tracingState")
}

/// The previous state of `cell`, after setting it to the first argument unless that is `NULL`.
fn toggle_state<'s>(
    context: &mut Cx<'s>,
    arguments: &Args<'_, 's>,
    cell: &'static std::thread::LocalKey<std::cell::Cell<bool>>,
    name: &str,
) -> R<Local<'s>> {
    let state = arguments.value(0);
    let previous = cell.with(|current| current.get());
    if state.r_type() != SexpType::Nil {
        let value = handles::logical_scalar(context, state);
        if value == NA_LOGICAL {
            return Err(arguments.error(format!("Value for '{name}' must be TRUE or FALSE")));
        }
        cell.with(|current| current.set(value != 0));
    }
    handles::logical_constant(context, i32::from(previous))
}

/// `R_compiled_by()`: GNU R reports the C and Fortran compilers that built it, and "" for one
/// it does not know. ry's runtime is Rust, built by neither.
fn do_compiler_version<'s>(context: &mut Cx<'s>, _arguments: &Args<'_, 's>) -> R<Local<'s>> {
    let mut result = context.alloc::<Str>(2)?;
    let mut names = context.alloc::<Str>(2)?;
    for (index, (compiler, version)) in [("C", ""), ("Fortran", "")].into_iter().enumerate() {
        handles::set_text(context, &mut result, index, version)?;
        handles::set_text(context, &mut names, index, compiler)?;
    }
    handles::set_attribute_named(context, &mut result, "names", names.finish().value())?;
    Ok(result.finish().value())
}

/// `Sys.localeconv()`: the C library's `localeconv` for the current locale, its numbers as
/// strings, where `127` (`CHAR_MAX`) means the locale does not say.
unsafe fn do_sys_localeconv(_call: &Call<'_>) -> R<Sexp> {
    #[cfg(unix)]
    let values = {
        let conventions = &*libc::localeconv();
        let text = |field: *const libc::c_char| {
            if field.is_null() {
                String::new()
            } else {
                std::ffi::CStr::from_ptr(field)
                    .to_string_lossy()
                    .into_owned()
            }
        };
        let number = |field: libc::c_char| (field as i32).to_string();
        [
            text(conventions.decimal_point),
            text(conventions.thousands_sep),
            text(conventions.grouping),
            text(conventions.int_curr_symbol),
            text(conventions.currency_symbol),
            text(conventions.mon_decimal_point),
            text(conventions.mon_thousands_sep),
            text(conventions.mon_grouping),
            text(conventions.positive_sign),
            text(conventions.negative_sign),
            number(conventions.int_frac_digits),
            number(conventions.frac_digits),
            number(conventions.p_cs_precedes),
            number(conventions.p_sep_by_space),
            number(conventions.n_cs_precedes),
            number(conventions.n_sep_by_space),
            number(conventions.p_sign_posn),
            number(conventions.n_sign_posn),
        ]
    };
    // The libc crate declares no `localeconv` for Windows, so it answers for the C locale.
    #[cfg(not(unix))]
    let values: [String; 18] = std::array::from_fn(|index| match index {
        0 => ".".to_owned(),
        10.. => "127".to_owned(),
        _ => String::new(),
    });
    let result = values::string_vector(&values)?;
    crate::heap().root(result);
    let names = values::string_vector(&[
        "decimal_point",
        "thousands_sep",
        "grouping",
        "int_curr_symbol",
        "currency_symbol",
        "mon_decimal_point",
        "mon_thousands_sep",
        "mon_grouping",
        "positive_sign",
        "negative_sign",
        "int_frac_digits",
        "frac_digits",
        "p_cs_precedes",
        "p_sep_by_space",
        "n_cs_precedes",
        "n_sep_by_space",
        "p_sign_posn",
        "n_sign_posn",
    ])?;
    values::set_attr(result, symbols().names, names)?;
    Ok(result)
}

/// `Sys.glob` calls the C library's `glob`, as GNU R does, so wildcards work in every path
/// component and each pattern's matches stay in pattern order, sorted only among themselves.
unsafe fn do_sys_glob(call: &Call<'_>) -> R<Sexp> {
    let patterns = call.arg(0);
    if patterns.kind() != SexpType::String {
        return Err(error("invalid 'paths' argument"));
    }
    let dirmark = values::as_logical_scalar(call.arg(1));
    if dirmark == NA_LOGICAL {
        return Err(error("invalid 'dirmark' argument"));
    }
    let expanded: Vec<String> = (0..length(patterns))
        .filter_map(|index| values::string_at(patterns, index))
        .map(|pattern| crate::connections::expand_path(&pattern))
        .collect();
    let matches = crate::platform::glob(&expanded, dirmark != 0, false)
        .ok_or_else(|| error("internal out-of-memory condition"))?;
    if matches.read_error {
        crate::conditions::warning("read error on directory")?;
    }
    string_vector(&matches.paths)
}

unsafe fn do_sys_setlocale(call: &Call<'_>) -> R<Sexp> {
    let number = values::as_integer_scalar_warning(call.arg(0))?;
    let category = locale_category(number).ok_or_else(|| error("invalid 'category' argument"))?;
    let locale = call.arg(1);
    let Some(name) = (locale.kind() == SexpType::String && length(locale) == 1)
        .then(|| values::string_at(locale, 0))
        .flatten()
    else {
        return Err(error("invalid 'locale' argument"));
    };
    let Ok(text) = std::ffi::CString::new(name.as_bytes()) else {
        return Err(error("invalid 'locale' argument"));
    };
    let honoured = if category == libc::LC_ALL {
        // As in GNU R, LC_ALL sets the categories R uses but leaves LC_NUMERIC at C.
        let honoured = !set_locale(libc::LC_CTYPE, text.as_ptr()).is_null();
        if honoured {
            for category in [libc::LC_COLLATE, libc::LC_MONETARY, libc::LC_TIME] {
                set_locale(category, text.as_ptr());
            }
        }
        honoured
    } else {
        if category == libc::LC_NUMERIC && name != "C" {
            crate::conditions::warning("setting 'LC_NUMERIC' may cause R to function strangely")?;
        }
        !set_locale(category, text.as_ptr()).is_null()
    };
    if category == libc::LC_ALL || category == libc::LC_COLLATE {
        crate::sort::refresh_collation();
    }
    if !honoured {
        crate::conditions::warning(format!(
            "OS reports request to set locale to \"{name}\" cannot be honored"
        ))?;
        return scalar_string("");
    }
    scalar_string(&current_locale(category))
}

unsafe fn do_sys_getlocale(call: &Call<'_>) -> R<Sexp> {
    let category = locale_category(values::as_integer_scalar_warning(call.arg(0))?)
        .ok_or_else(|| error("invalid 'category' argument"))?;
    scalar_string(&current_locale(category))
}

/// Takes the locale of the categories GNU R uses from the environment, as it does at startup;
/// numbers stay in the C locale. Returns the categories the system cannot provide, which fall
/// back to "C", in GNU R's order: start-up warns about them last.
pub unsafe fn init_locale() -> Vec<&'static str> {
    let mut failed = Vec::new();
    for (category, name) in [
        (libc::LC_CTYPE, "LC_CTYPE"),
        (libc::LC_COLLATE, "LC_COLLATE"),
        (libc::LC_TIME, "LC_TIME"),
        (LC_MESSAGES, "LC_MESSAGES"),
        (libc::LC_MONETARY, "LC_MONETARY"),
        (LC_PAPER, "LC_PAPER"),
        (LC_MEASUREMENT, "LC_MEASUREMENT"),
    ] {
        if category < 0 {
            continue;
        }
        if set_locale(category, c"".as_ptr()).is_null() {
            set_locale(category, c"C".as_ptr());
            failed.push(name);
        }
        #[cfg(windows)]
        use_utf8_codeset(category);
    }
    // A C or POSIX `LC_CTYPE` from the environment moves to C.UTF-8, as in Python (PEP 538),
    // unless `LC_ALL` asks for it: the string builtins read native strings as UTF-8 in every
    // locale, and this keeps the C library (`MB_CUR_MAX`, `mbrtowc`) agreeing with them.
    #[cfg(unix)]
    if !failed.contains(&"LC_CTYPE")
        && std::env::var_os("LC_ALL").is_none_or(|value| value.is_empty())
        && matches!(current_locale(libc::LC_CTYPE).as_str(), "C" | "POSIX")
    {
        for name in [c"C.UTF-8", c"C.utf8", c"UTF-8"] {
            if !set_locale(libc::LC_CTYPE, name.as_ptr()).is_null() {
                break;
            }
        }
    }
    crate::sort::refresh_collation();
    failed
}

/// Moves a Windows locale category to the UTF-8 codeset of the same language and region
/// (`English_United States.1252` becomes `English_United States.utf8`). ry's native encoding is
/// UTF-8 on Windows, as GNU R's is from 4.2 on, and `ry.exe` asks Windows for the UTF-8 code page
/// in its manifest. A system that ignores the manifest (older Windows, Wine) still starts the C
/// runtime in the ANSI code page, which would convert native strings as Latin-1 and report a
/// locale that contradicts `l10n_info()`.
#[cfg(windows)]
unsafe fn use_utf8_codeset(category: libc::c_int) {
    let current = current_locale(category);
    let Some((language, codeset)) = current.rsplit_once('.') else {
        return;
    };
    if codeset.eq_ignore_ascii_case("utf8") || codeset.eq_ignore_ascii_case("utf-8") {
        return;
    }
    if let Ok(name) = std::ffi::CString::new(format!("{language}.UTF-8")) {
        set_locale(category, name.as_ptr());
    }
}

/// macOS's C library has no paper or measurement category, and Windows's has no messages
/// category either. These read as `""` and cannot be set, as in GNU R there.
#[cfg(unix)]
const LC_MESSAGES: libc::c_int = libc::LC_MESSAGES;
#[cfg(windows)]
const LC_MESSAGES: libc::c_int = -1;
#[cfg(target_os = "linux")]
const LC_PAPER: libc::c_int = libc::LC_PAPER;
#[cfg(target_os = "linux")]
const LC_MEASUREMENT: libc::c_int = libc::LC_MEASUREMENT;
#[cfg(not(target_os = "linux"))]
const LC_PAPER: libc::c_int = -1;
#[cfg(not(target_os = "linux"))]
const LC_MEASUREMENT: libc::c_int = -1;

/// The C library category for `Sys.setlocale`'s category number, which indexes
/// `c("LC_ALL", "LC_COLLATE", "LC_CTYPE", "LC_MONETARY", "LC_NUMERIC", "LC_TIME",
/// "LC_MESSAGES", "LC_PAPER", "LC_MEASUREMENT")`.
fn locale_category(number: i32) -> Option<libc::c_int> {
    Some(match number {
        1 => libc::LC_ALL,
        2 => libc::LC_COLLATE,
        3 => libc::LC_CTYPE,
        4 => libc::LC_MONETARY,
        5 => libc::LC_NUMERIC,
        6 => libc::LC_TIME,
        7 => LC_MESSAGES,
        8 => LC_PAPER,
        9 => LC_MEASUREMENT,
        _ => return None,
    })
}

/// `setlocale`, except that a category the platform lacks fails without calling it: Windows's
/// C runtime treats an unknown category as a fatal invalid parameter.
unsafe fn set_locale(category: libc::c_int, name: *const libc::c_char) -> *mut libc::c_char {
    if category < 0 {
        std::ptr::null_mut()
    } else {
        libc::setlocale(category, name)
    }
}

unsafe fn current_locale(category: libc::c_int) -> String {
    let current = set_locale(category, std::ptr::null());
    if current.is_null() {
        return String::new();
    }
    let name = std::ffi::CStr::from_ptr(current)
        .to_string_lossy()
        .into_owned();
    // Some C runtimes (Wine's) name the UTF-8 codeset by its code page number; Microsoft's
    // reports `.utf8`, which code testing the locale name for UTF-8 expects and which `setlocale`
    // accepts back.
    // The composite `LC_ALL` name joins every category as `LC_COLLATE=...;LC_CTYPE=...`.
    #[cfg(windows)]
    if name.contains(".65001") {
        return name
            .split(';')
            .map(|part| match part.strip_suffix(".65001") {
                Some(language) => format!("{language}.utf8"),
                None => part.to_owned(),
            })
            .collect::<Vec<_>>()
            .join(";");
    }
    name
}

unsafe fn do_file_access(call: &Call<'_>) -> R<Sexp> {
    let paths = call.arg(0);
    if paths.kind() != SexpType::String {
        return Err(error("invalid 'names' argument"));
    }
    let mode = values::as_integer_scalar_warning(call.arg(1))?;
    if !(0..=7).contains(&mode) {
        return Err(error("invalid 'mode' argument"));
    }
    let result = alloc(SexpType::Integer, length(paths))?;
    for index in 0..length(paths) {
        let accessible = values::string_at(paths, index).is_some_and(|path| {
            crate::platform::file_access(Path::new(&crate::connections::expand_path(&path)), mode)
        });
        values::ints_mut(result)[index] = if accessible { 0 } else { -1 };
    }
    Ok(result)
}

/// `Sys.umask(NA)` reports the mask visibly; setting a new one returns the old one invisibly.
unsafe fn do_sys_umask(call: &Call<'_>) -> R<Sexp> {
    let mode = values::as_integer_scalar_warning(call.arg(0))?;
    let old = if mode == NA_INTEGER {
        interp().visible = true;
        crate::platform::umask()
    } else {
        interp().visible = false;
        crate::platform::set_umask(mode as u32)
    };
    let result = scalar_integer(old as i32)?;
    let octmode = scalar_string("octmode")?;
    values::set_attr(result, symbols().class, octmode)?;
    Ok(result)
}

unsafe fn do_sys_chmod(call: &Call<'_>) -> R<Sexp> {
    if call.arg(0).kind() != SexpType::String {
        return Err(error("invalid 'paths' argument"));
    }
    let (paths, modes) = (
        call.arg(0),
        crate::coerce::coerce_vector(call.arg(1), SexpType::Integer)?,
    );
    let use_umask = values::as_logical_scalar(call.arg(2)) == 1;
    let result = alloc(SexpType::Logical, length(paths))?;
    for index in 0..length(paths) {
        let mode = match length(modes) {
            0 => 0o777,
            count => values::ints(modes)
                .get(index % count)
                .copied()
                .unwrap_or(0o777) as u32,
        };
        let mode = if use_umask {
            mode & !crate::platform::umask()
        } else {
            mode
        };
        let changed = values::string_at(paths, index).is_some_and(|path| {
            crate::platform::set_file_mode(Path::new(&crate::connections::expand_path(&path)), mode)
                .is_ok()
        });
        values::ints_mut(result)[index] = changed as i32;
    }
    Ok(result)
}

unsafe fn do_sys_set_file_time(call: &Call<'_>) -> R<Sexp> {
    let (paths, times) = (
        call.arg(0),
        crate::coerce::coerce_vector(call.arg(1), SexpType::Real)?,
    );
    if length(times) == 0 {
        return Err(error("'time' must be of length at least one"));
    }
    let result = alloc(SexpType::Logical, length(paths))?;
    for index in 0..length(paths) {
        let time = match length(times) {
            0 => None,
            count => values::reals(times)
                .get(index % count)
                .copied()
                .filter(|time| time.is_finite()),
        };
        let changed = match (values::string_at(paths, index), time) {
            (Some(path), Some(time)) => {
                set_modified_time(&crate::connections::expand_path(&path), time).is_ok()
            }
            _ => false,
        };
        values::ints_mut(result)[index] = changed as i32;
    }
    Ok(result)
}

fn set_modified_time(path: &str, seconds: f64) -> std::io::Result<()> {
    let out_of_range =
        || std::io::Error::new(std::io::ErrorKind::InvalidInput, "time out of range");
    let offset = Duration::try_from_secs_f64(seconds.abs()).map_err(|_| out_of_range())?;
    let time = if seconds >= 0.0 {
        std::time::UNIX_EPOCH.checked_add(offset)
    } else {
        std::time::UNIX_EPOCH.checked_sub(offset)
    }
    .ok_or_else(out_of_range)?;
    crate::platform::set_file_times(Path::new(path), time)
}

/// Whether each string is `NA`, valid UTF-8 or marked with an encoding in the `EXEMPT` bits.
unsafe fn valid_strings<const EXEMPT: u16>(call: &Call<'_>) -> R<Sexp> {
    let strings = call.arg(0);
    if strings.kind() != SexpType::String {
        return Err(error("invalid 'x' argument"));
    }
    let result = alloc(SexpType::Logical, length(strings))?;
    for index in 0..length(strings) {
        let charsxp = strings.element(index);
        let valid = charsxp == values::na_string()
            || charsxp.gp() & EXEMPT != 0
            || std::str::from_utf8(charsxp.bytes()).is_ok();
        values::ints_mut(result)[index] = valid as i32;
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use {
        super::{base_name, captured_lines, dir_name, directory_outside, split_command_line},
        std::path::Path,
    };

    #[test]
    fn a_windows_command_line_splits_at_its_first_unquoted_space() {
        // What `system2(file.path(R.home("bin"), "Rterm.exe"), "--vanilla")` passes on Windows.
        assert_eq!(
            split_command_line(r#"  "C:/Program Files/R/bin/x64/Rterm.exe"   --vanilla "a b""#),
            Ok((
                r#""C:/Program Files/R/bin/x64/Rterm.exe""#,
                r#"--vanilla "a b""#
            ))
        );
        assert_eq!(
            split_command_line(r"C:\Windows\system32\cmd.exe /c dir"),
            Ok((r"C:\Windows\system32\cmd.exe", "/c dir"))
        );
        assert_eq!(split_command_line("make"), Ok(("make", "")));
        assert_eq!(
            split_command_line(r#""make -f x"#),
            Err("A \" is missing (expandcmd)".to_owned())
        );
    }

    #[test]
    fn captured_output_loses_line_ends_but_keeps_a_last_partial_line() {
        assert_eq!(captured_lines("a\r\nb\n\nc"), ["a", "b", "", "c"]);
        assert_eq!(captured_lines("a\n"), ["a"]);
        assert!(captured_lines("").is_empty());
    }

    #[test]
    fn windows_paths_split_at_either_separator() {
        let package = r"C:\rtools45\tmp\ry-smoke.XVYEQP\twice";
        assert_eq!(base_name(package, true), "twice");
        assert_eq!(base_name(package, false), package);
        assert_eq!(base_name("C:/a/b\\", true), "b");
        assert_eq!(dir_name(package, true), "C:/rtools45/tmp/ry-smoke.XVYEQP");
        assert_eq!(dir_name(package, false), ".");
        assert_eq!(dir_name(r"C:\a", true), "C:/");
        assert_eq!(dir_name("C:/", true), "C:/");
        assert_eq!(dir_name("C:/", false), ".");
        assert_eq!(dir_name("/a//b/", true), "/a");
        assert_eq!(dir_name("/a", false), "/");
    }

    #[test]
    fn leaves_a_working_directory_inside_the_removed_one() {
        let root = std::env::temp_dir().join(format!("ry-outside-{}", std::process::id()));
        let temp = root.join("Rtmp");
        let inside = temp.join("Rbuild").join("twice");
        std::fs::create_dir_all(&inside).expect("create the test directories");
        let parent = std::fs::canonicalize(&root).expect("canonical root");
        assert_eq!(directory_outside(&inside, &temp), Some(parent.clone()));
        assert_eq!(directory_outside(&temp, &temp), Some(parent));
        assert_eq!(directory_outside(&root, &temp), None);
        assert_eq!(directory_outside(Path::new("/"), &temp), None);
        std::fs::remove_dir_all(&root).expect("remove the test directories");
    }
}
