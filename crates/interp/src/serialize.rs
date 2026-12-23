//! R's serialization format (versions 2 and 3, XDR, binary and ASCII), and the lazy-load
//! databases installed packages keep their R objects in. Byte-compiled closures from GNU R are
//! read back as their source expressions, which ry compiles itself.

use {
    crate::{
        builtins::{BuiltinDef, Call, builtin, internal},
        code_image::{self, Source},
        connections::Rconnection,
        eval::{self, on_large_stack},
        unwind::{R, Unwind, error},
        values::{self, alloc, length, nil, symbols, unbound},
    },
    flate2::{Decompress, FlushDecompress, Status, read::ZlibDecoder},
    heap::{
        object::{Sexp, SexpType, gp},
        strings::Encoding,
    },
    rustc_hash::FxHashMap,
    smallvec::SmallVec,
    std::io::Read,
};

pub const BUILTINS: &[BuiltinDef] = &[
    builtin("lazyLoadDBfetch", 4, do_lazy_load_fetch),
    internal("unserializeFromConn", 2, do_unserialize_from_conn),
    internal("serializeInfoFromConn", 1, do_stream_info),
    internal("loadInfoFromConn2", 1, do_stream_info),
    internal("unserialize", 2, do_unserialize),
    internal("lazyLoadDBflush", 1, |call| unsafe {
        forget_database(&values::require_str(call.arg(0), "file")?);
        Ok(nil())
    })
    .invisible(),
    internal("loadFromConn2", 3, do_load_from_conn).invisible(),
    internal("load", 2, do_load).invisible(),
    internal("getVarsFromFrame", 3, do_get_vars_from_frame),
    internal("memCompress", 2, do_mem_compress),
    internal("memDecompress", 2, do_mem_decompress),
];

/// The fewest bytes an item takes in the binary formats: its flags word.
const ITEM_BYTES: usize = 4;

// Special item codes.
const REFSXP: u32 = 255;
const NILVALUE_SXP: u32 = 254;
const GLOBALENV_SXP: u32 = 253;
const UNBOUNDVALUE_SXP: u32 = 252;
const MISSINGARG_SXP: u32 = 251;
const BASENAMESPACE_SXP: u32 = 250;
const NAMESPACESXP: u32 = 249;
const PACKAGESXP: u32 = 248;
const PERSISTSXP: u32 = 247;
const CLASSREFSXP: u32 = 246;
const GENERICREFSXP: u32 = 245;
const BCREPDEF: u32 = 244;
const EMPTYENV_SXP: u32 = 242;
const BASEENV_SXP: u32 = 241;
const ATTRLANGSXP: u32 = 240;
const ATTRLISTSXP: u32 = 239;
const ALTREP_SXP: u32 = 238;
const BCREPREF: u32 = 243;

const IS_OBJECT: u32 = 1 << 8;
const HAS_ATTR: u32 = 1 << 9;
const HAS_TAG: u32 = 1 << 10;
/// The bits of a promise that GNU R writes: whether its evaluation is under way or was interrupted.
const GNU_PROMISE_BITS: u16 = 0b11;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Xdr,
    Binary,
    Ascii,
}

struct Reader<'a> {
    input: Input<'a>,
    format: Format,
    references: Vec<Sexp>,
    hook: Sexp,
    /// The closures read so far, in the order they were made, when the caller asked for them
    /// (see [`unserialize_with_closures`]).
    closures: Option<Vec<Sexp>>,
}

/// GNU R's message for serialized data in memory that ends too early.
const MEMORY_END: &str = "read error";

/// Where a stream's bytes come from. A connection is read only as far as the object goes, so
/// the next object on it, or a peer's next message on a socket, stays unread.
enum Input<'a> {
    Slice {
        bytes: &'a [u8],
        position: usize,
    },
    Connection {
        con: Rconnection,
        buffer: Vec<u8>,
        /// The bytes the connection has read ahead (see [`crate::connections::peek`]), of which
        /// the first `used` are taken but not yet consumed. Serving small reads from it skips a
        /// connection dispatch per read, which made `unserialize` on a gzip file read its input
        /// a few bytes per call. It borrows the connection's buffer, so it is valid only until
        /// [`Reader::settle`] consumes it, which happens before anything else touches `con`.
        window: &'static [u8],
        used: usize,
    },
}

