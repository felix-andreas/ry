//! Connections: R's streams, as the C API exposes them through `struct Rconn` and as base R's
//! `file()`, `readLines()`, `writeBin()`, `sink()` and friends use them.
//!
//! A connection lives in a slot of a fixed table of [`NCONNECTIONS`], as in GNU R: slots 0, 1
//! and 2 are stdin, stdout and stderr, and the R-level connection object is an integer vector
//! holding the slot number, classed `c(<class>, "connection")`. Every connection but the
//! standard three also carries a `conn_id` attribute, an external pointer whose address is a
//! serial number, as in GNU R. The slot number alone names the connection: an R object that
//! outlives its connection reads as invalid until a new connection takes the slot, and then
//! names that one, as in GNU R.
//!
//! Every connection is driven through the method pointers of its `Rconn`, because packages fill
//! them in for custom connections (curl, processx) and call them directly on any connection
//! (vroom). ry's built-in kinds install Rust methods whose state sits behind `private`. Calling
//! a method from Rust goes through the host's native trampoline ([`Hooks::connection_method`])
//! unless the pointer is ry's own method, which then runs directly: package code is never
//! called from a Rust frame, and the common path pays no context switch.
//!
//! [`Hooks::connection_method`]: crate::Hooks

use {
    crate::{
        builtins::{BuiltinDef, Call, internal},
        format::{display_width, encode_string},
        http::{self, FetchError},
        interp,
        platform::{self, Iconv, convert_all},
        unwind::{R, Unwind, error},
        values::{self, nil, scalar_bool, scalar_integer, symbols},
        write_terminal,
    },
    bzip2::{read::MultiBzDecoder, write::BzEncoder},
    flate2::{Compression, GzBuilder, read::MultiGzDecoder, write::GzEncoder},
    heap::{
        object::{NA_INTEGER, NA_LOGICAL, Rcomplex, Sexp, SexpType, gp, is_na_real},
        strings::Encoding,
    },
    lzma_rust2::{CheckType, EncodeMode, LzmaOptions, MfType, XzOptions, XzReader, XzWriter},
    memchr::memchr,
    std::{
        borrow::Cow,
        ffi::{CStr, CString, c_char, c_int, c_void},
        fs::{File, OpenOptions},
        io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
        mem::ManuallyDrop,
        net::{Ipv4Addr, TcpListener, TcpStream, ToSocketAddrs},
        path::PathBuf,
        ptr::null_mut,
        time::Duration,
    },
};

pub const BUILTINS: &[BuiltinDef] = &[
    internal("file", 6, do_file),
    internal("gzfile", 4, |call| unsafe {
        compressed_file(call, Compressed::Gzip)
    }),
    internal("bzfile", 4, |call| unsafe {
        compressed_file(call, Compressed::Bzip2)
    }),
    internal("xzfile", 4, |call| unsafe {
        compressed_file(call, Compressed::Xz)
    }),
    // R 4.5 on.
    internal("zstdfile", 4, |call| unsafe {
        compressed_file(call, Compressed::Zstd)
    }),
    internal("fifo", 4, do_fifo),
    internal("url", 6, do_url),
    internal("pipe", 3, do_pipe),
    internal("rawConnection", 3, do_raw_connection),
    internal("unz", 3, do_unz),
    internal("gzcon", 4, do_gzcon),
    internal("socketConnection", 8, do_socket_connection),
    internal("serverSocket", 1, do_server_socket),
    internal("socketAccept", 6, do_socket_accept),
    internal("sockSelect", 3, do_sock_select),
    internal("socketTimeout", 2, do_socket_timeout),
    internal("rawConnectionValue", 1, |call| unsafe {
        raw_connection_value(call.arg(0))
    }),
    internal("textConnection", 5, do_text_connection),
    internal("textConnectionValue", 1, |call| unsafe {
        text_connection_value(call.arg(0))
    }),
    internal("open", 3, do_open).invisible(),
    internal("close", 2, |call| unsafe { close(call.arg(0)) }).invisible(),
    internal("isOpen", 2, do_is_open),
    internal("isIncomplete", 1, |call| unsafe {
        scalar_bool((*resolve_con(call.arg(0))?.1).incomplete != 0)
    }),
    internal("isSeekable", 1, |call| unsafe {
        scalar_bool((*resolve_con(call.arg(0))?.1).canseek != 0)
    }),
    internal("stdin", 0, |_| unsafe { connection_object(0) }),
    // GNU R's `stdout()` is the connection output currently goes to, so a call inside a `sink`
    // names the sink, while a `stdout()` kept from before writes past it to the console.
    internal("stdout", 0, |_| unsafe {
        connection_object(
            interp()
                .connections
                .sinks
                .last()
                .map_or(1, |sink| sink.slot),
        )
    }),
    internal("stderr", 0, |_| unsafe { connection_object(2) }),
    internal("readLines", 6, do_read_lines),
    internal("readDCF", 3, do_read_dcf),
    internal("writeLines", 4, do_write_lines).invisible(),
    internal("readChar", 3, do_read_char),
    internal("writeChar", 5, do_write_char).keep_visibility(),
    internal("readBin", 6, do_read_bin),
    internal("writeBin", 5, do_write_bin).keep_visibility(),
    internal("seek", 4, do_seek),
    internal("truncate", 1, do_truncate).invisible(),
    internal("flush", 1, do_flush).invisible(),
    internal("summary.connection", 1, |call| unsafe {
        summary(call.arg(0))
    }),
    internal("pushBack", 4, do_push_back).invisible(),
    internal("pushBackLength", 1, |call| unsafe {
        scalar_integer((*resolve_number(call.arg(0))?.1).nPushBack)
    }),
    internal("clearPushBack", 1, |call| unsafe {
        clear_push_back_lines(resolve_con(call.arg(0))?.1);
        Ok(nil())
    })
    .invisible(),
    internal("getConnection", 1, do_get_connection),
    internal("getAllConnections", 0, |_| unsafe { all_connections() }),
    internal("sink", 4, do_sink).invisible(),
    internal("sink.number", 1, do_sink_number),
    internal("readline", 1, do_readline),
    internal("cat", 6, do_cat).invisible(),
];

/// The version of the C interface in `R_ext/Connections.h`.
pub const R_CONNECTIONS_VERSION: c_int = 1;
/// How many connections can exist at once, the three standard ones included.
pub const NCONNECTIONS: usize = 128;

/// `Rboolean` is a C enum, so it has the size of `int`.
pub type Rboolean = c_int;

/// GNU R's `struct Rconn`, member for member.
#[repr(C)]
// The members keep the C names, which packages written against the header use.
#[allow(non_snake_case)]
pub struct Rconn {
    pub class: *mut c_char,
    pub description: *mut c_char,
    pub enc: c_int,
    pub mode: [c_char; 5],
    pub text: Rboolean,
    pub isopen: Rboolean,
    pub incomplete: Rboolean,
    pub canread: Rboolean,
    pub canwrite: Rboolean,
    pub canseek: Rboolean,
    pub blocking: Rboolean,
    pub isGzcon: Rboolean,
    pub open: Option<OpenMethod>,
    pub close: Option<VoidMethod>,
    pub destroy: Option<VoidMethod>,
    /// Takes a `va_list`, whose representation differs between platforms, so Rust never calls
    /// it and keeps it opaque; the host's native code casts it back.
    pub vfprintf: Option<OpaqueMethod>,
    pub fgetc: Option<IntMethod>,
    pub fgetc_internal: Option<IntMethod>,
    pub seek: Option<SeekMethod>,
    pub truncate: Option<VoidMethod>,
    pub fflush: Option<IntMethod>,
    pub read: Option<ReadMethod>,
    pub write: Option<WriteMethod>,
    pub nPushBack: c_int,
    pub posPushBack: c_int,
    pub PushBack: *mut *mut c_char,
    pub save: c_int,
    pub save2: c_int,
    pub encname: [c_char; 101],
    pub inconv: *mut c_void,
    pub outconv: *mut c_void,
    pub iconvbuff: [c_char; 25],
    pub oconvbuff: [c_char; 50],
    pub next: *mut c_char,
    pub init_out: [c_char; 25],
    pub navail: i16,
    pub inavail: i16,
    pub EOF_signalled: Rboolean,
    pub UTF8out: Rboolean,
    pub id: *mut c_void,
    pub ex_ptr: *mut c_void,
    pub private: *mut c_void,
    pub status: c_int,
    pub buff: *mut u8,
    pub buff_len: usize,
    pub buff_stored_len: usize,
    pub buff_pos: usize,
}

pub type Rconnection = *mut Rconn;
pub type OpenMethod = unsafe extern "C" fn(Rconnection) -> Rboolean;
pub type VoidMethod = unsafe extern "C" fn(Rconnection);
pub type OpaqueMethod = unsafe extern "C" fn();
pub type IntMethod = unsafe extern "C" fn(Rconnection) -> c_int;
pub type SeekMethod = unsafe extern "C" fn(Rconnection, f64, c_int, c_int) -> f64;
pub type ReadMethod = unsafe extern "C" fn(*mut c_void, usize, usize, Rconnection) -> usize;
pub type WriteMethod = unsafe extern "C" fn(*const c_void, usize, usize, Rconnection) -> usize;

/// A call of a method a package installed, which the host runs inside a native context so the
/// method's `Rf_error` comes back as an `Err`. Each variant carries the method, its arguments
/// beyond the connection, and where its result goes.
pub enum NativeMethod<'a> {
    Open {
        method: OpenMethod,
        result: &'a mut Rboolean,
    },
    Void(VoidMethod),
    Int {
        method: IntMethod,
        result: &'a mut c_int,
    },
    Seek {
        method: SeekMethod,
        position: f64,
        origin: c_int,
        rw: c_int,
        result: &'a mut f64,
    },
    Read {
        method: ReadMethod,
        buffer: &'a mut [u8],
        result: &'a mut usize,
    },
    Write {
        method: WriteMethod,
        bytes: &'a [u8],
        result: &'a mut usize,
    },
    /// `vfprintf`, given the text already formatted.
    Print {
        method: OpaqueMethod,
        text: &'a CStr,
        result: &'a mut c_int,
    },
}

/// The session's connections and the output diversions `sink` set up.
pub struct Table {
    entries: Vec<Option<Entry>>,
    /// Innermost last.
    sinks: Vec<Sink>,
    /// The connection messages, warnings and errors go to: `stderr` unless
    /// `sink(type = "message")` diverted them. Unlike output, these diversions do not nest.
    message_slot: usize,
    /// The serial number the next connection's `conn_id` gets as its address.
    next_id: usize,
}

struct Entry {
    con: Rconnection,
    /// Whether `private` holds a ry `Device`. A custom connection's `private` is the package's.
    builtin: bool,
    /// Whether the connection has diverted messages. GNU R never finalizes such a connection,
    /// so it stays open after it becomes unreachable.
    pinned: bool,
}

struct Sink {
    slot: usize,
    /// `sink(closeOnExit = TRUE)`: removing the diversion closes and destroys the connection.
    close_on_exit: bool,
    /// The diversion opened the connection, so removing it closes the connection again.
    opened: bool,
    /// Output also still goes to the console.
    split: bool,
}

/// GNU R's limit on nested output diversions.
const MAX_SINKS: usize = 21;

impl Table {
    /// The table with the three standard connections. `vfprintf` is the host's default
    /// `vfprintf` method, which every connection starts with.
    pub(crate) fn new(vfprintf: Option<OpaqueMethod>) -> Table {
        let mut entries: Vec<Option<Entry>> = (0..NCONNECTIONS).map(|_| None).collect();
        for (index, (stream, description, mode)) in [
            (Standard::Input, "stdin", "r"),
            (Standard::Output, "stdout", "w"),
            (Standard::Error, "stderr", "w"),
        ]
        .into_iter()
        .enumerate()
        {
            // SAFETY: allocating a fresh struct touches no R object.
            let con = unsafe {
                let con = allocate_rconn(
                    b"terminal",
                    description.as_bytes(),
                    mode.as_bytes(),
                    &BUILTIN_METHODS,
                    vfprintf,
                );
                (*con).private = Box::into_raw(Box::new(Device::Standard(stream))).cast();
                (*con).isopen = 1;
                (*con).canread = (stream == Standard::Input) as Rboolean;
                (*con).canwrite = (stream != Standard::Input) as Rboolean;
                con
            };
            if let Some(slot) = entries.get_mut(index) {
                *slot = Some(Entry {
                    con,
                    builtin: true,
                    pinned: false,
                });
            }
        }
        Table {
            entries,
            sinks: Vec::new(),
            message_slot: 2,
            next_id: 1,
        }
    }

    /// Marks the variables text output connections write to.
    pub(crate) unsafe fn trace(&self, marker: &mut heap::Marker<'_>) {
        for entry in self.entries.iter().flatten() {
            let (mut con, mut builtin) = (entry.con, entry.builtin);
            while builtin {
                let device = (*con).private as *const Device;
                match device.as_ref() {
                    Some(Device::TextOutput(output)) => {
                        marker.mark(output.lines);
                        if let Some(target) = output.target {
                            marker.mark(target.symbol);
                            marker.mark(target.env);
                        }
                        break;
                    }
                    Some(Device::Gzcon(gzcon)) => {
                        (con, builtin) = (gzcon.inner, gzcon.inner_builtin)
                    }
                    _ => break,
                }
            }
        }
        // A diversion keeps its connection alive, as GNU R preserves the `conn_id` of a sink, so
        // `sink(file(path))` is not closed as unused while output still goes to it.
        for slot in self
            .sinks
            .iter()
            .map(|sink| sink.slot)
            .chain([self.message_slot])
        {
            let id = self
                .entries
                .get(slot)
                .and_then(Option::as_ref)
                .and_then(|entry| Sexp::from_raw((*entry.con).ex_ptr.cast()));
            if let Some(id) = id {
                marker.mark(id);
            }
        }
    }
}

// The interface the rest of the interpreter and the host use.

/// The connection an R object names, after checking it is live. `not_connection` is the message
/// for an object that is not classed as a connection at all.
pub unsafe fn resolve(object: Sexp, not_connection: &str) -> R<(usize, Rconnection)> {
    if !values::inherits(object, "connection") {
        return Err(error(not_connection));
    }
    resolve_number(object)
}

/// The connection numbered by `object`, which need not carry the `connection` class.
unsafe fn resolve_number(object: Sexp) -> R<(usize, Rconnection)> {
    let invalid = || error("invalid connection");
    let slot = match object.kind() {
        SexpType::Integer if object.length() >= 1 => {
            *object.slice::<i32>().first().ok_or_else(invalid)?
        }
        SexpType::Real if object.length() >= 1 => {
            let number = *object.slice::<f64>().first().ok_or_else(invalid)?;
            // `as` turns NaN into 0, which would name stdin.
            if number.fract() != 0.0 || !(0.0..=i32::MAX as f64).contains(&number) {
                return Err(invalid());
            }
            number as i32
        }
        _ => return Err(invalid()),
    };
    let entry = usize::try_from(slot)
        .ok()
        .and_then(entry)
        .ok_or_else(invalid)?;
    // The slot alone names the connection, as in GNU R, which never looks at `conn_id`: an
    // object kept past `close()` names whatever connection takes its slot next, and one read
    // back by `unserialize()`, whose `conn_id` address is null, still names its slot.
    Ok((slot as usize, entry.con))
}

/// Registers a connection a package created with `R_new_custom_connection`.
pub unsafe fn new_custom(description: &[u8], mode: &[u8], class: &[u8]) -> R<(Sexp, Rconnection)> {
    if mode.len() > 4 {
        return Err(error("invalid 'mode' argument"));
    }
    let con = allocate_rconn(
        class,
        description,
        mode,
        &CUSTOM_METHODS,
        default_vfprintf(),
    );
    (*con).blocking = 0;
    let object = register(con, false)?;
    Ok((object, con))
}

/// Reads bytes as `R_ReadConnection` does: straight from the device, past any pushback.
pub unsafe fn read_raw(con: Rconnection, buffer: &mut [u8]) -> R<usize> {
    if (*con).isopen == 0 {
        return Err(error("connection is not open"));
    }
    if (*con).canread == 0 {
        return Err(error("cannot read from this connection"));
    }
    method_read(con, buffer)
}

/// Writes bytes as `R_WriteConnection` does.
pub unsafe fn write_raw(con: Rconnection, bytes: &[u8]) -> R<usize> {
    if (*con).isopen == 0 {
        return Err(error("connection is not open"));
    }
    if (*con).canwrite == 0 {
        return Err(error("cannot write to this connection"));
    }
    method_write(con, bytes)
}

/// How many slots are in use.
pub fn count() -> usize {
    interp().connections.entries.iter().flatten().count()
}

/// Writes standard output: to the console, or to where `sink` diverts it.
/// Writes a message, warning or error where `sink(type = "message")` sends them, flushing so
/// that a file sees each one at once, as GNU R does.
pub unsafe fn write_message(bytes: &[u8]) {
    let slot = interp().connections.message_slot;
    let target = match entry(slot) {
        Some(entry) if slot > 2 && (*entry.con).isopen != 0 => entry.con,
        _ => {
            write_terminal(bytes, true);
            return;
        }
    };
    if let Err(unwind) = method_print(target, bytes).and_then(|()| method_fflush(target)) {
        let message = match unwind {
            Unwind::Error(failure) => failure.message,
            _ => "the message connection could not be written".to_owned(),
        };
        write_terminal(
            format!("Error writing to the message connection: {message}\n").as_bytes(),
            true,
        );
        write_terminal(bytes, true);
    }
}

/// Writes ordinary output to the current sink. As in GNU R's `Rvprintf`, a split sink passes the
/// output on to the sink beneath it, so output reaches every level down to the first unsplit
/// one, or the console.
pub unsafe fn write_output(bytes: &[u8]) {
    let mut level = interp().connections.sinks.len();
    loop {
        let Some(sink) = level
            .checked_sub(1)
            .and_then(|index| interp().connections.sinks.get(index))
        else {
            write_terminal(bytes, false);
            return;
        };
        let (slot, split) = (sink.slot, sink.split);
        if slot == 1 {
            write_terminal(bytes, false);
        } else {
            write_sink(slot, bytes);
        }
        if !split || slot == 1 {
            return;
        }
        level -= 1;
    }
}

unsafe fn write_sink(slot: usize, bytes: &[u8]) {
    // GNU R's `Rvprintf` flushes after every write, so the file a sink writes to can be read
    // before the sink ends.
    let written = match entry(slot) {
        Some(entry) => method_print(entry.con, bytes)
            .and_then(|()| method_fflush(entry.con))
            .map(drop),
        None => Err(error("invalid connection")),
    };
    if let Err(unwind) = written {
        // Output has no caller to report a failed diversion to, so the console shows it.
        let message = match unwind {
            Unwind::Error(failure) => failure.message,
            _ => "the sink connection could not be written".to_owned(),
        };
        write_terminal(
            format!("Error writing to the sink connection: {message}\n").as_bytes(),
            true,
        );
        write_terminal(bytes, false);
    }
}

/// Writes out what every open file connection has buffered, so that a process about to fork
/// does not leave the same bytes in both copies of the buffer.
pub unsafe fn flush_pending_writes() -> R<()> {
    for entry in entries().iter().flatten() {
        if !entry.builtin || (*entry.con).isopen == 0 {
            continue;
        }
        let device = (*entry.con).private as *mut Device;
        if let Some(Device::File(FileDevice {
            stream: Some(Stream::Plain(plain)),
            ..
        })) = device.as_mut()
        {
            flush_writes(plain).map_err(io_error)?;
        }
    }
    Ok(())
}

/// Runs `read` over the unread text of the connection `file`, which advances the position it
/// is given. A closed connection is opened for the call and closed after it, as GNU R's readers
/// do; on an open one, the text `read` left waits for the next reader.
pub unsafe fn with_input<T>(file: Sexp, read: impl FnOnce(&[u8], &mut usize) -> T) -> R<T> {
    let con = resolve_con(file)?.1;
    let was_open = (*con).isopen != 0;
    if !was_open {
        (*con).UTF8out = 1;
    }
    let text = with_open(con, "rt", || {
        if (*con).canread == 0 {
            return Err(error("cannot read from this connection"));
        }
        text_ahead(con)
    })?;
    let mut position = 0;
    let result = read(text.unread(), &mut position);
    if was_open {
        skip_text(con, text, position)?;
    }
    Ok(result)
}

/// The whole text of a file path (decompressed when it is gzip data) or of a connection.
pub unsafe fn read_all_text(file: Sexp) -> R<String> {
    if file.kind() == SexpType::String {
        let path = expand_path(&values::require_str(file, "file")?);
        let bytes = std::fs::read(&path).map_err(|failure| {
            error(format!(
                "cannot open file '{path}': {}",
                os_message(&failure)
            ))
        })?;
        let bytes = decompress(&bytes)
            .map_err(|failure| error(format!("cannot read compressed file '{path}': {failure}")))?;
        return Ok(values::escape_invalid_bytes(&bytes).into_owned());
    }
    let mut text = String::new();
    with_input(file, |input, position| {
        text = values::escape_invalid_bytes(input).into_owned();
        *position = input.len();
    })?;
    Ok(text)
}

/// Every byte left on a connection, as `unserialize` reads them.
pub unsafe fn read_binary(file: Sexp) -> R<Vec<u8>> {
    let con = resolve_con(file)?.1;
    with_open(con, "rb", || {
        if (*con).canread == 0 {
            return Err(error("cannot read from this connection"));
        }
        let mut bytes = Vec::new();
        let mut chunk = vec![0u8; READ_CHUNK];
        loop {
            let count = method_read(con, &mut chunk)?;
            if count == 0 {
                return Ok(bytes);
            }
            bytes.extend_from_slice(chunk.get(..count).unwrap_or_default());
        }
    })
}

/// Runs `body` on a connection open for binary input, opening it for the call if needed, as
/// `unserialize` reads one object.
pub unsafe fn with_binary_input<T>(file: Sexp, body: impl FnOnce(Rconnection) -> R<T>) -> R<T> {
    let con = resolve_con(file)?.1;
    with_open(con, "rb", || {
        if (*con).canread == 0 {
            return Err(error("cannot read from this connection"));
        }
        body(con)
    })
}

/// Writes bytes to a connection opened for binary output, as `serialize` does.
pub unsafe fn write_binary(file: Sexp, bytes: &[u8]) -> R<()> {
    let con = resolve_con(file)?.1;
    with_open(con, "wb", || {
        if (*con).canwrite == 0 {
            return Err(error("cannot write to this connection"));
        }
        write_all(con, bytes)
    })
}

/// Whether a connection object is a text-mode one.
pub unsafe fn is_text_mode(file: Sexp) -> R<bool> {
    let con = resolve_con(file)?.1;
    Ok((*con).text != 0)
}

/// Writes text to a connection the way `cat` and `write.table` do.
pub unsafe fn print(file: Sexp, text: &[u8]) -> R<()> {
    print_pieces(file, text, &[])
}

/// Whether text printed to `file` is converted to another encoding.
pub unsafe fn reencodes(file: Sexp) -> R<bool> {
    let con = resolve_con(file)?.1;
    let builtin = (*con)
        .write
        .is_some_and(|method| is_method(method, builtin_write as WriteMethod));
    Ok(builtin && matches!(device(con)?, Device::File(file) if file.text_encoding.is_some()))
}

/// [`print()`] for text that GNU R prints piece by piece, with the end of each piece in `ends`: a
/// character the connection's encoding cannot hold drops the rest of its own piece only.
pub unsafe fn print_pieces(file: Sexp, text: &[u8], ends: &[usize]) -> R<()> {
    let (slot, con) = resolve_con(file)?;
    // Writing to the current sink is ordinary output, which a split sink also shows.
    if interp()
        .connections
        .sinks
        .last()
        .is_some_and(|sink| sink.slot == slot)
    {
        write_output(text);
        return Ok(());
    }
    with_open(con, "wt", || {
        if (*con).canwrite == 0 {
            return Err(error("cannot write to this connection"));
        }
        let mut start = 0;
        for &end in ends {
            method_print(con, &text[start..end])?;
            start = end;
        }
        method_print(con, &text[start..])
    })
}

/// Writes text to a connection, or a file path, or the console for `""`.
pub unsafe fn write_text(file: Sexp, text: &str) -> R<()> {
    if file.kind() == SexpType::String {
        let path = values::require_str(file, "file")?;
        if path.is_empty() {
            crate::write_console(text.as_bytes(), false);
            return Ok(());
        }
        let bytes = values::unescape_output(text.as_bytes());
        return std::fs::write(expand_path(&path), bytes).map_err(|failure| {
            error(format!(
                "cannot open file '{path}': {}",
                os_message(&failure)
            ))
        });
    }
    print(file, text.as_bytes())
}

/// The description of a connection, or the path itself.
pub unsafe fn description(file: Sexp) -> Option<String> {
    if file.kind() == SexpType::String {
        return values::first_string(file).map(|text| text.into_owned());
    }
    let con = resolve_con(file).ok()?.1;
    Some(description_of(con))
}

/// `~` expanded to the home directory.
pub fn expand_path(path: &str) -> String {
    if let Some(rest) = path.strip_prefix('~')
        && (rest.is_empty() || rest.starts_with('/'))
        && let Ok(home) = std::env::var("HOME")
    {
        return format!("{home}{rest}");
    }
    path.to_owned()
}

