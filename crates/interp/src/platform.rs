//! What differs between operating systems, behind one interface: CPU times, file modes, links,
//! globbing, processes, dynamic libraries, socket polling, `errno` and character set
//! conversion. Callers stay free of `cfg`; each function has a Unix and a Windows
//! implementation of the same contract.
//!
//! On Windows, R's C library conventions come from mingw-w64, which is the toolchain Rtools
//! builds packages with, and the conversion behind `iconv` is ry's own (`PortableIconv`), since
//! Windows has no `iconv(3)`.

pub use imp::*;
use std::path::Path;

/// CPU time in seconds that the process and its waited-for children have used.
pub struct CpuTimes {
    pub user: f64,
    pub system: f64,
    /// `None` where the platform does not report children's time (Windows).
    pub children: Option<(f64, f64)>,
}

/// What `glob` found: matches in pattern order, each pattern's own matches sorted.
pub struct GlobMatches {
    pub paths: Vec<String>,
    /// A directory could not be read while matching.
    pub read_error: bool,
}

/// Who owns a file, as `file.info` reports it.
pub struct FileOwner {
    pub user: u32,
    pub group: u32,
    pub user_name: Option<String>,
    pub group_name: Option<String>,
}

/// The `uname` fields `Sys.info()` reports.
pub struct SystemName {
    pub sysname: String,
    pub release: String,
    pub version: String,
    pub nodename: String,
    pub machine: String,
    pub login: String,
    pub user: String,
    pub effective_user: String,
}

/// A socket's operating system handle, which `poll_sockets` waits on.
#[cfg(unix)]
pub type SocketHandle = std::os::fd::RawFd;
#[cfg(windows)]
pub type SocketHandle = std::os::windows::io::RawSocket;

/// Why a conversion step stopped before using up its input, as `iconv(3)` reports through
/// `errno`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IconvStop {
    /// `E2BIG`: the output buffer is full.
    OutputFull,
    /// `EILSEQ`: the input holds a sequence that is invalid or has no target representation.
    Invalid,
    /// `EINVAL`: the input ends inside a multibyte sequence.
    Incomplete,
}

impl IconvStop {
    /// The `errno` value `iconv(3)` sets for this stop.
    pub fn errno(self) -> i32 {
        match self {
            IconvStop::OutputFull => libc::E2BIG,
            IconvStop::Invalid => libc::EILSEQ,
            IconvStop::Incomplete => libc::EINVAL,
        }
    }
}

/// Whether a file counts as executable on Windows, which keeps no execute bit: the path's text
/// from its last `.` is `.exe`, `.com`, `.bat` or `.cmd` in any case. GNU R's `file.access` and
/// the C runtime's `stat` behind `file.info` both look at the whole path this way, not only at
/// the file name.
#[cfg_attr(unix, allow(dead_code))]
fn windows_executable(path: &str) -> bool {
    path.rfind('.').is_some_and(|dot| {
        [".exe", ".com", ".bat", ".cmd"]
            .iter()
            .any(|known| path[dot..].eq_ignore_ascii_case(known))
    })
}

/// What Windows records about a path that exists (`GetFileAttributesW`).
#[derive(Clone, Copy)]
#[cfg_attr(unix, allow(dead_code))]
struct WindowsAttributes {
    directory: bool,
    read_only: bool,
}

/// GNU R's `file.access` rule on Windows (`winAccessW`), where the C runtime's `access` rejects
/// the execute bit. `mode` holds R's bits (1 execute, 2 write, 4 read), and `attributes` is
/// `None` for a path that does not exist. A directory passes every check, because its read-only
/// flag means nothing to Windows; a file fails a write check when it is read-only and an execute
/// check unless [`windows_executable`] holds. GNU R then also asks the path's security
/// descriptor, which this rule leaves out (`.agents/memory/decisions/builtins.md`,
/// "`file.access` on Windows").
#[cfg_attr(unix, allow(dead_code))]
fn windows_access(path: &str, attributes: Option<WindowsAttributes>, mode: i32) -> bool {
    let Some(attributes) = attributes else {
        return false;
    };
    if attributes.directory {
        return true;
    }
    let writable = mode & 2 == 0 || !attributes.read_only;
    let executable = mode & 1 == 0 || windows_executable(path);
    writable && executable
}

/// GNU R's `getRUser` on Windows, the directory its front end sets `R_USER` to, and `HOME` when
/// that is unset: `R_USER`, else `HOME`, else the user's Documents folder, else `HOMEDRIVE`
/// followed by `HOMEPATH`, else the working directory. A variable set to the empty string
/// counts as set. Trailing separators are removed, except the one of a drive's root (`C:\`).
#[cfg_attr(unix, allow(dead_code))]
fn r_user_directory(
    variable: impl Fn(&str) -> Option<String>,
    documents: impl FnOnce() -> Option<String>,
    working_directory: impl FnOnce() -> Option<String>,
) -> Option<String> {
    let mut directory = variable("R_USER")
        .or_else(|| variable("HOME"))
        .or_else(documents)
        .or_else(|| Some(variable("HOMEDRIVE")? + &variable("HOMEPATH")?))
        .or_else(working_directory)?;
    while let [.., previous, last] = directory.as_bytes()
        && matches!(last, b'/' | b'\\')
        && (directory.len() > 3 || *previous != b':')
    {
        directory.pop();
    }
    Some(directory)
}

/// A resolved path as R shows it. Windows' `canonicalize` returns a verbatim path (`\\?\C:\...`
/// or `\\?\UNC\server\...`), which GNU R never produces and many path functions mishandle, so
/// the prefix goes back to the ordinary drive or UNC form. Any other verbatim path, such as a
/// volume mounted without a drive letter (`\\?\Volume{...}\`), has no ordinary form and keeps
/// its prefix.
pub fn path_text(path: &Path) -> String {
    let text = path.to_string_lossy();
    if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{unc}");
    }
    if let Some(local) = text.strip_prefix(r"\\?\") {
        let bytes = local.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return local.to_owned();
        }
    }
    text.into_owned()
}

#[cfg(unix)]
mod imp {
    #[cfg(target_os = "linux")]
    use libc::__errno_location as errno_location;
    #[cfg(target_os = "macos")]
    use libc::__error as errno_location;
    use {
        super::{CpuTimes, FileOwner, GlobMatches, IconvStop, SocketHandle, SystemName},
        std::{
            ffi::{CStr, CString, c_char, c_void},
            fs::Metadata,
            io,
            os::unix::fs::{MetadataExt, PermissionsExt},
            path::Path,
        },
    };

    pub fn stream_handle(stream: &std::net::TcpStream) -> SocketHandle {
        std::os::fd::AsRawFd::as_raw_fd(stream)
    }

    pub fn listener_handle(listener: &std::net::TcpListener) -> SocketHandle {
        std::os::fd::AsRawFd::as_raw_fd(listener)
    }

    pub fn poll_sockets(
        sockets: &[(SocketHandle, bool)],
        timeout_milliseconds: i32,
    ) -> io::Result<Vec<bool>> {
        let mut descriptors: Vec<libc::pollfd> = sockets
            .iter()
            .map(|&(fd, write)| libc::pollfd {
                fd,
                events: if write { libc::POLLOUT } else { libc::POLLIN },
                revents: 0,
            })
            .collect();
        loop {
            // SAFETY: the array holds `descriptors.len()` initialized entries.
            let status = unsafe {
                libc::poll(
                    descriptors.as_mut_ptr(),
                    descriptors.len() as libc::nfds_t,
                    timeout_milliseconds,
                )
            };
            if status >= 0 {
                break;
            }
            let failure = io::Error::last_os_error();
            if failure.kind() != io::ErrorKind::Interrupted {
                return Err(failure);
            }
        }
        // A hang-up or error counts as ready: the next read reports the end or the error.
        Ok(descriptors
            .iter()
            .map(|descriptor| descriptor.revents != 0)
            .collect())
    }

    pub fn cpu_times() -> CpuTimes {
        let times = |who: libc::c_int| {
            // SAFETY: `getrusage` fills the zeroed struct it is given.
            let usage = unsafe {
                let mut usage: libc::rusage = std::mem::zeroed();
                libc::getrusage(who, &mut usage);
                usage
            };
            let seconds = |time: libc::timeval| time.tv_sec as f64 + time.tv_usec as f64 / 1e6;
            (seconds(usage.ru_utime), seconds(usage.ru_stime))
        };
        let (user, system) = times(libc::RUSAGE_SELF);
        CpuTimes {
            user,
            system,
            children: Some(times(libc::RUSAGE_CHILDREN)),
        }
    }