impl Reader<'_> {
    /// The next `count` bytes. Records read from a lazy-load database or a raw vector are
    /// slices, and reading them is most of what loading a package does, so that case is inlined
    /// and a connection goes through [`Reader::take_connection`].
    #[inline(always)]
    fn take(&mut self, count: usize) -> R<&[u8]> {
        match &mut self.input {
            Input::Slice { bytes, position } => {
                let start = *position;
                match start
                    .checked_add(count)
                    .and_then(|end| bytes.get(start..end))
                {
                    Some(slice) => {
                        *position = start + count;
                        Ok(slice)
                    }
                    None => Err(error(MEMORY_END)),
                }
            }
            Input::Connection { .. } => self.take_connection(count),
        }
    }

    #[inline(always)]
    fn take_array<const N: usize>(&mut self) -> R<[u8; N]> {
        let bytes = self.take(N)?;
        let mut array = [0u8; N];
        array.copy_from_slice(bytes);
        Ok(array)
    }

    #[inline(never)]
    fn take_connection(&mut self, count: usize) -> R<&[u8]> {
        if !self.window_holds(count) {
            self.settle()?;
            let Input::Connection { con, window, .. } = &mut self.input else {
                return Err(error(MEMORY_END));
            };
            // SAFETY: the connection stays open while the reader runs, and the window is
            // consumed before the connection is used any other way.
            if let Some(peeked) = unsafe { crate::connections::peek(*con)? } {
                *window = peeked;
            }
        }
        let Input::Connection {
            con,
            buffer,
            window,
            used,
        } = &mut self.input
        else {
            return Err(error(MEMORY_END));
        };
        if window.len() - *used >= count {
            let start = *used;
            *used += count;
            return Ok(&window[start..start + count]);
        }
        // A read longer than what the connection has buffered goes through the connection,
        // which hands out the buffered bytes first. Nothing of the window is used yet.
        *window = &[];
        // The buffer grows a block at a time, so a corrupt length runs into the end of the
        // input instead of allocating it all at once.
        const BLOCK: usize = 1 << 20;
        buffer.clear();
        while buffer.len() < count {
            let start = buffer.len();
            let step = (count - start).min(BLOCK);
            buffer.resize(start + step, 0);
            // SAFETY: the connection stays open while the reader runs.
            if unsafe { crate::connections::read_all(*con, &mut buffer[start..])? } != step {
                return Err(self.end_of_input());
            }
        }
        Ok(buffer)
    }

    fn next_byte(&mut self) -> R<Option<u8>> {
        match &mut self.input {
            Input::Slice { bytes, position } => {
                let byte = bytes.get(*position).copied();
                *position += byte.is_some() as usize;
                Ok(byte)
            }
            Input::Connection { .. } => {
                self.settle()?;
                let Input::Connection { con, .. } = &self.input else {
                    return Ok(None);
                };
                let mut byte = [0u8];
                // SAFETY: the connection stays open while the reader runs.
                let count = unsafe { crate::connections::read_all(*con, &mut byte)? };
                Ok((count == 1).then_some(byte[0]))
            }
        }
    }

    fn expect_byte(&mut self) -> R<u8> {
        self.next_byte()?.ok_or_else(|| self.end_of_input())
    }

    /// GNU R's error for a stream that ends too early, which depends on where it is read from.
    fn end_of_input(&self) -> Unwind {
        match &self.input {
            // SAFETY: the connection stays open while the reader runs.
            Input::Connection { con, .. } if unsafe { (**con).text } == 0 => {
                error("error reading from connection")
            }
            _ => error(MEMORY_END),
        }
    }

    fn window_holds(&self, count: usize) -> bool {
        match &self.input {
            Input::Connection { window, used, .. } => window.len() - used >= count,
            Input::Slice { .. } => false,
        }
    }

    /// Moves the connection past the bytes taken from its window and drops the window, so the
    /// connection's position is exactly after what the reader has read.
    fn settle(&mut self) -> R<()> {
        if let Input::Connection {
            con, window, used, ..
        } = &mut self.input
            && !window.is_empty()
        {
            let count = std::mem::take(used);
            *window = &[];
            // SAFETY: the connection stays open while the reader runs.
            unsafe { crate::connections::consume(*con, count)? };
        }
        Ok(())
    }

    /// The next whitespace-separated word of an ASCII stream, consuming the whitespace that
    /// ends it, without which the stream is incomplete.
    fn ascii_word(&mut self) -> R<String> {
        let mut word = Vec::new();
        loop {
            let byte = self.expect_byte()?;
            if !byte.is_ascii_whitespace() {
                word.push(byte);
            } else if !word.is_empty() {
                break;
            }
        }
        Ok(String::from_utf8_lossy(&word).into_owned())
    }

    #[inline(always)]
    fn integer(&mut self) -> R<i32> {
        match self.format {
            Format::Xdr => Ok(i32::from_be_bytes(self.take_array()?)),
            Format::Binary => Ok(i32::from_le_bytes(self.take_array()?)),
            Format::Ascii => self.ascii_integer(),
        }
    }

    #[inline(never)]
    fn ascii_integer(&mut self) -> R<i32> {
        let word = self.ascii_word()?;
        if word == "NA" {
            return Ok(i32::MIN);
        }
        // C's `%d`: the longest numeric prefix, saturated to 64 bits and truncated.
        let digits_start = usize::from(word.starts_with(['-', '+']));
        let digits = word[digits_start..].bytes().take_while(u8::is_ascii_digit);
        let end = digits_start + digits.count();
        if end == digits_start {
            return Err(error("read error"));
        }
        let saturated = if word.starts_with('-') {
            i64::MIN
        } else {
            i64::MAX
        };
        Ok(word[..end].parse().unwrap_or(saturated) as i32)
    }

    #[inline(always)]
    fn real(&mut self) -> R<f64> {
        match self.format {
            Format::Xdr => Ok(f64::from_be_bytes(self.take_array()?)),
            Format::Binary => Ok(f64::from_le_bytes(self.take_array()?)),
            Format::Ascii => self.ascii_real(),
        }
    }

    #[inline(never)]
    fn ascii_real(&mut self) -> R<f64> {
        let word = self.ascii_word()?;
        Ok(match word.as_str() {
            "NA" => values::na_real(),
            "NaN" => f64::NAN,
            "Inf" => f64::INFINITY,
            "-Inf" => f64::NEG_INFINITY,
            // `serialize(ascii = NA)` writes a double in hexadecimal, which keeps every bit.
            _ => word
                .parse()
                .ok()
                .or_else(|| crate::coerce::parse_real(&word))
                .ok_or_else(|| error("read error"))?,
        })
    }

    /// The next `length` bytes of a string, unescaped in an ASCII stream. Binary streams lend
    /// the bytes from the input, so reading a string copies it only into its `CHARSXP`.
    fn string(&mut self, length: usize) -> R<std::borrow::Cow<'_, [u8]>> {
        if self.format == Format::Ascii {
            return Ok(std::borrow::Cow::Owned(self.ascii_string(length)?));
        }
        Ok(std::borrow::Cow::Borrowed(self.take(length)?))
    }

    /// An escaped ASCII string of `length` bytes. Reading stops at the last byte, so the
    /// newline after it stays unread, as it does in GNU R: an object that ends in a string
    /// leaves that newline before whatever follows it on a connection.
    fn ascii_string(&mut self, length: usize) -> R<Vec<u8>> {
        let mut bytes = Vec::with_capacity(length.min(4096));
        // An empty string is written as nothing, so skipping whitespace would consume the
        // first byte of the next item.
        if length == 0 {
            return Ok(bytes);
        }
        let mut next = loop {
            match self.next_byte()? {
                Some(byte) if byte.is_ascii_whitespace() => {}
                Some(byte) => break Some(byte),
                None => return Err(self.end_of_input()),
            }
        };
        while bytes.len() < length {
            let current = match next.take() {
                Some(byte) => byte,
                None => self.expect_byte()?,
            };
            if current != b'\\' {
                bytes.push(current);
                continue;
            }
            let escaped = self.expect_byte()?;
            bytes.push(match escaped {
                b'n' => b'\n',
                b't' => b'\t',
                b'v' => 0x0b,
                b'b' => 0x08,
                b'r' => b'\r',
                b'f' => 0x0c,
                b'a' => 0x07,
                // Up to three octal digits; a byte that ends a shorter escape is the next one.
                b'0'..=b'7' => {
                    let mut value = u32::from(escaped - b'0');
                    for _ in 0..2 {
                        match self.expect_byte()? {
                            digit @ b'0'..=b'7' => value = value * 8 + u32::from(digit - b'0'),
                            other => {
                                next = Some(other);
                                break;
                            }
                        }
                    }
                    value as u8
                }
                other => other,
            });
        }
        Ok(bytes)
    }

    /// A count the format stores as one integer, which a corrupt stream may give as negative.
    fn count(&mut self) -> R<usize> {
        usize::try_from(self.integer()?)
            .map_err(|_| error("negative length vectors are not allowed"))
    }

    /// Refuses a vector of `count` elements that the rest of the input cannot hold, before the
    /// vector is allocated, so a corrupt length costs an error and not the memory it names.
    /// `width` is the fewest bytes an element takes in the binary formats; in the ASCII format
    /// an element is at least a character and a newline. How much a connection still holds is
    /// unknown, so only a slice is checked.
    fn expect_elements(&self, count: usize, width: usize) -> R<()> {
        let Input::Slice { bytes, position } = &self.input else {
            return Ok(());
        };
        let width = match self.format {
            Format::Ascii => width.min(2),
            Format::Xdr | Format::Binary => width,
        };
        match count.checked_mul(width) {
            Some(needed) if needed <= bytes.len() - position => Ok(()),
            _ => Err(error(MEMORY_END)),
        }
    }

    fn length(&mut self) -> R<usize> {
        let length = self.integer()?;
        if length == -1 {
            let high = self.integer()? as u32 as u64;
            let low = self.integer()? as u32 as u64;
            return Ok(((high << 32) + low) as usize);
        }
        if length < 0 {
            return Err(error("negative serialized length for vector"));
        }
        Ok(length as usize)
    }

    unsafe fn add_reference(&mut self, object: Sexp) {
        crate::heap().root(object);
        self.references.push(object);
    }

    unsafe fn string_vector(&mut self) -> R<Sexp> {
        if self.integer()? != 0 {
            return Err(error("names in persistent strings are not supported yet"));
        }
        let count = self.length()?;
        self.expect_elements(count, ITEM_BYTES)?;
        let result = alloc(SexpType::String, count)?;
        for index in 0..count {
            let item = self.character()?;
            values::set_elt(result, index, item);
        }
        Ok(result)
    }

    /// An item that must be a `CHARSXP`: a symbol's name or a string vector's element. The
    /// collector and the accessors take an object's kind from the position that holds it, so a
    /// stream that puts another kind there is refused rather than stored.
    unsafe fn character(&mut self) -> R<Sexp> {
        let item = self.item()?;
        if item.kind() != SexpType::Char {
            return Err(error(
                "a string in serialized data is not a character value",
            ));
        }
        Ok(item)
    }

    /// An item that must be an environment or `NULL`, for which this returns `None`: an
    /// environment's enclosure, a closure's or a promise's environment.
    unsafe fn environment(&mut self) -> R<Option<Sexp>> {
        let item = self.item()?;
        match item.kind() {
            SexpType::Environment => Ok(Some(item)),
            SexpType::Nil => Ok(None),
            _ => Err(error(
                "an environment in serialized data is not an environment",
            )),
        }
    }

    /// An item that must be an attribute list: `NULL`, or a pairlist of cells named by symbols.
    unsafe fn attributes(&mut self) -> R<Sexp> {
        let item = self.item()?;
        if !named_cells(item) {
            return Err(error(
                "attributes in serialized data are not a list of named values",
            ));
        }
        Ok(item)
    }

    /// An item that must be a cell's tag: a symbol or `NULL`. Calls and argument lists are read
    /// by tag everywhere, and a reader takes a tag that is not `NULL` for a symbol.
    unsafe fn tag(&mut self) -> R<Sexp> {
        let item = self.item()?;
        if item.kind() != SexpType::Nil && !named_symbol(item) {
            return Err(error("a name in serialized data is not a symbol"));
        }
        Ok(item)
    }

    unsafe fn item(&mut self) -> R<Sexp> {
        let flags = self.integer()? as u32;
        // A stream nests as deeply as its writer liked, and every level is a frame here.
        on_large_stack(|| unsafe { self.item_with(flags) })
    }

    /// One cell of a pairlist, call or `...` list, without its cdr. The cell is not rooted: the
    /// caller links it into a rooted list before anything else allocates.
    unsafe fn cell(&mut self, kind: SexpType, flags: u32) -> R<Sexp> {
        let attributes = if flags & HAS_ATTR != 0 {
            self.attributes()?
        } else {
            nil()
        };
        let tag = if flags & HAS_TAG != 0 {
            self.tag()?
        } else {
            nil()
        };
        let car = self.item()?;
        let heap = crate::heap();
        let cell = heap.alloc_triple(kind, car, nil(), tag)?;
        if attributes != nil() {
            heap.set_attrib(cell, attributes);
        }
        cell.set_object(flags & IS_OBJECT != 0);
        cell.set_gp((flags >> 12) as u16);
        Ok(cell)
    }

    unsafe fn item_with(&mut self, flags: u32) -> R<Sexp> {
        let kind = flags & 0xFF;
        let levels = (flags >> 12) as u16;
        let is_object = flags & IS_OBJECT != 0;
        let has_attributes = flags & HAS_ATTR != 0;
        let has_tag = flags & HAS_TAG != 0;
        match kind {
            NILVALUE_SXP => return Ok(crate::heap().known().nil),
            EMPTYENV_SXP => return Ok(crate::heap().known().empty_env),
            BASEENV_SXP => return Ok(crate::heap().known().base_env),
            GLOBALENV_SXP => return Ok(crate::heap().known().global_env),
            UNBOUNDVALUE_SXP => return Ok(crate::heap().known().unbound),
            MISSINGARG_SXP => return Ok(crate::heap().known().missing_arg),
            BASENAMESPACE_SXP => return Ok(crate::heap().known().base_namespace),
            REFSXP => {
                let mut index = (flags >> 8) as usize;
                if index == 0 {
                    index = self.integer()? as usize;
                }
                return self
                    .references
                    .get(index.wrapping_sub(1))
                    .copied()
                    .ok_or_else(|| error("invalid reference in serialized data"));
            }
            PERSISTSXP => {
                let names = self.string_vector()?;
                let value = if self.hook == nil() {
                    return Err(error("no restore method available"));
                } else {
                    // The hook may read from the same connection.
                    self.settle()?;
                    outside_pretenuring(|| {
                        eval::apply(
                            nil(),
                            self.hook,
                            &eval::value_args(&[names]),
                            values::global_env(),
                        )
                    })?
                };
                self.add_reference(value);
                return Ok(value);
            }
            1 => {
                let name = self.character()?;
                let symbol = crate::heap().install_char(name)?;
                self.add_reference(symbol);
                return Ok(symbol);
            }
            PACKAGESXP => {
                let names = self.string_vector()?;
                let env = outside_pretenuring(|| {
                    let function =
                        eval::find_fun(values::install("findPackageEnv")?, values::base_env())?;
                    eval::apply(
                        nil(),
                        function,
                        &eval::value_args(&[names]),
                        values::global_env(),
                    )
                })?;
                self.add_reference(env);
                return Ok(env);
            }
            NAMESPACESXP => {
                let names = self.string_vector()?;
                let env = outside_pretenuring(|| {
                    let function =
                        eval::find_fun(values::install("..getNamespace")?, values::base_env())?;
                    // GNU R names the object being read when it knows it, else "<unknown>",
                    // which `..getNamespace` compares as a string when the namespace fails to
                    // load.
                    let location = values::scalar_string("<unknown>")?;
                    crate::heap().root(location);
                    eval::apply(
                        nil(),
                        function,
                        &eval::value_args(&[names, location]),
                        values::global_env(),
                    )
                })?;
                self.add_reference(env);
                return Ok(env);
            }
            4 => {
                let locked = self.integer()? != 0;
                let env = values::new_env(crate::heap().known().empty_env)?;
                self.add_reference(env);
                // GNU R's oldest streams wrote the base environment as `NULL`.
                let base = crate::heap().known().base_env;
                let enclosure = self.environment()?.unwrap_or(base);
                let frame = self.item()?;
                let hash_table = self.item()?;
                let attributes = self.attributes()?;
                crate::heap().set_enclosure(env, enclosure);
                fill_frame(env, frame)?;
                if hash_table.kind() == SexpType::List {
                    for index in 0..length(hash_table) {
                        fill_frame(env, hash_table.element(index))?;
                    }
                }
                if attributes != nil() {
                    crate::heap().set_attrib(env, attributes);
                    if values::get_attr(env, symbols().class) != nil() {
                        env.set_object(true);
                    }
                }
                if is_object {
                    env.set_object(true);
                }
                env.set_gp(levels & gp::S4_OBJECT | env.gp());
                if locked {
                    env.set_gp_bits(gp::FRAME_LOCKED, true);
                }
                return Ok(env);
            }
            3 | 5 => {
                let attributes = if has_attributes {
                    self.attributes()?
                } else {
                    nil()
                };
                let object_kind = if kind == 3 {
                    SexpType::Closure
                } else {
                    SexpType::Promise
                };
                // The tag is the environment. A promise that was forced has none, and a closure
                // always has one.
                let environment = if has_tag { self.environment()? } else { None };
                let tag = environment.unwrap_or(if object_kind == SexpType::Closure {
                    crate::heap().known().base_env
                } else {
                    nil()
                });
                let car = self.item()?;
                if object_kind == SexpType::Closure {
                    if !named_cells(car) {
                        return Err(error(
                            "the formal arguments in serialized data are not a list of named \
                             arguments",
                        ));
                    }
                } else if car == crate::heap().known().unbound && environment.is_none() {
                    return Err(error(
                        "a promise in serialized data has neither a value nor an environment",
                    ));
                }
                let cdr = bytecode_expression(self.item()?);
                let object = values::triple(object_kind, car, cdr, tag)?;
                if object_kind == SexpType::Closure
                    && let Some(closures) = &mut self.closures
                {
                    closures.push(object);
                }
                // A typed closure's stream carries its signature as the first attribute, which
                // goes back into the registry and is no attribute of the closure in memory.
                let mut attributes = attributes;
                if object_kind == SexpType::Closure
                    && attributes.kind() == SexpType::Pairlist
                    && named_symbol(attributes.tag())
                    && values::symbol_name(attributes.tag()) == crate::annotations::STREAM_ATTRIBUTE
                {
                    crate::heap().root(object);
                    crate::heap().root(attributes);
                    crate::annotations::restore_signature(object, attributes.car())?;
                    attributes = attributes.cdr();
                }
                if attributes != nil() {
                    crate::heap().set_attrib(object, attributes);
                }
                object.set_object(is_object);
                // GNU R keeps only a promise's evaluation state in its bits. ry's other promise
                // bits describe a live frame, so no stream may set them.
                object.set_gp(if object_kind == SexpType::Promise {
                    levels & GNU_PROMISE_BITS
                } else {
                    levels
                });
                return Ok(object);
            }
            2 | 6 | 17 => {
                let object_kind = match kind {
                    2 => SexpType::Pairlist,
                    6 => SexpType::Language,
                    _ => SexpType::Dots,
                };
                let head = self.cell(object_kind, flags)?;
                crate::heap().root(head);
                // The rest of a list is read in a loop rather than by recursing on each cdr, so a
                // long argument list or frame costs no stack. Each cell is linked into the rooted
                // head as soon as it exists.
                let mut last = head;
                loop {
                    let flags = self.integer()? as u32;
                    if flags & 0xFF != 2 {
                        let rest = self.item_with(flags)?;
                        argument_cells(rest)?;
                        crate::heap().set_cdr(last, rest);
                        return Ok(head);
                    }
                    let cell = self.cell(SexpType::Pairlist, flags)?;
                    crate::heap().set_cdr(last, cell);
                    last = cell;
                }
            }
            22 => {
                let pointer =
                    crate::heap().alloc_external_ptr(std::ptr::null_mut(), nil(), nil())?;
                self.add_reference(pointer);
                let protected = self.item()?;
                let tag = self.item()?;
                crate::heap().set_external_protected(pointer, protected);
                crate::heap().set_external_tag(pointer, tag);
                self.finish(pointer, is_object, levels, has_attributes)?;
                return Ok(pointer);
            }
            23 => {
                let weak = crate::heap().alloc_weak_ref(nil(), nil(), nil(), 0, false)?;
                self.add_reference(weak);
                self.finish(weak, is_object, levels, has_attributes)?;
                return Ok(weak);
            }
            7 | 8 => {
                let count = self.count()?;
                let name = String::from_utf8_lossy(&self.string(count)?).into_owned();
                let primitive = crate::builtins::primitive(&name)
                    .or_else(|| {
                        let symbol = values::install(&name).ok()?;
                        crate::builtins::internal_function(symbol)
                    })
                    .ok_or_else(|| {
                        error(format!("unrecognized internal function name \"{name}\""))
                    })?;
                return Ok(primitive);
            }
            9 => {
                let count = self.integer()?;
                if count == -1 {
                    return Ok(crate::heap().known().na_string);
                }
                let count = usize::try_from(count)
                    .map_err(|_| error("negative length vectors are not allowed"))?;
                let encoding = if levels & gp::UTF8 != 0 {
                    Encoding::Utf8
                } else if levels & gp::LATIN1 != 0 {
                    Encoding::Latin1
                } else if levels & gp::BYTES != 0 {
                    Encoding::Bytes
                } else {
                    Encoding::Native
                };
                return values::mkchar_bytes(&self.string(count)?, encoding);
            }
            21 => {
                // Every slot of the table is filled by a definition later in the stream.
                let reps_count = self.count()?;
                self.expect_elements(reps_count, ITEM_BYTES)?;
                let reps = alloc(SexpType::List, reps_count)?;
                let code = self.bytecode(reps)?;
                return Ok(code);
            }
            ALTREP_SXP => {
                let info = self.item()?;
                let state = self.item()?;
                let attributes = self.attributes()?;
                let host = crate::handles::with_result(|context| {
                    let info = crate::handles::adopt(context, info);
                    let state = crate::handles::adopt(context, state);
                    let attributes = crate::handles::adopt(context, attributes);
                    let object = (crate::interp().hooks.unserialize_altrep)(
                        context, info, state, attributes, levels, is_object,
                    )?;
                    Ok(object.map(|object| object.raw()))
                })?;
                if let Some(object) = host {
                    return Ok(object);
                }
                let object = altrep_unserialize(info, state)?;
                if attributes != nil() {
                    crate::heap().set_attrib(object, attributes);
                }
                object.set_object(is_object);
                return Ok(object);
            }
            CLASSREFSXP | GENERICREFSXP => {
                return Err(error("this version of R cannot read class references"));
            }
            _ => {}
        }
        let object = match kind {
            // ry's `I64` (see the writer in `libr`): whether it is a `List<I64>`, its length,
            // and each item's high and low 32 bits.
            28 => {
                // The writer gives an I64 no attributes, and a ry number cannot hold any.
                if has_attributes || is_object || levels != 0 {
                    return Err(error("an I64 in the stream carries attributes"));
                }
                let array = self.integer()? != 0;
                let count = self.length()?;
                self.expect_elements(count, 8)?;
                let mut items = Vec::with_capacity(count);
                for _ in 0..count {
                    let high = self.integer()? as u32 as u64;
                    let low = self.integer()? as u32 as u64;
                    items.push((high << 32 | low) as i64);
                }
                match (array, items.as_slice()) {
                    (true, _) => crate::numbers::list(&items)?,
                    (false, &[value]) => crate::numbers::alloc(value)?,
                    (false, _) => return Err(error("an I64 in the stream is not a scalar")),
                }
            }
            10 | 13 => {
                let count = self.length()?;
                self.expect_elements(count, 4)?;
                let vector = alloc(
                    if kind == 10 {
                        SexpType::Logical
                    } else {
                        SexpType::Integer
                    },
                    count,
                )?;
                let data = values::ints_mut(vector);
                if self.format == Format::Xdr {
                    let bytes = self.take(count * 4)?;
                    for (slot, chunk) in data.iter_mut().zip(bytes.as_chunks::<4>().0) {
                        *slot = i32::from_be_bytes(*chunk);
                    }
                } else {
                    for slot in data.iter_mut() {
                        *slot = self.integer()?;
                    }
                }
                vector
            }
            14 => {
                let count = self.length()?;
                self.expect_elements(count, 8)?;
                let vector = alloc(SexpType::Real, count)?;
                let data = values::reals_mut(vector);
                if self.format == Format::Xdr {
                    let bytes = self.take(count * 8)?;
                    for (slot, chunk) in data.iter_mut().zip(bytes.as_chunks::<8>().0) {
                        *slot = f64::from_be_bytes(*chunk);
                    }
                } else {
                    for slot in data.iter_mut() {
                        *slot = self.real()?;
                    }
                }
                vector
            }
            15 => {
                let count = self.length()?;
                self.expect_elements(count, 16)?;
                let vector = alloc(SexpType::Complex, count)?;
                for index in 0..count {
                    let r = self.real()?;
                    let i = self.real()?;
                    values::complexes_mut(vector)[index] = heap::object::Rcomplex { r, i };
                }
                vector
            }
            16 => {
                let count = self.length()?;
                self.expect_elements(count, ITEM_BYTES)?;
                let vector = alloc(SexpType::String, count)?;
                for index in 0..count {
                    let element = self.character()?;
                    values::set_elt(vector, index, element);
                }
                vector
            }
            19 | 20 => {
                let count = self.length()?;
                self.expect_elements(count, ITEM_BYTES)?;
                let vector = alloc(
                    if kind == 19 {
                        SexpType::List
                    } else {
                        SexpType::Expression
                    },
                    count,
                )?;
                for index in 0..count {
                    let element = self.item()?;
                    values::set_elt(vector, index, element);
                }
                vector
            }
            24 => {
                let count = self.length()?;
                self.expect_elements(count, 1)?;
                let vector = alloc(SexpType::Raw, count)?;
                if self.format == Format::Ascii {
                    for index in 0..count {
                        let word = self.ascii_word()?;
                        values::raws_mut(vector)[index] =
                            u8::from_str_radix(&word, 16).unwrap_or(0);
                    }
                } else {
                    let bytes = self.take(count)?;
                    values::raws_mut(vector).copy_from_slice(bytes);
                }
                vector
            }
            25 => values::triple(SexpType::Object, nil(), nil(), nil())?,
            _ => {
                return Err(error(format!(
                    "ReadItem: unknown type {kind}, perhaps written by later version of R"
                )));
            }
        };
        self.finish(object, is_object, levels, has_attributes)?;
        Ok(object)
    }

    unsafe fn finish(
        &mut self,
        object: Sexp,
        is_object: bool,
        levels: u16,
        has_attributes: bool,
    ) -> R<()> {
        object.set_gp(levels);
        object.set_object(is_object);
        if has_attributes {
            let attributes = self.attributes()?;
            crate::heap().set_attrib(object, attributes);
        }
        Ok(())
    }

    /// A GNU R byte-code object, which reads as its source expression, the first constant. ry
    /// compiles from that expression, so the code vector and the other constants are read past
    /// without being built where their size is known up front.
    unsafe fn bytecode(&mut self, reps: Sexp) -> R<Sexp> {
        self.discard_item()?;
        let count = self.count()?;
        self.expect_elements(count, ITEM_BYTES)?;
        let mut expression = nil();
        for index in 0..count {
            let kind = self.integer()? as u32;
            let value = match kind {
                21 => on_large_stack(|| unsafe { self.bytecode(reps) })?,
                6 | 2 | BCREPDEF | BCREPREF | ATTRLANGSXP | ATTRLISTSXP => {
                    self.bytecode_language(kind, reps)?
                }
                _ if index == 0 => self.item()?,
                _ => {
                    self.discard_item()?;
                    continue;
                }
            };
            if index == 0 {
                crate::heap().root(value);
                expression = value;
            }
        }
        Ok(expression)
    }

    /// Reads one item whose value nobody keeps. A vector of numbers or bytes in a binary format
    /// is skipped by its length, which saves allocating and filling it. Every other item is read
    /// as usual, because reading it can add to the reference table that later items index.
    unsafe fn discard_item(&mut self) -> R<()> {
        let flags = self.integer()? as u32;
        let width = match flags & 0xFF {
            _ if self.format == Format::Ascii => 0,
            10 | 13 => 4,
            14 => 8,
            15 => 16,
            24 => 1,
            _ => 0,
        };
        if width == 0 {
            on_large_stack(|| unsafe { self.item_with(flags) })?;
            return Ok(());
        }
        let count = self.length()?;
        let bytes = count
            .checked_mul(width)
            .ok_or_else(|| self.end_of_input())?;
        self.take(bytes)?;
        if flags & HAS_ATTR != 0 {
            self.attributes()?;
        }
        Ok(())
    }

    unsafe fn bytecode_language(&mut self, kind: u32, reps: Sexp) -> R<Sexp> {
        match kind {
            BCREPREF => {
                let index = reference_slot(reps, self.integer()?)?;
                Ok(reps.element(index))
            }
            BCREPDEF | 6 | 2 | ATTRLANGSXP | ATTRLISTSXP => {
                let mut kind = kind;
                let mut position: Option<usize> = None;
                if kind == BCREPDEF {
                    position = Some(reference_slot(reps, self.integer()?)?);
                    kind = self.integer()? as u32;
                }
                let mut has_attributes = false;
                let object_kind = match kind {
                    ATTRLANGSXP => {
                        has_attributes = true;
                        SexpType::Language
                    }
                    ATTRLISTSXP => {
                        has_attributes = true;
                        SexpType::Pairlist
                    }
                    6 => SexpType::Language,
                    _ => SexpType::Pairlist,
                };
                let object = values::triple(object_kind, nil(), nil(), nil())?;
                if has_attributes {
                    let attributes = self.attributes()?;
                    crate::heap().set_attrib(object, attributes);
                }
                let tag = self.tag()?;
                crate::heap().set_tag(object, tag);
                let car_kind = self.integer()? as u32;
                let car = on_large_stack(|| unsafe { self.bytecode_language(car_kind, reps) })?;
                crate::heap().set_car(object, car);
                let cdr_kind = self.integer()? as u32;
                let cdr = on_large_stack(|| unsafe { self.bytecode_language(cdr_kind, reps) })?;
                argument_cells(cdr)?;
                crate::heap().set_cdr(object, cdr);
                // GNU R fills the slot before it reads the cell's parts. A stream could then
                // refer to a cell from inside itself and build a list without an end, which no
                // expression is; here such a reference reads the empty slot.
                if let Some(position) = position {
                    values::set_elt(reps, position, object);
                }
                Ok(object)
            }
            _ => self.item(),
        }
    }
}