// The internals.

/// `file(description, open, blocking, encoding, method, raw)`. An empty description is an
/// anonymous file, opened `"w+"` unless `open` says otherwise, and a file opened for reading
/// that holds compressed data reads decompressed with class `gzfile`, `bzfile` or `xzfile`.
unsafe fn do_file(call: &Call<'_>) -> R<Sexp> {
    let description = values::require_str(call.arg(0), "description")?;
    values::refuse_bytes(call.arg(0))?;
    let open = values::require_str(call.arg(1), "open")?.into_owned();
    let blocking = values::require_flag(call.arg(2), "blocking")?;
    let mut raw = values::require_flag(call.arg(5), "raw")?;
    let text_encoding = text_encoding(call.arg(3));
    if ["http://", "https://", "ftp://", "ftps://"]
        .iter()
        .any(|scheme| description.starts_with(scheme))
    {
        return url_connection(&description, &open, Vec::new());
    }
    // A device or pipe is read as is, never sniffed for compression; GNU R says so for every
    // special file except `/dev/null`.
    if !raw && !description.is_empty() && description != "stdin" {
        let path = expand_path(&description);
        let special = std::fs::metadata(&path).is_ok_and(|metadata| !metadata.is_file());
        if special && path != "/dev/null" {
            crate::conditions::warning(format!(
                "'raw = FALSE' but '{description}' is not a regular file"
            ))?;
            raw = true;
        }
    }
    let (path, temporary, open) = if description.is_empty() {
        let open = match open.as_ref() {
            "" => "w+".to_owned(),
            "w+" | "w+b" => open,
            _ => {
                crate::conditions::warning(
                    "file(\"\") only supports open = \"w+\" and open = \"w+b\": using the former",
                )?;
                "w+".to_owned()
            }
        };
        (temporary_path(), true, open)
    } else if description == "stdin" {
        // `file("stdin")` is the process's standard input, unlike `stdin()`, which is the console.
        (PathBuf::from("/dev/stdin"), false, open)
    } else {
        (PathBuf::from(expand_path(&description)), false, open)
    };
    // GNU R sniffs the magic bytes only when `file()` is created unopened or for text reading,
    // and the connection then becomes a `gzfile` for good. Standard input is never sniffed,
    // here or when it opens, because the bytes sniffed would be gone from it.
    let sniffs = description != "stdin"
        && (open.is_empty()
            || parse_mode(open.as_bytes())
                .is_some_and(|mode| mode.read && !mode.write && !mode.binary));
    let compression = if !raw && sniffs {
        file_compression(&path).ok().flatten()
    } else {
        None
    };
    // A sniffed file is a compressed file connection from then on, so a later `open(con, "rb")`
    // reads it decompressed too, as in GNU R.
    let device = Device::File(FileDevice {
        path,
        temporary,
        encoding: compression,
        text_encoding,
        output_converter: None,
        invalid_input: false,
        raw: raw || description == "stdin",
        compression: 6,
        stream: None,
    });
    let default_mode = if compression.is_some() { "rt" } else { "r" };
    let object = new_builtin(
        "file",
        description.as_bytes(),
        &open,
        default_mode,
        device,
        |con| {
            (*con).blocking = blocking as Rboolean;
        },
    )?;
    // The object keeps the class it was created with; only the struct says what it became.
    if let Some(compression) = compression {
        let class: &[u8] = match compression {
            Compressed::Gzip => b"gzfile",
            Compressed::Bzip2 => b"bzfile",
            Compressed::Xz => b"xzfile",
            Compressed::Zstd => b"zstdfile",
        };
        let con = resolve_con(object)?.1;
        libc::free((*con).class.cast());
        (*con).class = malloc_string(class);
    }
    Ok(object)
}

/// The `encoding` argument of a connection constructor: the encoding its text converts from and
/// to, or `None` for the session's own.
unsafe fn text_encoding(encoding: Sexp) -> Option<String> {
    values::first_string(encoding)
        .map(|name| name.into_owned())
        .filter(|name| !name.is_empty() && name != "native.enc")
}

/// `gzfile`, `bzfile` and `xzfile(description, open, encoding, compression)`: reads decompress
/// gzip, bzip2 or xz data, whichever the magic bytes announce, and pass anything else through,
/// as GNU R's do. Writes use the connection's own format.
unsafe fn compressed_file(call: &Call<'_>, encoding: Compressed) -> R<Sexp> {
    let description = values::require_str(call.arg(0), "description")?;
    let open = values::require_str(call.arg(1), "open")?;
    let compression = values::as_integer_scalar_warning(call.arg(3))?;
    let valid = match encoding {
        Compressed::Xz => (-9..=9).contains(&compression),
        Compressed::Gzip | Compressed::Bzip2 => (0..=9).contains(&compression),
        Compressed::Zstd => (0..=22).contains(&compression),
    };
    if !valid {
        return Err(error("invalid 'compress' argument"));
    }
    let class = match encoding {
        Compressed::Gzip => "gzfile",
        Compressed::Bzip2 => "bzfile",
        Compressed::Xz => "xzfile",
        Compressed::Zstd => "zstdfile",
    };
    let device = Device::File(FileDevice {
        path: PathBuf::from(expand_path(&description)),
        temporary: false,
        encoding: Some(encoding),
        text_encoding: text_encoding(call.arg(2)),
        output_converter: None,
        invalid_input: false,
        raw: false,
        compression,
        stream: None,
    });
    new_builtin(class, description.as_bytes(), &open, "rb", device, |_| {})
}

/// `socketConnection(host, port, server, blocking, open, encoding, timeout, options)`: a TCP
/// client of `host:port`, or with `server = TRUE` the first client to connect to `port`. The
/// socket connects or accepts when the connection opens.
unsafe fn do_socket_connection(call: &Call<'_>) -> R<Sexp> {
    let host = values::require_str(call.arg(0), "host")?.into_owned();
    let port = socket_port(call.arg(1))?;
    let server = values::require_flag(call.arg(2), "server")?;
    let blocking = values::require_flag(call.arg(3), "blocking")?;
    let open = values::require_str(call.arg(4), "open")?;
    let (timeout, no_delay) = socket_settings(call.arg(6), call.arg(7));
    let description = if server {
        format!("<-localhost:{port}")
    } else {
        format!("->{host}:{port}")
    };
    let device = Device::Socket(SocketDevice {
        peer: if server {
            SocketPeer::Accept { port }
        } else {
            SocketPeer::Connect { host, port }
        },
        timeout,
        no_delay,
        stream: None,
        input: Vec::new(),
        input_position: 0,
    });
    new_builtin(
        "sockconn",
        description.as_bytes(),
        &open,
        "a+",
        device,
        |con| {
            (*con).blocking = blocking as Rboolean;
        },
    )
}

/// `serverSocket(port)`: a listening socket that `socketAccept()` takes clients from. It is
/// open from the start and cannot be read or written.
unsafe fn do_server_socket(call: &Call<'_>) -> R<Sexp> {
    let port = socket_port(call.arg(0))?;
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).map_err(|_| {
        error(format!(
            "creation of server socket failed: port {port} cannot be opened"
        ))
    })?;
    let device = Device::ServerSocket(ServerSocketDevice {
        listener: Some(listener),
    });
    new_builtin("servsockconn", b"localhost", "", "a+", device, |con| {
        (*con).isopen = 1;
        (*con).canread = 1;
        (*con).canwrite = 1;
        (*con).text = 1;
    })
}

/// `socketAccept(socket, blocking, open, encoding, timeout, options)`: waits up to `timeout`
/// seconds for a client of a server socket, and returns the open connection to it.
unsafe fn do_socket_accept(call: &Call<'_>) -> R<Sexp> {
    let con = resolve_con(call.arg(0))?.1;
    let Device::ServerSocket(server) = device(con)? else {
        return Err(error("'socket' is not a servsockconn"));
    };
    let blocking = values::require_flag(call.arg(1), "blocking")?;
    let open = values::require_str(call.arg(2), "open")?;
    let (timeout, no_delay) = socket_settings(call.arg(4), call.arg(5));
    let listener = server
        .listener
        .as_ref()
        .ok_or_else(|| error("connection is not open"))?;
    let port = listener.local_addr().map_err(io_error)?.port();
    let Some(stream) = accept_within(listener, timeout)? else {
        crate::conditions::warning("problem in accepting connections on this socket")?;
        return Err(error("cannot open the connection"));
    };
    let device = Device::Socket(SocketDevice {
        peer: SocketPeer::Accepted,
        timeout,
        no_delay,
        stream: Some(stream),
        input: Vec::new(),
        input_position: 0,
    });
    let open = if open.is_empty() { "a+" } else { open.as_ref() };
    let description = format!("<-localhost:{port}");
    new_builtin(
        "sockconn",
        description.as_bytes(),
        open,
        open,
        device,
        |con| {
            (*con).blocking = blocking as Rboolean;
        },
    )
}

/// `socketSelect()`'s internal: for each socket, whether it can be read without waiting (or
/// written, where `write` says so), after waiting up to `timeout` seconds (-1 waits forever)
/// for at least one to be ready. A server socket is readable while a client waits to be
/// accepted, and a socket with input already buffered is readable at once.
unsafe fn do_sock_select(call: &Call<'_>) -> R<Sexp> {
    let sockets = call.arg(0);
    let count = values::length(sockets);
    if sockets.kind() != SexpType::List || count == 0 {
        return Err(error("not a list of sockets"));
    }
    let write = call.arg(1);
    let timeout = values::as_real_scalar_warning(call.arg(2))?;
    let mut handles = Vec::with_capacity(count);
    let mut buffered = vec![false; count];
    for (index, ready) in buffered.iter_mut().enumerate() {
        let con = resolve(values::list_elt(sockets, index), "not a socket connection")?.1;
        let wants_write = matches!(write.kind(), SexpType::Logical | SexpType::Integer)
            && values::ints(write).get(index) == Some(&1);
        let handle = match device(con)? {
            Device::Socket(socket) => match &socket.stream {
                Some(stream) => {
                    *ready = !wants_write && socket.input_position < socket.input.len();
                    platform::stream_handle(stream)
                }
                None => return Err(error("not a socket connection")),
            },
            Device::ServerSocket(ServerSocketDevice {
                listener: Some(listener),
                ..
            }) => platform::listener_handle(listener),
            _ => return Err(error("not a socket connection")),
        };
        handles.push((handle, wants_write));
    }
    let timeout_milliseconds = if buffered.contains(&true) {
        0
    } else if timeout.is_nan() || timeout < 0.0 {
        -1
    } else {
        (timeout * 1000.0).min(f64::from(i32::MAX)) as i32
    };
    let polled = wait_sockets(&handles, timeout_milliseconds)?;
    let ready: Vec<i32> = polled
        .iter()
        .zip(&buffered)
        .map(|(&polled, &buffered)| (polled || buffered) as i32)
        .collect();
    values::logical_vector(&ready)
}

/// `socketTimeout(socket, timeout)`: returns the socket's timeout in seconds, and sets it to
/// `timeout` unless that is negative.
unsafe fn do_socket_timeout(call: &Call<'_>) -> R<Sexp> {
    let con = resolve(call.arg(0), "invalid 'socket' argument")?.1;
    let timeout = values::as_real_scalar_warning(call.arg(1))?;
    let Device::Socket(SocketDevice {
        timeout: current, ..
    }) = device(con)?
    else {
        return Err(error("invalid 'socket' argument"));
    };
    let previous = *current;
    if timeout >= 0.0 {
        *current = timeout;
    }
    values::scalar_real(previous)
}

/// The timeout GNU R uses when `getOption("timeout")` is unset.
const DEFAULT_SOCKET_TIMEOUT: f64 = 60.0;

unsafe fn socket_port(port: Sexp) -> R<u16> {
    let value = values::as_integer_scalar(port);
    if value == NA_INTEGER {
        return Err(error("invalid 'port' argument"));
    }
    u16::try_from(value).map_err(|_| error("invalid 'port' argument"))
}

/// The timeout in seconds of a socket call's `timeout` argument, and whether its `options`
/// (`getOption("socketOptions")`) ask for `"no-delay"`, which turns off Nagle's algorithm so
/// small writes go out at once.
unsafe fn socket_settings(timeout: Sexp, options: Sexp) -> (f64, bool) {
    let timeout = match values::as_real_scalar(timeout) {
        seconds if seconds.is_nan() => DEFAULT_SOCKET_TIMEOUT,
        seconds => seconds,
    };
    let no_delay = values::strings(options)
        .iter()
        .any(|option| option.as_deref() == Some("no-delay"));
    (timeout, no_delay)
}

/// Accepts the next client of `listener`, or `None` when none comes within `timeout` seconds.
fn accept_within(listener: &TcpListener, timeout: f64) -> R<Option<TcpStream>> {
    let handle = platform::listener_handle(listener);
    let ready = wait_sockets(&[(handle, false)], timeout_milliseconds(timeout))?;
    if !ready.contains(&true) {
        return Ok(None);
    }
    Ok(listener.accept().ok().map(|(stream, _)| stream))
}

/// Polls `sockets` for up to `timeout_milliseconds` (-1 waits forever). The wait goes in short
/// slices, between which a user interrupt stops it.
fn wait_sockets(
    sockets: &[(platform::SocketHandle, bool)],
    timeout_milliseconds: i32,
) -> R<Vec<bool>> {
    const SLICE_MILLISECONDS: i32 = 100;
    let mut remaining = timeout_milliseconds;
    loop {
        let slice = if remaining < 0 {
            SLICE_MILLISECONDS
        } else {
            remaining.min(SLICE_MILLISECONDS)
        };
        let ready = platform::poll_sockets(sockets, slice).map_err(io_error)?;
        if ready.contains(&true) || remaining == 0 {
            return Ok(ready);
        }
        if remaining > 0 {
            remaining -= slice;
        }
        crate::unwind::check_interrupt_while_waiting()?;
    }
}

fn timeout_milliseconds(timeout: f64) -> i32 {
    if timeout > 0.0 {
        (timeout * 1000.0).min(f64::from(i32::MAX)) as i32
    } else {
        -1
    }
}

fn socket_duration(timeout: f64) -> Option<Duration> {
    (timeout > 0.0 && timeout.is_finite()).then(|| Duration::from_secs_f64(timeout))
}

/// Connects a socket connection's stream, warning as GNU R does when it cannot.
unsafe fn socket_open(socket: &mut SocketDevice) -> R<bool> {
    let stream = match &socket.peer {
        SocketPeer::Accepted => return Ok(socket.stream.is_some()),
        SocketPeer::Connect { host, port } => match connect_within(host, *port, socket.timeout) {
            Some(stream) => stream,
            None => {
                crate::conditions::warning(format!("{host}:{port} cannot be opened"))?;
                return Ok(false);
            }
        },
        SocketPeer::Accept { port } => {
            let Ok(listener) = TcpListener::bind((Ipv4Addr::UNSPECIFIED, *port)) else {
                crate::conditions::warning(format!("port {port} cannot be opened"))?;
                return Ok(false);
            };
            let Some(stream) = accept_within(&listener, socket.timeout)? else {
                crate::conditions::warning("problem in listening on this socket")?;
                return Ok(false);
            };
            stream
        }
    };
    socket.stream = Some(stream);
    Ok(true)
}

fn connect_within(host: &str, port: u16, timeout: f64) -> Option<TcpStream> {
    let addresses = (host, port).to_socket_addrs().ok()?;
    addresses.into_iter().find_map(|address| {
        match socket_duration(timeout) {
            Some(limit) => TcpStream::connect_timeout(&address, limit),
            None => TcpStream::connect(address),
        }
        .ok()
    })
}

/// Reads buffered socket input, receiving more when the buffer is empty. A non-blocking
/// connection with nothing to read marks itself incomplete and reads nothing; a blocking one
/// waits up to its timeout first, and reads nothing if the timeout passes.
unsafe fn socket_read(con: Rconnection, socket: &mut SocketDevice, buffer: &mut [u8]) -> R<usize> {
    if socket.input_position == socket.input.len() {
        let stream = socket
            .stream
            .as_mut()
            .ok_or_else(|| error("connection is not open"))?;
        let wait = if (*con).blocking == 0 {
            0
        } else {
            timeout_milliseconds(socket.timeout)
        };
        let handle = platform::stream_handle(stream);
        if !wait_sockets(&[(handle, false)], wait)?.contains(&true) {
            if (*con).blocking == 0 {
                (*con).incomplete = 1;
            }
            return Ok(0);
        }
        socket.input.resize(SOCKET_READ_SIZE, 0);
        socket.input_position = 0;
        let received = loop {
            match stream.read(&mut socket.input) {
                Ok(count) => break count,
                Err(failure) if failure.kind() == std::io::ErrorKind::Interrupted => {}
                Err(failure)
                    if matches!(
                        failure.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    break 0;
                }
                // A peer that reset the connection ends the input, as an orderly close does.
                Err(failure) if failure.kind() == std::io::ErrorKind::ConnectionReset => break 0,
                Err(failure) => {
                    socket.input.clear();
                    return Err(io_error(failure));
                }
            }
        };
        socket.input.truncate(received);
    }
    let available = &socket.input[socket.input_position..];
    let count = available.len().min(buffer.len());
    buffer[..count].copy_from_slice(&available[..count]);
    socket.input_position += count;
    Ok(count)
}

/// How much one receive asks the operating system for.
const SOCKET_READ_SIZE: usize = 64 * 1024;

/// `pipe(description, open, encoding)`: the command's standard output to read, or its input to
/// write.
unsafe fn do_pipe(call: &Call<'_>) -> R<Sexp> {
    let command = values::require_str(call.arg(0), "description")?;
    let open = values::require_str(call.arg(1), "open")?;
    let command_text =
        CString::new(command.as_ref()).map_err(|_| error("embedded nul in a pipe command"))?;
    let device = Device::Pipe(PipeDevice {
        command: command_text,
        stream: null_mut(),
    });
    // A pipe's reader may be waiting on the command, so an unfinished last line is kept back.
    new_builtin("pipe", command.as_bytes(), &open, "r", device, |con| {
        (*con).blocking = 0;
    })
}

/// `fifo(description, open, blocking, encoding)`: a named pipe, created when it opens for
/// writing. `fifo("")` is an anonymous one, opened `"w+"` and unlinked once open.
unsafe fn do_fifo(call: &Call<'_>) -> R<Sexp> {
    let description = values::require_str(call.arg(0), "description")?;
    let mut open = values::require_str(call.arg(1), "open")?.into_owned();
    let blocking = values::require_flag(call.arg(2), "blocking")?;
    if description.is_empty() {
        if open.is_empty() {
            "w+".clone_into(&mut open);
        }
        if open != "w+" && open != "w+b" {
            "w+".clone_into(&mut open);
            crate::conditions::warning(
                "fifo(\"\") only supports open = \"w+\" and open = \"w+b\": using the former",
            )?;
        }
    }
    let device = Device::Fifo(FifoDevice {
        path: (!description.is_empty()).then(|| PathBuf::from(expand_path(&description))),
        file: None,
    });
    new_builtin("fifo", description.as_bytes(), &open, "r", device, |con| {
        (*con).blocking = blocking as Rboolean;
    })
}

/// `rawConnection(description, object, open)`: reads from or writes into a copy of a raw vector.
unsafe fn do_raw_connection(call: &Call<'_>) -> R<Sexp> {
    let description = values::require_str(call.arg(0), "description")?.into_owned();
    let object = call.arg(1);
    if object.kind() != SexpType::Raw {
        return Err(error("invalid 'raw' argument"));
    }
    let open = values::require_str(call.arg(2), "open")?.into_owned();
    let open = if open.is_empty() {
        "r".to_owned()
    } else {
        open
    };
    let mode = parse_mode(open.as_bytes()).ok_or_else(|| error("unsupported mode"))?;
    let mut data = values::raws(object).to_vec();
    if mode.truncate {
        data.clear();
    }
    let position = if mode.append { data.len() } else { 0 };
    let device = Device::Raw(RawDevice { data, position });
    new_builtin(
        "rawConnection",
        description.as_bytes(),
        &open,
        &open,
        device,
        |con| {
            (*con).canseek = 1;
        },
    )
}

/// `unz(description, open, encoding)`: reads one member of a zip archive, named
/// `"archive:member"` with the member after the last colon, as GNU R splits it.
unsafe fn do_unz(call: &Call<'_>) -> R<Sexp> {
    let description = values::require_str(call.arg(0), "description")?;
    let open = values::require_str(call.arg(1), "open")?;
    let Some((archive, member)) = description.rsplit_once(':') else {
        return Err(error("invalid 'description' argument"));
    };
    let device = Device::Loaded(LoadedDevice {
        source: LoadSource::ZipMember {
            archive: PathBuf::from(expand_path(archive)),
            member: member.to_owned(),
        },
        data: Vec::new(),
        position: 0,
        body: None,
    });
    new_builtin("unz", description.as_bytes(), &open, "r", device, |con| {
        (*con).canwrite = 0;
    })
}

/// `url(description, open, blocking, encoding, method, headers)`. A `file://` URL is a file
/// connection; any other URL is requested when the connection opens and its body read as it
/// arrives.
unsafe fn do_url(call: &Call<'_>) -> R<Sexp> {
    let description = values::require_str(call.arg(0), "description")?;
    let open = values::require_str(call.arg(1), "open")?;
    let method = values::require_str(call.arg(4), "method")?;
    if method == "internal" && !description.starts_with("file://") {
        let scheme = description.split_once("://").map(|(scheme, _)| scheme);
        return Err(error(match scheme {
            Some("http" | "ftp") => {
                "the 'internal' method of url() is defunct for http:// and ftp:// URLs".to_owned()
            }
            Some("https") => {
                "https:// URLs are not supported by the \"internal\" method".to_owned()
            }
            Some("ftps") => "ftps:// URLs are not supported by this method".to_owned(),
            _ => "URL scheme unsupported by this method".to_owned(),
        }));
    }
    let headers = header_lines(call.arg(5));
    if let Some(path) = description.strip_prefix("file://") {
        // GNU R opens the path as a plain file: seekable, writable and never decompressed.
        let device = Device::File(FileDevice {
            path: PathBuf::from(expand_path(path)),
            temporary: false,
            encoding: None,
            text_encoding: text_encoding(call.arg(3)),
            output_converter: None,
            invalid_input: false,
            raw: true,
            compression: 6,
            stream: None,
        });
        return new_builtin("file", path.as_bytes(), &open, "r", device, |_| {});
    }
    url_connection(&description, &open, headers)
}

/// A connection reading a remote `url`. The struct's class is `url-libcurl`, which
/// `summary()` and `getConnection()` report, but the object the constructor returns is
/// classed `url`, as in GNU R.
unsafe fn url_connection(url: &str, open: &str, headers: Vec<String>) -> R<Sexp> {
    let device = Device::Loaded(LoadedDevice {
        source: LoadSource::Url {
            url: url.to_owned(),
            headers,
        },
        data: Vec::new(),
        position: 0,
        body: None,
    });
    let object = new_builtin("url-libcurl", url.as_bytes(), open, "r", device, |con| {
        (*con).canwrite = 0;
    })?;
    let class = values::get_attr(object, symbols().class);
    crate::heap().set_element(class, 0, values::mkchar_bytes(b"url", Encoding::Native)?);
    Ok(object)
}

/// Request header lines from `url()`'s or `download.file()`'s `headers`: NULL, or strings that
/// each hold one or more CRLF-terminated `Name: value` lines. `url()` passes a list whose first
/// element holds the lines one per string and whose second joins them, so only the first counts.
pub(crate) unsafe fn header_lines(headers: Sexp) -> Vec<String> {
    let headers = if headers.kind() == SexpType::List && values::length(headers) > 0 {
        values::list_elt(headers, 0)
    } else {
        headers
    };
    let mut lines = Vec::new();
    for index in 0..values::length(headers) {
        if let Some(text) = values::string_at(headers, index) {
            lines.extend(
                text.split(['\r', '\n'])
                    .filter(|line| !line.trim().is_empty())
                    .map(str::to_owned),
            );
        }
    }
    lines
}