    /// The owner of a file: its user and group numbers, and their names where the system has one.
    pub fn file_owner(metadata: &Metadata) -> Option<FileOwner> {
        let (user, group) = (metadata.uid(), metadata.gid());
        // SAFETY: both calls return null or a record that stays valid until the next such call,
        // and its name is copied before that.
        unsafe {
            let user_entry = libc::getpwuid(user);
            let user_name = (!user_entry.is_null()).then(|| {
                CStr::from_ptr((*user_entry).pw_name)
                    .to_string_lossy()
                    .into_owned()
            });
            let group_entry = libc::getgrgid(group);
            let group_name = (!group_entry.is_null()).then(|| {
                CStr::from_ptr((*group_entry).gr_name)
                    .to_string_lossy()
                    .into_owned()
            });
            Some(FileOwner {
                user,
                group,
                user_name,
                group_name,
            })
        }
    }

    /// When the file's status last changed, in seconds since the epoch.
    pub fn status_change_time(metadata: &Metadata) -> f64 {
        metadata.ctime() as f64 + 1e-9 * metadata.ctime_nsec() as f64
    }

    pub fn file_mode(_path: &Path, metadata: &Metadata) -> u32 {
        metadata.permissions().mode() & 0o7777
    }

    pub fn set_file_mode(path: &Path, mode: u32) -> io::Result<()> {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    }

    pub fn symlink(from: &Path, to: &Path) -> io::Result<()> {
        std::os::unix::fs::symlink(from, to)
    }

    /// Creates a fresh directory, private to this user, from `template`: a path ending in
    /// `XXXXXX`, which `mkdtemp(3)` replaces to make the name unique.
    pub fn make_temp_dir(template: &str) -> io::Result<String> {
        let template = CString::new(template)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in the template"))?;
        let mut bytes = template.into_bytes_with_nul();
        // SAFETY: `bytes` is a NUL-terminated template that mkdtemp rewrites in place.
        if unsafe { libc::mkdtemp(bytes.as_mut_ptr().cast()) }.is_null() {
            return Err(io::Error::last_os_error());
        }
        bytes.pop();
        String::from_utf8(bytes).map_err(|_| io::Error::from(io::ErrorKind::InvalidData))
    }

    /// Whether this process may create files in the directory `path`.
    pub fn writable_directory(path: &Path) -> bool {
        path.is_dir() && file_access(path, libc::W_OK)
    }

    /// Whether `path` is a directory this user owns, creating it private to this user when
    /// nothing is there.
    pub fn ensure_private_dir(path: &Path) -> bool {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        match std::fs::symlink_metadata(path) {
            // SAFETY: geteuid has no preconditions.
            Ok(metadata) => metadata.is_dir() && metadata.uid() == unsafe { libc::geteuid() },
            Err(_) => std::fs::DirBuilder::new().mode(0o700).create(path).is_ok(),
        }
    }

    pub fn system_name() -> SystemName {
        // SAFETY: `uname` fills the zeroed struct it is given.
        let name = unsafe {
            let mut name: libc::utsname = std::mem::zeroed();
            libc::uname(&mut name);
            name
        };
        let field = |raw: &[c_char]| -> String {
            let bytes: Vec<u8> = raw
                .iter()
                .take_while(|&&byte| byte != 0)
                .map(|&byte| byte as u8)
                .collect();
            String::from_utf8_lossy(&bytes).into_owned()
        };
        // SAFETY: `getlogin` and `getpwuid` return null or a C string that stays valid until the
        // next call, which is copied before then.
        let (login, user, effective_user) = unsafe {
            (
                c_string(libc::getlogin()),
                account(libc::getuid()),
                account(libc::geteuid()),
            )
        };
        SystemName {
            sysname: field(&name.sysname),
            release: field(&name.release),
            version: field(&name.version),
            nodename: field(&name.nodename),
            machine: field(&name.machine),
            // GNU R reads the login name from the terminal session and the two user names from
            // the password database, so a process without a controlling terminal still knows
            // its user.
            login,
            user,
            effective_user,
        }
    }

    unsafe fn c_string(raw: *const c_char) -> String {
        if raw.is_null() {
            "unknown".into()
        } else {
            unsafe { std::ffi::CStr::from_ptr(raw) }
                .to_string_lossy()
                .into_owned()
        }
    }

    unsafe fn account(uid: libc::uid_t) -> String {
        let entry = unsafe { libc::getpwuid(uid) };
        if entry.is_null() {
            "unknown".into()
        } else {
            unsafe { c_string((*entry).pw_name) }
        }
    }

    /// Expands each pattern with the C library's `glob(3)`, marking directories with a trailing
    /// slash when `mark` is set and keeping a pattern that matches nothing as itself when
    /// `no_check` is set (`GLOB_NOCHECK`). `None` is the out-of-memory condition `glob` reports.
    pub fn glob(patterns: &[String], mark: bool, no_check: bool) -> Option<GlobMatches> {
        // SAFETY: `buffer` is zeroed before the first call, extended by each call with
        // GLOB_APPEND, and freed once on every path out.
        unsafe {
            let mut buffer: libc::glob_t = std::mem::zeroed();
            let mut appended = false;
            let mut read_error = false;
            for pattern in patterns {
                let Ok(pattern) = CString::new(pattern.as_str()) else {
                    continue;
                };
                let mut flags = if mark { libc::GLOB_MARK } else { 0 };
                if no_check {
                    flags |= libc::GLOB_NOCHECK;
                }
                if appended {
                    flags |= libc::GLOB_APPEND;
                }
                match libc::glob(pattern.as_ptr(), flags, None, &mut buffer) {
                    0 => appended = true,
                    libc::GLOB_NOSPACE => {
                        libc::globfree(&mut buffer);
                        return None;
                    }
                    libc::GLOB_ABORTED => read_error = true,
                    _ => {}
                }
            }
            let paths = if appended {
                (0..buffer.gl_pathc)
                    .map(|index| {
                        CStr::from_ptr(*buffer.gl_pathv.add(index))
                            .to_string_lossy()
                            .into_owned()
                    })
                    .collect()
            } else {
                Vec::new()
            };
            libc::globfree(&mut buffer);
            Some(GlobMatches { paths, read_error })
        }
    }

    /// `file.access` for one expanded path: `access(2)`, whose mode bits are R's.
    pub fn file_access(path: &Path, mode: i32) -> bool {
        // SAFETY: the path is NUL-terminated.
        CString::new(path.as_os_str().as_encoded_bytes())
            .is_ok_and(|path| unsafe { libc::access(path.as_ptr(), mode) } == 0)
    }

    /// The directory GNU R's front end sets `R_USER` to. Only the Windows front end has one.
    pub fn r_user() -> Option<String> {
        None
    }

    /// The home directory from the password database, of `user` or of the current user.
    pub fn home_directory(user: Option<&[u8]>) -> Option<Vec<u8>> {
        // SAFETY: the password database entry is copied out before anything else can
        // overwrite it.
        unsafe {
            let entry = match user {
                Some(user) => {
                    let user = CString::new(user).ok()?;
                    libc::getpwnam(user.as_ptr())
                }
                None => libc::getpwuid(libc::getuid()),
            };
            if entry.is_null() || (*entry).pw_dir.is_null() {
                return None;
            }
            Some(CStr::from_ptr((*entry).pw_dir).to_bytes().to_vec())
        }
    }

    /// Sets the name the program sees itself under.
    pub fn program_name(command: &mut std::process::Command, name: &str) {
        std::os::unix::process::CommandExt::arg0(command, name);
    }

    /// Starts `command` as the leader of a process group of its own, which `kill` takes as the
    /// negated process id.
    pub fn own_process_group(command: &mut std::process::Command) {
        std::os::unix::process::CommandExt::process_group(command, 0);
    }

    /// The exit code, or the number of the signal that ended the process.
    pub fn exit_status(status: std::process::ExitStatus) -> i32 {
        status
            .code()
            .or_else(|| std::os::unix::process::ExitStatusExt::signal(&status))
            .unwrap_or(127)
    }

    /// Sends `signal` to the process; whether that worked.
    pub fn kill(pid: i32, signal: i32) -> bool {
        // SAFETY: `kill` has no memory preconditions.
        unsafe { libc::kill(pid, signal) == 0 }
    }