/// The slot of the byte-code reference table that a stream names. GNU R trusts the index; a
/// stream that names a slot outside the table is refused here, because reading or writing that
/// slot would touch memory past the table.
unsafe fn reference_slot(reps: Sexp, index: i32) -> R<usize> {
    match usize::try_from(index) {
        Ok(index) if index < values::length(reps) => Ok(index),
        _ => Err(error(
            "byte-code reference outside its table in serialized data",
        )),
    }
}

/// Makes the rest of a call or pairlist a pairlist. GNU R walks argument lists by `CDR` alone,
/// so it never notices a call cell (`LANGSXP`) in an argument position, and its streams carry
/// some, notably in byte-code constants. ry's argument loops stop at the first cell that is not
/// a pairlist, so such a call would silently lose its arguments.
unsafe fn argument_cells(rest: Sexp) -> R<()> {
    if rest.kind() == SexpType::Language {
        crate::heap().retype(rest, SexpType::Pairlist)?;
    }
    Ok(())
}

/// Whether `object` is a symbol that has a name. The marker for an unbound value, which a stream
/// can put anywhere, is a symbol without one.
unsafe fn named_symbol(object: Sexp) -> bool {
    object.kind() == SexpType::Symbol && object.car().kind() == SexpType::Char
}

/// Whether `list` ends in `NULL` and every cell of it is named by a symbol. Formal arguments and
/// attributes are read on that assumption, without a check.
unsafe fn named_cells(mut list: Sexp) -> bool {
    while list.kind() == SexpType::Pairlist {
        if !named_symbol(list.tag()) {
            return false;
        }
        list = list.cdr();
    }
    list.kind() == SexpType::Nil
}

/// A closure body or promise code that GNU R compiled: its expression.
unsafe fn bytecode_expression(value: Sexp) -> Sexp {
    value
}

unsafe fn fill_frame(env: Sexp, mut frame: Sexp) -> R<()> {
    while frame.kind() == SexpType::Pairlist {
        let symbol = frame.tag();
        if !named_symbol(symbol) {
            return Err(error(
                "a binding in serialized data is not named by a symbol",
            ));
        }
        let value = frame.car();
        crate::heap().define(env, symbol, value)?;
        // GNU R keeps active and locked bindings in the cell's gp bits, which it serializes
        // as the cell's levels.
        let cell_bits = frame.gp();
        if let Some(cell) = crate::heap().frame_cell(env, symbol) {
            if cell_bits & gp::ACTIVE_BINDING != 0 {
                cell.set_gp_bits(gp::ACTIVE_BINDING, true);
            }
            if cell_bits & gp::BINDING_LOCKED != 0 {
                cell.set_gp_bits(gp::BINDING_LOCKED, true);
            }
        }
        frame = frame.cdr();
    }
    Ok(())
}