/// `gzcon(con, level, allowNonCompressed, text)`: wraps `con` so that reads decompress gzip
/// data and writes compress it. The wrapper takes over the slot (and the `conn_id`) of `con`,
/// so every R object naming `con` now names the wrapper, as in GNU R.
unsafe fn do_gzcon(call: &Call<'_>) -> R<Sexp> {
    let object = call.arg(0);
    let (slot, inner) = resolve_con(object)?;
    let level = values::as_integer_scalar_warning(call.arg(1))?;
    if level == NA_INTEGER || !(0..=9).contains(&level) {
        return Err(error("'level' must be one of 0 ... 9"));
    }
    let allow_plain = values::as_logical_scalar(call.arg(2));
    if allow_plain == NA_LOGICAL {
        return Err(error("'allowNonCompression' must be TRUE or FALSE"));
    }
    let text = values::as_logical_scalar(call.arg(3));
    if text == NA_LOGICAL {
        return Err(error("'text' must be TRUE or FALSE"));
    }
    if class_of(inner) == "gzcon" {
        crate::conditions::warning("this is already a 'gzcon' connection")?;
        return Ok(object);
    }
    let inner_mode = mode_of(inner);
    if class_of(inner) == "textConnection" && inner_mode.contains(&b'w') {
        return Err(error(
            "cannot create a 'gzcon' connection from a writable textConnection; maybe use rawConnection",
        ));
    }
    let mode: &[u8] = if inner_mode.contains(&b'w') {
        b"wb"
    } else if inner_mode.contains(&b'a') {
        b"ab"
    } else {
        b"rb"
    };
    if class_of(inner) == "file" && (inner_mode == b"r" || inner_mode == b"w") {
        crate::conditions::warning("using a text-mode 'file' connection may not work correctly")?;
    }
    let inner_builtin = entry(slot)
        .ok_or_else(|| error("invalid connection"))?
        .builtin;
    let description = format!("gzcon({})", description_of(inner));
    let con = allocate_rconn(
        b"gzcon",
        description.as_bytes(),
        mode,
        &BUILTIN_METHODS,
        default_vfprintf(),
    );
    (*con).private = Box::into_raw(Box::new(Device::Gzcon(GzconDevice {
        inner,
        inner_builtin,
        level: level as u32,
        allow_plain: allow_plain != 0,
        data: Vec::new(),
        position: 0,
    })))
    .cast();
    (*con).canread = (*inner).canread;
    (*con).canwrite = (*inner).canwrite;
    (*con).text = text as Rboolean;
    // GNU R leaves this connection non-blocking, whatever the inner one is.
    (*con).blocking = 0;
    (*con).ex_ptr = (*inner).ex_ptr;
    (*con).id = (*inner).id;
    if let Some(Some(slot_entry)) = entries().get_mut(slot) {
        *slot_entry = Entry {
            con,
            builtin: true,
            pinned: false,
        };
    }
    if (*inner).isopen != 0 {
        open_con(con)?;
    }
    let result = connection_object(slot)?;
    Ok(result)
}

/// `textConnection(nm, object, open, env, type)`: reads the lines of a character vector, or
/// collects written lines, into the variable `object` names in `env` when it names one.
unsafe fn do_text_connection(call: &Call<'_>) -> R<Sexp> {
    let description = values::require_str(call.arg(0), "description")?.into_owned();
    let object = call.arg(1);
    let open = values::require_str(call.arg(2), "open")?;
    let env = call.arg(3);
    // GNU R reads only the mode's first letter, so `"rt"` reads and knitr's `"wr"` writes.
    let device = match open.bytes().next() {
        None | Some(b'r') => {
            if object.kind() != SexpType::String {
                return Err(error("invalid 'text' argument"));
            }
            // GNU R's `text_init` copies a string's own bytes for `encoding = "bytes"` and
            // translates it otherwise, which refuses a string declared as bytes.
            let as_bytes = values::as_integer_scalar_warning(call.arg(4))? == 2;
            if !as_bytes {
                values::refuse_bytes(object)?;
            }
            let mut data = Vec::new();
            for (index, line) in values::strings(object).into_iter().enumerate() {
                match line.as_deref() {
                    None => data.extend_from_slice(b"NA"),
                    Some(_) if as_bytes => data.extend_from_slice(object.element(index).bytes()),
                    Some(text) => match values::unescape_invalid_bytes(text) {
                        Some(bytes) => data.extend_from_slice(&bytes),
                        None => data.extend_from_slice(text.as_bytes()),
                    },
                }
                data.push(b'\n');
            }
            Device::TextInput(TextInput { data, position: 0 })
        }
        // GNU R appends for every write mode but a plain "w", including "wb".
        Some(b'w' | b'a') => {
            let target = if object == nil() {
                None
            } else {
                let name = values::require_str(object, "object")?;
                Some(TextTarget {
                    symbol: values::install(&name)?,
                    env,
                })
            };
            let mut lines = values::alloc(SexpType::String, 0)?;
            if let Some(target) = target
                && open != "w"
            {
                let existing = crate::eval::find_var(target.symbol, target.env)?;
                if existing.kind() == SexpType::String {
                    let count = values::length(existing);
                    lines = text_lines_with_room(existing, count, count)?;
                } else {
                    crate::conditions::warning(
                        "text connection: appending to a non-existent char vector",
                    )?;
                }
            }
            let output = TextOutput {
                lines,
                partial: Vec::new(),
                target,
            };
            update_text_target(&output)?;
            Device::TextOutput(output)
        }
        _ => return Err(error("unsupported mode")),
    };
    // An output connection is described by the variable it writes, as in GNU R.
    let description = match &device {
        Device::TextOutput(TextOutput {
            target: Some(target),
            ..
        }) => values::symbol_name(target.symbol).into_owned(),
        _ => description,
    };
    let open = if open.is_empty() { "r" } else { open.as_ref() };
    new_builtin(
        "textConnection",
        description.as_bytes(),
        open,
        open,
        device,
        |con| {
            // GNU R leaves a text connection non-blocking.
            (*con).blocking = 0;
        },
    )
}

/// `open(con, open, blocking)`. Opening an open connection only warns, as in GNU R.
unsafe fn do_open(call: &Call<'_>) -> R<Sexp> {
    let (slot, con) = resolve_con(call.arg(0))?;
    let mode = values::require_str(call.arg(1), "open")?;
    let blocking = values::require_flag(call.arg(2), "blocking")?;
    if slot <= 2 {
        return Err(error("cannot open standard connections"));
    }
    if (*con).isopen != 0 {
        crate::conditions::warning("connection is already open")?;
        return Ok(nil());
    }
    if !mode.is_empty() {
        set_mode(con, mode.as_bytes());
    }
    (*con).blocking = blocking as Rboolean;
    drop_unconvertible(con)?;
    open_con(con)?;
    Ok(nil())
}

/// `close(con, type)`: closes the connection and frees its slot. Returns the close status where
/// the kind has one (a pipe's exit status), `NULL` otherwise.
unsafe fn close(con: Sexp) -> R<Sexp> {
    let (slot, _) = resolve_con(con)?;
    if slot <= 2 {
        return Err(error("cannot close standard connections"));
    }
    if interp().connections.message_slot == slot {
        return Err(error("cannot close 'message' sink connection"));
    }
    let status = close_slot(slot)?;
    if status == NA_INTEGER {
        Ok(nil())
    } else {
        scalar_integer(status)
    }
}

/// `isOpen(con, rw)`, with `rw` 0 for either, 1 for reading and 2 for writing.
unsafe fn do_is_open(call: &Call<'_>) -> R<Sexp> {
    let slot = values::as_integer_scalar_warning(call.arg(0))?;
    let con = usize::try_from(slot)
        .ok()
        .and_then(entry)
        .ok_or_else(|| error("invalid connection"))?
        .con;
    let open = (*con).isopen != 0;
    scalar_bool(match values::as_integer_scalar_warning(call.arg(1))? {
        1 => open && (*con).canread != 0,
        2 => open && (*con).canwrite != 0,
        _ => open,
    })
}

/// `readLines(con, n, ok, warn, encoding, skipNul)`. `n < 0` reads every line.
/// `readline(prompt)`: the console's next line, or in a script, as in GNU R, the prompt on a line
/// of its own and an empty answer.
unsafe fn do_readline(call: &Call<'_>) -> R<Sexp> {
    let prompt = crate::coerce::coerce_vector(call.arg(0), SexpType::String)?;
    crate::heap().root(prompt);
    let prompt = values::first_string(prompt).unwrap_or_default();
    if !crate::console_server::interactive() {
        crate::write_console(format!("{prompt}\n").as_bytes(), false);
        return values::scalar_string("");
    }
    values::scalar_string(&crate::console_server::prompt(&prompt).unwrap_or_default())
}

/// Whether `stdin()` is the interactive console: no script is feeding it, and a console is
/// reading.
fn stdin_is_console() -> bool {
    crate::session::read_script_input(&mut []).is_none() && crate::console_server::interactive()
}

/// The text `scan()` reads from the console when `file` is `stdin()`: lines asked for with a
/// "N: " prompt, as GNU R's console `scan()`, until an empty line, the end of the input, or
/// `max_items` items. `None` when `file` is any other connection, which `scan()` reads whole.
pub unsafe fn console_scan_text(file: Sexp, max_items: i32) -> R<Option<Vec<u8>>> {
    if resolve_con(file)?.0 != 0 || !stdin_is_console() {
        return Ok(None);
    }
    let mut text = String::new();
    let mut items = 0;
    while max_items <= 0 || items < max_items {
        let prompt = format!("{}: ", items + 1);
        match unsafe { crate::console_server::prompt(&prompt) } {
            Some(line) if !line.trim().is_empty() => {
                items += line.split_whitespace().count() as i32;
                text.push_str(&line);
                text.push('\n');
            }
            _ => break,
        }
    }
    Ok(Some(text.into_bytes()))
}

unsafe fn do_read_lines(call: &Call<'_>) -> R<Sexp> {
    let con = resolve_con(call.arg(0))?.1;
    let n = match values::as_integer_scalar_warning(call.arg(1))? {
        NA_INTEGER => -1,
        n => n as i64,
    };
    let ok = values::require_flag(call.arg(2), "ok")?;
    let warn = values::require_flag(call.arg(3), "warn")?;
    let encoding = match values::first_string(call.arg(4)).as_deref() {
        Some("UTF-8" | "utf8") => Encoding::Utf8,
        Some("latin1") => Encoding::Latin1,
        Some("bytes") => Encoding::Bytes,
        _ => Encoding::Native,
    };
    let skip_nul = values::require_flag(call.arg(5), "skipNul")?;
    if (*con).isopen == 0 {
        (*con).UTF8out = 1;
    }
    with_open(con, "rt", || {
        if (*con).canread == 0 {
            return Err(error("cannot read from this connection"));
        }
        (*con).incomplete = 0;
        let mut lines: Vec<Vec<u8>> = Vec::new();
        let mut line = Vec::new();
        // Reading to the end takes the device's bytes in blocks, which costs a fraction of
        // asking the connection for each character.
        let rest = if n < 0 && reads_device_bytes(con)? {
            let text = text_ahead(con)?;
            for _ in 0..text.pending {
                read_char(con)?;
            }
            Some(text)
        } else {
            None
        };
        let mut offset = 0;
        while n < 0 || (lines.len() as i64) < n {
            let (character, nul) = match &rest {
                Some(text) => text_line(text.unread(), &mut offset, skip_nul, &mut line),
                None => connection_line(con, skip_nul, &mut line)?,
            };
            if nul && warn {
                crate::conditions::warning(format!(
                    "line {} appears to contain an embedded nul",
                    lines.len() + 1
                ))?;
            }
            if character == EOF {
                if !line.is_empty() || nul {
                    if (*con).text != 0
                        && (*con).blocking == 0
                        && !matches!(class_of(con).as_ref(), "gzfile" | "bzfile" | "xzfile")
                    {
                        push_back_bytes(con, &line);
                        (*con).incomplete = 1;
                    } else {
                        lines.push(std::mem::take(&mut line));
                        if warn {
                            crate::conditions::warning(format!(
                                "incomplete final line found on '{}'",
                                description_of(con)
                            ))?;
                        }
                    }
                }
                break;
            }
            // GNU R drops a UTF-8 byte order mark from the first line each call reads.
            if lines.is_empty() && line.starts_with(b"\xef\xbb\xbf") {
                line.drain(..3);
            }
            lines.push(std::mem::take(&mut line));
        }
        if n > 0 && (lines.len() as i64) < n && !ok {
            return Err(error("too few lines read in readLines"));
        }
        let encoding = if (*con).UTF8out != 0 {
            Encoding::Utf8
        } else {
            encoding
        };
        strings_vector(&lines, encoding)
    })
}

/// Reads one line of `con` into `line` a character at a time: the character that ended it
/// (a newline or `EOF`), and whether an embedded nul cut the line short.
unsafe fn connection_line(
    con: Rconnection,
    skip_nul: bool,
    line: &mut Vec<u8>,
) -> R<(c_int, bool)> {
    let mut nul = false;
    loop {
        let character = read_char(con)?;
        if character == EOF || character == b'\n' as c_int {
            return Ok((character, nul));
        }
        if character == 0 {
            nul = !skip_nul;
        } else if !nul {
            line.push(character as u8);
        }
    }
}

/// [`connection_line`] over text already read: the line of `text` that starts at `offset`,
/// which moves past it.
fn text_line(text: &[u8], offset: &mut usize, skip_nul: bool, line: &mut Vec<u8>) -> (c_int, bool) {
    let rest = text.get(*offset..).unwrap_or_default();
    let (content, character) = match memchr(b'\n', rest) {
        Some(end) => {
            *offset += end + 1;
            (rest.get(..end).unwrap_or_default(), b'\n' as c_int)
        }
        None => {
            *offset = text.len();
            (rest, EOF)
        }
    };
    match memchr(0, content) {
        None => line.extend_from_slice(content),
        Some(_) if skip_nul => line.extend(content.iter().filter(|&&byte| byte != 0)),
        Some(first) => {
            line.extend_from_slice(content.get(..first).unwrap_or_default());
            return (character, true);
        }
    }
    (character, false)
}

/// Whether [`read_char`] on `con` returns the device's own bytes, and reading the device ahead
/// of the reader changes nothing a user can see. A connection with an encoding or with methods
/// from native code converts or produces its characters one at a time, and a console or a
/// socket hands over what has arrived so far.
unsafe fn reads_device_bytes(con: Rconnection) -> R<bool> {
    let builtin = (*con)
        .fgetc
        .is_some_and(|method| is_method(method, builtin_fgetc as IntMethod));
    Ok(builtin
        && matches!(
            device(con)?,
            Device::File(_)
                | Device::Raw(_)
                | Device::TextInput(_)
                | Device::Loaded(_)
                | Device::Gzcon(_)
                | Device::Pipe(_)
        ))
}

/// `writeLines(text, con, sep, useBytes)`.
unsafe fn do_write_lines(call: &Call<'_>) -> R<Sexp> {
    let text = call.arg(0);
    if text.kind() != SexpType::String {
        return Err(error("can only write character objects"));
    }
    let con = resolve_con(call.arg(1))?.1;
    let separator = values::require_str(call.arg(2), "sep")?;
    let use_bytes = values::as_logical_scalar(call.arg(3)) == 1;
    with_open(con, "wt", || {
        if (*con).canwrite == 0 {
            return Err(error("cannot write to this connection"));
        }
        let mut line = Vec::new();
        for index in 0..values::length(text) {
            line.clear();
            let charsxp = text.element(index);
            // Only Latin-1 text needs re-encoding for the UTF-8 session; every other string,
            // bytes-declared or invalid UTF-8 included, goes out as the bytes it holds, and
            // `useBytes = TRUE` writes Latin-1 text as its bytes too.
            if charsxp == values::na_string() {
                line.extend_from_slice(b"NA");
            } else if !use_bytes && charsxp.has_gp(heap::object::gp::LATIN1) {
                line.extend_from_slice(values::char_str(charsxp).as_bytes());
            } else {
                line.extend_from_slice(charsxp.bytes());
            }
            line.extend_from_slice(separator.as_bytes());
            method_print(con, &line)?;
        }
        Ok(())
    })?;
    Ok(nil())
}

/// `read.dcf()`: one row per record of a Debian control file (records are separated by blank
/// lines), one column per field. Values of the fields not in `keep.white` are folded: every line
/// is trimmed and the lines are joined with newlines. A continuation line holding only `.`
/// stands for an empty line.
unsafe fn do_read_dcf(call: &Call<'_>) -> R<Sexp> {
    let fields = call.arg(1);
    let keep_white = values::strings(call.arg(2));
    let text = with_input(call.arg(0), |bytes, position| {
        let text = values::escape_invalid_bytes(&bytes[*position..]).into_owned();
        *position = bytes.len();
        text
    })?;
    let mut records: Vec<Vec<(String, String)>> = Vec::new();
    let mut record: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            if !record.is_empty() {
                records.push(std::mem::take(&mut record));
            }
            continue;
        }
        if line.starts_with([' ', '\t']) {
            let Some((tag, value)) = record.last_mut() else {
                let start: String = line.chars().take(20).collect();
                return Err(call.error(format!(
                    "Found continuation line starting '{start} ...' at begin of record."
                )));
            };
            let line = if line.trim() == "." { "" } else { line };
            let keep = keep_white
                .iter()
                .any(|kept| kept.as_deref() == Some(tag.as_str()));
            value.push('\n');
            value.push_str(if keep { line } else { line.trim() });
            continue;
        }
        let Some((tag, value)) = line.split_once(':').filter(|(tag, _)| !tag.is_empty()) else {
            let start: String = line.chars().take(20).collect();
            return Err(call.error(format!("Line starting '{start} ...' is malformed!")));
        };
        let keep = keep_white.iter().any(|kept| kept.as_deref() == Some(tag));
        let value = if keep {
            value.trim_start()
        } else {
            value.trim()
        }
        .to_owned();
        match record.iter_mut().find(|(seen, _)| seen == tag) {
            Some(entry) => entry.1 = value,
            None => record.push((tag.to_owned(), value)),
        }
    }
    if !record.is_empty() {
        records.push(record);
    }
    let columns: Vec<String> = if fields == nil() {
        let mut columns: Vec<String> = Vec::new();
        for (tag, _) in records.iter().flatten() {
            if !columns.contains(tag) {
                columns.push(tag.clone());
            }
        }
        columns
    } else {
        values::strings(fields)
            .into_iter()
            .map(Option::unwrap_or_default)
            .collect()
    };
    let mut cells = Vec::with_capacity(records.len() * columns.len());
    for column in &columns {
        let keep = keep_white
            .iter()
            .any(|kept| kept.as_deref() == Some(column.as_str()));
        for record in &records {
            cells.push(
                record
                    .iter()
                    .find(|(tag, _)| tag == column)
                    .map(|(_, value)| {
                        if keep {
                            value.clone()
                        } else {
                            value.trim().to_owned()
                        }
                    }),
            );
        }
    }
    // GNU R's `mkChar` leaves every value in the native encoding, whatever its bytes, and
    // desc compares these values against `read.dcf(all = TRUE)`'s, which are native too.
    let matrix = values::alloc(SexpType::String, cells.len())?;
    for (index, cell) in cells.iter().enumerate() {
        let charsxp = match cell {
            Some(text) => match values::unescape_invalid_bytes(text) {
                Some(bytes) => values::mkchar_bytes(&bytes, Encoding::Native)?,
                None => values::mkchar_bytes(text.as_bytes(), Encoding::Native)?,
            },
            None => values::na_string(),
        };
        crate::heap().set_element(matrix, index, charsxp);
    }
    let dim = values::integer_vector(&[records.len() as i32, columns.len() as i32])?;
    values::set_attr(matrix, symbols().dim, dim)?;
    let dimnames = values::alloc(SexpType::List, 2)?;
    if !columns.is_empty() {
        values::set_elt(dimnames, 1, values::string_vector(&columns)?);
    }
    values::set_attr(matrix, symbols().dimnames, dimnames)?;
    Ok(matrix)
}

/// `readChar(con, nchars, useBytes)`: one string per count, stopping at the end of the data.
/// `con` may be a raw vector, which is read from memory.
unsafe fn do_read_char(call: &Call<'_>) -> R<Sexp> {
    let source = call.arg(0);
    let counts = values::ints(call.arg(1)).to_vec();
    if source.kind() == SexpType::Raw {
        if counts.is_empty() {
            return values::alloc(SexpType::String, 0);
        }
        let use_bytes = values::require_flag(call.arg(2), "useBytes")?;
        let strings = raw_fixed_strings(values::raws(source), &counts, use_bytes)?;
        return strings_vector(&strings, Encoding::Native);
    }
    let con = resolve_number(source)?.1;
    if (*con).canread == 0 {
        return Err(error("cannot read from this connection"));
    }
    if counts.is_empty() {
        return values::alloc(SexpType::String, 0);
    }
    let use_bytes = values::require_flag(call.arg(2), "useBytes")?;
    with_open(con, "rb", || {
        if (*con).canread == 0 {
            return Err(error("cannot read from this connection"));
        }
        if (*con).text != 0 {
            crate::conditions::warning(
                "text connection used with readChar(), results may be incorrect",
            )?;
        }
        let strings = read_fixed_strings(con, &counts, use_bytes)?;
        strings_vector(&strings, Encoding::Native)
    })
}

/// `writeChar(object, con, nchars, eos, useBytes)`: the first `nchars[i]` characters of each
/// string, zero-padded when it has fewer, then `eos` and a nul unless `eos` is `NULL`. A raw
/// vector `con` gets the bytes as a new raw vector instead.
unsafe fn do_write_char(call: &Call<'_>) -> R<Sexp> {
    let object = call.arg(0);
    if object.kind() != SexpType::String {
        return Err(error("can only write character objects"));
    }
    let target = call.arg(1);
    let con = if target.kind() == SexpType::Raw {
        None
    } else {
        let con = resolve_number(target)?.1;
        if (*con).canwrite == 0 {
            return Err(error("cannot write to this connection"));
        }
        Some(con)
    };
    let counts = values::ints(call.arg(2)).to_vec();
    let use_bytes = values::require_flag(call.arg(4), "useBytes")?;
    let terminator = match call.arg(3) {
        eos if eos == nil() => None,
        eos if eos.kind() == SexpType::String && values::length(eos) == 1 => {
            Some(translated_bytes(eos.element(0), use_bytes)?)
        }
        _ => return Err(error("invalid 'sep' argument")),
    };
    if values::length(object) < counts.len() {
        return Err(error("'object' is too short"));
    }
    if counts.is_empty() {
        interp().visible = true;
        return match con {
            None => raw_vector(&[]),
            Some(_) => Ok(nil()),
        };
    }
    if counts.iter().any(|&count| count == NA_INTEGER || count < 0) {
        return Err(error("invalid 'nchars' argument"));
    }
    // Every string is cut before the first byte goes out, so a failure writes nothing.
    let mut bytes = Vec::new();
    for (index, &count) in counts.iter().enumerate() {
        let text = translated_bytes(object.element(index), use_bytes)?;
        let wanted = count as usize;
        // A string the locale cannot decode has no character count, so it is never padded
        // and the walk over its first `wanted` characters fails at the undecodable byte.
        match character_count(&text) {
            Some(available) if wanted >= available => {
                if wanted > available {
                    crate::conditions::warning(
                        "writeChar: more characters requested than are in the string - will zero-pad",
                    )?;
                }
                bytes.extend_from_slice(&text);
                bytes.resize(bytes.len() + (wanted - available), 0);
            }
            _ => {
                let mut end = 0;
                for _ in 0..wanted {
                    let rest = text.get(end..).unwrap_or_default();
                    if rest.is_empty() {
                        break;
                    }
                    end += multibyte_length(rest).ok_or_else(|| invalid_multibyte(rest))?;
                }
                bytes.extend_from_slice(text.get(..end).unwrap_or_default());
            }
        }
        if let Some(terminator) = &terminator {
            bytes.extend_from_slice(terminator);
            bytes.push(0);
        }
    }
    let Some(con) = con else {
        interp().visible = true;
        return raw_vector(&bytes);
    };
    with_open(con, "wb", || {
        if (*con).canwrite == 0 {
            return Err(error("cannot write to this connection"));
        }
        let builtin = (*con)
            .write
            .is_some_and(|method| is_method(method, builtin_write as WriteMethod));
        match device(con) {
            // The console connections print text and have no method for bytes.
            Ok(Device::Standard(_)) if builtin => return Err(missing("write")),
            Ok(Device::File(file))
                if builtin && (*con).text != 0 && file.output_converter.is_some() =>
            {
                crate::conditions::warning(
                    "text connection used with writeChar(), results may be incorrect",
                )?;
            }
            _ => {}
        }
        write_all(con, &bytes)
    })?;
    interp().visible = false;
    Ok(nil())
}

/// `readBin(con, what, n, size, signed, swap)`, from a connection or from a raw vector.
unsafe fn do_read_bin(call: &Call<'_>) -> R<Sexp> {
    let source = call.arg(0);
    let con = if source.kind() == SexpType::Raw {
        None
    } else {
        let con = resolve_number(source)?.1;
        if (*con).text != 0 {
            return Err(error("can only read from a binary connection"));
        }
        Some(con)
    };
    let kind = match values::require_str(call.arg(1), "what")?.as_ref() {
        "numeric" | "double" => BinaryType::Double,
        "integer" | "int" => BinaryType::Integer,
        "logical" => BinaryType::Logical,
        "complex" => BinaryType::Complex,
        "raw" => BinaryType::Raw,
        "character" => BinaryType::Character,
        _ => return Err(error("invalid 'what' argument")),
    };
    let count = values::as_real_scalar_warning(call.arg(2))?;
    if count.is_nan() || count < 0.0 {
        return Err(error("invalid 'n' argument"));
    }
    let count = count as usize;
    let size = size_argument(call.arg(3));
    let signed = values::require_flag(call.arg(4), "signed")?;
    let swap = values::require_flag(call.arg(5), "swap")?;
    let Some(con) = con else {
        return read_bin_bytes(values::raws(source), kind, count, size, signed, swap);
    };
    with_open(con, "rb", || {
        if (*con).canread == 0 {
            return Err(error("cannot read from this connection"));
        }
        if kind == BinaryType::Character {
            let mut strings = Vec::new();
            'strings: for _ in 0..count {
                let mut text = Vec::new();
                loop {
                    if text.len() == STRING_LIMIT {
                        crate::conditions::warning(format!(
                            "null terminator not found: breaking string at {STRING_LIMIT} bytes"
                        ))?;
                        break;
                    }
                    let mut byte = [0u8];
                    if method_read(con, &mut byte)? == 0 {
                        if !text.is_empty() {
                            crate::conditions::warning(
                                "incomplete string at end of file has been discarded",
                            )?;
                        }
                        break 'strings;
                    }
                    if byte[0] == 0 {
                        break;
                    }
                    text.push(byte[0]);
                }
                strings.push(text);
            }
            return strings_vector(&strings, Encoding::Native);
        }
        let size = binary_size(kind, size, true)?;
        warn_unsigned(kind, size, signed)?;
        let total = count
            .checked_mul(size)
            .ok_or_else(|| error("too many items"))?;
        // The buffer grows with the data, because `n` is an upper bound that callers set far
        // above what the connection holds.
        let mut bytes = Vec::new();
        while bytes.len() < total {
            let start = bytes.len();
            bytes.resize(total.min(start + READ_CHUNK), 0);
            let wanted = bytes.len() - start;
            let got = read_all(con, &mut bytes[start..])?;
            if got < wanted {
                bytes.truncate(start + got);
                break;
            }
        }
        let whole = bytes.len() / size * size;
        decode_binary(&bytes[..whole], kind, size, signed, swap)
    })
}