    /// The platform's number for a signal tools names by its BSD number.
    pub fn signal_number(bsd: i32) -> Option<i32> {
        Some(match bsd {
            1 => libc::SIGHUP,
            2 => libc::SIGINT,
            3 => libc::SIGQUIT,
            9 => libc::SIGKILL,
            15 => libc::SIGTERM,
            17 => libc::SIGSTOP,
            18 => libc::SIGTSTP,
            19 => libc::SIGCONT,
            20 => libc::SIGCHLD,
            30 => libc::SIGUSR1,
            31 => libc::SIGUSR2,
            _ => return None,
        })
    }

    /// The process's niceness, after setting it to `value` when given; `None` when the process
    /// cannot be queried.
    pub fn priority(pid: i32, value: Option<i32>) -> Option<i32> {
        // SAFETY: getpriority may return -1 legitimately, so success is told apart through
        // errno, which belongs to this thread.
        unsafe {
            *errno_location() = 0;
            let current = libc::getpriority(libc::PRIO_PROCESS, pid as libc::id_t);
            if current == -1 && *errno_location() != 0 {
                return None;
            }
            if let Some(value) = value {
                libc::setpriority(libc::PRIO_PROCESS, pid as libc::id_t, value);
            }
            Some(current)
        }
    }

    /// The process umask. The C library can only read it by setting it, so this sets it back at
    /// once.
    pub fn umask() -> u32 {
        let mask = set_umask(0);
        set_umask(mask);
        mask
    }

    /// Sets the umask and returns the previous one.
    pub fn set_umask(mask: u32) -> u32 {
        // SAFETY: umask only swaps the process's file creation mask and cannot fail.
        unsafe { libc::umask(mask as libc::mode_t) as u32 }
    }

    /// Sets a file's access and modification times. `utimensat`, as in GNU R, needs only
    /// ownership, so a read-only file the user owns still takes the new time, and nothing is
    /// opened, which would block on a FIFO.
    pub fn set_file_times(path: &Path, time: std::time::SystemTime) -> io::Result<()> {
        let (whole, nanoseconds) = match time.duration_since(std::time::UNIX_EPOCH) {
            Ok(after) => (after.as_secs() as i64, after.subsec_nanos() as i64),
            Err(before) => {
                let before = before.duration();
                let nanoseconds = before.subsec_nanos() as i64;
                if nanoseconds == 0 {
                    (-(before.as_secs() as i64), 0)
                } else {
                    (-(before.as_secs() as i64) - 1, 1_000_000_000 - nanoseconds)
                }
            }
        };
        let stamp = libc::timespec {
            tv_sec: whole as libc::time_t,
            tv_nsec: nanoseconds as _,
        };
        let path = CString::new(path.as_os_str().as_encoded_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path holds a NUL"))?;
        // SAFETY: both pointers point at live values for the duration of the call.
        match unsafe { libc::utimensat(libc::AT_FDCWD, path.as_ptr(), [stamp, stamp].as_ptr(), 0) }
        {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }

    /// The codeset of the current LC_CTYPE, as `l10n_info()` reports it.
    pub fn native_codeset() -> String {
        // SAFETY: `nl_langinfo` returns a pointer to a static string or null.
        unsafe {
            let codeset = libc::nl_langinfo(libc::CODESET);
            if codeset.is_null() {
                return "UTF-8".to_owned();
            }
            CStr::from_ptr(codeset).to_string_lossy().into_owned()
        }
    }

    pub fn set_errno(code: i32) {
        // SAFETY: errno belongs to this thread.
        unsafe { *errno_location() = code }
    }

    /// Opens a shared library, making its symbols available to libraries loaded later when
    /// `global` is set. The library stays loaded for the life of the process.
    pub fn open_library(path: &str, global: bool) -> Result<*mut c_void, String> {
        let name = CString::new(path).map_err(|_| format!("invalid library name {path}"))?;
        let visibility = if global {
            libc::RTLD_GLOBAL
        } else {
            libc::RTLD_LOCAL
        };
        // SAFETY: `name` is a valid NUL-terminated string.
        let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | visibility) };
        if handle.is_null() {
            Err(last_library_error())
        } else {
            Ok(handle)
        }
    }

    /// A handle that finds symbols in the executable and every library loaded so far.
    pub fn process_library() -> *mut c_void {
        // SAFETY: a null name asks for the main program's handle.
        unsafe { libc::dlopen(std::ptr::null(), libc::RTLD_NOW) }
    }

    /// The address of `name` in the library, or null.
    ///
    /// # Safety
    ///
    /// `handle` came from `open_library` or `process_library`.
    pub unsafe fn library_symbol(handle: *mut c_void, name: &CStr) -> *mut c_void {
        // SAFETY: the caller passes a live handle; `name` is NUL-terminated.
        unsafe { libc::dlsym(handle, name.as_ptr()) }
    }

    /// The file of the library that holds `address`.
    // `dladdr` only looks the address up in the loader's tables and never reads through it.
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    pub fn library_path(address: *const c_void) -> Option<String> {
        // SAFETY: dladdr fills the zeroed struct and leaves `dli_fname` pointing into the
        // loader's own storage.
        unsafe {
            let mut info: libc::Dl_info = std::mem::zeroed();
            if libc::dladdr(address, &mut info) == 0 || info.dli_fname.is_null() {
                return None;
            }
            Some(
                CStr::from_ptr(info.dli_fname)
                    .to_string_lossy()
                    .into_owned(),
            )
        }
    }

    /// The loader's message for the last failed `dlopen`.
    pub fn last_library_error() -> String {
        // SAFETY: dlerror returns null or a string the loader owns until the next call.
        unsafe {
            let message = libc::dlerror();
            if message.is_null() {
                "unknown error".to_owned()
            } else {
                CStr::from_ptr(message).to_string_lossy().into_owned()
            }
        }
    }

    /// An `iconv(3)` conversion descriptor, closed on drop. `identity` marks UTF-8 to UTF-8,
    /// which copies the input's strictly valid UTF-8 prefix itself instead of letting glibc
    /// decode and re-encode it at about 30 instructions a byte.
    pub struct Iconv {
        descriptor: IconvDescriptor,
        pub(super) identity: bool,
    }

    type IconvDescriptor = *mut c_void;

    // Declared here rather than taken from `libc`, whose Apple bindings are deprecated: on
    // macOS these functions live in the system `libiconv`, not in libSystem.
    #[cfg_attr(target_os = "macos", link(name = "iconv"))]
    unsafe extern "C" {
        fn iconv_open(to: *const c_char, from: *const c_char) -> IconvDescriptor;
        fn iconv(
            descriptor: IconvDescriptor,
            input: *mut *mut c_char,
            input_left: *mut usize,
            output: *mut *mut c_char,
            output_left: *mut usize,
        ) -> usize;
        fn iconv_close(descriptor: IconvDescriptor) -> libc::c_int;
    }

    impl Iconv {
        pub fn open(from: &str, to: &str) -> Option<Iconv> {
            let from = CString::new(from).ok()?;
            let to = CString::new(to).ok()?;
            // SAFETY: both names are valid NUL-terminated strings.
            let descriptor = unsafe { iconv_open(to.as_ptr(), from.as_ptr()) };
            if descriptor as isize == -1 {
                return None;
            }
            let utf8 = |name: &CString| {
                let name = name.as_bytes();
                name.eq_ignore_ascii_case(b"UTF-8") || name.eq_ignore_ascii_case(b"UTF8")
            };
            Some(Iconv {
                descriptor,
                identity: utf8(&from) && utf8(&to),
            })
        }

        /// Converts from the start of `input` into `output`, advancing `input` past what was
        /// used. Returns how many bytes were written, and either how many characters were
        /// converted irreversibly (as `iconv(3)` counts them) or why it stopped early.
        pub fn convert(
            &mut self,
            input: &mut &[u8],
            output: &mut [u8],
        ) -> (usize, Result<usize, IconvStop>) {
            if !self.identity {
                return self.convert_with_iconv(input, output);
            }
            // UTF-8 is stateless, so glibc continuing after the copied prefix answers exactly
            // as one call over the whole input would. glibc is the one to judge what follows the
            // prefix, because it accepts more than strict UTF-8 (code points past U+10FFFF and
            // five-byte forms) and reports an invalid sequence cut off by the end as incomplete.
            let valid = match std::str::from_utf8(input) {
                Ok(_) => input.len(),
                Err(error) => error.valid_up_to(),
            };
            let mut end = valid.min(output.len());
            if end < valid {
                while end > 0 && input[end] & 0xC0 == 0x80 {
                    end -= 1;
                }
            }
            output[..end].copy_from_slice(&input[..end]);
            *input = &input[end..];
            if input.is_empty() {
                return (end, Ok(0));
            }
            if end < valid {
                return (end, Err(IconvStop::OutputFull));
            }
            let (written, outcome) = self.convert_with_iconv(input, &mut output[end..]);
            (end + written, outcome)
        }