/// Materializes the ALTREP classes GNU R serializes (compact sequences, deferred strings and
/// wrappers) when the host has no class registry of its own.
unsafe fn altrep_unserialize(info: Sexp, state: Sexp) -> R<Sexp> {
    let class = if info.kind() == SexpType::Pairlist && named_symbol(info.car()) {
        values::symbol_name(info.car()).into_owned()
    } else {
        String::new()
    };
    match class.as_str() {
        "compact_intseq" => {
            let (count, start, step) = compact_sequence(state)?;
            let (start, step) = (start as i64, step as i64);
            let result = alloc(SexpType::Integer, count)?;
            for (index, slot) in values::ints_mut(result).iter_mut().enumerate() {
                *slot = start.wrapping_add((index as i64).wrapping_mul(step)) as i32;
            }
            Ok(result)
        }
        "compact_realseq" => {
            let (count, start, step) = compact_sequence(state)?;
            let result = alloc(SexpType::Real, count)?;
            for (index, slot) in values::reals_mut(result).iter_mut().enumerate() {
                *slot = start + index as f64 * step;
            }
            Ok(result)
        }
        "deferred_string" => {
            let argument = if state.kind() == SexpType::Pairlist {
                state.car()
            } else {
                state
            };
            crate::coerce::coerce_vector(argument, SexpType::String)
        }
        name => {
            let kind = match name {
                "wrap_logical" => SexpType::Logical,
                "wrap_integer" => SexpType::Integer,
                "wrap_real" => SexpType::Real,
                "wrap_complex" => SexpType::Complex,
                "wrap_string" => SexpType::String,
                "wrap_raw" => SexpType::Raw,
                "wrap_list" => SexpType::List,
                _ => {
                    return Err(error(format!(
                        "cannot unserialize ALTVEC object of class '{class}'"
                    )));
                }
            };
            // GNU serializes a wrapper's state as the pairlist `(wrapped, metadata)`.
            let wrapped = if state.kind() == SexpType::Pairlist {
                state.car()
            } else if state.kind() == SexpType::List && length(state) >= 1 {
                state.element(0)
            } else {
                state
            };
            // The caller sets the stream's attributes on the result. A vector of the wrapper's
            // type was read from this stream and belongs to nothing else, whereas `NULL`, a
            // string's element or an environment would be shared with the whole session.
            if wrapped.kind() != kind {
                return Err(error(format!(
                    "a '{class}' object in serialized data does not wrap a vector of its type"
                )));
            }
            Ok(wrapped)
        }
    }
}

/// The length, first value and step of a compact sequence, which GNU R writes as three doubles.
unsafe fn compact_sequence(state: Sexp) -> R<(usize, f64, f64)> {
    if matches!(state.kind(), SexpType::Real | SexpType::Integer)
        && let [count, start, step, ..] =
            *values::reals(crate::coerce::coerce_vector(state, SexpType::Real)?)
        && count >= 0.0
    {
        return Ok((count as usize, start, step));
    }
    Err(error(
        "cannot unserialize a compact sequence whose state is not a length, a start and a step",
    ))
}

/// Reads one serialized object from `bytes`.
pub unsafe fn unserialize(bytes: &[u8], hook: Sexp) -> R<Sexp> {
    Ok(unserialize_into(bytes, hook, None)?.0)
}

/// Unserializes `bytes` as [`unserialize`] does, and also returns every closure the stream made,
/// in the order the reader made them. A code image names a record's closures by that order
/// (`crate::code_image`), which depends only on the stream.
pub unsafe fn unserialize_with_closures(bytes: &[u8], hook: Sexp) -> R<(Sexp, Vec<Sexp>)> {
    let (value, closures) = unserialize_into(bytes, hook, Some(Vec::new()))?;
    Ok((value, closures.unwrap_or_default()))
}

unsafe fn unserialize_into(
    bytes: &[u8],
    hook: Sexp,
    closures: Option<Vec<Sexp>>,
) -> R<(Sexp, Option<Vec<Sexp>>)> {
    let mut bytes = bytes;
    // `save()` files carry an extra magic line.
    for magic in [
        &b"RDX2\n"[..],
        b"RDX3\n",
        b"RDA2\n",
        b"RDA3\n",
        b"RDB2\n",
        b"RDB3\n",
    ] {
        if let Some(rest) = bytes.strip_prefix(magic) {
            bytes = rest;
        }
    }
    let (format, skip) = match bytes {
        [b'\n', b'A', _, ..] => (Format::Ascii, 3),
        [b'\n', b'A'] | [] | [_] => return Err(error(MEMORY_END)),
        [first, ..] => (stream_format(*first)?, 2),
    };
    read_object(Reader {
        input: Input::Slice {
            bytes,
            position: skip,
        },
        format,
        references: Vec::new(),
        hook,
        closures,
    })
}

/// Reads one object from an open connection, and no further.
pub unsafe fn unserialize_connection(con: Rconnection, hook: Sexp) -> R<Sexp> {
    Ok(read_object(connection_reader(con, hook, false)?)?.0)
}

/// A reader positioned after the format code of the stream on `con`, which follows the magic
/// number of a `save()` file when `saved` is set.
unsafe fn connection_reader(con: Rconnection, hook: Sexp, saved: bool) -> R<Reader<'static>> {
    let mut reader = Reader {
        input: Input::Connection {
            con,
            buffer: Vec::new(),
            window: &[],
            used: 0,
        },
        format: Format::Xdr,
        references: Vec::new(),
        hook,
        closures: None,
    };
    if saved {
        let mut magic = SmallVec::<[u8; 5]>::new();
        while magic.len() < 5
            && let Some(byte) = reader.next_byte()?
        {
            magic.push(byte);
        }
        if magic.is_empty() {
            return Err(error("no input is available"));
        }
        if !is_save_magic(&magic) {
            return Err(error(
                "the input does not start with a magic number compatible with loading from a connection",
            ));
        }
    }
    // SAFETY: the caller holds `con` open for the whole read.
    let text = unsafe { (*con).text } != 0;
    let mut start = [0u8; 2];
    for byte in &mut start {
        // The end of a text connection reads as a character that starts no format.
        *byte = match reader.next_byte()? {
            None if text => u8::MAX,
            byte => byte.ok_or_else(|| reader.end_of_input())?,
        };
    }
    if start == *b"\nA" {
        start = [b'A', reader.expect_byte()?];
    }
    reader.format = stream_format(start[0])?;
    // A text-mode connection may translate bytes, so only the ASCII format survives it.
    if text && reader.format != Format::Ascii {
        return Err(error("input format does not match specified format"));
    }
    Ok(reader)
}

/// The format the first byte of a stream names. GNU R reads the byte after it and ignores it.
fn stream_format(first: u8) -> R<Format> {
    match first {
        b'X' => Ok(Format::Xdr),
        b'B' => Ok(Format::Binary),
        b'A' => Ok(Format::Ascii),
        _ => Err(error("unknown input format")),
    }
}

/// The rest of a stream after its format line: the version header, then the object.
unsafe fn read_object(mut reader: Reader<'_>) -> R<(Sexp, Option<Vec<Sexp>>)> {
    let mark = crate::heap().handle_mark();
    let result = read_header(&mut reader).and_then(|header| {
        if !matches!(header.version, 2 | 3) {
            let release = |packed: i32| {
                format!(
                    "{}.{}.{}",
                    packed >> 16,
                    (packed >> 8) & 0xff,
                    packed & 0xff
                )
            };
            return Err(error(format!(
                "cannot read workspace version {} written by R {}; need R {} or newer",
                header.version,
                release(header.writer),
                release(header.min_reader)
            )));
        }
        reader.item()
    });
    crate::heap().release_handles(mark);
    reader.settle()?;
    let value = result?;
    crate::heap().root(value);
    Ok((value, reader.closures))
}

/// A serialization stream's header, which `serializeInfoFromConn` reports.
struct Header {
    version: i32,
    /// The R versions packed as `major * 65536 + minor * 256 + patch`.
    writer: i32,
    min_reader: i32,
    native_encoding: Option<String>,
}

/// Reads the header that follows the format code, leaving `reader` at the first item.
unsafe fn read_header(reader: &mut Reader<'_>) -> R<Header> {
    let version = reader.integer()?;
    let writer = reader.integer()?;
    let min_reader = reader.integer()?;
    let native_encoding = match version {
        3 => {
            let encoding_length = reader.count()?;
            Some(if reader.format == Format::Ascii {
                reader.ascii_word()?
            } else {
                String::from_utf8_lossy(reader.take(encoding_length)?).into_owned()
            })
        }
        _ => None,
    };
    Ok(Header {
        version,
        writer,
        min_reader,
        native_encoding,
    })
}

// Writing.

// Lazy-load databases.

/// Drops a database file this process mapped, because the installer appends to it.
pub fn forget_database(path: &str) {
    code_image::forget(path);
}

/// One lazy-load database record holding `stream`, as GNU R's `R_compress1`, `R_compress2` and
/// `R_compress3` write it: the stream's length (big-endian), then for `kind` 1 a zlib stream, and
/// for 2 and 3 a type byte and bzip2 or raw LZMA2 data, or `0` and the stream itself when
/// compressing does not make it smaller. `kind` 0 is the stream alone.
pub fn compress_record(stream: &[u8], kind: i32) -> R<Vec<u8>> {
    use std::io::Write;
    if kind == 0 {
        return Ok(stream.to_vec());
    }
    let length = u32::try_from(stream.len())
        .map_err(|_| error("a lazy-load database record cannot exceed 4GB"))?;
    let mut record = length.to_be_bytes().to_vec();
    fn failed(failure: impl std::fmt::Display) -> crate::unwind::Unwind {
        error(format!("compression failed: {failure}"))
    }
    let packed = match kind {
        2 => {
            let mut encoder = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::best());
            encoder.write_all(stream).map_err(failed)?;
            Some((b'2', encoder.finish().map_err(failed)?))
        }
        3 => {
            // GNU R reads these records with preset 6's dictionary, so a larger one written
            // here would make long records undecodable there.
            let options = lzma_rust2::Lzma2Options::with_preset(6);
            let mut encoder = lzma_rust2::Lzma2Writer::new(Vec::new(), options);
            encoder.write_all(stream).map_err(failed)?;
            Some((b'Z', encoder.finish().map_err(failed)?))
        }
        _ => None,
    };
    match packed {
        Some((_, data)) if data.len() >= stream.len() => {
            record.push(b'0');
            record.extend_from_slice(stream);
        }
        Some((method, data)) => {
            record.push(method);
            record.extend_from_slice(&data);
        }
        None => {
            let mut encoder =
                flate2::write::ZlibEncoder::new(record, flate2::Compression::default());
            encoder.write_all(stream).map_err(failed)?;
            record = encoder.finish().map_err(failed)?;
        }
    }
    Ok(record)
}

/// The stream inside one lazy-load database record. `kind` is `lazyLoadDBfetch`'s `compressed`:
/// `1` is a length and a zlib stream, `2` and `3` a length, a type byte and the data.
pub fn decompress_record(record: &[u8], kind: i32) -> R<Vec<u8>> {
    if record.len() < 4 {
        return Err(error("lazy-load database record is too short"));
    }
    let expected = u32::from_be_bytes([record[0], record[1], record[2], record[3]]) as usize;
    let body = &record[4..];
    let (method, payload) = match kind {
        2 | 3 => (
            body.first().copied().unwrap_or(b'1'),
            body.get(1..).unwrap_or(&[]),
        ),
        _ => (b'1', body),
    };
    let mut output = Vec::with_capacity(expected);
    let corrupt = |failure: &dyn std::fmt::Display| {
        error(format!("lazy-load database is corrupt: {failure}"))
    };
    match method {
        b'1' => {
            inflate_into(payload, &mut output, usize::MAX).map_err(|failure| corrupt(&failure))?
        }
        b'0' => output.extend_from_slice(payload),
        // A raw LZMA2 stream (GNU R writes no xz container), which `datasets` and packages built
        // with `--data-compress=xz` use.
        b'Z' => {
            // The record states its decompressed size, and no LZMA2 dictionary needs to be
            // larger than the output it produces.
            let dictionary = expected.clamp(4096, u32::MAX as usize) as u32;
            lzma_rust2::Lzma2Reader::new(payload, dictionary, None)
                .read_to_end(&mut output)
                .map_err(|failure| corrupt(&failure))?;
        }
        b'2' => {
            bzip2::read::MultiBzDecoder::new(payload)
                .read_to_end(&mut output)
                .map_err(|failure| corrupt(&failure))?;
        }
        _ => inflate_into(body, &mut output, usize::MAX).map_err(|failure| corrupt(&failure))?,
    }
    if output.len() != expected {
        return Err(corrupt(&"its length does not match"));
    }
    Ok(output)
}

/// The first `limit` bytes (or fewer, for a shorter record) of the stream a lazy-load record
/// holds, or `None` for a compression other than zlib, which is read whole instead.
fn record_prefix(record: &[u8], kind: i32, limit: usize) -> R<Option<Vec<u8>>> {
    if kind == 0 {
        return Ok(Some(record[..record.len().min(limit)].to_vec()));
    }
    let body = record.get(4..).unwrap_or_default();
    let payload = match kind {
        2 | 3 => match body.split_first() {
            Some((b'1', payload)) => payload,
            _ => return Ok(None),
        },
        _ => body,
    };
    let mut output = Vec::with_capacity(limit);
    inflate_into(payload, &mut output, limit)
        .map_err(|failure| error(format!("lazy-load database is corrupt: {failure}")))?;
    Ok(Some(output))
}

/// Inflates the zlib stream `input` into `output`, whose capacity is the size the record states.
/// A package load fetches hundreds of records, so one inflater is reset between them rather than
/// built per record, and the stream is decoded straight from the record without the intermediate
/// buffer a reading decoder allocates.
/// Inflating stops once `output` holds `limit` bytes, which reads the start of a record alone.
fn inflate_into(input: &[u8], output: &mut Vec<u8>, limit: usize) -> Result<(), String> {
    thread_local! {
        static INFLATER: std::cell::RefCell<Decompress> = std::cell::RefCell::new(Decompress::new(true));
    }
    INFLATER.with_borrow_mut(|inflater| {
        inflater.reset(true);
        loop {
            let consumed = inflater.total_in() as usize;
            let rest = input.get(consumed..).unwrap_or_default();
            if output.len() == output.capacity() {
                output.reserve(output.capacity().max(4096));
            }
            let before = (inflater.total_in(), inflater.total_out());
            let status = inflater
                .decompress_vec(rest, output, FlushDecompress::Finish)
                .map_err(|failure| failure.to_string())?;
            if status == Status::StreamEnd || output.len() >= limit {
                return Ok(());
            }
            if (inflater.total_in(), inflater.total_out()) == before {
                return Err("the stream ends early".to_owned());
            }
        }
    })
}