/// The longest string `readBin(what = "character")` reads from a connection before it breaks
/// the string, as in GNU R.
const STRING_LIMIT: usize = 10000;

/// `writeBin(object, con, size, swap, useBytes)`. A raw vector `con` gets the bytes as a new raw
/// vector instead.
unsafe fn do_write_bin(call: &Call<'_>) -> R<Sexp> {
    let object = values::materialize(call.arg(0))?;
    if !matches!(
        object.kind(),
        SexpType::Logical
            | SexpType::Integer
            | SexpType::Real
            | SexpType::Complex
            | SexpType::String
            | SexpType::Raw
    ) {
        return Err(error("'x' is not an atomic vector type"));
    }
    let target = call.arg(1);
    let con = if target.kind() == SexpType::Raw {
        None
    } else {
        let con = resolve_number(target)?.1;
        if (*con).text != 0 {
            return Err(error("can only write to a binary connection"));
        }
        if (*con).canwrite == 0 {
            return Err(error("cannot write to this connection"));
        }
        Some(con)
    };
    let size = size_argument(call.arg(2));
    let swap = values::require_flag(call.arg(3), "swap")?;
    let use_bytes = values::require_flag(call.arg(4), "useBytes")?;
    let Some(con) = con else {
        interp().visible = true;
        if values::length(object) == 0 {
            return raw_vector(&[]);
        }
        let mut result = nil();
        encode_binary(object, size, swap, use_bytes, |total| {
            result = values::alloc_uninit(SexpType::Raw, total)?;
            Ok(values::raws_mut(result))
        })?;
        return Ok(result);
    };
    if values::length(object) == 0 {
        interp().visible = true;
        return Ok(nil());
    }
    let mut bytes = Vec::new();
    encode_binary(object, size, swap, use_bytes, |total| {
        bytes.resize(total, 0);
        Ok(bytes.as_mut_slice())
    })?;
    with_open(con, "wb", || {
        if (*con).canwrite == 0 {
            return Err(error("cannot write to this connection"));
        }
        write_all(con, &bytes)
    })?;
    interp().visible = false;
    Ok(nil())
}

/// The `size` argument of `readBin` and `writeBin`, `None` for the type's natural size.
unsafe fn size_argument(value: Sexp) -> Option<i32> {
    match values::as_integer_scalar(value) {
        NA_INTEGER => None,
        size => Some(size),
    }
}

/// `seek(con, where, origin, rw)`: the position before the move; a NaN `where` only queries.
/// `origin` is 1, 2 or 3 for the start, the current position and the end, and `rw` is 0 for
/// the last used position, 1 for reading and 2 for writing. Moving discards pushback.
unsafe fn do_seek(call: &Call<'_>) -> R<Sexp> {
    let con = resolve_con(call.arg(0))?.1;
    let position = values::as_real_scalar_warning(call.arg(1))?;
    let origin = match values::as_integer_scalar_warning(call.arg(2))? {
        2 => SeekOrigin::Current,
        3 => SeekOrigin::End,
        _ => SeekOrigin::Start,
    };
    let side = seek_side(values::as_integer_scalar_warning(call.arg(3))?);
    if (*con).isopen == 0 {
        return Err(error("connection is not open"));
    }
    if !position.is_nan() {
        clear_push_back_lines(con);
        (*con).save = NO_SAVE;
        (*con).save2 = NO_SAVE;
    }
    // The device stands past the text it has given to `buff`.
    let unread = ((*con).buff_stored_len - (*con).buff_pos) as f64;
    if unread == 0.0 || matches!(side, SeekSide::Write) {
        return values::scalar_real(method_seek(con, position, origin, side)?);
    }
    let current = method_seek(con, f64::NAN, SeekOrigin::Current, side)? - unread;
    if !position.is_nan() {
        take_buffer(con);
        let position = match origin {
            SeekOrigin::Current => position - unread,
            SeekOrigin::Start | SeekOrigin::End => position,
        };
        method_seek(con, position, origin, side)?;
    }
    values::scalar_real(current)
}

/// `truncate(con)`: cuts the file at the current position.
unsafe fn do_truncate(call: &Call<'_>) -> R<Sexp> {
    let con = resolve_con(call.arg(0))?.1;
    if (*con).isopen == 0 {
        return Err(error("can only truncate an open connection"));
    }
    method_truncate(con)?;
    Ok(nil())
}

unsafe fn do_flush(call: &Call<'_>) -> R<Sexp> {
    let con = resolve_con(call.arg(0))?.1;
    if (*con).canwrite != 0 {
        method_fflush(con)?;
    }
    Ok(nil())
}

/// `summary.connection(object)`: description, class, mode, text, opened, can read, can write.
unsafe fn summary(con: Sexp) -> R<Sexp> {
    // GNU R's `showConnections()` passes bare connection numbers.
    let con = resolve_number(con)?.1;
    let yes_no = |flag: Rboolean| if flag != 0 { "yes" } else { "no" };
    let description = values::scalar_string(&description_of(con))?;
    let class = values::scalar_string(&class_of(con))?;
    let mode = values::scalar_string(&String::from_utf8_lossy(&mode_of(con)))?;
    let text = values::scalar_string(if (*con).text != 0 { "text" } else { "binary" })?;
    let opened = values::scalar_string(if (*con).isopen != 0 {
        "opened"
    } else {
        "closed"
    })?;
    let can_read = values::scalar_string(yes_no((*con).canread))?;
    let can_write = values::scalar_string(yes_no((*con).canwrite))?;
    values::named_list(&[
        ("description", description),
        ("class", class),
        ("mode", mode),
        ("text", text),
        ("opened", opened),
        ("can read", can_read),
        ("can write", can_write),
    ])
}

/// `pushBack(data, connection, newLine, type)`: the lines are read before anything else, in
/// order, and before any pushback already waiting.
unsafe fn do_push_back(call: &Call<'_>) -> R<Sexp> {
    let data = call.arg(0);
    if data.kind() != SexpType::String {
        return Err(error("invalid 'data' argument"));
    }
    let con = resolve_con(call.arg(1))?.1;
    let newline = values::require_flag(call.arg(2), "newLine")?;
    // `encoding = "bytes"` (type 2) pushes every string back as the bytes it holds. The other
    // two re-encode Latin-1 text for the UTF-8 session and leave any other string's bytes alone.
    let as_bytes = values::as_integer_scalar_warning(call.arg(3))? == 2;
    let lines: Vec<Vec<u8>> = (0..values::length(data))
        .map(|index| {
            let charsxp = data.element(index);
            let mut line = if charsxp == values::na_string() {
                b"NA".to_vec()
            } else if !as_bytes && charsxp.has_gp(heap::object::gp::LATIN1) {
                values::char_str(charsxp).into_owned().into_bytes()
            } else {
                charsxp.bytes().to_vec()
            };
            if newline {
                line.push(b'\n');
            }
            line
        })
        .collect();
    for line in lines.iter().rev() {
        push_back_bytes(con, line);
    }
    Ok(nil())
}

/// `rawConnectionValue(con)`: everything written so far.
unsafe fn raw_connection_value(con: Sexp) -> R<Sexp> {
    let (slot, con) = resolve_con(con)?;
    let builtin = entry(slot).is_some_and(|entry| entry.builtin);
    match device(con) {
        Ok(Device::Raw(raw)) if builtin => {
            if (*con).canwrite == 0 {
                return Err(error("'con' is not an output rawConnection"));
            }
            raw_vector(&raw.data)
        }
        _ => Err(error("'con' is not a rawConnection")),
    }
}

/// `textConnectionValue(con)`: the completed lines written so far.
unsafe fn text_connection_value(con: Sexp) -> R<Sexp> {
    let (slot, con) = resolve_con(con)?;
    let builtin = entry(slot).is_some_and(|entry| entry.builtin);
    match device(con) {
        Ok(Device::TextOutput(output)) if builtin => {
            let count = values::length(output.lines);
            text_lines_with_room(output.lines, count, count)
        }
        Ok(Device::TextInput(_)) if builtin => Err(error("'con' is not an output textConnection")),
        _ => Err(error("'con' is not a textConnection")),
    }
}

/// `getConnection(what)`.
unsafe fn do_get_connection(call: &Call<'_>) -> R<Sexp> {
    let slot = values::as_integer_scalar_warning(call.arg(0))?;
    match usize::try_from(slot)
        .ok()
        .filter(|&slot| entry(slot).is_some())
    {
        Some(slot) => connection_object(slot),
        None => Err(error(format!("there is no connection {slot}"))),
    }
}

/// `getAllConnections()`: the slots in use, ascending.
unsafe fn all_connections() -> R<Sexp> {
    let slots: Vec<i32> = (0..NCONNECTIONS)
        .filter(|&slot| entry(slot).is_some())
        .map(|slot| slot as i32)
        .collect();
    values::integer_vector(&slots)
}

/// `sink(con, closeOnExit, type, split)`: diverts output to connection `con`, or ends the
/// innermost diversion for `con = -1`. Diverting messages is accepted and ignored.
unsafe fn do_sink(call: &Call<'_>) -> R<Sexp> {
    let target = call.arg(0);
    let close_on_exit = values::require_flag(call.arg(1), "closeOnExit")?;
    let messages = values::require_flag(call.arg(2), "type")?;
    let split = values::require_flag(call.arg(3), "split")?;
    if messages {
        let slot = if values::inherits(target, "connection") {
            resolve_con(target)?.0
        } else {
            match values::as_integer_scalar(target) {
                slot if slot < 0 => 2,
                slot => slot as usize,
            }
        };
        let Some(diverted) = entries().get_mut(slot).and_then(Option::as_mut) else {
            return Err(error("invalid connection"));
        };
        diverted.pinned = true;
        interp().connections.message_slot = slot;
        return Ok(nil());
    }
    if !values::inherits(target, "connection") && values::as_integer_scalar(target) < 0 {
        let Some(sink) = interp().connections.sinks.pop() else {
            crate::conditions::warning_call(call.call, "no sink to remove")?;
            return Ok(nil());
        };
        let con = entry(sink.slot)
            .ok_or_else(|| error("invalid connection"))?
            .con;
        if sink.close_on_exit {
            close_slot(sink.slot)?;
        } else if sink.opened {
            method_close(con)?;
        }
        return Ok(nil());
    }
    let (slot, con) = resolve_con(target)?;
    if interp().connections.sinks.len() >= MAX_SINKS {
        return Err(error("sink stack is full"));
    }
    let opened = (*con).isopen == 0;
    if opened {
        let saved = mode_of(con);
        set_mode(con, b"wt");
        let result = open_con(con);
        set_mode(con, &saved);
        result?;
    }
    if (*con).canwrite == 0 {
        return Err(error("cannot write to this connection"));
    }
    interp().connections.sinks.push(Sink {
        slot,
        close_on_exit,
        opened,
        split,
    });
    Ok(nil())
}

/// `sink.number(type != "message")`.
unsafe fn do_sink_number(call: &Call<'_>) -> R<Sexp> {
    if values::as_logical_scalar(call.arg(0)) == 1 {
        scalar_integer(interp().connections.sinks.len() as i32)
    } else {
        scalar_integer(interp().connections.message_slot as i32)
    }
}

/// `cat(list(...), file, sep, fill, labels, append)`.
///
/// The line filling follows GNU R's `do_cat` step for step, because its rule is not "break
/// when the line is full": a piece is measured in bytes and a separator in columns, a newline
/// inside a piece leaves the running width alone, and an object's first piece is tested
/// differently from its later ones.
unsafe fn do_cat(call: &Call<'_>) -> R<Sexp> {
    let items = call.arg(0);
    let file = call.arg(1);
    let separators = call.arg(2);
    let fill = call.arg(3);
    let labels = call.arg(4);
    if separators.kind() != SexpType::String {
        return Err(error("invalid 'sep' specification"));
    }
    let fill_is_number = matches!(fill.kind(), SexpType::Integer | SexpType::Real)
        && !values::inherits(fill, "factor");
    if !(fill_is_number || fill.kind() == SexpType::Logical) || values::length(fill) != 1 {
        return Err(error("invalid 'fill' argument"));
    }
    // `None` is no filling. A logical `NA` is no filling too, and a number below one is ignored
    // with a warning.
    let fill_width = if fill.kind() == SexpType::Logical {
        (values::as_logical_scalar(fill) == 1).then(|| crate::format::width_option())
    } else {
        let width = values::as_integer_scalar(fill);
        if width <= 0 {
            crate::conditions::warning("non-positive 'fill' argument will be ignored")?;
            None
        } else {
            Some(width as usize)
        }
    };
    if !matches!(labels.kind(), SexpType::String | SexpType::Nil) {
        return Err(error("invalid 'labels' argument"));
    }
    if values::as_logical_scalar(call.arg(5)) == NA_LOGICAL {
        return Err(error("invalid 'append' specification"));
    }
    let separator_count = values::length(separators);
    let separator_at = |index: usize| -> String {
        if separator_count == 0 {
            String::new()
        } else {
            values::string_at(separators, index % separator_count)
                .map_or_else(|| "NA".into(), |text| text.into_owned())
        }
    };
    let separator_width = |index: usize| display_width(&encode_string(&separator_at(index), None));
    // GNU R divides by the number of labels, so `labels = character(0)` with a line to break
    // stops it with a floating point exception. Here no labels means no labels.
    let label_count = values::length(labels);
    // A label that is `NA` starts the first line as `NA` and a later line as `<NA>`, each four
    // columns wide: GNU R writes the first label as text and encodes the others.
    let label_at = |line: usize, first: bool| -> (String, usize) {
        match values::string_at(labels, line % label_count) {
            Some(text) => {
                let encoded = encode_string(&text, None);
                let width = display_width(&encoded);
                (if first { text.into_owned() } else { encoded }, width)
            }
            None => (if first { "NA" } else { "<NA>" }.into(), 4),
        }
    };
    let mut output = CatOutput {
        text: String::new(),
        ends: Vec::new(),
        reencodes: reencodes(file)?,
    };
    let mut line_width = 0usize;
    let mut line_count = 0usize;
    let break_line = |output: &mut CatOutput, line_width: &mut usize, line_count: &mut usize| {
        output.push_str("\n");
        *line_width = 0;
        if label_count > 0 {
            let (label, width) = label_at(*line_count, false);
            *line_width = width + 1;
            output.push_str(&format!("{label} "));
        }
        *line_count += 1;
    };
    let overflows = |line_width: usize, piece: &str, separator: usize| {
        // A piece is measured as GNU R's `strlen` measures it, so an invalid byte counts one.
        let bytes = values::unescape_invalid_bytes(piece).map_or(piece.len(), |bytes| bytes.len());
        (
            bytes,
            fill_width.is_some_and(|fill| line_width + bytes + separator > fill),
        )
    };
    let settings = crate::format::Settings::current();
    // The number of pieces written, which selects the separator after each one.
    let mut piece_count = 0usize;
    for item_index in 0..values::length(items) {
        let item = items.element(item_index);
        // Every object after the first, even an empty one, is preceded by a separator, but a
        // NULL object is skipped without one.
        if item_index > 0 && item.kind() != SexpType::Nil {
            output.push_str(&separator_at(piece_count));
            piece_count += 1;
        }
        let texts: Vec<String> = match item.kind() {
            SexpType::Nil => continue,
            SexpType::Symbol => vec![values::symbol_name(item).into_owned()],
            SexpType::String => (0..values::length(item))
                .map(|index| {
                    values::string_at(item, index)
                        .map_or_else(|| "NA".into(), |text| text.into_owned())
                })
                .collect(),
            SexpType::Logical
            | SexpType::Integer
            | SexpType::Real
            | SexpType::Complex
            | SexpType::Raw => {
                let item = values::materialize(item)?;
                (0..values::length(item))
                    .map(|index| cat_element(item, index, settings))
                    .collect::<R<_>>()?
            }
            // GNU R handles only atomic vectors and names; a list, even of length-one
            // elements, a call and anything else is an error, reported against `cat()`'s own
            // call. An object of length zero, such as an empty list or environment, prints
            // nothing.
            _ if values::length(item) == 0 => Vec::new(),
            kind => {
                // GNU R writes each object as it goes, so the objects before this one and the
                // separator in front of it are already out when the error is raised.
                cat_pieces(file, output.text.as_bytes(), &output.ends)?;
                return Err(error(format!(
                    "argument {} (type '{}') cannot be handled by 'cat'",
                    item_index + 1,
                    kind.name()
                )));
            }
        };
        let Some(first) = texts.first() else {
            continue;
        };
        // Only a first object that prints something starts the first line with a label.
        if item_index == 0 && label_count > 0 && fill_width.is_some() {
            let (label, width) = label_at(line_count, true);
            line_width += width + 1;
            output.push_str(&format!("{label} "));
            line_count += 1;
        }
        let mut separator = separator_width(piece_count);
        let (mut bytes, overflow) = overflows(line_width, first, separator);
        if item_index > 0 && overflow {
            break_line(&mut output, &mut line_width, &mut line_count);
        }
        for (position, text) in texts.iter().enumerate() {
            output.push_str(text);
            line_width += bytes + separator;
            if let Some(next) = texts.get(position + 1) {
                output.push_str(&separator_at(piece_count));
                separator = separator_width(piece_count);
                let overflow;
                (bytes, overflow) = overflows(line_width, next, separator);
                if overflow {
                    break_line(&mut output, &mut line_width, &mut line_count);
                }
                piece_count += 1;
            }
        }
    }
    // Filling ends the output with a newline, and so does a separator holding one, even when
    // there was nothing to print.
    let newline_separator = (0..separator_count).any(|index| separator_at(index).contains('\n'));
    if fill_width.is_some() || newline_separator {
        output.push_str("\n");
    }
    cat_pieces(file, output.text.as_bytes(), &output.ends)?;
    Ok(nil())
}

/// What one `cat()` prints.
struct CatOutput {
    text: String,
    /// The end of each piece GNU R prints on its own, recorded only when the connection
    /// `reencodes`.
    ends: Vec<usize>,
    reencodes: bool,
}

impl CatOutput {
    fn push_str(&mut self, piece: &str) {
        self.text.push_str(piece);
        if self.reencodes {
            self.ends.push(self.text.len());
        }
    }
}

/// Writes text to a connection as `cat(text, file = file, sep = "")` does.
pub unsafe fn cat_text(file: Sexp, text: &[u8]) -> R<()> {
    cat_pieces(file, text, &[])
}

/// [`cat_text`] with the piece ends [`print_pieces`] takes.
unsafe fn cat_pieces(file: Sexp, text: &[u8], ends: &[usize]) -> R<()> {
    print_pieces(file, text, ends)?;
    // GNU R flushes the connection after `cat`, so a reader opened on the same file sees the
    // text at once, although `writeLines` stays buffered. A connection `print` opened is
    // closed again, which flushed it already.
    let con = resolve_con(file)?.1;
    if (*con).isopen != 0 {
        method_fflush(con)?;
    }
    Ok(())
}

/// The connection object `stderr()` returns.
pub unsafe fn stderr_connection() -> R<Sexp> {
    connection_object(2)
}

/// One element as `cat` prints it: numbers with up to 7 significant digits.
unsafe fn cat_element(vector: Sexp, index: usize, settings: crate::format::Settings) -> R<String> {
    Ok(match vector.kind() {
        SexpType::Real => {
            let value = values::reals(vector)[index];
            crate::format::warn_decimal_width(1)?;
            if values::is_na(value) {
                "NA".into()
            } else {
                crate::format::localize_decimal(crate::format::format_real_alone_scipen(
                    value,
                    settings.digits,
                    settings.scipen,
                ))
            }
        }
        SexpType::String => {
            values::string_at(vector, index).map_or_else(|| "NA".into(), |text| text.into_owned())
        }
        SexpType::Complex => {
            let value = values::complexes(vector)[index];
            if !is_na_real(value.r) && !is_na_real(value.i) {
                crate::format::warn_decimal_width(2)?;
            }
            crate::format::localize_decimal(crate::format::format_complex_alone(
                value,
                7,
                crate::format::Settings::current_scipen(),
            ))
        }
        _ => crate::coerce::element_as_charsxp(vector, index)
            .map(|charsxp| {
                if charsxp == values::na_string() {
                    "NA".to_owned()
                } else {
                    values::char_str(charsxp).into_owned()
                }
            })
            .unwrap_or_default(),
    })
}

// The table and the connection objects.

/// `save` and `save2` hold this when they hold no character.
const NO_SAVE: c_int = -1000;
const EOF: c_int = -1;
const READ_CHUNK: usize = 64 * 1024;

/// Which position `seek` reports and moves, as `seek(rw = )` chooses it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SeekSide {
    LastUsed = 0,
    Read = 1,
    Write = 2,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SeekOrigin {
    Start = 1,
    Current = 2,
    End = 3,
}

/// A text connection's target variable: each completed line updates it.
#[derive(Clone, Copy)]
struct TextTarget {
    symbol: Sexp,
    env: Sexp,
}

/// The element types `readBin` and `writeBin` move.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BinaryType {
    Integer,
    Double,
    Logical,
    Complex,
    Character,
    Raw,
}

fn entries() -> &'static mut Vec<Option<Entry>> {
    &mut interp().connections.entries
}

fn entry(slot: usize) -> Option<&'static Entry> {
    entries().get(slot).and_then(Option::as_ref)
}

unsafe fn resolve_con(object: Sexp) -> R<(usize, Rconnection)> {
    resolve(object, "'con' is not a connection")
}

fn default_vfprintf() -> Option<OpaqueMethod> {
    interp().hooks.connection_vfprintf
}

/// Takes a free slot for `con`, failing as GNU R does when the table is full.
fn claim_slot(con: Rconnection, builtin: bool) -> R<usize> {
    let entries = entries();
    let slot = (3..NCONNECTIONS)
        .find(|&slot| entries.get(slot).is_some_and(Option::is_none))
        .ok_or_else(|| error("all connections are in use"))?;
    entries[slot] = Some(Entry {
        con,
        builtin,
        pinned: false,
    });
    Ok(slot)
}

struct Methods {
    open: OpenMethod,
    close: VoidMethod,
    destroy: VoidMethod,
    fgetc: IntMethod,
    fgetc_internal: IntMethod,
    seek: SeekMethod,
    truncate: VoidMethod,
    fflush: IntMethod,
    read: ReadMethod,
    write: WriteMethod,
}

static BUILTIN_METHODS: Methods = Methods {
    open: builtin_open,
    close: builtin_close,
    destroy: builtin_destroy,
    fgetc: builtin_fgetc,
    fgetc_internal: builtin_fgetc,
    seek: builtin_seek,
    truncate: builtin_truncate,
    fflush: builtin_fflush,
    read: builtin_read,
    write: builtin_write,
};

/// What `R_new_custom_connection` installs: each method reports that it is not enabled, except
/// that `fgetc` reads through `fgetc_internal`, the method packages actually supply.
static CUSTOM_METHODS: Methods = Methods {
    open: null_open,
    close: null_close,
    destroy: null_destroy,
    fgetc: custom_fgetc,
    fgetc_internal: null_fgetc,
    seek: null_seek,
    truncate: null_truncate,
    fflush: null_fflush,
    read: null_read,
    write: null_write,
};

/// A zeroed struct with the given names and methods, closed, reading and writing allowed, as
/// GNU R initializes one before its class opens it.
unsafe fn allocate_rconn(
    class: &[u8],
    description: &[u8],
    mode: &[u8],
    methods: &Methods,
    vfprintf: Option<OpaqueMethod>,
) -> Rconnection {
    let con = Box::into_raw(Box::<Rconn>::new_zeroed().assume_init());
    (*con).class = malloc_string(class);
    (*con).description = malloc_string(description);
    set_mode(con, mode);
    (*con).text = 1;
    (*con).canread = 1;
    (*con).canwrite = 1;
    (*con).blocking = 1;
    (*con).open = Some(methods.open);
    (*con).close = Some(methods.close);
    (*con).destroy = Some(methods.destroy);
    (*con).vfprintf = vfprintf;
    (*con).fgetc = Some(methods.fgetc);
    (*con).fgetc_internal = Some(methods.fgetc_internal);
    (*con).seek = Some(methods.seek);
    (*con).truncate = Some(methods.truncate);
    (*con).fflush = Some(methods.fflush);
    (*con).read = Some(methods.read);
    (*con).write = Some(methods.write);
    (*con).save = NO_SAVE;
    (*con).save2 = NO_SAVE;
    (*con).status = NA_INTEGER;
    for (target, &byte) in (*con).encname.iter_mut().zip(b"native.enc") {
        *target = byte as c_char;
    }
    con
}