        fn convert_with_iconv(
            &mut self,
            input: &mut &[u8],
            output: &mut [u8],
        ) -> (usize, Result<usize, IconvStop>) {
            let mut input_pointer = input.as_ptr() as *mut c_char;
            let mut input_left = input.len();
            let mut output_pointer = output.as_mut_ptr() as *mut c_char;
            let mut output_left = output.len();
            // SAFETY: the pointers and lengths describe `input` and `output`, which outlive
            // the call; iconv only reads the input.
            let status = unsafe {
                iconv(
                    self.descriptor,
                    &mut input_pointer,
                    &mut input_left,
                    &mut output_pointer,
                    &mut output_left,
                )
            };
            let error = io::Error::last_os_error().raw_os_error();
            *input = &input[input.len() - input_left..];
            let written = output.len() - output_left;
            if status != usize::MAX {
                return (written, Ok(status));
            }
            let stop = match error {
                Some(libc::E2BIG) => IconvStop::OutputFull,
                Some(libc::EINVAL) => IconvStop::Incomplete,
                _ => IconvStop::Invalid,
            };
            (written, Err(stop))
        }

        /// Writes the sequence a stateful target needs to return to its initial state, and
        /// resets the descriptor.
        pub fn finish(&mut self, output: &mut [u8]) -> (usize, Result<(), IconvStop>) {
            let mut output_pointer = output.as_mut_ptr() as *mut c_char;
            let mut output_left = output.len();
            // SAFETY: a null input asks for the final shift sequence; the output pointer and
            // length describe `output`.
            let status = unsafe {
                iconv(
                    self.descriptor,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &mut output_pointer,
                    &mut output_left,
                )
            };
            let written = output.len() - output_left;
            if status == usize::MAX {
                (written, Err(IconvStop::OutputFull))
            } else {
                (written, Ok(()))
            }
        }

        /// Returns the descriptor to its initial shift state without writing anything.
        pub fn reset(&mut self) {
            // SAFETY: a null input and output reset the descriptor's shift state.
            unsafe {
                iconv(
                    self.descriptor,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                );
            }
        }
    }

    impl Drop for Iconv {
        fn drop(&mut self) {
            // SAFETY: the descriptor came from a successful iconv_open and is closed once.
            unsafe {
                iconv_close(self.descriptor);
            }
        }
    }
}

#[cfg(windows)]
mod imp {
    pub use super::PortableIconv as Iconv;
    use {
        super::{
            CpuTimes, FileOwner, GlobMatches, SocketHandle, SystemName, WindowsAttributes,
            r_user_directory, windows_access, windows_executable,
        },
        std::{
            ffi::{CStr, c_void},
            fs::Metadata,
            io,
            os::windows::{
                ffi::{OsStrExt, OsStringExt},
                fs::{MetadataExt, OpenOptionsExt},
            },
            path::Path,
        },
        windows_sys::Win32::{
            Foundation::{CloseHandle, FILETIME, GetLastError, HMODULE, STILL_ACTIVE},
            Storage::FileSystem::{
                FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_READONLY, FILE_FLAG_BACKUP_SEMANTICS,
                FILE_WRITE_ATTRIBUTES,
            },
            System::{
                Com::CoTaskMemFree,
                Diagnostics::Debug::{
                    FORMAT_MESSAGE_FROM_SYSTEM, FORMAT_MESSAGE_IGNORE_INSERTS, FormatMessageW,
                },
                LibraryLoader::{
                    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
                    GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW,
                    GetModuleHandleExW, GetModuleHandleW, GetProcAddress,
                    LOAD_WITH_ALTERED_SEARCH_PATH, LoadLibraryExW,
                },
                Threading::{
                    GetCurrentProcess, GetExitCodeProcess, GetProcessTimes, OpenProcess,
                    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, TerminateProcess,
                },
            },
            UI::Shell::{FOLDERID_Documents, KF_FLAG_CREATE, SHGetKnownFolderPath},
        },
    };

    unsafe extern "C" {
        /// The C runtime's per-thread `errno`.
        fn _errno() -> *mut i32;
    }

    pub fn stream_handle(stream: &std::net::TcpStream) -> SocketHandle {
        std::os::windows::io::AsRawSocket::as_raw_socket(stream)
    }

    pub fn listener_handle(listener: &std::net::TcpListener) -> SocketHandle {
        std::os::windows::io::AsRawSocket::as_raw_socket(listener)
    }

    pub fn poll_sockets(
        sockets: &[(SocketHandle, bool)],
        timeout_milliseconds: i32,
    ) -> io::Result<Vec<bool>> {
        use windows_sys::Win32::Networking::WinSock::{
            POLLRDNORM, POLLWRNORM, WSAGetLastError, WSAPOLLFD, WSAPoll,
        };
        // WSAPoll rejects an empty set, where poll(2) would only wait.
        if sockets.is_empty() {
            return Ok(Vec::new());
        }
        let mut descriptors: Vec<WSAPOLLFD> = sockets
            .iter()
            .map(|&(socket, write)| WSAPOLLFD {
                fd: socket as usize,
                events: if write { POLLWRNORM } else { POLLRDNORM },
                revents: 0,
            })
            .collect();
        // SAFETY: the array holds `descriptors.len()` initialized entries.
        let status = unsafe {
            WSAPoll(
                descriptors.as_mut_ptr(),
                descriptors.len() as u32,
                timeout_milliseconds,
            )
        };
        if status < 0 {
            // SAFETY: reads the calling thread's last Winsock error.
            return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
        }
        Ok(descriptors
            .iter()
            .map(|descriptor| descriptor.revents != 0)
            .collect())
    }