/// `lazyLoadDBfetch(key, file, compressed, hook)`.
unsafe fn do_lazy_load_fetch(call: &Call<'_>) -> R<Sexp> {
    let database = code_image::database(database_name(call.arg(1), "file")?);
    let key = call.arg(0);
    let compressed = values::as_integer_scalar_warning(call.arg(2))?;
    let hook = call.arg(3);
    let (offset, size) = record_key(key);
    // A record is decoded (or copied) out of the mapped database before `unserialize` runs,
    // because its refhook can fetch from another database and so map it.
    let value = pretenured(
        || match code_image::source(database, offset as u64, size)? {
            Source::Image(record) => code_image::read_image_record(database, &record, hook),
            Source::Recording => {
                let stream = record_stream(database, offset, size, compressed)?;
                code_image::read_recorded(database, offset as u64, size, stream, hook)
            }
            Source::Database => {
                let stream = record_stream(database, offset, size, compressed)?;
                code_image::read_database_record(database, offset as u64, &stream, hook)
            }
        },
    )?;
    if value.kind() == SexpType::Promise {
        return eval::force_promise(value);
    }
    crate::handles::with(|context| {
        let value = crate::handles::adopt(context, value);
        crate::base_fast_paths::recognize_routine_closure(context, value)
    })?;
    Ok(value)
}

/// Runs `read` with what it allocates pretenured ([`heap::Heap::begin_pretenuring`]). A lazy-load
/// fetch builds a package's functions and data, which live as long as the session, and in a
/// package load almost all of what minor collections traced was such objects, traced only to
/// be promoted.
unsafe fn pretenured<T>(read: impl FnOnce() -> R<T>) -> R<T> {
    struct End;
    impl Drop for End {
        fn drop(&mut self) {
            // SAFETY: the guard lives on the interpreter's thread, inside the pretenuring it ends.
            unsafe { crate::heap().end_pretenuring() }
        }
    }
    crate::heap().begin_pretenuring();
    let _end = End;
    read()
}

/// Runs R code from inside [`pretenured`] with young allocation: a hook's temporaries are
/// garbage, which the old generation would keep until an intermediate collection, and the hook
/// may need a collection to finish.
unsafe fn outside_pretenuring<T>(run: impl FnOnce() -> R<T>) -> R<T> {
    struct Resume(u32);
    impl Drop for Resume {
        fn drop(&mut self) {
            crate::heap().resume_pretenuring(self.0);
        }
    }
    let _resume = Resume(unsafe { crate::heap().suspend_pretenuring() });
    run()
}

/// The `CHARSXP` of the database path `file`, a single string.
unsafe fn database_name(file: Sexp, what: &str) -> R<Sexp> {
    if file.kind() != SexpType::String || length(file) != 1 {
        return Err(error(format!("invalid '{what}' argument")));
    }
    let name = values::string_elt(file, 0);
    if name == values::na_string() {
        return Err(error(format!("invalid '{what}' argument")));
    }
    Ok(name)
}

/// The offset and length a lazy-load key names.
unsafe fn record_key(key: Sexp) -> (usize, usize) {
    (
        crate::arith::real_at(key, 0) as usize,
        crate::arith::real_at(key, 1) as usize,
    )
}

/// The decompressed stream of the record at `offset` of `database`.
unsafe fn record_stream(database: u32, offset: usize, size: usize, compressed: i32) -> R<Vec<u8>> {
    let record = code_image::database_record(database, offset, size)?;
    if compressed != 0 {
        decompress_record(record, compressed)
    } else {
        Ok(record.to_vec())
    }
}

/// The object a lazy-load promise (`lazyLoadDBfetch(key, datafile, compressed, envhook)` as
/// `makeLazy` builds it) would fetch, described by its kind and header flags without reading
/// it into the heap: `Some((kind, is_object, levels))`. `None` when `promise` is not such a
/// promise, is forced, or names its database in a way that would need evaluating code.
pub unsafe fn lazy_record_header(promise: Sexp) -> R<Option<(u32, bool, u16)>> {
    if promise.kind() != SexpType::Promise || promise.car() != unbound() {
        return Ok(None);
    }
    let code = promise.cdr();
    if code.kind() != SexpType::Language || code.car() != values::install("lazyLoadDBfetch")? {
        return Ok(None);
    }
    let arguments = values::pairlist_items(code.cdr());
    let [(_, key), (_, file), (_, compressed), _] = arguments[..] else {
        return Ok(None);
    };
    let env = eval::promise_env(promise)?;
    let plain = |argument: Sexp| -> R<Option<Sexp>> {
        if argument.kind() != SexpType::Symbol {
            return Ok(Some(argument));
        }
        let value = eval::find_var(argument, env)?;
        Ok((value.kind() != SexpType::Promise && value != unbound()).then_some(value))
    };
    let (Some(file), Some(compressed)) = (plain(file)?, plain(compressed)?) else {
        return Ok(None);
    };
    if !matches!(key.kind(), SexpType::Real | SexpType::Integer)
        || length(key) != 2
        || file.kind() != SexpType::String
        || length(file) != 1
    {
        return Ok(None);
    }
    let database = code_image::database(database_name(file, "file")?);
    // The format line, the header (with a version-3 encoding name) and the object's flags fit
    // in the first 64 bytes, so only those are read, from the image or by inflating the record.
    let (offset, size) = record_key(key);
    let data = match code_image::source(database, offset as u64, size)? {
        Source::Image(record) => {
            let stream = code_image::stream(&record);
            stream[..stream.len().min(64)].to_vec()
        }
        Source::Recording | Source::Database => {
            let record = code_image::database_record(database, offset, size)?;
            match record_prefix(record, values::as_integer_scalar(compressed), 64)? {
                Some(data) => data,
                None => return Ok(None),
            }
        }
    };
    let (format, skip) = match data.get(..2) {
        Some(b"X\n") => (Format::Xdr, 2),
        Some(b"B\n") => (Format::Binary, 2),
        _ => return Ok(None),
    };
    let mut reader = Reader {
        input: Input::Slice {
            bytes: &data,
            position: skip,
        },
        format,
        references: Vec::new(),
        hook: nil(),
        closures: None,
    };
    read_header(&mut reader)?;
    let flags = reader.integer()? as u32;
    Ok(Some((
        flags & 0xFF,
        flags & IS_OBJECT != 0,
        (flags >> 12) as u16,
    )))
}

unsafe fn do_unserialize_from_conn(call: &Call<'_>) -> R<Sexp> {
    let hook = call.arg(1);
    crate::connections::with_binary_input(call.arg(0), |con| unserialize_connection(con, hook))
}

/// `serializeInfoFromConn(con)`, the header of the serialized stream on `con`, or
/// `loadInfoFromConn2(con)`, the header of the `save()` file on `con`.
unsafe fn do_stream_info(call: &Call<'_>) -> R<Sexp> {
    let saved = call.name() == "loadInfoFromConn2";
    let (format, header) = crate::connections::with_binary_input(call.arg(0), |con| {
        let mut reader = connection_reader(con, nil(), saved)?;
        let header = read_header(&mut reader);
        reader.settle()?;
        Ok((reader.format, header?))
    })?;
    let release = |packed: i32| {
        format!(
            "{}.{}.{}",
            packed / 65536,
            (packed / 256) % 256,
            packed % 256
        )
    };
    let format = match format {
        Format::Xdr => "xdr",
        Format::Binary => "binary",
        Format::Ascii => "ascii",
    };
    let rooted = |value: Sexp| {
        crate::heap().root(value);
        value
    };
    let mut items = vec![
        ("version", rooted(values::scalar_integer(header.version)?)),
        (
            "writer_version",
            rooted(values::scalar_string(&release(header.writer))?),
        ),
        (
            "min_reader_version",
            rooted(values::scalar_string(&release(header.min_reader))?),
        ),
        ("format", rooted(values::scalar_string(format)?)),
    ];
    if let Some(encoding) = &header.native_encoding {
        items.push(("native_encoding", rooted(values::scalar_string(encoding)?)));
    }
    values::named_list(&items)
}

/// `loadFromConn2(con, envir, verbose)`: reads a `save()` file, whose single object is a
/// pairlist of the saved bindings, defines each in `envir`, and returns their names.
unsafe fn do_load_from_conn(call: &Call<'_>) -> R<Sexp> {
    let env = call.arg(1);
    if env.kind() != SexpType::Environment {
        return Err(error("invalid 'envir' argument"));
    }
    let bytes = crate::connections::read_binary(call.arg(0))?;
    // The stream carries its own format header, so XDR, ASCII and binary read alike.
    let body = match bytes.split_at_checked(5) {
        Some((magic, body)) if is_save_magic(magic) => body,
        _ => {
            return Err(error(
                "the input does not start with a magic number compatible with loading from a connection",
            ));
        }
    };
    let mut bindings = unserialize(body, nil())?;
    crate::heap().root(bindings);
    let mut names = Vec::new();
    while bindings.kind() == SexpType::Pairlist {
        let symbol = bindings.tag();
        crate::heap().define(env, symbol, bindings.car())?;
        names.push(values::symbol_name(symbol).into_owned());
        bindings = bindings.cdr();
    }
    values::string_vector(&names)
}

/// Whether `magic` opens a file of save version 2 or 3, in any of its formats.
fn is_save_magic(magic: &[u8]) -> bool {
    matches!(
        magic,
        b"RDX2\n" | b"RDX3\n" | b"RDA2\n" | b"RDA3\n" | b"RDB2\n" | b"RDB3\n"
    )
}

/// `load(file, envir)`: the reader `load()` falls back to for a file that does not start with
/// the magic number of save version 2 or 3. Save version 1 is the only format left for it, so
/// every other file fails the way GNU R fails it.
unsafe fn do_load(call: &Call<'_>) -> R<Sexp> {
    let file = call.arg(0);
    if file.kind() != SexpType::String || values::length(file) == 0 {
        return Err(error("first argument must be a file name"));
    }
    let env = call.arg(1);
    if env == nil() {
        return Err(error("use of NULL environment is defunct"));
    }
    if env.kind() != SexpType::Environment {
        return Err(error("invalid 'envir' argument"));
    }
    let path = crate::connections::expand_path(&values::char_str(file.element(0)));
    let Ok(bytes) = std::fs::read(&path) else {
        return Err(error("unable to open file"));
    };
    Err(error(match bytes.get(..5) {
        None if bytes.is_empty() => "restore file may be empty -- no data loaded",
        Some(b"RDA1\n" | b"RDB1\n" | b"RDX1\n") => {
            "restore file uses save version 1, which ry does not read -- no data loaded"
        }
        Some(magic) if magic.starts_with(b"RD") => {
            "restore file may be from a newer version of R -- no data loaded"
        }
        _ => "bad restore file magic number (file may be corrupted) -- no data loaded",
    }))
}

/// `getVarsFromFrame(vars, env, force)`: the named list of the bindings in `env`'s own frame.
unsafe fn do_get_vars_from_frame(call: &Call<'_>) -> R<Sexp> {
    let names = call.arg(0);
    let env = call.arg(1);
    if names.kind() != SexpType::String || env.kind() != SexpType::Environment {
        return Err(call.error("bad variable names or environment"));
    }
    let force = values::as_logical_scalar(call.arg(2)) == 1;
    let items = saved_bindings(call, names, env, force, true)?;
    let result = alloc(SexpType::List, items.len())?;
    for (index, &(_, value)) in items.iter().enumerate() {
        values::set_elt(result, index, value);
    }
    values::set_attr(result, symbols().names, names)?;
    Ok(result)
}

/// The values bound to `names`, as `(symbol, value)` pairs. Each value stays reachable from
/// `env`, which keeps it alive.
pub unsafe fn saved_bindings(
    call: &Call<'_>,
    names: Sexp,
    env: Sexp,
    force: bool,
    frame_only: bool,
) -> R<Vec<(Sexp, Sexp)>> {
    let mut items = Vec::with_capacity(length(names));
    for index in 0..length(names) {
        let name = values::string_at(names, index).unwrap_or_default();
        let symbol = values::install(&name)?;
        let mut value = if frame_only {
            crate::eval::find_var_in_frame(symbol, env)?
        } else {
            crate::eval::find_var(symbol, env)?
        };
        if value == values::unbound() {
            return Err(call.error(format!("object '{name}' not found")));
        }
        if force && value.kind() == SexpType::Promise {
            value = crate::eval::force_promise(value)?;
        }
        items.push((symbol, value));
    }
    Ok(items)
}