/// The class and description are `malloc`ed, as in GNU R, because a package may replace one
/// with its own `malloc`ed string and the runtime frees whatever is there.
unsafe fn malloc_string(bytes: &[u8]) -> *mut c_char {
    let text = libc::malloc(bytes.len() + 1) as *mut c_char;
    if text.is_null() {
        panic!("out of memory allocating a connection string");
    }
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), text.cast(), bytes.len());
    *text.add(bytes.len()) = 0;
    text
}

unsafe fn set_mode(con: Rconnection, mode: &[u8]) {
    (*con).mode = [0; 5];
    for (target, &byte) in (*con).mode.iter_mut().zip(mode.iter().take(4)) {
        *target = byte as c_char;
    }
}

unsafe fn mode_of(con: Rconnection) -> Vec<u8> {
    CStr::from_ptr((*con).mode.as_ptr()).to_bytes().to_vec()
}

unsafe fn description_of(con: Rconnection) -> String {
    String::from_utf8_lossy(c_text((*con).description)).into_owned()
}

unsafe fn class_of(con: Rconnection) -> String {
    String::from_utf8_lossy(c_text((*con).class)).into_owned()
}

unsafe fn c_text<'a>(text: *const c_char) -> &'a [u8] {
    if text.is_null() {
        &[]
    } else {
        CStr::from_ptr(text).to_bytes()
    }
}

/// The R object for a slot: the slot number, its classes, and the `conn_id` pointer.
unsafe fn connection_object(slot: usize) -> R<Sexp> {
    let con = entry(slot)
        .ok_or_else(|| error(format!("there is no connection {slot}")))?
        .con;
    let object = scalar_integer(slot as c_int)?;
    let classes = values::alloc(SexpType::String, 2)?;
    for (index, name) in [c_text((*con).class), b"connection"]
        .into_iter()
        .enumerate()
    {
        let charsxp = values::mkchar_bytes(name, Encoding::Native)?;
        crate::heap().set_element(classes, index, charsxp);
    }
    values::set_attr(object, symbols().class, classes)?;
    if let Some(id) = Sexp::from_raw((*con).ex_ptr.cast()) {
        values::set_attr(object, values::install("conn_id")?, id)?;
    }
    Ok(object)
}

/// Registers a new connection and gives it its `conn_id`. A collection that finds the pointer
/// unreachable closes the connection, with GNU R's warning.
unsafe fn register(con: Rconnection, builtin: bool) -> R<Sexp> {
    let slot = match claim_slot(con, builtin) {
        Ok(slot) => slot,
        Err(unwind) => {
            free_rconn(con, builtin);
            return Err(unwind);
        }
    };
    let heap = crate::heap();
    let tag = values::install("connection")?;
    // GNU R's `conn_id` address is a small serial number rather than the struct's address, and
    // packages read it: parallelly parses it with `strtoi(, 16L)` to tell connections apart.
    let table = &mut interp().connections;
    let serial = table.next_id as *mut c_void;
    table.next_id += 1;
    let id = heap.alloc_external_ptr(serial, tag, nil())?;
    heap.root(id);
    heap.alloc_weak_ref(
        id,
        nil(),
        nil(),
        connection_finalizer as *const () as usize,
        false,
    )?;
    (*con).ex_ptr = id.as_ptr().cast();
    (*con).id = serial;
    connection_object(slot)
}

/// Runs when a connection's `conn_id` becomes unreachable.
unsafe extern "C" fn connection_finalizer(id: Sexp) {
    from_native(|| {
        if id.external_address().is_null() {
            return Ok(());
        }
        let found = (3..NCONNECTIONS).find_map(|slot| {
            entry(slot)
                .filter(|entry| (*entry.con).ex_ptr == id.as_ptr().cast() && !entry.pinned)
                .map(|entry| (slot, entry.con))
        });
        if let Some((slot, con)) = found {
            // GNU R destroys a closed connection, or any text connection, silently and warns
            // only about an open one of another class.
            if (*con).isopen == 0 || class_of(con) == "textConnection" {
                close_slot(slot)?;
                return Ok(());
            }
            crate::conditions::warning(format!(
                "closing unused connection {slot} ({})",
                description_of(con)
            ))?;
            close_slot(slot)?;
        }
        Ok(())
    })
}

/// Closes and destroys the connection in `slot`, freeing the slot. Returns the close status.
unsafe fn close_slot(slot: usize) -> R<c_int> {
    let Some(Entry { con, builtin, .. }) = entries().get_mut(slot).and_then(Option::take) else {
        return Err(error("invalid connection"));
    };
    let closed = if (*con).isopen != 0 {
        method_close(con)
    } else {
        Ok(())
    };
    let status = (*con).status;
    let destroyed = method_destroy(con);
    let wrapped = if builtin {
        match ((*con).private as *const Device).as_ref() {
            Some(Device::Gzcon(gzcon)) => Some((gzcon.inner, gzcon.inner_builtin)),
            _ => None,
        }
    } else {
        None
    };
    if let Some((inner, inner_builtin)) = wrapped {
        // The wrapped connection shares the wrapper's `conn_id`.
        let destroyed = method_destroy(inner);
        free_rconn(inner, inner_builtin);
        destroyed?;
    }
    // GNU R leaves a destroyed connection's `conn_id` address in place: future reads a null
    // address as a connection that came back from `unserialize()`, and so would wait forever
    // on a worker whose connection was closed under it.
    free_rconn(con, builtin);
    closed?;
    destroyed?;
    Ok(status)
}

unsafe fn free_rconn(con: Rconnection, builtin: bool) {
    clear_push_back_lines(con);
    take_buffer(con);
    if builtin && !(*con).private.is_null() {
        drop(Box::from_raw((*con).private as *mut Device));
    }
    libc::free((*con).class.cast());
    libc::free((*con).description.cast());
    drop(Box::from_raw(con));
}

/// A built-in connection, registered and, when `open` is not empty, opened. `configure` sets
/// the struct's flags before the connection opens.
unsafe fn new_builtin(
    class: &str,
    description: &[u8],
    open: &str,
    default_mode: &str,
    device: Device,
    configure: impl FnOnce(Rconnection),
) -> R<Sexp> {
    let mode = if open.is_empty() { default_mode } else { open };
    let con = allocate_rconn(
        class.as_bytes(),
        description,
        mode.as_bytes(),
        &BUILTIN_METHODS,
        default_vfprintf(),
    );
    (*con).private = Box::into_raw(Box::new(device)).cast();
    let object = register(con, true)?;
    configure(con);
    if !open.is_empty() {
        let slot = resolve_con(object)?.0;
        // GNU R drops a connection whose text encoding cannot convert, and its constructor
        // then reports only that the connection is gone.
        if unsupported_conversion(con)?.is_some() {
            close_slot(slot)?;
            return Err(error("invalid connection"));
        }
        if let Err(unwind) = open_con(con) {
            close_slot(slot)?;
            return Err(unwind);
        }
    }
    Ok(object)
}

fn temporary_path() -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let count = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    std::env::temp_dir().join(format!("ry-connection-{}-{count}", std::process::id()))
}

/// Opens the named pipe at `path`, or an anonymous one. A writing mode creates a missing pipe
/// and refuses a path that is not one. `Ok(Err(message))` is GNU R's warning when it cannot
/// open, which the caller raises before it reports the connection as not opened.
#[cfg(unix)]
fn fifo_open(
    path: Option<&std::path::Path>,
    read: bool,
    write: bool,
    mode: &[u8],
    blocking: bool,
) -> R<Result<File, String>> {
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};
    let anonymous = path.is_none();
    static ANONYMOUS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let path = match path {
        Some(path) => path.to_path_buf(),
        None => {
            let directory = crate::system::session_temp_dir().map_err(error)?;
            let count = ANONYMOUS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            PathBuf::from(directory).join(format!("Rf{:x}{count:x}", std::process::id()))
        }
    };
    let name = path.to_string_lossy().into_owned();
    if write {
        match std::fs::metadata(&path) {
            Ok(metadata) if !metadata.file_type().is_fifo() => {
                return Ok(Err(format!("'{name}' exists but is not a fifo")));
            }
            Ok(_) => {}
            Err(_) => {
                let permissions = std::fs::Permissions::from_mode(0o644);
                if let Err(failure) = std::os::unix::fs::mkfifo(&path, permissions) {
                    return Ok(Err(format!(
                        "cannot create fifo '{name}', reason '{}'",
                        os_message(&failure)
                    )));
                }
            }
        }
    }
    let mut flags = 0;
    if !blocking {
        flags |= libc::O_NONBLOCK;
    }
    let opened = std::fs::OpenOptions::new()
        .read(read)
        .write(write && mode.first() != Some(&b'a'))
        .append(mode.first() == Some(&b'a'))
        .custom_flags(flags)
        .open(&path);
    match opened {
        Ok(file) => {
            if anonymous {
                // The open descriptor keeps the pipe alive, and no one else may find it.
                std::fs::remove_file(&path).map_err(io_error)?;
            }
            Ok(Ok(file))
        }
        Err(failure) if failure.raw_os_error() == Some(libc::ENXIO) => {
            Ok(Err(format!("fifo '{name}' is not ready")))
        }
        Err(_) => Ok(Err(format!("cannot open fifo '{name}'"))),
    }
}

#[cfg(not(unix))]
fn fifo_open(
    _path: Option<&std::path::Path>,
    _read: bool,
    _write: bool,
    _mode: &[u8],
    _blocking: bool,
) -> R<Result<File, String>> {
    Err(error("fifo connections are not available on this system"))
}

unsafe fn open_con(con: Rconnection) -> R<()> {
    take_buffer(con);
    if !method_open(con)? {
        let writes = parse_mode(&mode_of(con)).is_some_and(|mode| mode.write);
        if class_of(con) == "url-libcurl" && !writes {
            return Err(error(format!(
                "cannot open the connection to '{}'",
                description_of(con)
            )));
        }
        return Err(error("cannot open the connection"));
    }
    Ok(())
}

/// GNU R's message when a file connection opened in text mode names an encoding that cannot
/// convert to or from UTF-8. `con` must be one of ry's own connections.
unsafe fn unsupported_conversion(con: Rconnection) -> R<Option<String>> {
    let Device::File(file) = device(con)? else {
        return Ok(None);
    };
    let Some(encoding) = file.text_encoding.as_deref() else {
        return Ok(None);
    };
    let Some(mode) = parse_mode(&mode_of(con)) else {
        return Ok(None);
    };
    let reads_marked = encoding == "UTF-8-BOM" && !mode.write;
    if mode.binary || reads_marked || Iconv::open(encoding, "UTF-8").is_some() {
        return Ok(None);
    }
    Ok(Some(format!(
        "unsupported conversion from '{encoding}' to ''"
    )))
}

/// Fails for a connection of ry's own whose text encoding cannot convert in its current mode,
/// and destroys it first, as GNU R does when it opens one: the object names no connection
/// afterwards, so `con` must not be used after an error.
unsafe fn drop_unconvertible(con: Rconnection) -> R<()> {
    let builtin = (*con)
        .open
        .is_some_and(|method| is_method(method, builtin_open as OpenMethod));
    if !builtin {
        return Ok(());
    }
    let Some(message) = unsupported_conversion(con)? else {
        return Ok(());
    };
    let slot = entries()
        .iter()
        .position(|entry| entry.as_ref().is_some_and(|entry| entry.con == con));
    if let Some(slot) = slot {
        close_slot(slot)?;
    }
    Err(error(message))
}

/// Runs `body` with the connection open in `mode`, opening it first and closing it afterwards
/// when it was closed, as R's readers and writers do for an unopened connection.
unsafe fn with_open<T>(con: Rconnection, mode: &str, body: impl FnOnce() -> R<T>) -> R<T> {
    if (*con).isopen != 0 {
        return body();
    }
    let saved = mode_of(con);
    set_mode(con, mode.as_bytes());
    drop_unconvertible(con)?;
    let opened = open_con(con);
    set_mode(con, &saved);
    opened?;
    let result = body();
    let closed = method_close(con);
    match (result, closed) {
        (Err(unwind), _) => Err(unwind),
        (Ok(_), Err(unwind)) => Err(unwind),
        (Ok(value), Ok(())) => Ok(value),
    }
}

// Text reads, pushback, and binary data.

/// One character as text reads see it: pushback first, then the look-ahead, then the device,
/// with `\r` and `\r\n` both read as `\n`.
unsafe fn read_char(con: Rconnection) -> R<c_int> {
    if (*con).save2 != NO_SAVE {
        let character = (*con).save2;
        (*con).save2 = NO_SAVE;
        return Ok(character);
    }
    while (*con).nPushBack > 0 {
        let top_index = (*con).nPushBack as usize - 1;
        let top = *(*con).PushBack.add(top_index);
        let position = (*con).posPushBack as usize;
        let character = *top.add(position) as u8;
        if character == 0 {
            pop_push_back(con);
            continue;
        }
        (*con).posPushBack += 1;
        if *top.add(position + 1) == 0 {
            pop_push_back(con);
        }
        return Ok(character as c_int);
    }
    device_char(con)
}

/// One character of the device's text, which leaves the character after a lone `\r` in `save`.
unsafe fn device_char(con: Rconnection) -> R<c_int> {
    if (*con).save != NO_SAVE {
        let character = (*con).save;
        (*con).save = NO_SAVE;
        return Ok(character);
    }
    let character = method_fgetc(con)?;
    if character == b'\r' as c_int {
        let next = method_fgetc(con)?;
        if next != b'\n' as c_int {
            (*con).save = if next != b'\r' as c_int {
                next
            } else {
                b'\n' as c_int
            };
        }
        return Ok(b'\n' as c_int);
    }
    Ok(character)
}

/// The text a read of an open connection has ahead of it, as [`read_char`] would deliver it.
/// The device's text sits in one buffer that moves between the connection's `buff` and this
/// value, so a reader that takes a few lines per call copies no text it leaves behind.
struct TextAhead {
    bytes: Vec<u8>,
    /// Where the unread text starts in `bytes`.
    start: usize,
    /// How many of the unread bytes are copies of pushback and look-ahead, which the
    /// connection keeps until [`skip_text`] drops them.
    pending: usize,
}

impl TextAhead {
    fn unread(&self) -> &[u8] {
        self.bytes.get(self.start..).unwrap_or_default()
    }
}

/// Reads the device to its end and returns all the unread text. The connection has to get the
/// text back with [`skip_text`], unless it closes.
unsafe fn text_ahead(con: Rconnection) -> R<TextAhead> {
    let mut pending = Vec::new();
    let mut ended = false;
    if (*con).save2 != NO_SAVE {
        pending.push((*con).save2 as u8);
    }
    for index in (0..(*con).nPushBack as usize).rev() {
        let line = c_text(*(*con).PushBack.add(index));
        let read = if index + 1 == (*con).nPushBack as usize {
            (*con).posPushBack as usize
        } else {
            0
        };
        pending.extend_from_slice(line.get(read..).unwrap_or_default());
    }
    if (*con).save == EOF {
        (*con).save = NO_SAVE;
        ended = true;
    } else if (*con).save != NO_SAVE {
        pending.push((*con).save as u8);
    }
    let (mut bytes, mut start) = take_buffer(con);
    if !ended && let Err(unwind) = read_device_text(con, &mut bytes) {
        store_buffer(con, bytes, start);
        return Err(unwind);
    }
    match start.checked_sub(pending.len()) {
        Some(before) => {
            if let Some(space) = bytes.get_mut(before..start) {
                space.copy_from_slice(&pending);
            }
            start = before;
        }
        None => {
            bytes.splice(..start, pending.iter().copied());
            start = 0;
        }
    }
    Ok(TextAhead {
        bytes,
        start,
        pending: pending.len(),
    })
}

/// Gives a connection its text back with the first `count` unread characters read.
unsafe fn skip_text(con: Rconnection, text: TextAhead, count: usize) -> R<()> {
    let TextAhead {
        bytes,
        start,
        pending,
    } = text;
    let from_device = count.saturating_sub(pending);
    store_buffer(con, bytes, start + pending + from_device);
    for _ in 0..count.min(pending) {
        read_char(con)?;
    }
    Ok(())
}

/// Appends the rest of the device's text to `text`. A built-in device is read in bulk.
unsafe fn read_device_text(con: Rconnection, text: &mut Vec<u8>) -> R<()> {
    let builtin = (*con)
        .fgetc
        .is_some_and(|method| is_method(method, builtin_fgetc as IntMethod));
    if !builtin {
        loop {
            let character = device_char(con)?;
            if character == EOF {
                return Ok(());
            }
            text.push(character as u8);
        }
    }
    let start = text.len();
    // The buffer is zeroed before each read, so the blocks start small and double: a short
    // file pays for a few kilobytes, not for a whole block.
    let mut block = 4096;
    loop {
        let filled = text.len();
        text.resize(filled + block, 0);
        let count = device_read(con, text.get_mut(filled..).unwrap_or_default());
        text.truncate(filled + *count.as_ref().unwrap_or(&0));
        if count? == 0 {
            break;
        }
        block = (block * 2).min(READ_CHUNK);
    }
    let Some(first) = memchr(b'\r', text.get(start..).unwrap_or_default()) else {
        return Ok(());
    };
    // `read_char` reads the character after a `\r` to drop a `\n`. The bytes are folded in
    // place: the write position never passes the read position.
    let first = start + first;
    let mut kept = first;
    let mut after_return = false;
    for position in first..text.len() {
        let byte = text.get(position).copied().unwrap_or_default();
        let folded = match (after_return, byte) {
            (true, b'\n') => {
                after_return = false;
                continue;
            }
            // The second `\r` reads as `\n` without starting a pair of its own.
            (true, b'\r') => {
                after_return = false;
                b'\n'
            }
            (_, b'\r') => {
                after_return = true;
                b'\n'
            }
            (_, byte) => {
                after_return = false;
                byte
            }
        };
        if let Some(slot) = text.get_mut(kept) {
            *slot = folded;
        }
        kept += 1;
    }
    text.truncate(kept);
    Ok(())
}

/// Takes the text a bulk read left in `buff`, with the position its unread part starts at.
unsafe fn take_buffer(con: Rconnection) -> (Vec<u8>, usize) {
    if (*con).buff.is_null() {
        return (Vec::new(), 0);
    }
    let bytes = Vec::from_raw_parts((*con).buff, (*con).buff_stored_len, (*con).buff_len);
    let position = (*con).buff_pos;
    (*con).buff = null_mut();
    (*con).buff_len = 0;
    (*con).buff_stored_len = 0;
    (*con).buff_pos = 0;
    (bytes, position)
}

/// Leaves the text of `bytes` from `position` on for the next read, over an empty `buff`.
unsafe fn store_buffer(con: Rconnection, bytes: Vec<u8>, position: usize) {
    if position >= bytes.len() {
        return;
    }
    let mut bytes = ManuallyDrop::new(bytes);
    (*con).buff = bytes.as_mut_ptr();
    (*con).buff_len = bytes.capacity();
    (*con).buff_stored_len = bytes.len();
    (*con).buff_pos = position;
}

/// Copies buffered text into `target` and returns how many bytes it held.
unsafe fn read_buffer(con: Rconnection, target: &mut [u8]) -> usize {
    let unread = (*con).buff_stored_len - (*con).buff_pos;
    if unread == 0 {
        return 0;
    }
    let count = unread.min(target.len());
    std::ptr::copy_nonoverlapping((*con).buff.add((*con).buff_pos), target.as_mut_ptr(), count);
    (*con).buff_pos += count;
    if count == unread {
        take_buffer(con);
    }
    count
}

unsafe fn pop_push_back(con: Rconnection) {
    let count = (*con).nPushBack as usize;
    libc::free((*(*con).PushBack.add(count - 1)).cast());
    (*con).nPushBack -= 1;
    (*con).posPushBack = 0;
    if (*con).nPushBack == 0 {
        libc::free((*con).PushBack.cast());
        (*con).PushBack = null_mut();
    }
}

unsafe fn clear_push_back_lines(con: Rconnection) {
    for _ in 0..(*con).nPushBack {
        pop_push_back(con);
    }
}

/// Pushes one line on top of the pushback stack. A partly read top line is first cut to its
/// unread rest, so `posPushBack` can apply to the new top.
unsafe fn push_back_bytes(con: Rconnection, line: &[u8]) {
    if (*con).nPushBack > 0 && (*con).posPushBack > 0 {
        let top_slot = (*con).PushBack.add((*con).nPushBack as usize - 1);
        let rest = c_text((*top_slot).add((*con).posPushBack as usize)).to_vec();
        libc::free((*top_slot).cast());
        *top_slot = malloc_string(&rest);
        (*con).posPushBack = 0;
    }
    let count = (*con).nPushBack as usize + 1;
    let lines =
        libc::realloc((*con).PushBack.cast(), count * size_of::<*mut c_char>()) as *mut *mut c_char;
    if lines.is_null() {
        panic!("out of memory pushing back onto a connection");
    }
    *lines.add(count - 1) = malloc_string(line);
    (*con).PushBack = lines;
    (*con).nPushBack = count as c_int;
}

/// `readChar`'s strings from a connection, one per count. Without `use_bytes` a count is in
/// characters, each read by its lead byte and then checked. A string ends at its first nul,
/// and the reading stops at the first count that finds the connection at its end.
unsafe fn read_fixed_strings(con: Rconnection, counts: &[i32], use_bytes: bool) -> R<Vec<Vec<u8>>> {
    let mut strings = Vec::new();
    let mut warned = false;
    'strings: for &count in counts {
        if count == NA_INTEGER || count < 0 {
            return Err(error("invalid 'nchars' argument"));
        }
        let count = count as usize;
        let mut text = Vec::new();
        if use_bytes {
            text.resize(count, 0);
            let filled = read_all(con, &mut text)?;
            text.truncate(filled);
            if count > 0 && filled == 0 {
                break;
            }
        } else {
            for index in 0..count {
                let mut sequence = [0u8; 6];
                if method_read(con, &mut sequence[..1])? == 0 {
                    if index == 0 {
                        break 'strings;
                    }
                    break;
                }
                let length = utf8_sequence_length(sequence[0]);
                if length > 1
                    && (read_all(con, &mut sequence[1..length])? < length - 1
                        || multibyte_length(&sequence[..length]) != Some(length))
                {
                    return Err(error("invalid UTF-8 input in readChar()"));
                }
                text.extend_from_slice(&sequence[..length]);
            }
        }
        if let Some(end) = memchr(0, &text) {
            text.truncate(end);
            if !warned {
                warned = true;
                crate::conditions::warning("truncating string with embedded nuls")?;
            }
        }
        strings.push(text);
    }
    Ok(strings)
}

/// `readChar`'s strings from bytes in memory. A count is clipped to the bytes that remain,
/// and a character is taken by its lead byte alone, so only one that runs past the end fails.
fn raw_fixed_strings<'a>(bytes: &'a [u8], counts: &[i32], use_bytes: bool) -> R<Vec<&'a [u8]>> {
    let mut strings = Vec::new();
    let mut position = 0;
    for &count in counts {
        if count == NA_INTEGER || count < 0 {
            return Err(error("invalid 'nchars' argument"));
        }
        let remaining = bytes.len() - position;
        let mut count = count as usize;
        if count > remaining {
            if remaining == 0 {
                break;
            }
            count = remaining;
        }
        let start = position;
        if use_bytes {
            position += count;
        } else {
            for _ in 0..count {
                let Some(&lead) = bytes.get(position) else {
                    break;
                };
                position += utf8_sequence_length(lead);
                if position > bytes.len() {
                    return Err(error("invalid UTF-8 input in readChar()"));
                }
            }
        }
        strings.push(&bytes[start..position]);
    }
    Ok(strings)
}

/// The length a lead byte announces, as GNU R's `utf8clen` reads it: a continuation byte
/// counts as a character of its own, and the lead bytes of the five and six byte forms count.
pub fn utf8_sequence_length(lead: u8) -> usize {
    match lead {
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        0xf8..=0xfb => 5,
        0xfc..=0xff => 6,
        _ => 1,
    }
}

/// The length of the character glibc's `mbrtowc` decodes at the start of `bytes` in a UTF-8
/// locale, or `None` for a sequence it rejects or that `bytes` cuts short. It rejects overlong
/// forms and surrogates, but accepts code points above U+10FFFF, the five and six byte forms
/// included.
pub fn multibyte_length(bytes: &[u8]) -> Option<usize> {
    let lead = *bytes.first()?;
    let (length, least_second) = match lead {
        0..=0x7f => return Some(1),
        0xc2..=0xdf => (2, 0x80),
        0xe0 => (3, 0xa0),
        0xe1..=0xef => (3, 0x80),
        0xf0 => (4, 0x90),
        0xf1..=0xf7 => (4, 0x80),
        0xf8 => (5, 0x88),
        0xf9..=0xfb => (5, 0x80),
        0xfc => (6, 0x84),
        0xfd => (6, 0x80),
        _ => return None,
    };
    let rest = bytes.get(1..length)?;
    let second = *rest.first()?;
    let accepted = rest.iter().all(|byte| byte & 0xc0 == 0x80)
        && second >= least_second
        && !(lead == 0xed && second >= 0xa0);
    accepted.then_some(length)
}