    pub fn cpu_times() -> CpuTimes {
        let seconds = |time: FILETIME| {
            ((u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)) as f64 / 1e7
        };
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut creation, mut exit, mut kernel, mut user) = (zero, zero, zero, zero);
        // SAFETY: the pseudo handle of the current process needs no closing, and each out
        // parameter is a valid FILETIME.
        unsafe {
            GetProcessTimes(
                GetCurrentProcess(),
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            );
        }
        CpuTimes {
            user: seconds(user),
            system: seconds(kernel),
            children: None,
        }
    }

    /// The mode GNU R reports on Windows: read and write for everyone unless the file is
    /// read-only, plus execute for directories and executables.
    pub fn file_owner(_metadata: &Metadata) -> Option<FileOwner> {
        None
    }

    /// The file's creation time, which the C runtime's `stat` reports in this place.
    pub fn status_change_time(metadata: &Metadata) -> f64 {
        metadata
            .created()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(f64::NAN, |duration| duration.as_secs_f64())
    }

    pub fn file_mode(path: &Path, metadata: &Metadata) -> u32 {
        let mut mode = if metadata.permissions().readonly() {
            0o444
        } else {
            0o666
        };
        if metadata.is_dir() || windows_executable(&path.to_string_lossy()) {
            mode |= 0o111;
        }
        mode
    }

    /// Windows keeps only a read-only flag, which the owner's write bit sets.
    pub fn set_file_mode(path: &Path, mode: u32) -> io::Result<()> {
        let mut permissions = std::fs::metadata(path)?.permissions();
        permissions.set_readonly(mode & 0o200 == 0);
        std::fs::set_permissions(path, permissions)
    }

    pub fn symlink(from: &Path, to: &Path) -> io::Result<()> {
        if from.is_dir() {
            std::os::windows::fs::symlink_dir(from, to)
        } else {
            std::os::windows::fs::symlink_file(from, to)
        }
    }

    /// Creates a fresh directory from `template`, a path ending in `XXXXXX`, by replacing those
    /// characters until the name is unused, as `mkdtemp(3)` does where it exists.
    pub fn make_temp_dir(template: &str) -> io::Result<String> {
        use std::hash::{BuildHasher, RandomState};
        const LETTERS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
        let stem = template
            .strip_suffix("XXXXXX")
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no XXXXXX suffix"))?;
        let random = RandomState::new();
        for attempt in 0u32..100 {
            let mut bits = random.hash_one(attempt);
            let suffix: String = (0..6)
                .map(|_| {
                    let letter = LETTERS[(bits % LETTERS.len() as u64) as usize];
                    bits /= LETTERS.len() as u64;
                    char::from(letter)
                })
                .collect();
            let path = format!("{stem}{suffix}");
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(path),
                Err(failure) if failure.kind() == io::ErrorKind::AlreadyExists => {}
                Err(failure) => return Err(failure),
            }
        }
        Err(io::Error::from(io::ErrorKind::AlreadyExists))
    }

    /// Whether this process may create files in the directory `path`. Windows keeps only a
    /// read-only flag, as in [`file_mode`].
    pub fn writable_directory(path: &Path) -> bool {
        std::fs::metadata(path)
            .is_ok_and(|metadata| metadata.is_dir() && !metadata.permissions().readonly())
    }

    /// Whether `path` is a directory, creating it when nothing is there. Windows has no POSIX
    /// owner or mode to check.
    pub fn ensure_private_dir(path: &Path) -> bool {
        match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata.is_dir(),
            Err(_) => std::fs::create_dir(path).is_ok(),
        }
    }

    pub fn system_name() -> SystemName {
        let user = std::env::var("USERNAME").unwrap_or_else(|_| "unknown".into());
        let machine = match std::env::consts::ARCH {
            "x86_64" => "x86-64",
            other => other,
        };
        SystemName {
            sysname: "Windows".into(),
            release: "10 x64".into(),
            version: String::new(),
            nodename: std::env::var("COMPUTERNAME").unwrap_or_default(),
            machine: machine.into(),
            login: user.clone(),
            effective_user: user.clone(),
            user,
        }
    }

    /// Expands each pattern with the `glob` crate, writing forward slashes as GNU R does on
    /// Windows. With `no_check`, a pattern that matches nothing stands for itself.
    pub fn glob(patterns: &[String], mark: bool, no_check: bool) -> Option<GlobMatches> {
        let mut paths = Vec::new();
        let mut read_error = false;
        for pattern in patterns {
            let Ok(entries) = glob::glob(pattern) else {
                if no_check {
                    paths.push(pattern.clone());
                }
                continue;
            };
            let found = paths.len();
            for entry in entries {
                match entry {
                    Ok(path) => {
                        let mut text = path.to_string_lossy().replace('\\', "/");
                        if mark && path.is_dir() && !text.ends_with('/') {
                            text.push('/');
                        }
                        paths.push(text);
                    }
                    Err(_) => read_error = true,
                }
            }
            if no_check && paths.len() == found {
                paths.push(pattern.clone());
            }
        }
        Some(GlobMatches { paths, read_error })
    }

    /// `file.access` for one expanded path, by GNU R's Windows rule ([`windows_access`]).
    pub fn file_access(path: &Path, mode: i32) -> bool {
        // The link's own attributes, as `GetFileAttributesW` reports them.
        let attributes = std::fs::symlink_metadata(path).ok().map(|metadata| {
            let attributes = metadata.file_attributes();
            WindowsAttributes {
                directory: attributes & FILE_ATTRIBUTE_DIRECTORY != 0,
                read_only: attributes & FILE_ATTRIBUTE_READONLY != 0,
            }
        });
        windows_access(&path.to_string_lossy(), attributes, mode)
    }

    /// The directory GNU R's front end sets `R_USER` to, by its `getRUser` ([`r_user_directory`]).
    pub fn r_user() -> Option<String> {
        r_user_directory(
            |name| std::env::var(name).ok(),
            documents_folder,
            || {
                std::env::current_dir()
                    .ok()
                    .map(|directory| directory.to_string_lossy().into_owned())
            },
        )
    }

    /// The user's Documents folder, created if missing, as the shell names it.
    fn documents_folder() -> Option<String> {
        let mut path = std::ptr::null_mut();
        // SAFETY: the shell writes a string it allocated, which is freed after it is copied,
        // also when the call fails.
        unsafe {
            let status = SHGetKnownFolderPath(
                &FOLDERID_Documents,
                KF_FLAG_CREATE as u32,
                std::ptr::null_mut(),
                &mut path,
            );
            let folder = (status == 0 && !path.is_null()).then(|| {
                let length = (0..).take_while(|&index| *path.add(index) != 0).count();
                std::ffi::OsString::from_wide(std::slice::from_raw_parts(path, length))
                    .to_string_lossy()
                    .into_owned()
            });
            CoTaskMemFree(path as *const c_void);
            folder
        }
    }

    /// The current user's profile directory; another user's home is not known.
    pub fn home_directory(user: Option<&[u8]>) -> Option<Vec<u8>> {
        match user {
            Some(_) => None,
            None => std::env::var("USERPROFILE")
                .ok()
                .map(|home| home.replace('\\', "/").into_bytes()),
        }
    }

    /// A Windows program's name is part of its command line.
    pub fn program_name(_command: &mut std::process::Command, _name: &str) {}

    /// Only the Unix form of `system()` starts a process group.
    pub fn own_process_group(_command: &mut std::process::Command) {}

    pub fn exit_status(status: std::process::ExitStatus) -> i32 {
        status.code().unwrap_or(127)
    }

    /// Windows has no signals between processes: signal 0 asks whether the process is alive,
    /// and any other signal terminates it, as GNU R's `pskill` does there.
    pub fn kill(pid: i32, signal: i32) -> bool {
        let access = if signal == 0 {
            PROCESS_QUERY_LIMITED_INFORMATION
        } else {
            PROCESS_TERMINATE
        };
        // SAFETY: the handle is checked before use and closed once.
        unsafe {
            let process = OpenProcess(access, 0, pid as u32);
            if process.is_null() {
                return false;
            }
            let succeeded = if signal == 0 {
                // An exited process still answers while any handle to it is open, so only
                // STILL_ACTIVE means alive.
                let mut code = 0;
                GetExitCodeProcess(process, &mut code) != 0 && code == STILL_ACTIVE as u32
            } else {
                TerminateProcess(process, 1) != 0
            };
            CloseHandle(process);
            succeeded
        }
    }

    /// mingw's `signal.h` defines only the C standard's signals, of which tools names SIGINT
    /// and SIGTERM.
    pub fn signal_number(bsd: i32) -> Option<i32> {
        matches!(bsd, 2 | 15).then_some(bsd)
    }

    /// Windows has priority classes rather than niceness, so there is nothing to report.
    pub fn priority(_pid: i32, _value: Option<i32>) -> Option<i32> {
        None
    }

    /// Windows has no umask; GNU R reports 0 there and ignores a new one.
    pub fn umask() -> u32 {
        0
    }

    pub fn set_umask(_mask: u32) -> u32 {
        0
    }

    /// Sets a file's access and modification times, opening it only for attribute writes, as GNU
    /// R does, so a read-only file still takes them; the backup-semantics flag admits directories.
    pub fn set_file_times(path: &Path, time: std::time::SystemTime) -> io::Result<()> {
        let file = std::fs::OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
        file.set_times(
            std::fs::FileTimes::new()
                .set_accessed(time)
                .set_modified(time),
        )
    }

    /// GNU R 4.2 and later run Windows in UTF-8, and so does ry.
    pub fn native_codeset() -> String {
        "UTF-8".to_owned()
    }

    /// The system's ANSI code page, which `l10n_info()` reports as `system.codepage`.
    pub fn system_codepage() -> u32 {
        // SAFETY: GetACP only reads a process-wide setting.
        unsafe { windows_sys::Win32::Globalization::GetACP() }
    }

    pub fn set_errno(code: i32) {
        // SAFETY: `_errno` returns this thread's errno slot.
        unsafe { *_errno() = code }
    }

    /// Opens a DLL. Windows resolves each DLL's imports against the DLLs it names, so
    /// `global` has no counterpart; the DLL's own directory is searched for its dependencies.
    /// That altered search order applies only to a path written with backslashes, and R spells
    /// paths with forward slashes, so they are converted first.
    pub fn open_library(path: &str, _global: bool) -> Result<*mut c_void, String> {
        let wide = wide_string(&path.replace('/', "\\"));
        // SAFETY: `wide` is a NUL-terminated UTF-16 string.
        let handle = unsafe {
            LoadLibraryExW(
                wide.as_ptr(),
                std::ptr::null_mut(),
                LOAD_WITH_ALTERED_SEARCH_PATH,
            )
        };
        if handle.is_null() {
            Err(last_library_error())
        } else {
            Ok(handle)
        }
    }

    /// The executable's module. Windows has no handle that searches every loaded DLL, so a
    /// symbol is looked up in the executable only.
    pub fn process_library() -> *mut c_void {
        // SAFETY: a null name asks for the executable's own module.
        unsafe { GetModuleHandleW(std::ptr::null()) }
    }

    /// The address of `name` in the library, or null.
    ///
    /// # Safety
    ///
    /// `handle` came from `open_library` or `process_library`.
    pub unsafe fn library_symbol(handle: *mut c_void, name: &CStr) -> *mut c_void {
        // SAFETY: the caller passes a live module; `name` is NUL-terminated.
        unsafe {
            GetProcAddress(handle as HMODULE, name.as_ptr().cast())
                .map_or(std::ptr::null_mut(), |symbol| symbol as *mut c_void)
        }
    }

    /// The file of the DLL that holds `address`.
    pub fn library_path(address: *const c_void) -> Option<String> {
        let mut module: HMODULE = std::ptr::null_mut();
        // SAFETY: the flags make `address` an address inside the module and leave its
        // reference count alone; the buffer length is passed with it.
        unsafe {
            if GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS
                    | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                address.cast(),
                &mut module,
            ) == 0
            {
                return None;
            }
            let mut buffer = vec![0u16; 32768];
            let length = GetModuleFileNameW(module, buffer.as_mut_ptr(), buffer.len() as u32);
            if length == 0 {
                return None;
            }
            buffer.truncate(length as usize);
            Some(
                std::ffi::OsString::from_wide(&buffer)
                    .to_string_lossy()
                    .into_owned(),
            )
        }
    }

    /// The system's message for the last failed call, as GNU R words a `LoadLibrary` failure.
    pub fn last_library_error() -> String {
        // SAFETY: GetLastError only reads the thread's last error code.
        library_error_message(unsafe { GetLastError() })
    }

    /// The system's message for a `LoadLibrary` error code, as GNU R words it.
    pub fn library_error_message(code: u32) -> String {
        // SAFETY: FormatMessageW writes at most the buffer's length.
        unsafe {
            let mut buffer = [0u16; 512];
            let length = FormatMessageW(
                FORMAT_MESSAGE_FROM_SYSTEM | FORMAT_MESSAGE_IGNORE_INSERTS,
                std::ptr::null(),
                code,
                0,
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                std::ptr::null(),
            );
            let message = String::from_utf16_lossy(&buffer[..length as usize]);
            format!("LoadLibrary failure:  {}", message.trim_end())
        }
    }

    fn wide_string(text: &str) -> Vec<u16> {
        std::ffi::OsStr::new(text)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }
}