/// `memCompress(from, type)`, with `type` 1 to 5 for none, gzip (a zlib stream, as GNU R
/// writes), bzip2, xz and zstd. Base R offers zstd from R 4.5 on.
unsafe fn do_mem_compress(call: &Call<'_>) -> R<Sexp> {
    let from = values::raws(call.arg(0));
    let compressed = match values::as_integer_scalar_warning(call.arg(1))? {
        1 => from.to_vec(),
        2 => {
            let mut encoder =
                flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(6));
            std::io::Write::write_all(&mut encoder, from)
                .map_err(|failure| call.error(failure.to_string()))?;
            encoder
                .finish()
                .map_err(|failure| call.error(failure.to_string()))?
        }
        3 => {
            let mut encoder = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::best());
            std::io::Write::write_all(&mut encoder, from)
                .map_err(|failure| call.error(failure.to_string()))?;
            encoder
                .finish()
                .map_err(|failure| call.error(failure.to_string()))?
        }
        4 => {
            let options = crate::connections::xz_options(-9);
            let mut encoder = lzma_rust2::XzWriter::new(Vec::new(), options)
                .map_err(|failure| call.error(failure.to_string()))?;
            std::io::Write::write_all(&mut encoder, from)
                .map_err(|failure| call.error(failure.to_string()))?;
            encoder
                .finish()
                .map_err(|failure| call.error(failure.to_string()))?
        }
        // GNU R compresses at zstd's default level.
        5 => zstd::bulk::compress(from, 3).map_err(|failure| {
            call.error(format!("internal libzstd error ({failure}) in memCompress"))
        })?,
        _ => return Err(call.error("invalid 'type' argument")),
    };
    raw_vector(&compressed)
}

/// `memDecompress(from, type)`, with `type` 1 to 6 for none, gzip, bzip2, xz, unknown (which
/// detects the format from its magic bytes, as GNU R's `comp_type_from_memory` does) and zstd.
unsafe fn do_mem_decompress(call: &Call<'_>) -> R<Sexp> {
    let from = values::raws(call.arg(0));
    let gzip_header = from.starts_with(&[0x1f, 0x8b]);
    // An LZMA-alone stream, the format `xz --format=lzma` writes, which GNU R's xz decoder
    // reads beside xz's own.
    let lzma_alone = from.starts_with(&[b']', 0, 0, 0x80, 0]);
    let mut kind = values::as_integer_scalar_warning(call.arg(1))?;
    if kind == 5 {
        kind = if gzip_header || from.starts_with(&[0x78, 0x9c]) {
            2
        } else if bzip2_header(from) {
            3
        } else if from.starts_with(&[0xfd, b'7', b'z', b'X', b'Z']) || lzma_alone {
            4
        } else if from.starts_with(&[0x89, b'L', b'Z', b'O']) {
            return Err(
                call.error("this is a lzop-compressed file which this build of R does not support")
            );
        } else if from.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
            6
        } else {
            crate::conditions::warning("unknown compression, assuming none")?;
            1
        };
    }
    let mut output = Vec::new();
    let outcome = match kind {
        1 => return raw_vector(from),
        2 if gzip_header => flate2::read::MultiGzDecoder::new(from)
            .read_to_end(&mut output)
            .map(drop),
        2 => ZlibDecoder::new(from).read_to_end(&mut output).map(drop),
        3 => bzip2::read::MultiBzDecoder::new(from)
            .read_to_end(&mut output)
            .map(drop),
        4 if lzma_alone => lzma_rust2::LzmaReader::new_mem_limit(from, u32::MAX, None)
            .and_then(|mut reader| reader.read_to_end(&mut output))
            .map(drop),
        4 => lzma_rust2::XzReader::new(from, true)
            .read_to_end(&mut output)
            .map(drop),
        6 => zstd::stream::read::Decoder::new(from)
            .and_then(|mut decoder| decoder.read_to_end(&mut output))
            .map(drop),
        _ => return Err(call.error("invalid 'type' argument")),
    };
    outcome.map_err(|_| call.error("internal error in memDecompress"))?;
    raw_vector(&output)
}

/// A bzip2 stream: `BZh`, a block size digit, then the magic of a block (the BCD digits of pi)
/// or of the end of the stream (those of the square root of pi). GNU R checks all of it so that
/// plain text starting with `BZh` is not taken for bzip2.
fn bzip2_header(bytes: &[u8]) -> bool {
    bytes.len() >= 10
        && bytes.starts_with(b"BZh")
        && (b'1'..=b'9').contains(&bytes[3])
        && matches!(
            &bytes[4..10],
            [0x31, 0x41, 0x59, 0x26, 0x53, 0x59] | [0x17, 0x72, 0x45, 0x38, 0x50, 0x90]
        )
}

unsafe fn raw_vector(bytes: &[u8]) -> R<Sexp> {
    let result = alloc(SexpType::Raw, bytes.len())?;
    values::raws_mut(result).copy_from_slice(bytes);
    Ok(result)
}

unsafe fn do_unserialize(call: &Call<'_>) -> R<Sexp> {
    let source = call.arg(0);
    if source.kind() == SexpType::Raw {
        let bytes = values::raws(source).to_vec();
        return unserialize(&bytes, call.arg(1));
    }
    if source.kind() == SexpType::String {
        return Err(error(
            "character vectors are no longer accepted by unserialize()",
        ));
    }
    let hook = call.arg(1);
    crate::connections::with_binary_input(source, |con| unserialize_connection(con, hook))
}

// ry's encoding of compiled code objects, which installed packages keep beside their lazy-load
// databases (see `crate::code_image`). GNU R's stream format carries byte code too, but only its
// own instruction set, and ry reads that back as source, so ry's code has a format of its own.
//
// A code object is encoded against the closure body it was compiled from. Every object the body
// reaches is numbered in the order `walk_source` visits it, and a constant that is one of them
// (the source expression itself, a call site's call, a nested function's body, a srcref) is
// written as its number. Loading numbers the freshly read body the same way and takes the object
// back by number, so a code object shares its source with the closure as a compiled one does, and
// the image never holds a second copy of the package's code.

/// Why a code object cannot be encoded: a constant of a kind the encoding does not carry, such as
/// an environment the body does not hold or a closure. The closure then compiles at its first call
/// instead, which is always correct.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unencodable(pub &'static str);

/// The objects a closure body reaches, numbered in `walk_source` order.
pub struct SourceObjects {
    pub objects: Vec<Sexp>,
}

/// The numbers [`SourceObjects`] gives, for encoding.
pub struct SourceNumbers {
    numbers: FxHashMap<Sexp, u32>,
}

/// A walk past this many objects stops numbering, in the encoder and the decoder alike, so a
/// pathological body costs a bounded walk and its later constants are written by value.
const MAX_SOURCE_OBJECTS: usize = 1 << 20;

/// Nesting deeper than this is refused by both sides: the encoder reports the constant as
/// unencodable and the decoder reports the input as corrupt, so neither recurses without bound.
const MAX_DEPTH: u32 = 512;

/// Numbers the objects `body` reaches: every object but symbols and `NULL` (which encode by name
/// and by tag), in preorder over calls, pairlists, lists, expression vectors and attributes. An
/// environment is numbered but not entered.
///
/// # Safety
/// `body` is a live object.
pub unsafe fn walk_source(body: Sexp) -> SourceObjects {
    let mut objects = Vec::new();
    let mut stack = vec![body];
    while let Some(object) = stack.pop() {
        if objects.len() >= MAX_SOURCE_OBJECTS {
            break;
        }
        if matches!(object.kind(), SexpType::Symbol | SexpType::Nil) {
            continue;
        }
        objects.push(object);
        if object.kind() == SexpType::Environment {
            continue;
        }
        let attributes = object.attrib();
        match object.kind() {
            SexpType::Language | SexpType::Pairlist | SexpType::Dots => {
                stack.push(object.cdr());
                stack.push(object.car());
            }
            SexpType::List | SexpType::Expression => {
                for index in (0..length(object)).rev() {
                    stack.push(object.element(index));
                }
            }
            _ => {}
        }
        if attributes != nil() {
            stack.push(attributes);
        }
    }
    SourceObjects { objects }
}

impl SourceObjects {
    pub fn numbers(&self) -> SourceNumbers {
        let mut numbers = FxHashMap::default();
        for (number, object) in self.objects.iter().enumerate() {
            numbers.entry(*object).or_insert(number as u32);
        }
        SourceNumbers { numbers }
    }
}

/// Encodes the code object `code`, compiled from a body numbered as `source`, onto `out`.
/// `trained` keeps what running the code recorded (type feedback, profile counters, slot hints);
/// otherwise those are written as a fresh compile leaves them, so an install's output depends on
/// the package alone.
///
/// # Safety
/// `code` is a live `BCODESXP` made by [`crate::bytecode`].
pub unsafe fn encode_code(
    code: Sexp,
    source: &SourceNumbers,
    trained: bool,
    out: &mut Vec<u8>,
) -> Result<(), Unencodable> {
    let mut encoder = Encoder {
        out,
        source,
        trained,
        guarded: None,
    };
    encoder.code(code, 0)
}

/// Decodes a code object [`encode_code`] wrote, against the numbered body `source`.
///
/// # Safety
/// Runs on the interpreter's thread; `source` holds live objects.
pub unsafe fn decode_code(input: &mut CodeInput<'_>, source: &SourceObjects) -> R<Sexp> {
    let mut decoder = Decoder { input, source };
    decoder.code(0)
}

/// The bytes a code object is decoded from.
pub struct CodeInput<'a> {
    pub bytes: &'a [u8],
    pub position: usize,
}

impl CodeInput<'_> {
    fn byte(&mut self) -> R<u8> {
        let byte = *self
            .bytes
            .get(self.position)
            .ok_or_else(|| error("the code image ends early"))?;
        self.position += 1;
        Ok(byte)
    }

    pub fn varint(&mut self) -> R<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = self.byte()?;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(error("the code image holds an overlong number"))
    }

    fn signed(&mut self) -> R<i64> {
        let value = self.varint()?;
        Ok((value >> 1) as i64 ^ -((value & 1) as i64))
    }

    /// A count of at most `limit`, for items that take no bytes of their own.
    pub fn bounded(&mut self, limit: usize) -> R<usize> {
        let count = self.varint()?;
        usize::try_from(count)
            .ok()
            .filter(|&count| count <= limit)
            .ok_or_else(|| error("the code image holds an impossible length"))
    }

    /// A count of items that each take at least one byte, so a corrupt count is caught before
    /// anything that large is allocated.
    pub fn count(&mut self) -> R<usize> {
        let count = self.varint()?;
        usize::try_from(count)
            .ok()
            .filter(|&count| count <= self.bytes.len() - self.position.min(self.bytes.len()))
            .ok_or_else(|| error("the code image holds an impossible length"))
    }

    fn take(&mut self, count: usize) -> R<&[u8]> {
        let end = self
            .position
            .checked_add(count)
            .filter(|&end| end <= self.bytes.len())
            .ok_or_else(|| error("the code image ends early"))?;
        let slice = &self.bytes[self.position..end];
        self.position = end;
        Ok(slice)
    }

    fn u32_value(&mut self) -> R<u32> {
        u32::try_from(self.varint()?).map_err(|_| error("the code image holds an overlong number"))
    }

    fn i32_value(&mut self) -> R<i32> {
        i32::try_from(self.signed()?).map_err(|_| error("the code image holds an overlong number"))
    }
}

pub fn write_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn write_signed(out: &mut Vec<u8>, value: i64) {
    write_varint(out, ((value << 1) ^ (value >> 63)) as u64);
}

mod tag {
    pub const NULL: u8 = 0;
    pub const UNBOUND: u8 = 1;
    pub const MISSING_ARG: u8 = 2;
    pub const SYMBOL: u8 = 3;
    pub const SOURCE: u8 = 4;
    pub const LOGICAL: u8 = 5;
    pub const INTEGER: u8 = 6;
    pub const REAL: u8 = 7;
    pub const COMPLEX: u8 = 8;
    pub const STRING: u8 = 9;
    pub const RAW: u8 = 10;
    pub const LIST: u8 = 11;
    pub const EXPRESSION: u8 = 12;
    pub const CELLS: u8 = 13;
    pub const BUILTIN: u8 = 14;
    pub const CODE: u8 = 15;
    pub const GLOBAL_ENV: u8 = 16;
    pub const BASE_ENV: u8 = 17;
    pub const EMPTY_ENV: u8 = 18;
    pub const BASE_NAMESPACE: u8 = 19;
    pub const BASE_FUNCTION: u8 = 20;
}

/// The namespace a [`tag::BASE_FUNCTION`] constant is found in. Only base closures are written
/// by name, because only base is guaranteed to be loaded, with the same functions, wherever an
/// image is read.
const BASE_NAMESPACE_NAME: &str = "base";

struct Encoder<'a> {
    out: &'a mut Vec<u8>,
    source: &'a SourceNumbers,
    trained: bool,
    /// The symbol the guard of the constant being written names, which is the name a base
    /// closure in a guard is written under.
    guarded: Option<Sexp>,
}