/// How many characters `mbstowcs` counts in `bytes`, or `None` when it cannot decode them.
fn character_count(bytes: &[u8]) -> Option<usize> {
    let mut count = 0;
    let mut position = 0;
    while position < bytes.len() {
        position += multibyte_length(&bytes[position..])?;
        count += 1;
    }
    Some(count)
}

/// GNU R's error for a character walk that stops at bytes the locale cannot decode, which
/// `rest` starts with. The message shows `rest` with each byte the replay cannot decode as
/// `<xx>`.
pub fn invalid_multibyte(rest: &[u8]) -> Unwind {
    // GNU R's `Mbrtowc` replays `rest` through one decoder with a budget of six bytes that it
    // never refills, and steps one byte after each failure whatever the decoder consumed. So a
    // character the budget cuts stays half read in the decoder: `held` of its `whole` bytes.
    let mut shown = Vec::new();
    let mut budget = 6usize;
    let (mut held, mut whole) = (0, 0);
    let mut position = 0;
    while let Some(tail) = rest.get(position..).filter(|tail| !tail.is_empty()) {
        let decoded = if position == 0 || budget == 0 {
            None
        } else if held > 0 {
            let continuation = tail
                .iter()
                .take(budget.min(whole - held))
                .take_while(|&&byte| byte & 0xc0 == 0x80)
                .count();
            if held + continuation == whole {
                held = 0;
                Some(continuation)
            } else {
                if continuation == budget {
                    held += continuation;
                }
                None
            }
        } else {
            match multibyte_length(tail) {
                Some(length) if length > budget => {
                    (held, whole) = (budget, length);
                    None
                }
                length => length,
            }
        };
        match decoded {
            Some(length) => {
                shown.extend_from_slice(&tail[..length]);
                position += length;
                budget -= length;
            }
            None => {
                shown.extend_from_slice(format!("<{:02x}>", tail[0]).as_bytes());
                position += 1;
                budget = budget.wrapping_sub(1);
            }
        }
    }
    let mut message = b"invalid multibyte string at '".to_vec();
    message.extend_from_slice(&shown);
    message.push(b'\'');
    crate::conditions::c_error(&message)
}

/// The bytes a binary writer puts out for one string: `NA` as the text "NA", Latin-1 text
/// re-encoded for the UTF-8 session unless `use_bytes`, and any other string as the bytes it
/// holds, valid text or not.
unsafe fn output_bytes<'a>(charsxp: Sexp, use_bytes: bool) -> Cow<'a, [u8]> {
    if charsxp == values::na_string() {
        Cow::Borrowed(b"NA")
    } else if !use_bytes && charsxp.has_gp(gp::LATIN1) {
        match values::char_str(charsxp) {
            Cow::Borrowed(text) => Cow::Borrowed(text.as_bytes()),
            Cow::Owned(text) => Cow::Owned(text.into_bytes()),
        }
    } else {
        Cow::Borrowed(charsxp.bytes())
    }
}

/// [`output_bytes`] for a writer that needs the characters of the string, which GNU R's
/// `translateChar` refuses to give for one declared as bytes unless it is ASCII.
unsafe fn translated_bytes<'a>(charsxp: Sexp, use_bytes: bool) -> R<Cow<'a, [u8]>> {
    if !use_bytes && charsxp.has_gp(gp::BYTES) && !charsxp.bytes().is_ascii() {
        return Err(error(
            "translating strings with \"bytes\" encoding is not allowed",
        ));
    }
    Ok(output_bytes(charsxp, use_bytes))
}

/// Fills `buffer`, short only at the end of the input.
pub(crate) unsafe fn read_all(con: Rconnection, buffer: &mut [u8]) -> R<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        let count = method_read(con, &mut buffer[filled..])?;
        if count == 0 {
            break;
        }
        filled += count;
    }
    Ok(filled)
}

/// The bytes a binary connection has read ahead of its position, without consuming them, or
/// `None` when its device keeps no such buffer or has nothing buffered. [`consume`] then moves
/// the position past the bytes the caller used, so a reader that takes a few bytes at a time
/// skips the per-read dispatch and still leaves the connection exactly after what it read.
/// An empty slice means the input is exhausted.
pub(crate) unsafe fn peek<'a>(con: Rconnection) -> R<Option<&'a [u8]>> {
    if !is_method(
        (*con).read.ok_or_else(|| missing("read"))?,
        builtin_read as ReadMethod,
    ) {
        return Ok(None);
    }
    Ok(match device(con)? {
        Device::File(file) => match &mut file.stream {
            Some(Stream::Inflate(inflate)) if !file.invalid_input => {
                Some(inflate.reader.fill_buf().map_err(io_error)?)
            }
            _ => None,
        },
        Device::Loaded(loaded) => {
            if let Some(message) = refill(loaded) {
                crate::conditions::warning(message)?;
                (*con).isopen = 0;
                return Err(error("cannot read from connection"));
            }
            Some(loaded.data.get(loaded.position..).unwrap_or_default())
        }
        Device::Raw(RawDevice { data, position })
        | Device::Gzcon(GzconDevice { data, position, .. }) => {
            Some(data.get(*position..).unwrap_or_default())
        }
        _ => None,
    })
}

/// Moves `con` past `count` bytes of what [`peek`] returned.
pub(crate) unsafe fn consume(con: Rconnection, count: usize) -> R<()> {
    match device(con)? {
        Device::File(file) => {
            if let Some(Stream::Inflate(inflate)) = &mut file.stream {
                inflate.reader.consume(count);
                inflate.position += count as u64;
            }
        }
        Device::Raw(RawDevice { position, .. })
        | Device::Loaded(LoadedDevice { position, .. })
        | Device::Gzcon(GzconDevice { position, .. }) => *position += count,
        _ => {}
    }
    Ok(())
}

/// Writes every byte, as `R_WriteConnection` callers expect.
unsafe fn write_all(con: Rconnection, bytes: &[u8]) -> R<()> {
    if !bytes.is_empty() {
        method_write(con, bytes)?;
    }
    Ok(())
}

unsafe fn strings_vector(lines: &[impl AsRef<[u8]>], encoding: Encoding) -> R<Sexp> {
    let vector = values::alloc(SexpType::String, lines.len())?;
    for (index, line) in lines.iter().enumerate() {
        let charsxp = values::mkchar_bytes(line.as_ref(), encoding)?;
        crate::heap().set_element(vector, index, charsxp);
    }
    Ok(vector)
}

unsafe fn raw_vector(bytes: &[u8]) -> R<Sexp> {
    let vector = values::alloc(SexpType::Raw, bytes.len())?;
    values::raws_mut(vector).copy_from_slice(bytes);
    Ok(vector)
}

/// The bytes each `readBin`/`writeBin` element takes: the type's natural size, or `size` when
/// the type allows it.
fn binary_size(kind: BinaryType, size: Option<i32>, reading: bool) -> R<usize> {
    let (natural, allowed): (usize, &[i32]) = match kind {
        BinaryType::Integer | BinaryType::Logical => (4, &[1, 2, 4, 8]),
        BinaryType::Double if cfg!(target_arch = "x86_64") => (8, &[4, 8, 16]),
        BinaryType::Double => (8, &[4, 8]),
        BinaryType::Complex => (16, &[16]),
        BinaryType::Raw | BinaryType::Character => (1, &[1]),
    };
    match size {
        None => Ok(natural),
        Some(size) if allowed.contains(&size) => Ok(size as usize),
        Some(size) => Err(error(match kind {
            BinaryType::Complex => "size changing is not supported for complex vectors".to_owned(),
            BinaryType::Raw if reading => "raw is always of size 1".to_owned(),
            BinaryType::Raw => "size changing is not supported for raw vectors".to_owned(),
            _ => format!("size {size} is unknown on this machine"),
        })),
    }
}

/// `readBin`'s warning for `signed = FALSE` on a type or size that has no unsigned reading.
unsafe fn warn_unsigned(kind: BinaryType, size: usize, signed: bool) -> R<()> {
    let integral = matches!(
        kind,
        BinaryType::Integer | BinaryType::Logical | BinaryType::Raw
    );
    if !signed && (kind == BinaryType::Double || (integral && size > 2)) {
        crate::conditions::warning("'signed = FALSE' is only valid for integers of sizes 1 and 2")?;
    }
    Ok(())
}

/// `readBin` on bytes in memory, as for a raw vector argument.
unsafe fn read_bin_bytes(
    bytes: &[u8],
    kind: BinaryType,
    n: usize,
    size: Option<i32>,
    signed: bool,
    swap: bool,
) -> R<Sexp> {
    if kind == BinaryType::Character {
        // Unlike a connection, a raw vector always yields `n` strings, as GNU R's `rawOneString`
        // does: an unterminated tail is the last string, and reading past the end gives "".
        let vector = values::alloc(SexpType::String, n)?;
        for (index, piece) in bytes.split_inclusive(|&byte| byte == 0).take(n).enumerate() {
            let text = piece.strip_suffix(&[0]).unwrap_or(piece);
            let charsxp = values::mkchar_bytes(text, Encoding::Native)?;
            crate::heap().set_element(vector, index, charsxp);
        }
        return Ok(vector);
    }
    let size = binary_size(kind, size, true)?;
    warn_unsigned(kind, size, signed)?;
    let count = (bytes.len() / size).min(n);
    decode_binary(&bytes[..count * size], kind, size, signed, swap)
}

unsafe fn decode_binary(
    bytes: &[u8],
    kind: BinaryType,
    size: usize,
    signed: bool,
    swap: bool,
) -> R<Sexp> {
    let count = bytes.len() / size;
    let element = |index: usize| -> [u8; 16] {
        let mut value = [0u8; 16];
        value[..size].copy_from_slice(&bytes[index * size..(index + 1) * size]);
        if swap {
            value[..size].reverse();
        }
        value
    };
    match kind {
        BinaryType::Integer | BinaryType::Logical => {
            let vector = values::alloc(
                if kind == BinaryType::Integer {
                    SexpType::Integer
                } else {
                    SexpType::Logical
                },
                count,
            )?;
            for (index, target) in vector.slice_mut::<i32>().iter_mut().enumerate() {
                let raw = element(index);
                *target = match (size, signed) {
                    (1, true) => raw[0] as i8 as i32,
                    (1, false) => raw[0] as i32,
                    (2, true) => i16::from_ne_bytes([raw[0], raw[1]]) as i32,
                    (2, false) => u16::from_ne_bytes([raw[0], raw[1]]) as i32,
                    (8, _) => i64::from_ne_bytes([
                        raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
                    ]) as i32,
                    _ => i32::from_ne_bytes([raw[0], raw[1], raw[2], raw[3]]),
                };
            }
            Ok(vector)
        }
        BinaryType::Double => {
            let vector = values::alloc(SexpType::Real, count)?;
            for (index, target) in vector.slice_mut::<f64>().iter_mut().enumerate() {
                let raw = element(index);
                *target = match size {
                    4 => f32::from_ne_bytes([raw[0], raw[1], raw[2], raw[3]]) as f64,
                    16 => double_from_extended(raw),
                    _ => f64::from_ne_bytes([
                        raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
                    ]),
                };
            }
            Ok(vector)
        }
        BinaryType::Complex => {
            let vector = values::alloc(SexpType::Complex, count)?;
            for (index, target) in vector.slice_mut::<Rcomplex>().iter_mut().enumerate() {
                let mut raw = [0u8; 16];
                raw.copy_from_slice(&bytes[index * 16..(index + 1) * 16]);
                if swap {
                    raw[..8].reverse();
                    raw[8..].reverse();
                }
                let mut half = [0u8; 8];
                half.copy_from_slice(&raw[..8]);
                target.r = f64::from_ne_bytes(half);
                half.copy_from_slice(&raw[8..]);
                target.i = f64::from_ne_bytes(half);
            }
            Ok(vector)
        }
        BinaryType::Raw => raw_vector(bytes),
        BinaryType::Character => Err(error("character data has no fixed size")),
    }
}

/// The bytes `writeBin(object, size, endian)` writes. `object` must not be ALTREP.
/// Encodes what `writeBin` writes for `object` into the buffer `buffer` gives for the byte
/// count: each element in `size` bytes, byte-reversed when `swap`, or for a character vector
/// each string followed by a NUL.
unsafe fn encode_binary<'a>(
    object: Sexp,
    size: Option<i32>,
    swap: bool,
    use_bytes: bool,
    buffer: impl FnOnce(usize) -> R<&'a mut [u8]>,
) -> R<()> {
    let kind = match object.kind() {
        SexpType::Integer => BinaryType::Integer,
        SexpType::Logical => BinaryType::Logical,
        SexpType::Real => BinaryType::Double,
        SexpType::Complex => BinaryType::Complex,
        SexpType::Raw => {
            binary_size(BinaryType::Raw, size, false)?;
            let raws = values::raws(object);
            buffer(raws.len())?.copy_from_slice(raws);
            return Ok(());
        }
        SexpType::String => {
            let count = object.length() as usize;
            let total = (0..count)
                .map(|index| output_bytes(object.element(index), use_bytes).len() + 1)
                .sum();
            let out = buffer(total)?;
            let mut position = 0;
            for index in 0..count {
                let text = output_bytes(object.element(index), use_bytes);
                let end = position + text.len();
                out[position..end].copy_from_slice(&text);
                out[end] = 0;
                position = end + 1;
            }
            return Ok(());
        }
        _ => return Err(error("can only write vector objects")),
    };
    let size = binary_size(kind, size, false)?;
    let count = object.length() as usize;
    match kind {
        BinaryType::Integer | BinaryType::Logical => {
            let ints = object.slice::<i32>();
            let out = buffer(count * size)?;
            match size {
                1 => encode(out, ints, swap, |value| [value as u8]),
                2 => encode(out, ints, swap, |value| (value as i16).to_ne_bytes()),
                8 => encode(out, ints, swap, |value| i64::from(value).to_ne_bytes()),
                _ => encode(out, ints, swap, i32::to_ne_bytes),
            }
        }
        BinaryType::Double => {
            let out = buffer(count * size)?;
            let doubles = object.slice::<f64>();
            match size {
                4 => encode(out, doubles, swap, |value| (value as f32).to_ne_bytes()),
                16 => encode(out, doubles, swap, extended_from_double),
                _ => encode(out, doubles, swap, f64::to_ne_bytes),
            }
        }
        BinaryType::Complex => {
            // Each part is written, and swapped, as its own double.
            let parts = std::slice::from_raw_parts(object.data() as *const f64, 2 * count);
            encode(buffer(2 * count * 8)?, parts, swap, f64::to_ne_bytes);
        }
        BinaryType::Raw | BinaryType::Character => {}
    }
    Ok(())
}

/// A double as an x86 `long double`, which `size = 16` reads and writes: the 80-bit extended
/// format (a 64-bit mantissa with an explicit leading bit, then sign and a 15-bit exponent)
/// in sixteen bytes, the last six zero.
fn extended_from_double(value: f64) -> [u8; 16] {
    let bits = value.to_bits();
    let fraction = bits & ((1 << 52) - 1);
    let (exponent, mantissa) = match (bits >> 52) & 0x7ff {
        0 if fraction == 0 => (0, 0),
        0 => {
            let shift = fraction.leading_zeros();
            (15372 - shift as u16, fraction << shift)
        }
        // The widening quiets a signalling NaN, which `NA_real_` is.
        0x7ff if fraction != 0 => (0x7fff, (0b11 << 62) | (fraction << 11)),
        0x7ff => (0x7fff, 1 << 63),
        exponent => (
            exponent as u16 + (16383 - 1023),
            (1 << 63) | (fraction << 11),
        ),
    };
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&mantissa.to_le_bytes());
    bytes[8..10].copy_from_slice(&(exponent | ((bits >> 63) as u16) << 15).to_le_bytes());
    bytes
}

/// The double nearest to an x86 `long double`.
fn double_from_extended(bytes: [u8; 16]) -> f64 {
    let mantissa = u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]);
    let tag = u16::from_le_bytes([bytes[8], bytes[9]]);
    let exponent = i32::from(tag & 0x7fff);
    let magnitude = if exponent != 0 && mantissa >> 63 == 0 {
        // The processor rejects a nonzero exponent without the leading mantissa bit.
        f64::NAN
    } else if exponent == 0x7fff {
        if mantissa << 1 == 0 {
            f64::INFINITY
        } else {
            f64::from_bits((0x7ff8 << 48) | ((mantissa >> 11) & ((1 << 52) - 1)))
        }
    } else {
        // Scaled in two steps so that neither power of two leaves the double range before the
        // product does.
        let power = exponent.max(1) - 16383 - 63;
        mantissa as f64 * 2f64.powi(power / 2) * 2f64.powi(power - power / 2)
    };
    if tag >> 15 == 0 {
        magnitude
    } else {
        -magnitude
    }
}

fn encode<T: Copy, const N: usize>(
    out: &mut [u8],
    values: &[T],
    swap: bool,
    bytes: impl Fn(T) -> [u8; N],
) {
    for (chunk, &value) in out.chunks_exact_mut(N).zip(values) {
        let mut element = bytes(value);
        if swap {
            element.reverse();
        }
        chunk.copy_from_slice(&element);
    }
}

// Method dispatch. A method pointer that is ry's own runs its device directly; any other is
// package code and runs through the host.

fn is_method<F: Copy>(method: F, own: F) -> bool {
    // SAFETY: both are function pointers of the same type, compared by address.
    unsafe {
        std::mem::transmute_copy::<F, usize>(&method) == std::mem::transmute_copy::<F, usize>(&own)
    }
}

fn missing(what: &str) -> Unwind {
    error(format!("'{what}' not enabled for this connection"))
}

unsafe fn call_native(con: Rconnection, method: NativeMethod<'_>) -> R<()> {
    (interp().hooks.connection_method)(con, method)
}

/// Runs the body of a Rust method that native code called, through the host, which turns an
/// `Err` into the jump native code expects.
unsafe fn from_native<T: Default>(body: impl FnOnce() -> R<T>) -> T {
    let mut body = Some(body);
    let mut value = T::default();
    (interp().hooks.enter_from_native)(&mut || {
        if let Some(body) = body.take() {
            value = body()?;
        }
        Ok(())
    });
    value
}

unsafe fn method_open(con: Rconnection) -> R<bool> {
    let method = (*con)
        .open
        .ok_or_else(|| error("open not enabled for this connection"))?;
    if is_method(method, builtin_open as OpenMethod) {
        return device_open(con);
    }
    let mut result = 0;
    call_native(
        con,
        NativeMethod::Open {
            method,
            result: &mut result,
        },
    )?;
    Ok(result != 0)
}

unsafe fn method_close(con: Rconnection) -> R<()> {
    match (*con).close {
        Some(method) if is_method(method, builtin_close as VoidMethod) => device_close(con),
        Some(method) => call_native(con, NativeMethod::Void(method)),
        None => {
            (*con).isopen = 0;
            Ok(())
        }
    }
}

unsafe fn method_destroy(con: Rconnection) -> R<()> {
    match (*con).destroy {
        Some(method) if is_method(method, builtin_destroy as VoidMethod) => Ok(()),
        Some(method) => call_native(con, NativeMethod::Void(method)),
        None => Ok(()),
    }
}

unsafe fn method_fgetc(con: Rconnection) -> R<c_int> {
    let mut byte = [0];
    if read_buffer(con, &mut byte) == 1 {
        return Ok(byte[0] as c_int);
    }
    let method = (*con).fgetc.ok_or_else(|| missing("getc"))?;
    if is_method(method, builtin_fgetc as IntMethod) {
        return device_fgetc(con);
    }
    if is_method(method, custom_fgetc as IntMethod) {
        return method_fgetc_internal(con);
    }
    let mut result = 0;
    call_native(
        con,
        NativeMethod::Int {
            method,
            result: &mut result,
        },
    )?;
    Ok(result)
}

unsafe fn method_fgetc_internal(con: Rconnection) -> R<c_int> {
    let method = (*con).fgetc_internal.ok_or_else(|| missing("getc"))?;
    if is_method(method, builtin_fgetc as IntMethod) {
        return device_fgetc(con);
    }
    let mut result = 0;
    call_native(
        con,
        NativeMethod::Int {
            method,
            result: &mut result,
        },
    )?;
    Ok(result)
}

unsafe fn method_seek(
    con: Rconnection,
    position: f64,
    origin: SeekOrigin,
    side: SeekSide,
) -> R<f64> {
    let method = (*con).seek.ok_or_else(|| missing("seek"))?;
    if is_method(method, builtin_seek as SeekMethod) {
        return device_seek(con, position, origin, side);
    }
    let mut result = 0.0;
    call_native(
        con,
        NativeMethod::Seek {
            method,
            position,
            origin: origin as c_int,
            rw: side as c_int,
            result: &mut result,
        },
    )?;
    Ok(result)
}

unsafe fn method_truncate(con: Rconnection) -> R<()> {
    let method = (*con)
        .truncate
        .ok_or_else(|| error("truncation not enabled for this connection"))?;
    if is_method(method, builtin_truncate as VoidMethod) {
        return device_truncate(con);
    }
    call_native(con, NativeMethod::Void(method))
}

unsafe fn method_fflush(con: Rconnection) -> R<c_int> {
    let Some(method) = (*con).fflush else {
        return Ok(0);
    };
    if is_method(method, builtin_fflush as IntMethod) {
        return device_flush(con).map(|()| 0);
    }
    let mut result = 0;
    call_native(
        con,
        NativeMethod::Int {
            method,
            result: &mut result,
        },
    )?;
    Ok(result)
}

unsafe fn method_read(con: Rconnection, buffer: &mut [u8]) -> R<usize> {
    let method = (*con).read.ok_or_else(|| missing("read"))?;
    if is_method(method, builtin_read as ReadMethod) {
        return device_read(con, buffer);
    }
    let length = buffer.len();
    let mut result = 0;
    call_native(
        con,
        NativeMethod::Read {
            method,
            buffer,
            result: &mut result,
        },
    )?;
    // A method that claims more than it was given would make every caller read past the end.
    Ok(result.min(length))
}

unsafe fn method_write(con: Rconnection, bytes: &[u8]) -> R<usize> {
    let method = (*con).write.ok_or_else(|| missing("write"))?;
    if is_method(method, builtin_write as WriteMethod) {
        return device_write(con, bytes, false);
    }
    let mut result = 0;
    call_native(
        con,
        NativeMethod::Write {
            method,
            bytes,
            result: &mut result,
        },
    )?;
    Ok(result)
}

/// Writes text the way `Rconn_printf` does: through `vfprintf`, which by default formats and
/// calls `write`, so the default goes straight to `write`. ry's own connections print through
/// the device, because a text output connection takes text but has no `write` method.
unsafe fn method_print(con: Rconnection, text: &[u8]) -> R<()> {
    let text = &*values::unescape_output(text);
    let default = default_vfprintf();
    match (*con).vfprintf {
        Some(method) if default.is_none_or(|default| !is_method(method, default)) => {
            let text = CString::new(text)
                .map_err(|_| error("embedded nul in a string written to a connection"))?;
            let mut result = 0;
            call_native(
                con,
                NativeMethod::Print {
                    method,
                    text: &text,
                    result: &mut result,
                },
            )
        }
        _ => match (*con).write {
            Some(method) if is_method(method, builtin_write as WriteMethod) => {
                device_write(con, text, true).map(drop)
            }
            _ => method_write(con, text).map(drop),
        },
    }
}

unsafe extern "C" fn builtin_open(con: Rconnection) -> Rboolean {
    from_native(|| device_open(con).map(Rboolean::from))
}

unsafe extern "C" fn builtin_close(con: Rconnection) {
    from_native(|| device_close(con))
}

/// The device itself is dropped when the slot is freed, so destroy has nothing left to do.
unsafe extern "C" fn builtin_destroy(_con: Rconnection) {}

unsafe extern "C" fn builtin_fgetc(con: Rconnection) -> c_int {
    from_native(|| device_fgetc(con))
}

unsafe extern "C" fn builtin_seek(
    con: Rconnection,
    position: f64,
    origin: c_int,
    rw: c_int,
) -> f64 {
    let origin = match origin {
        2 => SeekOrigin::Current,
        3 => SeekOrigin::End,
        _ => SeekOrigin::Start,
    };
    from_native(|| device_seek(con, position, origin, seek_side(rw)))
}

unsafe extern "C" fn builtin_truncate(con: Rconnection) {
    from_native(|| device_truncate(con))
}

unsafe extern "C" fn builtin_fflush(con: Rconnection) -> c_int {
    from_native(|| device_flush(con).map(|()| 0))
}

unsafe extern "C" fn builtin_read(
    buffer: *mut c_void,
    size: usize,
    count: usize,
    con: Rconnection,
) -> usize {
    from_native(|| {
        let bytes = size
            .checked_mul(count)
            .ok_or_else(|| error("read request too large"))?;
        if bytes == 0 {
            return Ok(0);
        }
        let slice = std::slice::from_raw_parts_mut(buffer as *mut u8, bytes);
        Ok(device_read(con, slice)? / size)
    })
}