/// A conversion between character sets written in Rust, for platforms without `iconv(3)`. It
/// converts one character at a time, so it can stop at any character boundary the way `iconv`
/// does when the output is full or the input is bad.
///
/// UTF-8, Latin-1, ASCII, UTF-16 and UTF-32 are converted directly. Other encodings go
/// through `encoding_rs` by their WHATWG label (`CP1252` reads as `windows-1252`); its labels
/// for Latin-1 and ASCII mean windows-1252, which is why those two are handled here first.
#[cfg_attr(unix, allow(dead_code))]
pub struct PortableIconv {
    from: Codec,
    to: Codec,
    decoder: Option<encoding_rs::Decoder>,
    encoder: Option<encoding_rs::Encoder>,
    /// Whether a byte order mark has been read from the input or written to the output.
    input_started: bool,
    output_started: bool,
}

#[derive(Clone, Copy)]
#[cfg_attr(unix, allow(dead_code))]
enum Codec {
    Utf8,
    Latin1,
    Ascii,
    /// `big_endian` is `None` for plain "UTF-16", which reads a byte order mark and writes one.
    Utf16 {
        big_endian: Option<bool>,
    },
    Utf32 {
        big_endian: Option<bool>,
    },
    Other(&'static encoding_rs::Encoding),
}

#[cfg_attr(unix, allow(dead_code))]
impl PortableIconv {
    pub fn open(from: &str, to: &str) -> Option<PortableIconv> {
        let (from, to) = (codec(from)?, codec(to)?);
        let mut converter = PortableIconv {
            from,
            to,
            decoder: None,
            encoder: None,
            input_started: false,
            output_started: false,
        };
        converter.reset();
        Some(converter)
    }

    /// Like the `iconv(3)` wrapper's `convert`. Nothing converts irreversibly here: a
    /// character the target cannot represent stops the conversion as invalid instead.
    pub fn convert(
        &mut self,
        input: &mut &[u8],
        output: &mut [u8],
    ) -> (usize, Result<usize, IconvStop>) {
        let mut written = 0;
        while !input.is_empty() {
            if !self.input_started {
                self.input_started = true;
                if let Some(length) = self.read_byte_order_mark(input) {
                    *input = &input[length..];
                    continue;
                }
            }
            let (character, length) = match self.decode(input) {
                Ok(decoded) => decoded,
                Err(stop) => return (written, Err(stop)),
            };
            let mut encoded = [0u8; 16];
            let mut size = 0;
            if !self.output_started {
                size = self.byte_order_mark(&mut encoded);
            }
            match self.encode(character, &mut encoded[size..]) {
                Some(more) => size += more,
                None => return (written, Err(IconvStop::Invalid)),
            }
            let Some(target) = output.get_mut(written..written + size) else {
                return (written, Err(IconvStop::OutputFull));
            };
            target.copy_from_slice(&encoded[..size]);
            written += size;
            self.output_started = true;
            *input = &input[length..];
        }
        (written, Ok(0))
    }

    pub fn finish(&mut self, output: &mut [u8]) -> (usize, Result<(), IconvStop>) {
        let mut written = 0;
        if let Some(encoder) = self.encoder.as_mut() {
            let mut buffer = [0u8; 16];
            let (_, _, size) = encoder.encode_from_utf8_without_replacement("", &mut buffer, true);
            let Some(target) = output.get_mut(..size) else {
                return (0, Err(IconvStop::OutputFull));
            };
            target.copy_from_slice(&buffer[..size]);
            written = size;
        }
        self.reset();
        (written, Ok(()))
    }

    pub fn reset(&mut self) {
        self.decoder = match self.from {
            Codec::Other(encoding) => Some(encoding.new_decoder_without_bom_handling()),
            _ => None,
        };
        self.encoder = match self.to {
            Codec::Other(encoding) => Some(encoding.new_encoder()),
            _ => None,
        };
        self.input_started = false;
        self.output_started = false;
    }

    fn read_byte_order_mark(&mut self, input: &[u8]) -> Option<usize> {
        match self.from {
            Codec::Utf16 { big_endian: None } => {
                let big_endian = match input.get(..2)? {
                    [0xFE, 0xFF] => true,
                    [0xFF, 0xFE] => false,
                    _ => {
                        self.from = Codec::Utf16 {
                            big_endian: Some(true),
                        };
                        return None;
                    }
                };
                self.from = Codec::Utf16 {
                    big_endian: Some(big_endian),
                };
                Some(2)
            }
            Codec::Utf32 { big_endian: None } => {
                let big_endian = match input.get(..4)? {
                    [0, 0, 0xFE, 0xFF] => true,
                    [0xFF, 0xFE, 0, 0] => false,
                    _ => {
                        self.from = Codec::Utf32 {
                            big_endian: Some(true),
                        };
                        return None;
                    }
                };
                self.from = Codec::Utf32 {
                    big_endian: Some(big_endian),
                };
                Some(4)
            }
            _ => None,
        }
    }

    /// Plain "UTF-16" and "UTF-32" output starts with a little-endian byte order mark, as
    /// glibc and GNU libiconv write on little-endian machines.
    fn byte_order_mark(&self, buffer: &mut [u8]) -> usize {
        match self.to {
            Codec::Utf16 { big_endian: None } => {
                buffer[..2].copy_from_slice(&[0xFF, 0xFE]);
                2
            }
            Codec::Utf32 { big_endian: None } => {
                buffer[..4].copy_from_slice(&[0xFF, 0xFE, 0, 0]);
                4
            }
            _ => 0,
        }
    }