impl Encoder<'_> {
    unsafe fn code(&mut self, code: Sexp, depth: u32) -> Result<(), Unencodable> {
        use crate::bytecode::{
            EPOCHS, FEEDBACK, FIRST_CONSTANT, HINTS, LOOPS, PROFILE, REGISTERS, SLOTS, SOURCE,
            SUMMARY, profile,
        };
        if depth > MAX_DEPTH {
            return Err(Unencodable("code nested too deeply"));
        }
        let words = values::ints(code.car());
        write_varint(self.out, words.len() as u64);
        // Tier 0 specializes instructions in place for the operands this process saw, so an
        // image keeps each instruction as the compiler emitted it.
        let mut next_instruction = 0;
        for (pc, &word) in words.iter().enumerate() {
            let mut word = word as u32;
            if pc == next_instruction {
                let op =
                    crate::bytecode::op_of(word).ok_or(Unencodable("an invalid instruction"))?;
                word = crate::bytecode::op_word(op);
                next_instruction = pc + 1 + crate::bytecode::operand_count(op);
            }
            write_varint(self.out, u64::from(word));
        }
        let constants = code.cdr();
        let count = length(constants);
        if count < FIRST_CONSTANT {
            return Err(Unencodable("a code object without its fixed constants"));
        }
        let shapes = shape_constants(words)?;
        let guards = guard_constants(words)?;
        self.value(constants.element(SOURCE), depth + 1)?;
        let caches = length(constants.element(EPOCHS));
        if caches > words.len().saturating_mul(4) {
            return Err(Unencodable("more inline caches than the code has room for"));
        }
        write_varint(self.out, caches as u64);
        let loops = values::ints(constants.element(LOOPS));
        write_varint(self.out, loops.len() as u64);
        for &value in loops {
            write_signed(self.out, i64::from(value));
        }
        write_varint(
            self.out,
            values::ints(constants.element(REGISTERS))
                .first()
                .map_or(0, |&count| count as u32 as u64),
        );
        self.value(constants.element(SUMMARY), depth + 1)?;
        // The slot table's third element caches compiled defaults against the closure's
        // formals, so only the map and the names belong in the image.
        let slots = constants.element(SLOTS);
        self.out.push(u8::from(slots != nil()));
        if slots != nil() {
            self.value(slots.element(0), depth + 1)?;
            self.value(slots.element(1), depth + 1)?;
        }
        let trained = self.trained
            && values::ints(constants.element(PROFILE))[..profile::SERIALIZED]
                .iter()
                .any(|&counter| counter != 0);
        self.out.push(u8::from(trained));
        if trained {
            for (index, &counter) in values::ints(constants.element(PROFILE))[..profile::SERIALIZED]
                .iter()
                .enumerate()
            {
                // The tier state counts the compilations and cold refusals of this process's
                // optimized code, which the image does not carry, so a new process starts that
                // count afresh. A negative state is the tier's final refusal, a verdict about the
                // code that holds in any process, so it is kept. So is the decision to compile
                // the body: it rests on how often the body ran and how long its loops went on,
                // which a new process has not measured when the body arrives hot.
                let counter = if index != profile::TIER_STATE || counter < 0 {
                    counter
                } else {
                    counter & profile::TIER_TRAINED
                };
                write_signed(self.out, i64::from(counter));
            }
            let hints = values::ints(constants.element(HINTS));
            for &hint in hints {
                write_signed(self.out, i64::from(hint));
            }
            // Feedback is one word per instruction word and mostly zero, so it is written as
            // runs: a count of zeros, then the next nonzero word.
            let feedback = values::ints(constants.element(FEEDBACK));
            if feedback.len() != words.len() || hints.len() != caches {
                return Err(Unencodable("a code object whose tables disagree"));
            }
            let mut position = 0;
            while position < feedback.len() {
                let zeros = feedback[position..]
                    .iter()
                    .take_while(|&&value| value == 0)
                    .count();
                write_varint(self.out, zeros as u64);
                position += zeros;
                if position < feedback.len() {
                    write_signed(self.out, i64::from(feedback[position]));
                    position += 1;
                }
            }
        }
        write_varint(self.out, (count - FIRST_CONSTANT) as u64);
        for index in FIRST_CONSTANT..count {
            if shapes.contains(&index) {
                // A shape cache holds a record layout's number in this process, which means
                // nothing in another, so it is written empty.
                self.out.push(tag::INTEGER);
                write_varint(self.out, 0);
                self.out.push(0);
                write_varint(self.out, 2);
                write_signed(self.out, i64::from(crate::records::NO_LAYOUT));
                write_signed(self.out, 0);
                continue;
            }
            self.guarded = guards
                .iter()
                .find(|&&(expected, _)| expected == index)
                .map(|&(_, symbol)| constants.element(symbol));
            let written = self.value(constants.element(index), depth + 1);
            self.guarded = None;
            written?;
        }
        Ok(())
    }

    unsafe fn value(&mut self, value: Sexp, depth: u32) -> Result<(), Unencodable> {
        if depth > MAX_DEPTH {
            return Err(Unencodable("a constant nested too deeply"));
        }
        let heap = crate::heap();
        let known = heap.known();
        if value == nil() {
            self.out.push(tag::NULL);
            return Ok(());
        }
        if value == values::unbound() {
            self.out.push(tag::UNBOUND);
            return Ok(());
        }
        if value == values::missing_arg() {
            self.out.push(tag::MISSING_ARG);
            return Ok(());
        }
        if let Some(&number) = self.source.numbers.get(&value) {
            self.out.push(tag::SOURCE);
            write_varint(self.out, u64::from(number));
            return Ok(());
        }
        match value.kind() {
            SexpType::Symbol => {
                self.out.push(tag::SYMBOL);
                self.bytes(value.car().bytes());
                return Ok(());
            }
            SexpType::Environment => {
                let environment_tag = if value == known.global_env {
                    tag::GLOBAL_ENV
                } else if value == known.base_env {
                    tag::BASE_ENV
                } else if value == known.empty_env {
                    tag::EMPTY_ENV
                } else if value == known.base_namespace {
                    tag::BASE_NAMESPACE
                } else {
                    return Err(Unencodable("an environment"));
                };
                self.out.push(environment_tag);
                return Ok(());
            }
            SexpType::Builtin | SexpType::Special => {
                let definition =
                    eval::builtin_def(value).map_err(|_| Unencodable("an unknown builtin"))?;
                self.out.push(tag::BUILTIN);
                self.bytes(definition.name.as_bytes());
                return Ok(());
            }
            // A closure of base, which the compiler keeps as a guard's expected function or
            // resolves while compiling, is written as its name, and found again by name where
            // the image is read.
            SexpType::Closure => {
                let environment = value.tag();
                if environment != known.base_namespace && environment != known.base_env {
                    return Err(Unencodable("a closure"));
                }
                let symbol = self
                    .guarded
                    .filter(|&symbol| {
                        symbol.kind() == SexpType::Symbol && base_function_of(symbol) == Some(value)
                    })
                    .or_else(|| {
                        heap.frame_symbols(known.base_env)
                            .into_iter()
                            .find(|&symbol| base_function_of(symbol) == Some(value))
                    })
                    .ok_or(Unencodable("a base closure bound to no name"))?;
                self.out.push(tag::BASE_FUNCTION);
                self.bytes(BASE_NAMESPACE_NAME.as_bytes());
                self.bytes(symbol.car().bytes());
                return Ok(());
            }
            SexpType::Bytecode => {
                self.out.push(tag::CODE);
                return self.code(value, depth + 1);
            }
            _ => {}
        }
        if value.is_altrep() {
            return Err(Unencodable("an ALTREP vector"));
        }
        let kind_tag = match value.kind() {
            SexpType::Logical => tag::LOGICAL,
            SexpType::Integer => tag::INTEGER,
            SexpType::Real => tag::REAL,
            SexpType::Complex => tag::COMPLEX,
            SexpType::String => tag::STRING,
            SexpType::Raw => tag::RAW,
            SexpType::List => tag::LIST,
            SexpType::Expression => tag::EXPRESSION,
            SexpType::Language | SexpType::Pairlist => tag::CELLS,
            _ => return Err(Unencodable("a constant of an unsupported type")),
        };
        self.out.push(kind_tag);
        if kind_tag == tag::CELLS {
            return self.cells(value, depth);
        }
        self.header(value, depth)?;
        let count = length(value);
        write_varint(self.out, count as u64);
        match value.kind() {
            SexpType::Logical | SexpType::Integer => {
                for &element in values::ints(value) {
                    write_signed(self.out, i64::from(element));
                }
            }
            SexpType::Real => {
                for &element in values::reals(value) {
                    self.out.extend_from_slice(&element.to_bits().to_le_bytes());
                }
            }
            SexpType::Complex => {
                for element in values::complexes(value) {
                    self.out
                        .extend_from_slice(&element.r.to_bits().to_le_bytes());
                    self.out
                        .extend_from_slice(&element.i.to_bits().to_le_bytes());
                }
            }
            SexpType::String => {
                for index in 0..count {
                    let charsxp = value.element(index);
                    if charsxp == known.na_string {
                        self.out.push(0);
                        continue;
                    }
                    self.out.push(match Encoding::of(charsxp) {
                        Encoding::Utf8 => 2,
                        Encoding::Latin1 => 3,
                        Encoding::Bytes => 4,
                        _ => 1,
                    });
                    self.bytes(charsxp.bytes());
                }
            }
            SexpType::Raw => self.out.extend_from_slice(values::raws(value)),
            _ => {
                for index in 0..count {
                    self.value(value.element(index), depth + 1)?;
                }
            }
        }
        Ok(())
    }

    /// A call or pairlist, written as its run of cells and then the final `cdr`, so a long
    /// argument list does not nest.
    unsafe fn cells(&mut self, first: Sexp, depth: u32) -> Result<(), Unencodable> {
        let mut cells = Vec::new();
        let mut cell = first;
        loop {
            cells.push(cell);
            let next = cell.cdr();
            if matches!(next.kind(), SexpType::Language | SexpType::Pairlist)
                && !self.source.numbers.contains_key(&next)
            {
                cell = next;
            } else {
                break;
            }
        }
        write_varint(self.out, cells.len() as u64);
        for &cell in &cells {
            self.out.push(u8::from(cell.kind() == SexpType::Language));
            self.header(cell, depth)?;
            self.value(cell.tag(), depth + 1)?;
            self.value(cell.car(), depth + 1)?;
        }
        let last = cells[cells.len() - 1];
        self.value(last.cdr(), depth + 1)
    }

    /// The general-purpose bits, the object bit and the attributes of `value`.
    unsafe fn header(&mut self, value: Sexp, depth: u32) -> Result<(), Unencodable> {
        write_varint(self.out, u64::from(value.gp() & CONSTANT_GP));
        let attributes = value.attrib();
        self.out
            .push(u8::from(value.is_object()) | u8::from(attributes != nil()) << 1);
        if attributes != nil() {
            self.value(attributes, depth + 1)?;
        }
        Ok(())
    }

    fn bytes(&mut self, bytes: &[u8]) {
        write_varint(self.out, bytes.len() as u64);
        self.out.extend_from_slice(bytes);
    }
}

/// The general-purpose bits of a constant an image keeps: only whether it is an S4 object.
/// The others mark state of this process (a watched binding, a registered annotation check, an
/// encoding the string cache derives), which a constant read from a file must not claim.
const CONSTANT_GP: u16 = gp::S4_OBJECT;

/// The constant indices of the shape caches in the instruction words `words`, or why the code
/// cannot go into an image.
fn shape_constants(words: &[i32]) -> Result<SmallVec<[usize; 4]>, Unencodable> {
    use crate::bytecode::{Op, op_of, operand_count};
    let mut shapes = SmallVec::new();
    let mut pc = 0;
    while pc < words.len() {
        let op = op_of(words[pc] as u32).ok_or(Unencodable("an invalid instruction"))?;
        let shape = match op {
            Op::Field => Some(5),
            Op::Item => Some(4),
            // These name a record layout by the number this process interned it under.
            Op::MatchShape | Op::MatchTag | Op::Slot | Op::Construct => {
                return Err(Unencodable("a record instruction"));
            }
            _ => None,
        };
        if let Some(offset) = shape
            && let Some(&index) = words.get(pc + offset)
        {
            shapes.push(index as usize);
        }
        pc += 1 + operand_count(op);
    }
    Ok(shapes)
}

/// The `(expected function, symbol)` constant indices of every `Guard`.
fn guard_constants(words: &[i32]) -> Result<SmallVec<[(usize, usize); 4]>, Unencodable> {
    use crate::bytecode::{Op, op_of, operand_count};
    let mut guards = SmallVec::new();
    let mut pc = 0;
    while pc < words.len() {
        let op = op_of(words[pc] as u32).ok_or(Unencodable("an invalid instruction"))?;
        if op == Op::Guard
            && let (Some(&symbol), Some(&expected)) = (words.get(pc + 1), words.get(pc + 2))
        {
            guards.push((expected as usize, symbol as usize));
        }
        pc += 1 + operand_count(op);
    }
    Ok(guards)
}

/// The base closure bound to `symbol`, once something forced its lazy-load promise.
unsafe fn base_function_of(symbol: Sexp) -> Option<Sexp> {
    let heap = crate::heap();
    let cell = heap.frame_cell(heap.known().base_env, symbol)?;
    let mut value = cell.cdr();
    if value.kind() == SexpType::Promise {
        value = value.car();
    }
    (value.kind() == SexpType::Closure).then_some(value)
}