unsafe extern "C" fn builtin_write(
    buffer: *const c_void,
    size: usize,
    count: usize,
    con: Rconnection,
) -> usize {
    from_native(|| {
        let bytes = size
            .checked_mul(count)
            .ok_or_else(|| error("write request too large"))?;
        if bytes == 0 {
            return Ok(0);
        }
        let slice = std::slice::from_raw_parts(buffer as *const u8, bytes);
        Ok(device_write(con, slice, false)? / size)
    })
}

fn seek_side(code: c_int) -> SeekSide {
    match code {
        1 => SeekSide::Read,
        2 => SeekSide::Write,
        _ => SeekSide::LastUsed,
    }
}

unsafe extern "C" fn null_open(_con: Rconnection) -> Rboolean {
    from_native(|| Err::<Rboolean, _>(error("open not enabled for this connection")))
}

unsafe extern "C" fn null_close(con: Rconnection) {
    (*con).isopen = 0;
}

unsafe extern "C" fn null_destroy(_con: Rconnection) {}

unsafe extern "C" fn custom_fgetc(con: Rconnection) -> c_int {
    from_native(|| method_fgetc_internal(con))
}

unsafe extern "C" fn null_fgetc(_con: Rconnection) -> c_int {
    from_native(|| Err::<c_int, _>(missing("getc")))
}

unsafe extern "C" fn null_seek(
    _con: Rconnection,
    _position: f64,
    _origin: c_int,
    _rw: c_int,
) -> f64 {
    from_native(|| Err::<f64, _>(missing("seek")))
}

unsafe extern "C" fn null_truncate(_con: Rconnection) {
    from_native(|| Err::<(), _>(error("truncation not enabled for this connection")))
}

unsafe extern "C" fn null_fflush(_con: Rconnection) -> c_int {
    0
}

unsafe extern "C" fn null_read(
    _buffer: *mut c_void,
    _size: usize,
    _count: usize,
    _con: Rconnection,
) -> usize {
    from_native(|| Err::<usize, _>(missing("read")))
}

unsafe extern "C" fn null_write(
    _buffer: *const c_void,
    _size: usize,
    _count: usize,
    _con: Rconnection,
) -> usize {
    from_native(|| Err::<usize, _>(missing("write")))
}

// The built-in devices.

enum Device {
    Standard(Standard),
    File(FileDevice),
    Raw(RawDevice),
    TextInput(TextInput),
    TextOutput(TextOutput),
    Pipe(PipeDevice),
    Fifo(FifoDevice),
    Loaded(LoadedDevice),
    Gzcon(GzconDevice),
    Socket(SocketDevice),
    ServerSocket(ServerSocketDevice),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Standard {
    Input,
    Output,
    Error,
}

/// `file()` and `gzfile()`: a path, and the stream while open.
struct FileDevice {
    path: PathBuf,
    /// `file("")`: an anonymous file, removed when closed.
    temporary: bool,
    /// `gzfile()`, `bzfile()` and `xzfile()`: writes compress in this format; reads decompress
    /// whatever format the file is in.
    encoding: Option<Compressed>,
    /// The `encoding` argument: text reads re-encode from this encoding to UTF-8, and printed
    /// text re-encodes to it.
    text_encoding: Option<String>,
    /// The conversion of printed text to `text_encoding`, while open for writing in text mode.
    /// It lives as long as the stream, so a stateful encoding writes its byte order mark once.
    output_converter: Option<Iconv>,
    /// The re-encoded text stops at input that is invalid in `text_encoding`; the read that
    /// reaches that point warns.
    invalid_input: bool,
    /// `file(raw = TRUE)`: reads never decompress.
    raw: bool,
    /// The compression level; a negative one is an xz "extreme" preset.
    compression: i32,
    stream: Option<Stream>,
}

enum Stream {
    Plain(PlainFile),
    Inflate(Inflate),
    Deflate {
        encoder: Box<Encoder>,
        position: u64,
    },
}

/// A compressing writer for each format the compressed file connections write.
enum Encoder {
    Gzip(GzEncoder<File>),
    Bzip2(BzEncoder<File>),
    Xz(XzWriter<File>),
    Zstd(zstd::stream::write::Encoder<'static, File>),
}

impl Encoder {
    fn finish(self) -> std::io::Result<()> {
        match self {
            Encoder::Gzip(encoder) => encoder.finish().map(drop),
            Encoder::Bzip2(encoder) => encoder.finish().map(drop),
            Encoder::Xz(encoder) => encoder.finish().map(drop),
            Encoder::Zstd(encoder) => encoder.finish().map(drop),
        }
    }
}

impl Write for Encoder {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        match self {
            Encoder::Gzip(encoder) => encoder.write(bytes),
            Encoder::Bzip2(encoder) => encoder.write(bytes),
            Encoder::Xz(encoder) => encoder.write(bytes),
            Encoder::Zstd(encoder) => encoder.write(bytes),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Encoder::Gzip(encoder) => encoder.flush(),
            Encoder::Bzip2(encoder) => encoder.flush(),
            Encoder::Xz(encoder) => encoder.flush(),
            Encoder::Zstd(encoder) => encoder.flush(),
        }
    }
}

/// A file read and written through separate positions, as GNU R's file connections are.
struct PlainFile {
    file: File,
    append: bool,
    read_position: u64,
    write_position: u64,
    /// Where the operating system's file offset is, so a seek happens only when needed.
    os_position: u64,
    last_was_write: bool,
    /// Bytes read ahead; `read_buffer[read_offset..]` start at `read_position`.
    read_buffer: Vec<u8>,
    read_offset: usize,
    /// Bytes written but not yet passed to the operating system; they end at `write_position`.
    write_buffer: Vec<u8>,
}

/// A file read through gzip decompression when it starts with gzip's magic bytes.
struct Inflate {
    /// Buffered, so [`peek`] can lend out the decoded bytes.
    reader: Box<dyn BufRead>,
    path: PathBuf,
    position: u64,
}

struct RawDevice {
    data: Vec<u8>,
    position: usize,
}

/// `gzcon()`: the connection it wraps, owned from then on. Reading decompresses the whole
/// stream when the connection opens; writing collects the data and compresses it on close.
struct GzconDevice {
    inner: Rconnection,
    inner_builtin: bool,
    level: u32,
    allow_plain: bool,
    data: Vec<u8>,
    position: usize,
}

/// `unz()` and `url()`. A zip member is read whole when the connection opens; a URL's body
/// streams in, and `data` holds the part of it not yet consumed.
struct LoadedDevice {
    source: LoadSource,
    data: Vec<u8>,
    position: usize,
    /// The rest of a URL's body, until it ends.
    body: Option<Box<dyn Read + Send>>,
}

/// Reads the next part of a streamed body once everything before it is consumed. A transfer
/// that fails midway ends the body with the warning GNU R's libcurl connection gives; the
/// caller raises it, then closes the connection and fails the read, as GNU R does.
fn refill(loaded: &mut LoadedDevice) -> Option<String> {
    if loaded.position < loaded.data.len() {
        return None;
    }
    let body = loaded.body.as_mut()?;
    loaded.position = 0;
    loaded.data.resize(READ_CHUNK, 0);
    match body.read(&mut loaded.data) {
        Ok(count) => {
            loaded.data.truncate(count);
            if count == 0 {
                loaded.body = None;
            }
            None
        }
        Err(failure) => {
            loaded.data.clear();
            loaded.body = None;
            let url = match &loaded.source {
                LoadSource::Url { url, .. } => http::normalized(url),
                LoadSource::ZipMember { member, .. } => member.clone(),
            };
            Some(format!("URL '{url}': status was '{failure}'"))
        }
    }
}

enum LoadSource {
    ZipMember { archive: PathBuf, member: String },
    Url { url: String, headers: Vec<String> },
}

struct TextInput {
    data: Vec<u8>,
    position: usize,
}

struct TextOutput {
    /// The completed lines as the character vector the target variable holds, with spare
    /// capacity so a line appends in place. Rebuilding it from bytes for every line made
    /// `capture.output` of n lines cost n squared string allocations.
    lines: Sexp,
    partial: Vec<u8>,
    /// The variable each completed line updates, which [`Table::trace`] keeps alive.
    target: Option<TextTarget>,
}

struct PipeDevice {
    command: CString,
    stream: *mut libc::FILE,
}

/// `fifo()`: the named pipe's path, `None` for `fifo("")`, and its descriptor while open.
/// Reads and writes go straight to the descriptor, as in GNU R, because a pipe cannot seek.
struct FifoDevice {
    path: Option<PathBuf>,
    file: Option<File>,
}

impl Drop for PipeDevice {
    fn drop(&mut self) {
        if !self.stream.is_null() {
            // SAFETY: the stream came from popen and is closed once.
            unsafe { libc::pclose(self.stream) };
        }
    }
}

/// `socketConnection()` and `socketAccept()`: a TCP stream, and the input received but not
/// yet read.
struct SocketDevice {
    peer: SocketPeer,
    /// Seconds a blocking read, a connect or an accept waits.
    timeout: f64,
    no_delay: bool,
    stream: Option<TcpStream>,
    input: Vec<u8>,
    input_position: usize,
}

/// Where a socket connection's stream comes from when it opens.
enum SocketPeer {
    Connect {
        host: String,
        port: u16,
    },
    /// `socketConnection(server = TRUE)`: the first client to connect to the port.
    Accept {
        port: u16,
    },
    /// `socketAccept()`: the stream exists before the connection does.
    Accepted,
}

/// `serverSocket()`: the listener, until the connection closes.
struct ServerSocketDevice {
    listener: Option<TcpListener>,
}

unsafe fn device<'a>(con: Rconnection) -> R<&'a mut Device> {
    let device = (*con).private as *mut Device;
    if device.is_null() {
        return Err(error("invalid connection"));
    }
    Ok(&mut *device)
}

/// The parts of an fopen-style mode string that matter.
#[derive(Clone, Copy, Debug)]
struct Mode {
    read: bool,
    write: bool,
    append: bool,
    truncate: bool,
    binary: bool,
}

fn parse_mode(mode: &[u8]) -> Option<Mode> {
    let plus = mode.contains(&b'+');
    let binary = mode.contains(&b'b');
    match mode.first()? {
        b'r' => Some(Mode {
            read: true,
            write: plus,
            append: false,
            truncate: false,
            binary,
        }),
        b'w' => Some(Mode {
            read: plus,
            write: true,
            append: false,
            truncate: true,
            binary,
        }),
        b'a' => Some(Mode {
            read: plus,
            write: true,
            append: true,
            truncate: false,
            binary,
        }),
        _ => None,
    }
}

pub(crate) fn os_message(failure: &std::io::Error) -> String {
    // On Windows the raw code is a Win32 error, not an errno, so strerror would name the wrong
    // failure (ERROR_PATH_NOT_FOUND, 3, reads "No such process"). The kind carries the errno
    // wording GNU R reports there.
    #[cfg(windows)]
    {
        use std::io::ErrorKind;
        let text = match failure.kind() {
            ErrorKind::NotFound => "No such file or directory",
            ErrorKind::PermissionDenied => "Permission denied",
            ErrorKind::AlreadyExists => "File exists",
            ErrorKind::InvalidInput => "Invalid argument",
            _ => {
                let text = failure.to_string();
                return match text.rfind(" (os error") {
                    Some(end) => text[..end].to_owned(),
                    None => text,
                };
            }
        };
        text.to_owned()
    }
    #[cfg(not(windows))]
    match failure.raw_os_error() {
        // SAFETY: strerror returns a valid C string for any error number.
        Some(code) => unsafe {
            String::from_utf8_lossy(CStr::from_ptr(libc::strerror(code)).to_bytes()).into_owned()
        },
        None => failure.to_string(),
    }
}

/// xz options at `level`, with the CRC32 integrity check GNU R writes. A negative level is
/// the extreme variant of its preset, as `xzfile(compression = -9)` asks liblzma for.
pub(crate) fn xz_options(level: i32) -> XzOptions {
    XzOptions {
        lzma_options: lzma_preset(level),
        check_type: CheckType::Crc32,
        ..XzOptions::default()
    }
}

/// liblzma's `lzma_lzma_preset` for `level`, with `LZMA_PRESET_EXTREME` when it is negative.
pub(crate) fn lzma_preset(level: i32) -> LzmaOptions {
    let preset = level.unsigned_abs();
    let mut options = LzmaOptions::with_preset(preset);
    if level < 0 {
        options.mode = EncodeMode::Normal;
        options.mf = MfType::Bt4;
        (options.nice_len, options.depth_limit) = if preset == 3 || preset == 5 {
            (192, 0)
        } else {
            (273, 512)
        };
    }
    options
}

fn io_error(failure: std::io::Error) -> Unwind {
    error(os_message(&failure))
}

/// Opens the device for the struct's current mode. A device that cannot open warns why and
/// returns false; the caller turns that into "cannot open the connection".
unsafe fn device_open(con: Rconnection) -> R<bool> {
    if let Some(message) = unsupported_conversion(con)? {
        return Err(error(message));
    }
    let mode_bytes = mode_of(con);
    let device = device(con)?;
    let Some(mode) = parse_mode(&mode_bytes) else {
        crate::conditions::warning(format!(
            "cannot open file '{}': Invalid argument",
            description_of(con)
        ))?;
        return Ok(false);
    };
    // `readLines` and `scan` ask for UTF-8 marks before they open a connection, and only
    // re-encoded text gets them, which a file connection alone produces.
    if !matches!(device, Device::File(_)) {
        (*con).UTF8out = 0;
    }
    match device {
        Device::File(file) => {
            if file.stream.is_some() {
                return Ok(true);
            }
            match open_file(file, mode) {
                Ok(stream) => {
                    let text_encoding = file.text_encoding.as_deref().filter(|_| !mode.binary);
                    // The request for UTF-8 marks outlives the close, as in GNU R.
                    if text_encoding.is_none() {
                        (*con).UTF8out = 0;
                    }
                    file.output_converter = text_encoding
                        .filter(|_| mode.write)
                        .and_then(|encoding| Iconv::open("UTF-8", encoding));
                    file.stream = Some(stream);
                }
                Err(failure) => {
                    let (path, reason) = (description_of(con), os_message(&failure));
                    crate::conditions::warning(match file.encoding {
                        None => format!("cannot open file '{path}': {reason}"),
                        Some(Compressed::Bzip2) => format!(
                            "cannot open bzip2-ed file '{path}', probable reason '{reason}'"
                        ),
                        Some(_) => format!(
                            "cannot open compressed file '{path}', probable reason '{reason}'"
                        ),
                    })?;
                    return Ok(false);
                }
            }
            (*con).canseek = 1;
        }
        Device::Pipe(pipe) => {
            if pipe.stream.is_null() {
                let kind: &CStr = if mode.write { c"w" } else { c"r" };
                pipe.stream = libc::popen(pipe.command.as_ptr(), kind.as_ptr());
                if pipe.stream.is_null() {
                    let failure = std::io::Error::last_os_error();
                    crate::conditions::warning(format!(
                        "cannot open pipe() cmd '{}': {}",
                        pipe.command.to_string_lossy(),
                        os_message(&failure)
                    ))?;
                    return Ok(false);
                }
            }
            (*con).canseek = 0;
            (*con).isopen = 1;
            (*con).canread = (!mode.write) as Rboolean;
            (*con).canwrite = mode.write as Rboolean;
            (*con).text = (!mode.binary) as Rboolean;
            return Ok(true);
        }
        Device::Fifo(fifo) => {
            if fifo.file.is_some() {
                return Ok(true);
            }
            // As in GNU R, only a writing mode creates the pipe, and `"r+"` reads only.
            let write = mode_bytes
                .first()
                .is_some_and(|first| matches!(first, b'w' | b'a'));
            let read = !write || mode_bytes.get(1) == Some(&b'+');
            let file = match fifo_open(
                fifo.path.as_deref(),
                read,
                write,
                &mode_bytes,
                (*con).blocking != 0,
            )? {
                Ok(file) => file,
                Err(message) => {
                    crate::conditions::warning(message)?;
                    return Ok(false);
                }
            };
            fifo.file = Some(file);
            (*con).canseek = 0;
            (*con).isopen = 1;
            (*con).canread = read as Rboolean;
            (*con).canwrite = write as Rboolean;
            (*con).text = (!mode.binary) as Rboolean;
            return Ok(true);
        }
        Device::Socket(socket) => {
            if socket.stream.is_none() && !socket_open(socket)? {
                return Ok(false);
            }
            if let Some(stream) = &socket.stream
                && socket.no_delay
            {
                stream.set_nodelay(true).map_err(io_error)?;
            }
            (*con).isopen = 1;
            (*con).canread = 1;
            (*con).canwrite = 1;
            (*con).canseek = 0;
            (*con).text = (!mode.binary) as Rboolean;
            return Ok(true);
        }
        Device::ServerSocket(server) => {
            return Ok(server.listener.is_some());
        }
        Device::Raw(_) => {
            (*con).isopen = 1;
            (*con).canread = mode.read as Rboolean;
            (*con).canwrite = mode.write as Rboolean;
            // A raw connection is always binary, whatever its mode says.
            (*con).text = 0;
            (*con).save = NO_SAVE;
            return Ok(true);
        }
        Device::Loaded(loaded) => {
            if mode.write {
                match loaded.source {
                    LoadSource::ZipMember { .. } => {
                        return Err(error("can only open zip file connections for reading"));
                    }
                    // GNU R prints this without a line break and then fails the open.
                    LoadSource::Url { .. } => {
                        cat_text(stderr_connection()?, b"can only open URLs for reading")?;
                        return Ok(false);
                    }
                }
            }
            let data = match &loaded.source {
                LoadSource::ZipMember { archive, member } => {
                    let archive_name = archive.to_string_lossy().into_owned();
                    let Ok(bytes) = std::fs::read(archive) else {
                        crate::conditions::warning(format!(
                            "cannot open zip file '{archive_name}'"
                        ))?;
                        return Ok(false);
                    };
                    let Some(data) = crate::utils::zip_member_named(&bytes, member) else {
                        crate::conditions::warning(format!(
                            "cannot locate file '{member}' in zip file '{archive_name}'"
                        ))?;
                        return Ok(false);
                    };
                    data
                }
                LoadSource::Url { url, headers } => match http::open(url, headers) {
                    Ok(opened) => {
                        loaded.body = Some(opened.body);
                        Vec::new()
                    }
                    Err(FetchError::Status(status)) => {
                        crate::conditions::warning(format!(
                            "cannot open URL '{url}': HTTP status was '{}'",
                            http::status_text(status)
                        ))?;
                        return Ok(false);
                    }
                    Err(FetchError::Transport { message, .. }) => {
                        crate::conditions::warning(format!(
                            "URL '{}': status was '{message}'",
                            http::normalized(url)
                        ))?;
                        return Ok(false);
                    }
                },
            };
            loaded.data = data;
            loaded.position = 0;
            (*con).canseek = 0;
            (*con).isopen = 1;
            (*con).canread = 1;
            (*con).canwrite = 0;
            (*con).text = (!mode.binary) as Rboolean;
            return Ok(true);
        }
        Device::Gzcon(gzcon) => {
            let inner = gzcon.inner;
            if (*inner).isopen == 0 {
                set_mode(inner, &mode_bytes);
                if !method_open(inner)? {
                    return Ok(false);
                }
            }
            gzcon.data.clear();
            gzcon.position = 0;
            if !mode.write {
                let mut raw = Vec::new();
                let mut chunk = vec![0u8; READ_CHUNK];
                loop {
                    let count = method_read(inner, &mut chunk)?;
                    if count == 0 {
                        break;
                    }
                    raw.extend_from_slice(&chunk[..count.min(chunk.len())]);
                }
                if raw.starts_with(&[0x1f, 0x8b]) {
                    let mut decoder = MultiGzDecoder::new(raw.as_slice());
                    if let Err(failure) = decoder.read_to_end(&mut gzcon.data) {
                        crate::conditions::warning(format!(
                            "invalid or incomplete compressed data: {failure}"
                        ))?;
                    }
                } else if gzcon.allow_plain {
                    gzcon.data = raw;
                } else {
                    crate::conditions::warning("file stream does not have gzip magic number")?;
                }
            }
            (*con).canseek = 0;
            (*con).isopen = 1;
            (*con).canread = (!mode.write) as Rboolean;
            (*con).canwrite = mode.write as Rboolean;
            (*con).save = NO_SAVE;
            return Ok(true);
        }
        Device::Standard(_) | Device::TextInput(_) | Device::TextOutput(_) => {}
    }
    (*con).isopen = 1;
    (*con).canread = mode.read as Rboolean;
    (*con).canwrite = mode.write as Rboolean;
    // A text connection is text even when opened "wb".
    (*con).text = (!mode.binary || matches!(device, Device::TextInput(_) | Device::TextOutput(_)))
        as Rboolean;
    (*con).save = NO_SAVE;
    Ok(true)
}

fn open_file(device: &mut FileDevice, mode: Mode) -> std::io::Result<Stream> {
    if let Some(encoding) = device.encoding.filter(|_| mode.write) {
        if mode.read {
            return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
        }
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(!mode.append)
            .append(mode.append)
            .open(&device.path)?;
        let level = device.compression;
        let encoder = match encoding {
            Compressed::Gzip => Encoder::Gzip(gzip_encoder(file, level.unsigned_abs())),
            Compressed::Bzip2 => Encoder::Bzip2(BzEncoder::new(
                file,
                bzip2::Compression::new(level.unsigned_abs().clamp(1, 9)),
            )),
            Compressed::Xz => Encoder::Xz(XzWriter::new(file, xz_options(level))?),
            Compressed::Zstd => Encoder::Zstd(zstd::stream::write::Encoder::new(file, level)?),
        };
        return Ok(Stream::Deflate {
            encoder: Box::new(encoder),
            position: 0,
        });
    }
    // `file()` decompresses only in text mode, so `readBin()` sees a compressed file's bytes;
    // the compressed file connections decompress in either mode.
    let decodes = device.encoding.is_some() || !(mode.binary || device.raw);
    if let Some(text_encoding) = device
        .text_encoding
        .as_deref()
        .filter(|_| mode.read && !mode.write && !mode.binary)
    {
        let mut bytes = Vec::new();
        open_inflate(&device.path)?.reader.read_to_end(&mut bytes)?;
        // GNU R skips a byte order mark itself for the encodings whose iconv conversion would
        // keep it as a character.
        let (text_encoding, mark): (&str, &[u8]) = match text_encoding {
            "UTF-8-BOM" => ("UTF-8", b"\xef\xbb\xbf"),
            "UCS-2LE" | "UTF-16LE" => (text_encoding, b"\xff\xfe"),
            _ => (text_encoding, b""),
        };
        let bytes = bytes.strip_prefix(mark).unwrap_or(&bytes);
        let (text, complete) = crate::system::convert_to_utf8_prefix(text_encoding, bytes)
            .ok_or_else(|| std::io::Error::from_raw_os_error(libc::EINVAL))?;
        device.invalid_input = !complete;
        return Ok(Stream::Inflate(Inflate {
            reader: Box::new(std::io::Cursor::new(text)),
            path: device.path.clone(),
            position: 0,
        }));
    }
    if mode.read && !mode.write && decodes && file_compression(&device.path)?.is_some() {
        return Ok(Stream::Inflate(open_inflate(&device.path)?));
    }
    let file = OpenOptions::new()
        .read(mode.read)
        .write(mode.write && !mode.append)
        .append(mode.append)
        .create(mode.write)
        .truncate(mode.truncate)
        .open(&device.path)?;
    let mut plain = PlainFile {
        file,
        append: mode.append,
        read_position: 0,
        write_position: 0,
        os_position: 0,
        last_was_write: false,
        read_buffer: Vec::new(),
        read_offset: 0,
        write_buffer: Vec::new(),
    };
    if mode.append {
        let end = plain.file.seek(SeekFrom::End(0))?;
        plain.os_position = end;
        plain.write_position = end;
    }
    Ok(Stream::Plain(plain))
}

/// The compressions a file opened for reading is decoded from, recognized by their magic bytes.
/// GNU R's `gzfile()` reads all of them, because `save()` and `usethis::use_data()` write
/// bzip2 and xz `.rda` files through it; zstd is R 4.5's addition.
#[derive(Clone, Copy)]
enum Compressed {
    Gzip,
    Bzip2,
    Xz,
    Zstd,
}

fn compression_of(magic: &[u8]) -> Option<Compressed> {
    if magic.starts_with(&[0x1f, 0x8b]) {
        Some(Compressed::Gzip)
    } else if magic.starts_with(b"BZh") {
        Some(Compressed::Bzip2)
    } else if magic.starts_with(&[0xFD, b'7', b'z', b'X', b'Z', 0x00]) {
        Some(Compressed::Xz)
    } else if magic.starts_with(&[0x28, 0xB5, 0x2F, 0xFD]) {
        Some(Compressed::Zstd)
    } else {
        None
    }
}

fn file_compression(path: &PathBuf) -> std::io::Result<Option<Compressed>> {
    let mut magic = [0u8; 6];
    let mut file = File::open(path)?;
    let mut filled = 0;
    while filled < magic.len() {
        let count = file.read(&mut magic[filled..])?;
        if count == 0 {
            break;
        }
        filled += count;
    }
    Ok(compression_of(magic.get(..filled).unwrap_or_default()))
}

/// `bytes` decoded when they start with a known compression's magic bytes, else unchanged.
pub fn decompress(bytes: &[u8]) -> std::io::Result<Cow<'_, [u8]>> {
    let Some(compression) = compression_of(bytes) else {
        return Ok(Cow::Borrowed(bytes));
    };
    let mut decoded = Vec::new();
    decoder(compression, Box::new(bytes))?.read_to_end(&mut decoded)?;
    Ok(Cow::Owned(decoded))
}