    /// The first character of `input` and how many bytes it takes.
    fn decode(&mut self, input: &[u8]) -> Result<(char, usize), IconvStop> {
        match self.from {
            Codec::Utf8 => {
                let length = match input[0] {
                    0x00..=0x7F => 1,
                    0xC2..=0xDF => 2,
                    0xE0..=0xEF => 3,
                    0xF0..=0xF4 => 4,
                    _ => return Err(IconvStop::Invalid),
                };
                let Some(bytes) = input.get(..length) else {
                    return match std::str::from_utf8(input) {
                        Err(failure) if failure.error_len().is_none() => Err(IconvStop::Incomplete),
                        _ => Err(IconvStop::Invalid),
                    };
                };
                std::str::from_utf8(bytes)
                    .ok()
                    .and_then(|text| text.chars().next())
                    .map(|character| (character, length))
                    .ok_or(IconvStop::Invalid)
            }
            Codec::Latin1 => Ok((char::from(input[0]), 1)),
            Codec::Ascii if input[0] < 0x80 => Ok((char::from(input[0]), 1)),
            Codec::Ascii => Err(IconvStop::Invalid),
            Codec::Utf16 { big_endian } => {
                let big_endian = big_endian.unwrap_or(true);
                let unit = |bytes: &[u8]| -> Option<u32> {
                    let pair = [*bytes.first()?, *bytes.get(1)?];
                    Some(u32::from(if big_endian {
                        u16::from_be_bytes(pair)
                    } else {
                        u16::from_le_bytes(pair)
                    }))
                };
                let first = unit(input).ok_or(IconvStop::Incomplete)?;
                match first {
                    0xD800..=0xDBFF => {
                        let second = unit(&input[2..]).ok_or(IconvStop::Incomplete)?;
                        if !(0xDC00..=0xDFFF).contains(&second) {
                            return Err(IconvStop::Invalid);
                        }
                        let code = 0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00);
                        char::from_u32(code)
                            .map(|character| (character, 4))
                            .ok_or(IconvStop::Invalid)
                    }
                    0xDC00..=0xDFFF => Err(IconvStop::Invalid),
                    code => char::from_u32(code)
                        .map(|character| (character, 2))
                        .ok_or(IconvStop::Invalid),
                }
            }
            Codec::Utf32 { big_endian } => {
                let Some(bytes) = input.get(..4) else {
                    return Err(IconvStop::Incomplete);
                };
                let bytes = [bytes[0], bytes[1], bytes[2], bytes[3]];
                let code = if big_endian.unwrap_or(true) {
                    u32::from_be_bytes(bytes)
                } else {
                    u32::from_le_bytes(bytes)
                };
                char::from_u32(code)
                    .map(|character| (character, 4))
                    .ok_or(IconvStop::Invalid)
            }
            Codec::Other(_) => {
                let decoder = self.decoder.as_mut().ok_or(IconvStop::Invalid)?;
                // Feeding one byte at a time finds where the first character ends.
                let mut buffer = [0u8; 16];
                for length in 1..=input.len().min(8) {
                    let (result, _, written) = decoder.decode_to_utf8_without_replacement(
                        &input[length - 1..length],
                        &mut buffer,
                        false,
                    );
                    if let encoding_rs::DecoderResult::Malformed(..) = result {
                        if let Codec::Other(encoding) = self.from {
                            self.decoder = Some(encoding.new_decoder_without_bom_handling());
                        }
                        return Err(IconvStop::Invalid);
                    }
                    if written > 0 {
                        return std::str::from_utf8(&buffer[..written])
                            .ok()
                            .and_then(|text| text.chars().next())
                            .map(|character| (character, length))
                            .ok_or(IconvStop::Invalid);
                    }
                }
                if let Codec::Other(encoding) = self.from {
                    self.decoder = Some(encoding.new_decoder_without_bom_handling());
                }
                Err(IconvStop::Incomplete)
            }
        }
    }

    /// Writes `character` into `buffer`; `None` when the target cannot represent it.
    fn encode(&mut self, character: char, buffer: &mut [u8]) -> Option<usize> {
        let code = u32::from(character);
        match self.to {
            Codec::Utf8 => Some(character.encode_utf8(buffer).len()),
            Codec::Latin1 => {
                *buffer.first_mut()? = u8::try_from(code).ok()?;
                Some(1)
            }
            Codec::Ascii => {
                *buffer.first_mut()? = u8::try_from(code).ok().filter(|byte| *byte < 0x80)?;
                Some(1)
            }
            Codec::Utf16 { big_endian } => {
                let big_endian = big_endian.unwrap_or(false);
                let mut units = [0u16; 2];
                let mut size = 0;
                for unit in character.encode_utf16(&mut units).iter() {
                    let bytes = if big_endian {
                        unit.to_be_bytes()
                    } else {
                        unit.to_le_bytes()
                    };
                    buffer.get_mut(size..size + 2)?.copy_from_slice(&bytes);
                    size += 2;
                }
                Some(size)
            }
            Codec::Utf32 { big_endian } => {
                let bytes = if big_endian.unwrap_or(false) {
                    code.to_be_bytes()
                } else {
                    code.to_le_bytes()
                };
                buffer.get_mut(..4)?.copy_from_slice(&bytes);
                Some(4)
            }
            Codec::Other(_) => {
                let encoder = self.encoder.as_mut()?;
                let mut text = [0u8; 4];
                let (result, _, written) = encoder.encode_from_utf8_without_replacement(
                    character.encode_utf8(&mut text),
                    buffer,
                    false,
                );
                match result {
                    encoding_rs::EncoderResult::InputEmpty => Some(written),
                    _ => None,
                }
            }
        }
    }
}

/// The codec an `iconv` encoding name stands for, ignoring case and a `//TRANSLIT` or
/// `//IGNORE` suffix.
#[cfg_attr(unix, allow(dead_code))]
fn codec(name: &str) -> Option<Codec> {
    let base = name.split("//").next().unwrap_or(name).to_ascii_uppercase();
    Some(match base.as_str() {
        "" | "UTF-8" | "UTF8" => Codec::Utf8,
        "LATIN1" | "LATIN-1" | "ISO-8859-1" | "ISO8859-1" | "ISO_8859-1" | "L1" | "CP819" => {
            Codec::Latin1
        }
        "ASCII" | "US-ASCII" | "ANSI_X3.4-1968" | "646" => Codec::Ascii,
        "UTF-16" | "UTF16" | "UCS-2" => Codec::Utf16 { big_endian: None },
        "UTF-16BE" | "UTF16BE" | "UCS-2BE" => Codec::Utf16 {
            big_endian: Some(true),
        },
        "UTF-16LE" | "UTF16LE" | "UCS-2LE" => Codec::Utf16 {
            big_endian: Some(false),
        },
        "UTF-32" | "UTF32" | "UCS-4" => Codec::Utf32 { big_endian: None },
        "UTF-32BE" | "UTF32BE" | "UCS-4BE" => Codec::Utf32 {
            big_endian: Some(true),
        },
        "UTF-32LE" | "UTF32LE" | "UCS-4LE" => Codec::Utf32 {
            big_endian: Some(false),
        },
        other => {
            let label = match other.strip_prefix("CP") {
                Some(number) if number.bytes().all(|byte| byte.is_ascii_digit()) => {
                    format!("windows-{number}")
                }
                _ => other.to_string(),
            };
            let encoding = encoding_rs::Encoding::for_label(label.as_bytes())?;
            if encoding == encoding_rs::UTF_16LE || encoding == encoding_rs::UTF_16BE {
                return None;
            }
            Codec::Other(encoding)
        }
    })
}