struct Decoder<'a, 'b> {
    input: &'a mut CodeInput<'b>,
    source: &'a SourceObjects,
}

impl Decoder<'_, '_> {
    unsafe fn code(&mut self, depth: u32) -> R<Sexp> {
        use crate::bytecode::{
            EPOCHS, FEEDBACK, FIRST_CONSTANT, HINTS, LOOPS, PROFILE, REGISTERS, SLOTS, SOURCE,
            SUMMARY, TIER1, profile, tier,
        };
        if depth > MAX_DEPTH {
            return Err(error("the code image nests too deeply"));
        }
        let heap = crate::heap();
        let word_count = self.input.count()?;
        let words = alloc(SexpType::Integer, word_count)?;
        heap.root(words);
        for index in 0..word_count {
            values::ints_mut(words)[index] = self.input.u32_value()? as i32;
        }
        let source = self.value(depth + 1)?;
        heap.root(source);
        // Inline caches take no bytes of their own, so their count is bounded by the code's size.
        let caches = self.input.bounded(word_count.saturating_mul(4))?;
        let loop_count = self.input.count()?;
        if loop_count % 4 != 0 {
            return Err(error("the code image holds a malformed loop table"));
        }
        let loops = alloc(SexpType::Integer, loop_count)?;
        heap.root(loops);
        for index in 0..loop_count {
            values::ints_mut(loops)[index] = self.input.i32_value()?;
        }
        let registers = values::scalar_integer(
            i32::try_from(self.input.u32_value()?)
                .map_err(|_| error("the code image holds an overlong number"))?,
        )?;
        let summary = self.value(depth + 1)?;
        heap.root(summary);
        let slots = match self.input.byte()? {
            0 => nil(),
            1 => {
                let map = self.value(depth + 1)?;
                heap.root(map);
                let names = self.value(depth + 1)?;
                heap.root(names);
                let slots = alloc(SexpType::List, 4)?;
                heap.set_element(slots, 0, map);
                heap.set_element(slots, 1, names);
                slots
            }
            _ => return Err(error("the code image holds a malformed slot table")),
        };
        heap.root(slots);
        let epochs = alloc(SexpType::Real, caches)?;
        heap.root(epochs);
        values::reals_mut(epochs).fill(f64::from_bits(u64::MAX));
        let hints = alloc(SexpType::Integer, caches)?;
        heap.root(hints);
        values::ints_mut(hints).fill(0);
        let feedback = alloc(SexpType::Integer, word_count)?;
        heap.root(feedback);
        values::ints_mut(feedback).fill(0);
        let counters = alloc(SexpType::Integer, profile::LENGTH)?;
        heap.root(counters);
        values::ints_mut(counters).fill(0);
        values::ints_mut(counters)[profile::NEXT] = i32::MIN;
        match self.input.byte()? {
            0 => {}
            1 => {
                for index in 0..profile::SERIALIZED {
                    values::ints_mut(counters)[index] = self.input.i32_value()?;
                }
                if tier().is_none() {
                    values::ints_mut(counters)[profile::RECORDING] = 0;
                }
                for index in 0..caches {
                    values::ints_mut(hints)[index] = self.input.i32_value()?;
                }
                let mut position = 0;
                while position < word_count {
                    let zeros = self.input.bounded(word_count)?;
                    position = position
                        .checked_add(zeros)
                        .filter(|&end| end <= word_count)
                        .ok_or_else(|| error("the code image holds malformed feedback"))?;
                    if position < word_count {
                        values::ints_mut(feedback)[position] = self.input.i32_value()?;
                        position += 1;
                    }
                }
            }
            _ => return Err(error("the code image holds a malformed code object")),
        }
        let constant_count = self.input.count()?;
        let constants = alloc(SexpType::List, FIRST_CONSTANT + constant_count)?;
        heap.root(constants);
        heap.set_element(constants, SOURCE, source);
        heap.set_element(constants, EPOCHS, epochs);
        heap.set_element(constants, FEEDBACK, feedback);
        heap.set_element(constants, LOOPS, loops);
        heap.set_element(constants, REGISTERS, registers);
        heap.set_element(constants, PROFILE, counters);
        heap.set_element(constants, TIER1, nil());
        heap.set_element(constants, HINTS, hints);
        heap.set_element(constants, SUMMARY, summary);
        heap.set_element(constants, SLOTS, slots);
        for index in 0..constant_count {
            let constant = self.value(depth + 1)?;
            heap.set_element(constants, FIRST_CONSTANT + index, constant);
        }
        crate::bytecode::index_slots(words, constants)?;
        let inline_caches = alloc(SexpType::List, caches * 2)?;
        heap.root(inline_caches);
        heap.mark_weak_pairs(inline_caches);
        let code = values::triple(SexpType::Bytecode, words, constants, inline_caches)?;
        heap.root(code);
        crate::bytecode::verify(code)
            .map_err(|message| error(format!("the code image holds invalid code: {message}")))?;
        Ok(code)
    }

    unsafe fn value(&mut self, depth: u32) -> R<Sexp> {
        if depth > MAX_DEPTH {
            return Err(error("the code image nests too deeply"));
        }
        let heap = crate::heap();
        let known = *heap.known();
        let kind_tag = self.input.byte()?;
        let kind = match kind_tag {
            tag::NULL => return Ok(nil()),
            tag::UNBOUND => return Ok(values::unbound()),
            tag::MISSING_ARG => return Ok(values::missing_arg()),
            tag::SYMBOL => {
                let count = self.input.count()?;
                let name = self.input.take(count)?;
                return values::install_bytes(name);
            }
            tag::SOURCE => {
                let number = self.input.varint()?;
                return usize::try_from(number)
                    .ok()
                    .and_then(|number| self.source.objects.get(number).copied())
                    .ok_or_else(|| error("the code image does not match the closure's body"));
            }
            tag::GLOBAL_ENV => return Ok(known.global_env),
            tag::BASE_ENV => return Ok(known.base_env),
            tag::EMPTY_ENV => return Ok(known.empty_env),
            tag::BASE_NAMESPACE => return Ok(known.base_namespace),
            tag::BUILTIN => {
                let count = self.input.count()?;
                let name = String::from_utf8_lossy(self.input.take(count)?).into_owned();
                return crate::builtins::primitive(&name)
                    .or_else(|| {
                        let symbol = values::install(&name).ok()?;
                        crate::builtins::internal_function(symbol)
                    })
                    .ok_or_else(|| {
                        error(format!("the code image names an unknown builtin '{name}'"))
                    });
            }
            tag::BASE_FUNCTION => {
                let count = self.input.count()?;
                let namespace = String::from_utf8_lossy(self.input.take(count)?).into_owned();
                let count = self.input.count()?;
                let name = String::from_utf8_lossy(self.input.take(count)?).into_owned();
                if namespace != BASE_NAMESPACE_NAME {
                    return Err(error(format!(
                        "the code image names a function of namespace '{namespace}'"
                    )));
                }
                let symbol = values::install(&name)?;
                let mut function = heap
                    .frame_cell(known.base_env, symbol)
                    .map_or(nil(), |cell| cell.cdr());
                // Base is lazy-loaded, and the writer fetched every function it named, so a
                // session that has not called this one yet holds a promise for it.
                if function.kind() == SexpType::Promise {
                    function = crate::eval::force_promise(function)?;
                }
                if function.kind() != SexpType::Closure {
                    return Err(error(format!(
                        "the code image names base function '{name}', which is not a closure in base"
                    )));
                }
                return Ok(function);
            }
            tag::CODE => return self.code(depth + 1),
            tag::CELLS => return self.cells(depth),
            tag::LOGICAL => SexpType::Logical,
            tag::INTEGER => SexpType::Integer,
            tag::REAL => SexpType::Real,
            tag::COMPLEX => SexpType::Complex,
            tag::STRING => SexpType::String,
            tag::RAW => SexpType::Raw,
            tag::LIST => SexpType::List,
            tag::EXPRESSION => SexpType::Expression,
            _ => return Err(error("the code image holds an unknown constant")),
        };
        let (levels, is_object, attributes) = self.header(depth)?;
        let count = self.input.count()?;
        let value = alloc(kind, count)?;
        heap.root(value);
        match kind {
            SexpType::Logical | SexpType::Integer => {
                for index in 0..count {
                    values::ints_mut(value)[index] = self.input.i32_value()?;
                }
            }
            SexpType::Real => {
                for index in 0..count {
                    let bytes = self.input.take(8)?;
                    let mut array = [0u8; 8];
                    array.copy_from_slice(bytes);
                    values::reals_mut(value)[index] = f64::from_bits(u64::from_le_bytes(array));
                }
            }
            SexpType::Complex => {
                for index in 0..count {
                    let mut parts = [0f64; 2];
                    for part in &mut parts {
                        let mut array = [0u8; 8];
                        array.copy_from_slice(self.input.take(8)?);
                        *part = f64::from_bits(u64::from_le_bytes(array));
                    }
                    let element = &mut values::complexes_mut(value)[index];
                    element.r = parts[0];
                    element.i = parts[1];
                }
            }
            SexpType::String => {
                for index in 0..count {
                    let encoding = match self.input.byte()? {
                        0 => {
                            heap.set_element(value, index, known.na_string);
                            continue;
                        }
                        1 => Encoding::Native,
                        2 => Encoding::Utf8,
                        3 => Encoding::Latin1,
                        4 => Encoding::Bytes,
                        _ => return Err(error("the code image holds a malformed string")),
                    };
                    let length = self.input.count()?;
                    let bytes = self.input.take(length)?;
                    values::set_mkchar_bytes(value, index, bytes, encoding)?;
                }
            }
            SexpType::Raw => {
                let bytes = self.input.take(count)?;
                values::raws_mut(value).copy_from_slice(bytes);
            }
            _ => {
                for index in 0..count {
                    let element = self.value(depth + 1)?;
                    heap.set_element(value, index, element);
                }
            }
        }
        if attributes != nil() {
            heap.set_attrib(value, attributes);
        }
        value.set_gp(levels);
        value.set_object(is_object);
        Ok(value)
    }

    unsafe fn cells(&mut self, depth: u32) -> R<Sexp> {
        let heap = crate::heap();
        let count = self.input.count()?;
        if count == 0 {
            return Err(error("the code image holds an empty call"));
        }
        let mut cells = Vec::with_capacity(count);
        for _ in 0..count {
            let kind = match self.input.byte()? {
                0 => SexpType::Pairlist,
                1 => SexpType::Language,
                _ => return Err(error("the code image holds a malformed call")),
            };
            let (levels, is_object, attributes) = self.header(depth)?;
            let tag = self.value(depth + 1)?;
            heap.root(tag);
            let car = self.value(depth + 1)?;
            heap.root(car);
            let cell = values::triple(kind, car, nil(), tag)?;
            heap.root(cell);
            if attributes != nil() {
                heap.set_attrib(cell, attributes);
            }
            cell.set_gp(levels);
            cell.set_object(is_object);
            cells.push(cell);
        }
        let last = self.value(depth + 1)?;
        let mut next = last;
        for &cell in cells.iter().rev() {
            heap.set_cdr(cell, next);
            next = cell;
        }
        Ok(next)
    }

    unsafe fn header(&mut self, depth: u32) -> R<(u16, bool, Sexp)> {
        let levels = u16::try_from(self.input.varint()?)
            .map_err(|_| error("the code image holds an overlong number"))?;
        if levels & !CONSTANT_GP != 0 {
            return Err(error("the code image holds a malformed constant"));
        }
        let flags = self.input.byte()?;
        let attributes = if flags & 2 != 0 {
            let attributes = self.value(depth + 1)?;
            crate::heap().root(attributes);
            attributes
        } else {
            nil()
        };
        Ok((levels, flags & 1 != 0, attributes))
    }
}

#[cfg(test)]
mod tests {
    use {super::compress_record, std::io::Read};

    /// GNU R's `R_decompress3` decodes an LZMA2 record with preset 6's 8 MiB dictionary, so a
    /// record whose repeats lie further apart than that must not refer back to them.
    #[test]
    fn an_lzma_record_decodes_with_gnu_r_dictionary() {
        let mut state = 1u64;
        let block: Vec<u8> = (0..9_000_000)
            .map(|_| {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (state >> 56) as u8
            })
            .collect();
        let stream = [block.as_slice(), block.as_slice()].concat();
        let Ok(record) = compress_record(&stream, 3) else {
            panic!("compressing the record failed");
        };
        assert_eq!(record[..4], (stream.len() as u32).to_be_bytes());
        let payload = &record[5..];
        let mut output = Vec::new();
        match record[4] {
            b'0' => output.extend_from_slice(payload),
            b'Z' => {
                if let Err(failure) =
                    lzma_rust2::Lzma2Reader::new(payload, 1 << 23, None).read_to_end(&mut output)
                {
                    panic!("GNU R's dictionary cannot decode the record: {failure}");
                }
            }
            other => panic!("unexpected record type {other}"),
        }
        assert!(output == stream);
    }
}