fn decoder<'a>(
    compression: Compressed,
    input: Box<dyn Read + 'a>,
) -> std::io::Result<Box<dyn Read + 'a>> {
    Ok(match compression {
        Compressed::Gzip => Box::new(MultiGzDecoder::new(input)),
        Compressed::Bzip2 => Box::new(MultiBzDecoder::new(input)),
        Compressed::Xz => Box::new(XzReader::new(input, true)),
        Compressed::Zstd => Box::new(zstd::stream::read::Decoder::new(input)?),
    })
}

/// A decompressing reader that reads an uncompressed file as it is, as GNU R's gzfile does.
fn open_inflate(path: &PathBuf) -> std::io::Result<Inflate> {
    let file = BufReader::new(File::open(path)?);
    let reader: Box<dyn BufRead> = match file_compression(path)? {
        // `unserialize` reads a few bytes at a time, and each read straight from a decoder pays
        // for a checksum update and a decoder step, so the decoded bytes are buffered.
        Some(compression) => Box::new(BufReader::with_capacity(
            1 << 16,
            decoder(compression, Box::new(file))?,
        )),
        None => Box::new(file),
    };
    Ok(Inflate {
        reader,
        path: path.clone(),
        position: 0,
    })
}

unsafe fn device_close(con: Rconnection) -> R<()> {
    (*con).isopen = 0;
    match device(con)? {
        Device::File(file) => {
            file.output_converter = None;
            let stream = file.stream.take();
            let finished = match stream {
                // GNU R reports a plain file's close status, but not a compressed stream's.
                Some(Stream::Plain(mut plain)) => {
                    (*con).status = 0;
                    // A write that fails only when the buffer drains on close is a warning in
                    // GNU R, which closes the file anyway.
                    if let Err(failure) = flush_writes(&mut plain) {
                        crate::conditions::warning(format!(
                            "Problem closing connection:  {}",
                            os_message(&failure)
                        ))?;
                    }
                    Ok(())
                }
                Some(Stream::Deflate { encoder, .. }) => encoder.finish(),
                Some(Stream::Inflate(_)) | None => Ok(()),
            };
            if file.temporary {
                // The file may already be gone, and an anonymous file has no one to tell.
                drop(std::fs::remove_file(&file.path));
            }
            finished.map_err(io_error)
        }
        Device::Fifo(fifo) => {
            if fifo.file.take().is_some() {
                (*con).status = 0;
            }
            Ok(())
        }
        Device::Pipe(pipe) => {
            if !pipe.stream.is_null() {
                let status = libc::pclose(pipe.stream);
                pipe.stream = null_mut();
                (*con).status = if status == -1 { NA_INTEGER } else { status };
            }
            Ok(())
        }
        Device::TextOutput(output) => {
            if !output.partial.is_empty() {
                let line = std::mem::take(&mut output.partial);
                push_text_line(output, &line)?;
                update_text_target(output)?;
            }
            if let Some(target) = output.target {
                set_text_target_lock(target, false);
            }
            Ok(())
        }
        Device::Loaded(loaded) => {
            loaded.data = Vec::new();
            loaded.position = 0;
            loaded.body = None;
            Ok(())
        }
        Device::Gzcon(gzcon) => {
            let inner = gzcon.inner;
            let data = std::mem::take(&mut gzcon.data);
            gzcon.position = 0;
            let written = if (*con).canwrite != 0 {
                let mut encoder = gzip_encoder(Vec::new(), gzcon.level);
                encoder
                    .write_all(&data)
                    .and_then(|()| encoder.finish())
                    .map_err(io_error)
                    .and_then(|compressed| method_write(inner, &compressed).map(drop))
            } else {
                Ok(())
            };
            let closed = if (*inner).isopen != 0 {
                method_close(inner)
            } else {
                Ok(())
            };
            written.and(closed)
        }
        Device::Socket(socket) => {
            socket.stream = None;
            socket.input = Vec::new();
            socket.input_position = 0;
            Ok(())
        }
        Device::ServerSocket(server) => {
            server.listener = None;
            Ok(())
        }
        Device::Standard(_) | Device::Raw(_) | Device::TextInput(_) => Ok(()),
    }
}

unsafe fn device_fgetc(con: Rconnection) -> R<c_int> {
    let mut byte = [0u8];
    Ok(if device_read(con, &mut byte)? == 1 {
        byte[0] as c_int
    } else {
        EOF
    })
}

/// Reads up to `buffer.len()` bytes, fewer only at the end of the data.
unsafe fn device_read(con: Rconnection, buffer: &mut [u8]) -> R<usize> {
    let buffered = read_buffer(con, buffer);
    if buffered > 0 {
        let rest = buffer.get_mut(buffered..).unwrap_or_default();
        return Ok(if rest.is_empty() {
            buffered
        } else {
            buffered + device_read(con, rest)?
        });
    }
    match device(con)? {
        Device::Standard(Standard::Input) => match crate::session::read_script_input(buffer) {
            Some(count) => Ok(count),
            None if crate::console_server::interactive() => {
                Ok(crate::console_server::read_stdin(buffer))
            }
            None => read_fully(&mut std::io::stdin().lock(), buffer).map_err(io_error),
        },
        Device::Standard(_) => Err(error("cannot read from this connection")),
        Device::File(file) => match &mut file.stream {
            Some(Stream::Plain(plain)) => plain_read(plain, buffer).map_err(io_error),
            Some(Stream::Inflate(inflate)) => {
                let count = read_fully(&mut inflate.reader, buffer).map_err(io_error)?;
                inflate.position += count as u64;
                if count < buffer.len() && file.invalid_input {
                    file.invalid_input = false;
                    let description = CStr::from_ptr((*con).description).to_string_lossy();
                    crate::conditions::warning(format!(
                        "invalid input found on input connection '{description}'"
                    ))?;
                }
                Ok(count)
            }
            Some(Stream::Deflate { .. }) => Err(error("cannot read from this connection")),
            None => Err(error("connection is not open")),
        },
        Device::Loaded(loaded) => {
            if let Some(message) = refill(loaded) {
                crate::conditions::warning(message)?;
                (*con).isopen = 0;
                return Err(error("cannot read from connection"));
            }
            let available = loaded.data.get(loaded.position..).unwrap_or_default();
            let count = available.len().min(buffer.len());
            buffer[..count].copy_from_slice(&available[..count]);
            loaded.position += count;
            Ok(count)
        }
        Device::Raw(RawDevice { data, position })
        | Device::TextInput(TextInput { data, position })
        | Device::Gzcon(GzconDevice { data, position, .. }) => {
            let available = data.get(*position..).unwrap_or_default();
            let count = available.len().min(buffer.len());
            buffer[..count].copy_from_slice(&available[..count]);
            *position += count;
            Ok(count)
        }
        Device::TextOutput(_) => Err(error("cannot read from this connection")),
        Device::Pipe(pipe) => {
            if pipe.stream.is_null() {
                return Err(error("connection is not open"));
            }
            Ok(libc::fread(
                buffer.as_mut_ptr().cast(),
                1,
                buffer.len(),
                pipe.stream,
            ))
        }
        Device::Fifo(fifo) => {
            let file = fifo
                .file
                .as_mut()
                .ok_or_else(|| error("connection is not open"))?;
            match file.read(buffer) {
                Ok(count) => Ok(count),
                // A non-blocking pipe with nothing written yet has nothing to read.
                Err(failure) if failure.kind() == std::io::ErrorKind::WouldBlock => Ok(0),
                Err(failure) => Err(io_error(failure)),
            }
        }
        Device::Socket(socket) => socket_read(con, socket, buffer),
        // A server socket has no reading or printing methods in GNU R.
        Device::ServerSocket(_) => Err(missing("getc")),
    }
}

fn read_fully(reader: &mut dyn Read, buffer: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match reader.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(count) => filled += count,
            Err(failure) if failure.kind() == std::io::ErrorKind::Interrupted => {}
            Err(failure) => return Err(failure),
        }
    }
    Ok(filled)
}

fn plain_read(plain: &mut PlainFile, buffer: &mut [u8]) -> std::io::Result<usize> {
    if plain.last_was_write {
        flush_writes(plain)?;
        plain.last_was_write = false;
    }
    let mut done = 0;
    while done < buffer.len() {
        if plain.read_offset == plain.read_buffer.len() {
            plain.read_buffer.clear();
            plain.read_offset = 0;
            seek_os(plain, plain.read_position)?;
            if buffer.len() - done >= READ_CHUNK {
                let count = read_fully(&mut plain.file, &mut buffer[done..])?;
                plain.os_position += count as u64;
                plain.read_position += count as u64;
                done += count;
                break;
            }
            plain.read_buffer.resize(READ_CHUNK, 0);
            // One read, not a full chunk: a terminal or pipe has only what was written so far,
            // and a reader waiting for one line must not wait for the chunk to fill.
            let count = loop {
                match plain.file.read(&mut plain.read_buffer) {
                    Err(failure) if failure.kind() == std::io::ErrorKind::Interrupted => {}
                    result => break result?,
                }
            };
            plain.read_buffer.truncate(count);
            plain.os_position += count as u64;
            if count == 0 {
                break;
            }
        }
        let available = &plain.read_buffer[plain.read_offset..];
        let count = available.len().min(buffer.len() - done);
        buffer[done..done + count].copy_from_slice(&available[..count]);
        plain.read_offset += count;
        plain.read_position += count as u64;
        done += count;
    }
    Ok(done)
}

fn seek_os(plain: &mut PlainFile, position: u64) -> std::io::Result<()> {
    if plain.os_position != position {
        plain.file.seek(SeekFrom::Start(position))?;
        plain.os_position = position;
    }
    Ok(())
}

fn flush_writes(plain: &mut PlainFile) -> std::io::Result<()> {
    if plain.write_buffer.is_empty() {
        return Ok(());
    }
    let pending = std::mem::take(&mut plain.write_buffer);
    if plain.append {
        plain.file.write_all(&pending)?;
        plain.os_position = plain.file.stream_position()?;
        plain.write_position = plain.os_position;
    } else {
        seek_os(plain, plain.write_position - pending.len() as u64)?;
        plain.file.write_all(&pending)?;
        plain.os_position = plain.write_position;
    }
    Ok(())
}

/// Writes bytes, or printed text when `printing`, which is the only way into a text output
/// connection, as in GNU R. Standard output is the console itself, past any `sink`, as in GNU R.
unsafe fn device_write(con: Rconnection, bytes: &[u8], printing: bool) -> R<usize> {
    match device(con)? {
        Device::Standard(Standard::Input) => Err(error("cannot write to this connection")),
        Device::Standard(Standard::Output) => {
            crate::write_terminal(bytes, false);
            Ok(bytes.len())
        }
        Device::Standard(Standard::Error) => {
            // `stderr()` is where messages go, so it follows `sink(type = "message")`.
            write_message(bytes);
            Ok(bytes.len())
        }
        Device::File(file) => {
            let length = bytes.len();
            // Printed text is one conversion unit, as each `Rconn_printf` is in GNU R: what
            // follows a character the encoding cannot hold is dropped with a warning.
            let mut converted = Vec::new();
            let mut unconvertible = false;
            let bytes = match file.output_converter.as_mut().filter(|_| printing) {
                Some(converter) => {
                    let mut rest = bytes;
                    unconvertible = convert_all(converter, &mut rest, &mut converted).is_err();
                    &converted[..]
                }
                None => bytes,
            };
            match &mut file.stream {
                Some(Stream::Plain(plain)) => {
                    if !plain.last_was_write {
                        plain.read_buffer.clear();
                        plain.read_offset = 0;
                        plain.last_was_write = true;
                    }
                    plain.write_buffer.extend_from_slice(bytes);
                    plain.write_position += bytes.len() as u64;
                    if plain.write_buffer.len() >= READ_CHUNK {
                        flush_writes(plain).map_err(io_error)?;
                    }
                }
                Some(Stream::Deflate { encoder, position }) => {
                    encoder.write_all(bytes).map_err(io_error)?;
                    *position += bytes.len() as u64;
                }
                Some(Stream::Inflate(_)) => return Err(error("cannot write to this connection")),
                None => return Err(error("connection is not open")),
            }
            if unconvertible {
                crate::conditions::warning("invalid char string in output conversion")?;
            }
            Ok(length)
        }
        Device::Raw(raw) => {
            let end = raw.position + bytes.len();
            if end > raw.data.len() {
                raw.data.resize(end, 0);
            }
            raw.data[raw.position..end].copy_from_slice(bytes);
            raw.position = end;
            Ok(bytes.len())
        }
        Device::TextInput(_) | Device::Loaded(_) => Err(error("cannot write to this connection")),
        Device::Gzcon(gzcon) => {
            gzcon.data.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        Device::TextOutput(_) if !printing => Err(missing("write")),
        Device::TextOutput(output) => {
            let mut completed = false;
            for &byte in bytes {
                if byte == b'\n' {
                    let line = std::mem::take(&mut output.partial);
                    push_text_line(output, &line)?;
                    completed = true;
                } else {
                    output.partial.push(byte);
                }
            }
            if completed {
                update_text_target(output)?;
            }
            Ok(bytes.len())
        }
        Device::Pipe(pipe) => {
            if pipe.stream.is_null() {
                return Err(error("connection is not open"));
            }
            Ok(libc::fwrite(
                bytes.as_ptr().cast(),
                1,
                bytes.len(),
                pipe.stream,
            ))
        }
        Device::Fifo(fifo) => {
            let file = fifo
                .file
                .as_mut()
                .ok_or_else(|| error("connection is not open"))?;
            file.write_all(bytes).map_err(io_error)?;
            Ok(bytes.len())
        }
        Device::Socket(socket) => {
            let stream = socket
                .stream
                .as_mut()
                .ok_or_else(|| error("connection is not open"))?;
            stream
                .set_write_timeout(socket_duration(socket.timeout))
                .map_err(io_error)?;
            stream.write_all(bytes).map_err(io_error)?;
            Ok(bytes.len())
        }
        Device::ServerSocket(_) => Err(error("printing not enabled for this connection")),
    }
}

unsafe fn update_text_target(output: &TextOutput) -> R<()> {
    let Some(target) = output.target else {
        return Ok(());
    };
    set_text_target_lock(target, false);
    crate::eval::define(target.symbol, output.lines, target.env)?;
    // GNU R locks the variable while the connection is open, which also keeps R code from
    // changing the vector this connection appends to in place.
    set_text_target_lock(target, true);
    Ok(())
}

unsafe fn set_text_target_lock(target: TextTarget, locked: bool) {
    if let Some(cell) = crate::heap().frame_cell(target.env, target.symbol) {
        cell.set_gp_bits(gp::BINDING_LOCKED, locked);
    }
}

/// Appends one completed line. The vector grows in place unless it is full or something besides
/// the target variable also holds it, since R code may have kept the value it read earlier.
unsafe fn push_text_line(output: &mut TextOutput, line: &[u8]) -> R<()> {
    let heap = crate::heap();
    // GNU R's `mkCharLocal` marks a line of a UTF-8 session UTF-8, whatever its bytes.
    let charsxp = values::mkchar_bytes(line, Encoding::Utf8)?;
    heap.root(charsxp);
    let count = values::length(output.lines);
    if !heap.is_resizable(output.lines)
        || output.lines.capacity() <= count as isize
        || values::maybe_shared(output.lines)
    {
        output.lines = text_lines_with_room(output.lines, count, (count * 2).max(16))?;
    }
    heap.resize_vector(output.lines, count as isize + 1)?;
    heap.set_element(output.lines, count, charsxp);
    Ok(())
}

/// A gzip writer whose header names Unix as the operating system, the byte zlib writes for
/// GNU R, so a compressed file has the same bytes on every platform.
fn gzip_encoder<W: Write>(sink: W, level: u32) -> GzEncoder<W> {
    GzBuilder::new()
        .operating_system(3)
        .write(sink, Compression::new(level))
}

/// A resizable copy of the first `count` lines of `lines`, with room for `capacity`.
unsafe fn text_lines_with_room(lines: Sexp, count: usize, capacity: usize) -> R<Sexp> {
    let heap = crate::heap();
    let copy = heap.alloc_resizable_vector(SexpType::String, capacity.max(count) as isize)?;
    heap.root(copy);
    heap.resize_vector(copy, count as isize)?;
    for index in 0..count {
        heap.set_element(copy, index, values::string_elt(lines, index));
    }
    Ok(copy)
}

unsafe fn device_seek(
    con: Rconnection,
    position: f64,
    origin: SeekOrigin,
    side: SeekSide,
) -> R<f64> {
    let query = position.is_nan();
    match device(con)? {
        Device::Standard(_)
        | Device::Pipe(_)
        | Device::Fifo(_)
        | Device::Loaded(_)
        | Device::Gzcon(_)
        | Device::Socket(_)
        | Device::ServerSocket(_) => Err(missing("seek")),
        Device::TextInput(_) | Device::TextOutput(_) => {
            if !query && position >= 0.0 {
                return Err(error("seek is not relevant for text connection"));
            }
            Ok(0.0)
        }
        Device::Raw(raw) => {
            let current = raw.position as f64;
            if query {
                return Ok(current);
            }
            let target = match origin {
                SeekOrigin::Start => position,
                SeekOrigin::Current => current + position,
                SeekOrigin::End => raw.data.len() as f64 + position,
            };
            if target < 0.0 || target > raw.data.len() as f64 {
                return Err(error(
                    "attempt to seek outside the range of the raw connection",
                ));
            }
            raw.position = target as usize;
            Ok(current)
        }
        Device::File(file) => match &mut file.stream {
            Some(Stream::Plain(plain)) => {
                flush_writes(plain).map_err(io_error)?;
                let use_write = match side {
                    SeekSide::Read => false,
                    SeekSide::Write => true,
                    SeekSide::LastUsed => plain.last_was_write,
                };
                let current = if use_write {
                    plain.write_position
                } else {
                    plain.read_position
                };
                if query {
                    return Ok(current as f64);
                }
                let base = match origin {
                    SeekOrigin::Start => 0.0,
                    SeekOrigin::Current => current as f64,
                    SeekOrigin::End => plain.file.metadata().map_err(io_error)?.len() as f64,
                };
                let target = base + position;
                if target < 0.0 {
                    return Err(error("seek to a negative position"));
                }
                if use_write {
                    plain.write_position = target as u64;
                } else {
                    plain.read_position = target as u64;
                    plain.read_buffer.clear();
                    plain.read_offset = 0;
                }
                Ok(current as f64)
            }
            Some(Stream::Inflate(inflate)) => {
                let current = inflate.position as f64;
                if query {
                    return Ok(current);
                }
                let target = match origin {
                    SeekOrigin::Start => position,
                    SeekOrigin::Current => current + position,
                    SeekOrigin::End => {
                        return Err(error(
                            "whence = \"end\" is not implemented for gzfile connections",
                        ));
                    }
                };
                if target < 0.0 {
                    return Err(error("seek to a negative position"));
                }
                let target = target as u64;
                if target < inflate.position {
                    *inflate = open_inflate(&inflate.path).map_err(io_error)?;
                }
                let skip = target - inflate.position;
                let skipped =
                    std::io::copy(&mut (&mut inflate.reader).take(skip), &mut std::io::sink())
                        .map_err(io_error)?;
                inflate.position += skipped;
                Ok(current)
            }
            Some(Stream::Deflate {
                position: current, ..
            }) => {
                if query {
                    return Ok(*current as f64);
                }
                Err(error(
                    "seek on a gzfile connection open for writing is not supported",
                ))
            }
            None => Err(error("connection is not open")),
        },
    }
}

unsafe fn device_truncate(con: Rconnection) -> R<()> {
    if (*con).isopen == 0 || (*con).canwrite == 0 {
        return Err(error("can only truncate connections open for writing"));
    }
    match device(con)? {
        Device::File(FileDevice {
            stream: Some(Stream::Plain(plain)),
            ..
        }) => {
            flush_writes(plain).map_err(io_error)?;
            let position = if plain.last_was_write {
                plain.write_position
            } else {
                plain.read_position
            };
            plain.file.set_len(position).map_err(io_error)?;
            plain.read_buffer.clear();
            plain.read_offset = 0;
            Ok(())
        }
        Device::Raw(raw) => {
            raw.data.truncate(raw.position);
            Ok(())
        }
        _ => Err(error("truncation not enabled for this connection")),
    }
}

unsafe fn device_flush(con: Rconnection) -> R<()> {
    match device(con)? {
        Device::File(FileDevice {
            stream: Some(Stream::Plain(plain)),
            ..
        }) => {
            flush_writes(plain).map_err(io_error)?;
            plain.file.flush().map_err(io_error)
        }
        Device::File(FileDevice {
            stream: Some(Stream::Deflate { encoder, .. }),
            ..
        }) => encoder.flush().map_err(io_error),
        Device::Pipe(pipe) if !pipe.stream.is_null() => {
            libc::fflush(pipe.stream);
            Ok(())
        }
        Device::Standard(Standard::Output) => {
            // Console output that cannot be flushed has nowhere else to go, as in GNU R.
            drop(std::io::stdout().flush());
            Ok(())
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        std::mem::{offset_of, size_of},
    };

    /// The Rust mirror of `struct Rconn` must have GNU R's layout, which the ryconn test
    /// package's `layout.expected` records from GNU R's own header.
    #[test]
    fn the_struct_matches_gnu_r_layout() {
        let expected = include_str!("../../libr/tests/packages/ryconn/layout.expected");
        let actual: Vec<(&str, usize)> = vec![
            ("sizeof", size_of::<Rconn>()),
            ("class", offset_of!(Rconn, class)),
            ("description", offset_of!(Rconn, description)),
            ("enc", offset_of!(Rconn, enc)),
            ("mode", offset_of!(Rconn, mode)),
            ("text", offset_of!(Rconn, text)),
            ("isopen", offset_of!(Rconn, isopen)),
            ("incomplete", offset_of!(Rconn, incomplete)),
            ("canread", offset_of!(Rconn, canread)),
            ("canwrite", offset_of!(Rconn, canwrite)),
            ("canseek", offset_of!(Rconn, canseek)),
            ("blocking", offset_of!(Rconn, blocking)),
            ("isGzcon", offset_of!(Rconn, isGzcon)),
            ("open", offset_of!(Rconn, open)),
            ("close", offset_of!(Rconn, close)),
            ("destroy", offset_of!(Rconn, destroy)),
            ("vfprintf", offset_of!(Rconn, vfprintf)),
            ("fgetc", offset_of!(Rconn, fgetc)),
            ("fgetc_internal", offset_of!(Rconn, fgetc_internal)),
            ("seek", offset_of!(Rconn, seek)),
            ("truncate", offset_of!(Rconn, truncate)),
            ("fflush", offset_of!(Rconn, fflush)),
            ("read", offset_of!(Rconn, read)),
            ("write", offset_of!(Rconn, write)),
            ("nPushBack", offset_of!(Rconn, nPushBack)),
            ("posPushBack", offset_of!(Rconn, posPushBack)),
            ("PushBack", offset_of!(Rconn, PushBack)),
            ("save", offset_of!(Rconn, save)),
            ("save2", offset_of!(Rconn, save2)),
            ("encname", offset_of!(Rconn, encname)),
            ("inconv", offset_of!(Rconn, inconv)),
            ("outconv", offset_of!(Rconn, outconv)),
            ("iconvbuff", offset_of!(Rconn, iconvbuff)),
            ("oconvbuff", offset_of!(Rconn, oconvbuff)),
            ("next", offset_of!(Rconn, next)),
            ("init_out", offset_of!(Rconn, init_out)),
            ("navail", offset_of!(Rconn, navail)),
            ("inavail", offset_of!(Rconn, inavail)),
            ("EOF_signalled", offset_of!(Rconn, EOF_signalled)),
            ("UTF8out", offset_of!(Rconn, UTF8out)),
            ("id", offset_of!(Rconn, id)),
            ("ex_ptr", offset_of!(Rconn, ex_ptr)),
            ("private", offset_of!(Rconn, private)),
            ("status", offset_of!(Rconn, status)),
            ("buff", offset_of!(Rconn, buff)),
            ("buff_len", offset_of!(Rconn, buff_len)),
            ("buff_stored_len", offset_of!(Rconn, buff_stored_len)),
            ("buff_pos", offset_of!(Rconn, buff_pos)),
        ];
        for (name, offset) in actual {
            let line = expected
                .lines()
                .find(|line| line.split(' ').next() == Some(name))
                .unwrap_or_else(|| panic!("{name} is not in the expected layout"));
            let recorded: usize = line
                .split(' ')
                .nth(1)
                .and_then(|text| text.parse().ok())
                .unwrap_or_else(|| panic!("a malformed layout line: {line}"));
            assert_eq!(offset, recorded, "{name}");
        }
    }
}