/// Converts all of `input`, growing the output as needed. `Err` carries the stop and the
/// output so far, with `input` advanced to the offending bytes.
pub fn convert_all(
    converter: &mut Iconv,
    input: &mut &[u8],
    output: &mut Vec<u8>,
) -> Result<(), IconvStop> {
    let mut buffer = vec![0u8; input.len() * 4 + 16];
    loop {
        let (written, outcome) = converter.convert(input, &mut buffer);
        output.extend_from_slice(&buffer[..written]);
        match outcome {
            Ok(_) => return Ok(()),
            Err(IconvStop::OutputFull) => continue,
            Err(stop) => return Err(stop),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        IconvStop, PortableIconv, WindowsAttributes, r_user_directory, windows_access,
        windows_executable,
    };

    fn convert(from: &str, to: &str, input: &[u8]) -> (Vec<u8>, Result<usize, IconvStop>) {
        let mut converter = PortableIconv::open(from, to).expect("known encodings");
        let mut rest = input;
        let mut output = vec![0u8; 64];
        let (written, outcome) = converter.convert(&mut rest, &mut output);
        output.truncate(written);
        (output, outcome)
    }

    #[test]
    fn converts_between_unicode_forms_and_latin1() {
        assert_eq!(
            convert("UTF-8", "latin1", "café".as_bytes()),
            (b"caf\xe9".to_vec(), Ok(0))
        );
        assert_eq!(
            convert("latin1", "UTF-8", b"caf\xe9"),
            ("café".as_bytes().to_vec(), Ok(0))
        );
        assert_eq!(
            convert("UTF-8", "UTF-16LE", "a€".as_bytes()),
            (vec![b'a', 0, 0xAC, 0x20], Ok(0))
        );
        assert_eq!(
            convert("UTF-16", "UTF-8", &[0xFF, 0xFE, b'h', 0, b'i', 0]),
            (b"hi".to_vec(), Ok(0))
        );
        assert_eq!(
            convert("UTF-8", "UTF-32BE", "😀".as_bytes()),
            (vec![0, 1, 0xF6, 0x00], Ok(0))
        );
        assert_eq!(
            convert("UTF-8", "CP1252", "€".as_bytes()),
            (vec![0x80], Ok(0))
        );
        assert_eq!(
            convert("windows-1252", "UTF-8", &[0x80]),
            ("€".as_bytes().to_vec(), Ok(0))
        );
    }

    #[test]
    fn stops_where_iconv_would() {
        assert_eq!(
            convert("UTF-8", "ASCII", "aé".as_bytes()),
            (b"a".to_vec(), Err(IconvStop::Invalid))
        );
        assert_eq!(
            convert("UTF-8", "latin1", b"a\xff"),
            (b"a".to_vec(), Err(IconvStop::Invalid))
        );
        assert_eq!(
            convert("UTF-8", "latin1", b"a\xc3"),
            (b"a".to_vec(), Err(IconvStop::Incomplete))
        );
        let mut converter = PortableIconv::open("UTF-8", "UTF-16LE").expect("known encodings");
        let mut rest = "ab".as_bytes();
        let mut output = [0u8; 3];
        assert_eq!(
            converter.convert(&mut rest, &mut output),
            (2, Err(IconvStop::OutputFull))
        );
        assert_eq!(rest, b"b");
        assert!(PortableIconv::open("UTF-8", "no-such-encoding").is_none());
    }

    /// UTF-8 to UTF-8 copies the strictly valid prefix itself, so it must answer exactly as
    /// glibc's own conversion: the same stop, input used, bytes written and output, including on
    /// the forms glibc accepts beyond strict UTF-8 and on a full output buffer.
    #[cfg(target_os = "linux")]
    #[test]
    fn utf8_identity_matches_glibc() {
        use {
            super::imp::Iconv,
            syntax::testing::{SplitMix64, for_each_seed},
        };
        let pieces: [&[u8]; 28] = [
            b"a",
            b"xyz\n",
            "\u{e9}".as_bytes(),
            "\u{20ac}".as_bytes(),
            "\u{1d11e}".as_bytes(),
            "\u{fffe}".as_bytes(),
            "\u{feff}".as_bytes(),
            b"\0",
            b"\x80",
            b"\xc0\x80",
            b"\xc1\xbf",
            b"\xc2",
            b"\xe0",
            b"\xe0\x80",
            b"\xe0\xa0",
            b"\xed\xa0\x80",
            b"\xed\x9f\xbf",
            b"\xf0",
            b"\xf0\x80",
            b"\xf0\x90",
            b"\xf0\x90\x80",
            b"\xf4\x90\x80\x80",
            b"\xf4\x8f\xbf\xbf",
            b"\xf5\x80\x80\x80",
            b"\xf8\x88\x80\x80\x80",
            b"\xfe",
            b"\xff",
            b"\xe2\x82",
        ];
        let mut fast = Iconv::open("UTF-8", "utf8").expect("glibc converts UTF-8");
        assert!(Iconv::open("utf-8", "Utf8").is_some_and(|converter| converter.identity));
        // "" is glibc's name for the locale's codeset, which callers resolve before this point.
        assert!(Iconv::open("", "").is_some_and(|converter| !converter.identity));
        let mut glibc = Iconv::open("UTF-8", "UTF-8").expect("glibc converts UTF-8");
        glibc.identity = false;
        for_each_seed(20_000, |seed| {
            let mut rng = SplitMix64(seed);
            let mut input = Vec::new();
            for _ in 0..rng.below(9) {
                input.extend_from_slice(pieces[rng.below(pieces.len())]);
            }
            let capacity = rng.below(input.len() + 4);
            let run = |converter: &mut Iconv| {
                let mut rest = &input[..];
                let mut output = vec![0u8; capacity];
                let (written, outcome) = converter.convert(&mut rest, &mut output);
                output.truncate(written);
                (input.len() - rest.len(), output, outcome)
            };
            assert_eq!(
                run(&mut fast),
                run(&mut glibc),
                "input {input:02x?}, capacity {capacity}"
            );
        });
    }

    #[test]
    fn windows_executables_are_named_by_the_text_after_the_last_dot() {
        for path in [
            "C:/R/bin/R.exe",
            "run.CMD",
            "setup.Bat",
            "C:\\tools\\x.com",
            ".exe",
        ] {
            assert!(windows_executable(path), "{path}");
        }
        for path in [
            "C:/R/library/base",
            "notes.txt",
            "R.exe.bak",
            "C:/a.exe/file",
            "exe",
        ] {
            assert!(!windows_executable(path), "{path}");
        }
    }

    #[test]
    fn windows_file_access_treats_a_directory_as_executable() {
        let directory = Some(WindowsAttributes {
            directory: true,
            read_only: true,
        });
        let file = Some(WindowsAttributes {
            directory: false,
            read_only: false,
        });
        let read_only_file = Some(WindowsAttributes {
            directory: false,
            read_only: true,
        });
        for mode in 0..=7 {
            assert!(windows_access("C:/R/library/base", directory, mode));
            assert!(!windows_access("C:/missing", None, mode));
            assert!(windows_access("C:/R/bin/R.exe", file, mode));
        }
        assert!(windows_access("data.csv", file, 6));
        assert!(!windows_access("data.csv", file, 1));
        assert!(!windows_access("data.csv", file, 5));
        assert!(windows_access("data.csv", read_only_file, 4));
        assert!(!windows_access("data.csv", read_only_file, 2));
        assert!(!windows_access("tool.cmd", read_only_file, 3));
        assert!(windows_access("tool.cmd", read_only_file, 5));
    }

    #[test]
    fn the_r_user_directory_follows_gnu_r_search_order() {
        let resolve = |variables: &[(&str, &str)], documents: Option<&str>| {
            r_user_directory(
                |name| {
                    variables
                        .iter()
                        .find(|(variable, _)| *variable == name)
                        .map(|(_, value)| (*value).to_owned())
                },
                || documents.map(str::to_owned),
                || Some("C:\\work".to_owned()),
            )
        };
        let documents = Some("C:\\Users\\u\\Documents");
        assert_eq!(
            resolve(&[("R_USER", "D:/r"), ("HOME", "E:/h")], documents).as_deref(),
            Some("D:/r")
        );
        assert_eq!(
            resolve(&[("HOME", "E:/h/")], documents).as_deref(),
            Some("E:/h")
        );
        assert_eq!(
            resolve(
                &[("HOMEDRIVE", "C:"), ("HOMEPATH", "\\Users\\u")],
                documents
            )
            .as_deref(),
            documents
        );
        assert_eq!(
            resolve(&[("HOMEDRIVE", "C:"), ("HOMEPATH", "\\Users\\u\\")], None).as_deref(),
            Some("C:\\Users\\u")
        );
        assert_eq!(
            resolve(&[("HOMEDRIVE", "C:")], None).as_deref(),
            Some("C:\\work")
        );
        assert_eq!(resolve(&[("R_USER", "")], documents).as_deref(), Some(""));
        assert_eq!(resolve(&[("HOME", "C:\\")], None).as_deref(), Some("C:\\"));
        assert_eq!(
            resolve(&[("HOME", "C:\\\\")], None).as_deref(),
            Some("C:\\")
        );
        assert_eq!(resolve(&[("HOME", "//")], None).as_deref(), Some("/"));
    }

    #[cfg(windows)]
    #[test]
    fn file_access_on_windows_answers_the_execute_bit() {
        let directory = std::env::temp_dir().join(format!("ry-access-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a temporary directory");
        let text = directory.join("notes.txt");
        let script = directory.join("run.cmd");
        std::fs::write(&text, "").expect("a text file");
        std::fs::write(&script, "").expect("a script");
        assert!(super::file_access(&directory, 1));
        assert!(super::file_access(&directory, 7));
        assert!(super::file_access(&text, 6));
        assert!(!super::file_access(&text, 1));
        assert!(super::file_access(&script, 5));
        assert!(!super::file_access(&directory.join("missing"), 0));
        std::fs::remove_dir_all(&directory).expect("the temporary directory is removed");
    }

    #[cfg(windows)]
    #[test]
    fn the_r_user_directory_exists_on_windows() {
        let directory = super::r_user().expect("a user directory");
        assert!(!directory.is_empty());
    }
}
