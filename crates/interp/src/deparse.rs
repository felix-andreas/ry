//! Turning R values back into R source: `deparse`, `dput`, and the text error messages and
//! `print` show for calls and functions. The layout follows GNU R's deparser: operators by
//! precedence with the parentheses they need, a line break after a separator once a line is
//! longer than the cutoff, and four spaces per level of indentation.

use {
    crate::{
        annotations::{self, BINDERS, FIRST_FORMAL_SLOT, RETURN_SLOT, TEXTS},
        builtins::{BuiltinDef, Call, internal},
        format, records, standard_library, strings,
        unwind::{R, Unwind, error},
        values::{self, char_str, get_attr, length, nil, symbol_name, symbols},
    },
    heap::{
        object::{NA_INTEGER, NA_LOGICAL, Sexp, SexpType, gp, is_na_real},
        records::NativeKind,
    },
    std::cell::Cell,
    syntax::is_letter,
};

pub const BUILTINS: &[BuiltinDef] = &[
    internal("deparse", 5, do_deparse),
    internal("dput", 3, do_dput).invisible(),
    internal("dump", 5, do_dump).invisible(),
];

/// Deparse options, GNU R's bit values.
pub mod options {
    pub const KEEP_INTEGER: u32 = 1;
    pub const QUOTE_EXPRESSIONS: u32 = 2;
    pub const SHOW_ATTRIBUTES: u32 = 4;
    pub const USE_SOURCE: u32 = 8;
    pub const WARN_INCOMPLETE: u32 = 16;
    pub const KEEP_NA: u32 = 64;
    pub const HEX_NUMERIC: u32 = 256;
    pub const DIGITS17: u32 = 512;
    pub const NICE_NAMES: u32 = 1024;
    /// `c("keepNA", "keepInteger", "niceNames", "showAttributes")`, the default of `deparse`.
    pub const DEFAULT: u32 = KEEP_NA | KEEP_INTEGER | NICE_NAMES | SHOW_ATTRIBUTES;
    /// What error messages and `print` of a call use.
    pub const SIMPLE: u32 = KEEP_INTEGER | KEEP_NA | NICE_NAMES;
    /// ry's own: a typed closure shows its annotations. Only `print` asks, because `deparse`
    /// and `dput` write R code that another R may read.
    pub const TYPED_SIGNATURES: u32 = 1 << 20;
}

/// GNU R's `MAX_Cutoff`, the longest line it breaks at.
const MAX_CUTOFF: usize = 8180;

/// Deparses to lines at the default cutoff.
pub unsafe fn deparse_lines(object: Sexp, cutoff: usize, opts: u32) -> Vec<String> {
    deparse_lines_with(object, cutoff, opts, true)
}

/// [`deparse_lines`], where `backtick` says whether a non-syntactic name is written in backticks
/// (`deparse(backtick = )`) or, for names and symbols outside calls, in double quotes.
pub unsafe fn deparse_lines_with(
    object: Sexp,
    cutoff: usize,
    opts: u32,
    backtick: bool,
) -> Vec<String> {
    deparse_checked(object, cutoff, opts, backtick, usize::MAX).0
}

/// [`deparse_lines`] for printing a call, which raises the error a deparse raises.
pub unsafe fn deparse_lines_checked(object: Sexp, cutoff: usize, opts: u32) -> R<Vec<String>> {
    let (lines, _, failure) = deparse_checked(object, cutoff, opts, true, usize::MAX);
    match failure {
        Some(failure) => Err(failure),
        None => Ok(lines),
    }
}

/// Deparses, and also reports whether the text cannot reparse to the object because it holds
/// an environment, pointer, or other value with no source form, and the first error that
/// `deparse` itself raises (an S4 object whose class is not defined). The deparse stops after
/// `max_lines` lines, as GNU R's does for `deparse(nlines = )`: whatever follows them is neither
/// written nor looked at, so it raises no error and does not count as incomplete.
unsafe fn deparse_checked(
    object: Sexp,
    cutoff: usize,
    opts: u32,
    backtick: bool,
    max_lines: usize,
) -> (Vec<String>, bool, Option<Unwind>) {
    let mut deparser = Deparser::new(cutoff, opts);
    deparser.backtick = backtick;
    deparser.max_lines = max_lines;
    deparser.deparse(object);
    let incomplete = deparser.incomplete;
    let failure = deparser.failure.take();
    (deparser.finish(), incomplete, failure)
}

/// Deparses for `deparse`, `dput` and `dump`, warning as `warnIncomplete` asks. Only these,
/// coercion ([`deparse_for_coercion`]) and printing a call ([`deparse_lines_checked`]) raise a
/// deparse error; the text an error message shows falls back to the plain value, because a
/// message must never fail.
unsafe fn deparse_warning(
    object: Sexp,
    cutoff: usize,
    opts: u32,
    backtick: bool,
    max_lines: usize,
) -> R<Vec<String>> {
    let (lines, incomplete, failure) = deparse_checked(object, cutoff, opts, backtick, max_lines);
    if let Some(failure) = failure {
        return Err(failure);
    }
    if incomplete && opts & options::WARN_INCOMPLETE != 0 {
        crate::conditions::warning("deparse may be incomplete")?;
    }
    Ok(lines)
}

/// The first line of a deparse, as GNU R's `deparse1s` gives it to error and warning messages.
pub unsafe fn deparse_first_line(object: Sexp) -> String {
    deparse_lines(object, 60, options::SIMPLE)
        .into_iter()
        .next()
        .unwrap_or_default()
}

/// A deparse joined into one line, as GNU R's `deparse1line` gives it to coercion.
pub unsafe fn deparse_one_line(object: Sexp) -> String {
    join_one_line(deparse_lines(object, 60, options::SIMPLE))
}

/// `object` on one line, cut to its first ten bytes with `...` after them when there are more, as
/// `cbind(deparse.level = 2)` names a column.
pub unsafe fn deparse_abbreviated(object: Sexp) -> String {
    const KEPT: usize = 10;
    let mut text = deparse_lines(object, MAX_CUTOFF, options::SIMPLE)
        .into_iter()
        .next()
        .unwrap_or_default();
    if text.len() > KEPT {
        text.truncate(text.floor_char_boundary(KEPT));
        text.push_str("...");
    }
    text
}

/// The parenthesized arguments of an "unused argument" message, as GNU R deparses the
/// pairlist of them on one line with no option: an integer loses its `L` and a vector its names
/// (`f(1L, 4L)` reports `unused argument (4)`), a name that is not syntactic gets backticks,
/// the lines of a block are joined by newlines, and a list with an empty argument reads as the
/// `alist()` that makes it.
pub unsafe fn unused_arguments(arguments: &[(Option<&str>, Sexp)]) -> String {
    let missing = crate::values::missing_arg();
    let items: Vec<String> = arguments
        .iter()
        .map(|&(name, value)| {
            let text = if value == missing {
                String::new()
            } else {
                deparse_lines(value, 60, 0).join("\n")
            };
            match name {
                Some(name) => format!("{} = {text}", quote_name(name)),
                None => text,
            }
        })
        .collect();
    let items = items.join(", ");
    if arguments.iter().any(|&(_, value)| value == missing) {
        format!("(alist({items}))")
    } else {
        format!("({items})")
    }
}

/// The deparse `as.character` of a list stores for an element, GNU R's `deparse1line` with no
/// option but the names: integers lose their `L`, a missing value is a plain `NA`, and the lines
/// of a function or a block are joined by newlines. It raises deparse's errors.
pub unsafe fn deparse_for_coercion(object: Sexp) -> R<String> {
    let (lines, _, failure) = deparse_checked(object, 500, options::NICE_NAMES, true, usize::MAX);
    match failure {
        Some(failure) => Err(failure),
        None => Ok(lines.join("\n")),
    }
}

fn join_one_line(lines: Vec<String>) -> String {
    if lines.len() <= 1 {
        return lines.into_iter().next().unwrap_or_default();
    }
    lines
        .iter()
        .map(|line| line.trim())
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Binary,
    Binary2,
    Unary,
    Assign,
    Dollar,
    Subset,
}

/// GNU R's precedences.
mod precedence {
    pub const EQ: u8 = 1;
    pub const LEFT: u8 = 2;
    pub const TILDE: u8 = 4;
    pub const OR: u8 = 5;
    pub const AND: u8 = 6;
    pub const NOT: u8 = 7;
    pub const COMPARE: u8 = 8;
    pub const SUM: u8 = 9;
    pub const PRODUCT: u8 = 10;
    pub const PERCENT: u8 = 11;
    pub const COLON: u8 = 12;
    pub const SIGN: u8 = 13;
    pub const POWER: u8 = 14;
    pub const SUBSET: u8 = 15;
    pub const DOLLAR: u8 = 15;
    pub const NAMESPACE: u8 = 16;
}

#[derive(Clone, Copy, Debug)]
struct OperatorInfo {
    kind: Kind,
    precedence: u8,
    right_associative: bool,
}

fn operator_info(name: &[u8]) -> Option<OperatorInfo> {
    use precedence::*;
    let (kind, precedence, right_associative) = match name {
        b"+" | b"-" => (Kind::Binary, SUM, false),
        b"*" => (Kind::Binary, PRODUCT, false),
        b"/" => (Kind::Binary2, PRODUCT, false),
        b"^" => (Kind::Binary2, POWER, true),
        b"%%" | b"%/%" => (Kind::Binary2, PERCENT, false),
        b"%*%" => (Kind::Binary, PERCENT, false),
        b":" => (Kind::Binary2, COLON, false),
        b"==" | b"!=" | b"<" | b">" | b"<=" | b">=" => (Kind::Binary, COMPARE, false),
        b"!" => (Kind::Unary, NOT, false),
        b"&" | b"&&" => (Kind::Binary, AND, false),
        b"|" | b"||" => (Kind::Binary, OR, false),
        b"~" => (Kind::Binary, TILDE, false),
        b"<-" | b"<<-" => (Kind::Assign, LEFT, true),
        b"=" => (Kind::Assign, EQ, true),
        b"$" | b"@" => (Kind::Dollar, DOLLAR, false),
        b"[" | b"[[" => (Kind::Subset, SUBSET, false),
        b"::" | b":::" => (Kind::Binary2, NAMESPACE, false),
        _ => return None,
    };
    Some(OperatorInfo {
        kind,
        precedence,
        right_associative,
    })
}

fn is_user_binop(name: &[u8]) -> bool {
    name.len() >= 2 && name[0] == b'%' && name[name.len() - 1] == b'%'
}

/// Whether `name` can be written without backticks.
pub fn is_syntactic(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    if syntax::kind::SyntaxKind::from_keyword(name).is_some() {
        return false;
    }
    if name == "..." {
        return true;
    }
    if let Some(digits) = name.strip_prefix("..")
        && !digits.is_empty()
        && digits.bytes().all(|byte| byte.is_ascii_digit())
    {
        return true;
    }
    let mut characters = name.chars();
    let first = characters.next().unwrap_or(' ');
    if !(is_letter(first) || first == '.') {
        return false;
    }
    if first == '.'
        && let Some(second) = name.chars().nth(1)
        && second.is_ascii_digit()
    {
        return false;
    }
    name.chars().all(|character| {
        is_letter(character) || character.is_ascii_digit() || matches!(character, '.' | '_')
    })
}

/// A symbol's name, with backticks when it is not syntactic.
pub fn quote_name(name: &str) -> String {
    if is_syntactic(name) {
        name.to_owned()
    } else {
        format::encode_string(name, Some('`'))
    }
}

/// An argument's tag: a non-syntactic one is written in backticks under `backtick`, and in
/// double quotes otherwise.
fn tag_text(name: &str, backtick: bool) -> String {
    if is_syntactic(name) {
        name.to_owned()
    } else {
        format::encode_string(name, Some(if backtick { '`' } else { '"' }))
    }
}

struct Deparser {
    lines: Vec<String>,
    line: String,
    /// Characters on the current line, which the cutoff is measured against.
    length: usize,
    indent: usize,
    start_of_line: bool,
    cutoff: usize,
    opts: u32,
    in_curly: usize,
    in_list: usize,
    depth: usize,
    backtick: bool,
    /// The deparse stops once it has written this many lines.
    max_lines: usize,
    /// Set just before deparsing the left operand of a binary operator, to that operator's
    /// precedence. Whatever ends that operand without parentheses (an `if`, a loop, or a
    /// low-precedence unary operator) would swallow the rest of the expression on reparsing.
    left_of: Option<u8>,
    /// Set just before deparsing a call's argument: an `=` assignment there takes parentheses,
    /// since `f(a = b)` would read as a named argument.
    argument: bool,
    incomplete: bool,
    /// `options(scipen)`, read at the first double, since GNU R writes numbers under it.
    scipen: Option<i32>,
    /// The first error GNU R's deparser would raise. Deparsing goes on with the plain value, so
    /// callers that cannot fail still get text.
    failure: Option<Unwind>,
    /// The annotation texts of the closure whose formals are deparsed next, as its signature
    /// keeps them.
    formal_types: Option<Sexp>,
}

impl Deparser {
    fn new(cutoff: usize, opts: u32) -> Deparser {
        Deparser {
            lines: Vec::new(),
            line: String::new(),
            length: 0,
            indent: 0,
            start_of_line: true,
            cutoff,
            opts,
            in_curly: 0,
            in_list: 0,
            backtick: true,
            max_lines: usize::MAX,
            depth: 0,
            left_of: None,
            argument: false,
            incomplete: false,
            scipen: None,
            failure: None,
            formal_types: None,
        }
    }

    fn finish(mut self) -> Vec<String> {
        if !self.stopped() && (!self.line.is_empty() || self.lines.is_empty()) {
            self.lines.push(std::mem::take(&mut self.line));
        }
        self.lines
    }

    fn stopped(&self) -> bool {
        self.lines.len() >= self.max_lines
    }

    fn print(&mut self, text: &str) {
        if self.stopped() {
            return;
        }
        if self.start_of_line {
            self.start_of_line = false;
            for level in 1..=self.indent {
                let tab = if level <= 4 { "    " } else { "  " };
                self.line.push_str(tab);
                self.length += tab.len();
            }
        }
        self.line.push_str(text);
        // GNU R measures the line in bytes, so non-ASCII text breaks lines sooner.
        self.length += text.len();
    }

    fn write_line(&mut self) {
        if self.stopped() {
            return;
        }
        self.lines.push(std::mem::take(&mut self.line));
        self.length = 0;
        self.start_of_line = true;
    }

    /// GNU R's `linebreak`: breaks the line once it is past the cutoff, indenting the rest of
    /// the construct one level.
    fn line_break(&mut self, broken: &mut bool) {
        if self.length > self.cutoff {
            if !*broken {
                *broken = true;
                self.indent += 1;
            }
            self.write_line();
        }
    }

    unsafe fn deparse(&mut self, object: Sexp) {
        let left_of = self.left_of.take();
        let argument = std::mem::take(&mut self.argument);
        if self.stopped() {
            return;
        }
        self.depth += 1;
        if self.depth > 500 {
            self.print("...");
            self.depth -= 1;
            return;
        }
        if object.is_array() {
            self.array(object);
            self.depth -= 1;
            return;
        }
        if object.has_gp(gp::S4_OBJECT) {
            let class = get_attr(object, symbols().class);
            if class.kind() != SexpType::String || length(class) == 0 {
                // An S4 object without a class name, such as a class's prototype, has no
                // `new()` call to recreate it.
                if class == nil() && object.attrib() == nil() {
                    self.print("getClass(\"S4\")@prototype");
                } else {
                    self.print("<S4 object of class ");
                    self.deparse(class);
                    self.print(">");
                }
                self.depth -= 1;
                return;
            }
            match s4_parts(object, class) {
                Ok(Some(parts)) => {
                    self.s4(parts);
                    self.depth -= 1;
                    return;
                }
                Ok(None) => {}
                Err(failure) => {
                    self.failure.get_or_insert(failure);
                }
            }
        }
        // An expression vector written from its source text shows none of its attributes, and
        // neither does an object that is no S4 object.
        let attributes = self.opts & options::SHOW_ATTRIBUTES != 0
            && object.kind() != SexpType::Object
            && has_shown_attributes(object, self.opts & options::NICE_NAMES != 0)
            && self.expression_srcrefs(object).is_none();
        if attributes {
            self.print("structure(");
        }
        self.deparse_inner(object, if attributes { None } else { left_of }, argument);
        if attributes {
            self.attributes(object);
            self.print(")");
        }
        self.depth -= 1;
    }

    unsafe fn deparse_inner(&mut self, object: Sexp, left_of: Option<u8>, argument: bool) {
        match object.kind() {
            SexpType::Nil => self.print("NULL"),
            SexpType::Symbol => {
                let name = symbol_name(object);
                // The empty symbol, `R_MissingArg`, prints as nothing even when quoted, but it
                // indents the line it starts, as the last argument of `x[i, ]` can.
                if name.is_empty() {
                    self.print("");
                } else {
                    let quoted = self.opts & options::QUOTE_EXPRESSIONS != 0;
                    if quoted {
                        self.print("quote(");
                    }
                    // `backtick = FALSE`, the default for a symbol, prints a non-syntactic name bare.
                    if self.backtick {
                        self.print(&quote_name(&name));
                    } else {
                        self.print(&name);
                    }
                    if quoted {
                        self.print(")");
                    }
                }
            }
            SexpType::Closure => self.closure(object),
            SexpType::Builtin | SexpType::Special => {
                let name = values::primitive_name(object);
                self.print(&format!(".Primitive(\"{name}\")"));
            }
            SexpType::Environment => {
                self.incomplete = true;
                self.print("<environment>")
            }
            // A forced promise in a call, such as a replacement call's `value`, shows its value as
            // GNU R's does; deparsing never forces one, so an unforced promise shows its code.
            SexpType::Promise => {
                let shown = if object.car() == values::unbound() {
                    object.cdr()
                } else {
                    object.car()
                };
                self.left_of = left_of;
                self.deparse(shown);
            }
            SexpType::ExternalPtr => {
                self.incomplete = true;
                self.print(&crate::print::pointer_text(object))
            }
            SexpType::WeakRef => {
                self.incomplete = true;
                self.print("<weak reference>")
            }
            SexpType::Bytecode => {
                self.incomplete = true;
                self.print("<bytecode>")
            }
            SexpType::Char => self.print(&format::encode_element(object, Some('"'))),
            SexpType::Language => {
                // A call's attributes, a formula's class and environment among them, have no
                // source form.
                if object.attrib() != nil() {
                    self.incomplete = true;
                }
                self.language(object, left_of, argument)
            }
            SexpType::Pairlist | SexpType::Dots => {
                // `pairlist()` evaluates its arguments, so an empty one only survives `alist()`.
                let mut has_missing = false;
                let mut cell = object;
                while matches!(cell.kind(), SexpType::Pairlist | SexpType::Dots) {
                    has_missing |= cell.car() == values::missing_arg();
                    cell = cell.cdr();
                }
                self.print(if has_missing {
                    "as.pairlist(alist("
                } else {
                    "pairlist("
                });
                self.in_list += 1;
                // A tag is written as a symbol is, so it is bare unless `backtick` is set, and
                // the line never breaks between elements.
                let saved = self.opts;
                let mut cell = object;
                while matches!(cell.kind(), SexpType::Pairlist | SexpType::Dots) {
                    if cell.tag() != nil() {
                        self.opts = 0;
                        self.deparse(cell.tag());
                        self.opts = saved;
                        self.print(" = ");
                    }
                    self.deparse(cell.car());
                    cell = cell.cdr();
                    if matches!(cell.kind(), SexpType::Pairlist | SexpType::Dots) {
                        self.print(", ");
                    }
                }
                self.in_list -= 1;
                self.print(if has_missing { "))" } else { ")" });
            }
            SexpType::List => self.list(object, "list("),
            SexpType::Expression => match self.expression_srcrefs(object) {
                Some(srcrefs) => self.expression_from_source(object, srcrefs),
                None => {
                    // The elements of `expression()` are code, which its call does not evaluate.
                    let saved = self.opts;
                    self.opts &= !options::QUOTE_EXPRESSIONS;
                    self.list(object, "expression(");
                    self.opts = saved;
                }
            },
            SexpType::Object if !object.has_gp(gp::S4_OBJECT) => self.print("<object>"),
            SexpType::Object => self.print("<S4 object of class structure>"),
            SexpType::Record => self.native(object),
            SexpType::I64 => match crate::numbers::read(object) {
                Some(number) => self.print(&crate::numbers::literal(number)),
                None => self.print("<I64 vector>"),
            },
            kind if kind.is_atomic() => self.vector(object),
            _ => self.print("<unknown>"),
        }
    }

    /// An S4 object as the `new()` call that recreates it: its slots by name, then the data
    /// part of a class that extends a basic type without a `.Data` slot.
    unsafe fn s4(&mut self, parts: S4Parts) {
        self.print("new(");
        self.print(&format::encode_string(&parts.class, Some('"')));
        // GNU R writes the slots as a named list (`vec2buff`), which may break the line before
        // every element.
        let mut broken = false;
        for (name, value) in parts.slots {
            self.print(", ");
            self.line_break(&mut broken);
            self.print(&quote_name(&name));
            self.print(" = ");
            self.deparse(value);
        }
        if let Some(data) = parts.data {
            self.print(", ");
            self.line_break(&mut broken);
            self.deparse(data);
        }
        if broken {
            self.indent -= 1;
        }
        self.print(")");
    }

    /// The `srcref` list an expression vector is written from under `useSource`: one srcref per
    /// element.
    unsafe fn expression_srcrefs(&self, object: Sexp) -> Option<Sexp> {
        if self.opts & options::USE_SOURCE == 0 || object.kind() != SexpType::Expression {
            return None;
        }
        let srcrefs = get_attr(object, symbols().srcref);
        (srcrefs.kind() == SexpType::List && length(srcrefs) == length(object)).then_some(srcrefs)
    }

    unsafe fn expression_from_source(&mut self, object: Sexp, srcrefs: Sexp) {
        self.print("expression(");
        for index in 0..length(object) {
            if index > 0 {
                self.print(", ");
            }
            match source_lines(srcrefs.element(index)) {
                Some(lines) => self.source(&lines),
                None => self.deparse(object.element(index)),
            }
        }
        self.print(")");
    }

    /// Writes source text as it is, line by line.
    fn source(&mut self, lines: &[String]) {
        for (index, line) in lines.iter().enumerate() {
            if index > 0 {
                self.write_line();
            }
            self.print(line);
        }
    }

    unsafe fn closure(&mut self, function: Sexp) {
        if self.opts & options::USE_SOURCE != 0
            && let Some(lines) = source_lines(get_attr(function, symbols().srcref))
        {
            self.source(&lines);
            return;
        }
        let saved = self.opts;
        // GNU R deparses a function without its source under its simple options, so constants
        // in the formals and body show without their attributes.
        self.opts &= !(options::QUOTE_EXPRESSIONS | options::SHOW_ATTRIBUTES | options::USE_SOURCE);
        // A typed closure shows the annotation texts its signature keeps, so a function without
        // source, such as an installed package's, prints as the typed definition it is.
        let signature = match self.opts & options::TYPED_SIGNATURES {
            0 => None,
            _ => annotations::signature_of(function),
        };
        let types = signature.map(|signature| signature.element(TEXTS));
        self.print("function");
        if let Some(signature) = signature {
            let binders = values::string_elt(signature.element(BINDERS), 0);
            self.print(&annotation_line(binders.bytes()));
        }
        self.print(" (");
        self.formal_types = types;
        self.arguments(function.car(), true);
        self.print(")");
        if let Some(types) = types {
            let result = values::string_elt(types, RETURN_SLOT);
            if !result.bytes().is_empty() {
                self.print(" -> ");
                self.print(&annotation_line(result.bytes()));
            }
        }
        self.print(" ");
        self.write_line();
        self.deparse(crate::bytecode::closure_body(function));
        self.opts = saved;
    }

    /// The arguments of a call or the formals of a function: `tag = value`, with GNU R's line
    /// breaks.
    unsafe fn arguments(&mut self, mut list: Sexp, formals: bool) {
        let mut broken = false;
        // Taken, so a function literal in a default deparses its own formals untyped.
        let types = if formals {
            self.formal_types.take()
        } else {
            None
        };
        let mut position = 0;
        while list != nil() {
            if !matches!(
                list.kind(),
                SexpType::Pairlist | SexpType::Language | SexpType::Dots
            ) {
                self.failure
                    .get_or_insert(error("badly formed function expression"));
                break;
            }
            let tag = list.tag();
            if tag != nil() && tag.kind() == SexpType::Symbol {
                let name = symbol_name(tag);
                if name.is_empty() {
                    self.print("``");
                } else {
                    self.print(&tag_text(&name, self.backtick));
                }
                if formals {
                    if let Some(types) = types
                        && position + FIRST_FORMAL_SLOT < values::length(types)
                    {
                        let text = values::string_elt(types, position + FIRST_FORMAL_SLOT);
                        if !text.bytes().is_empty() {
                            self.print(": ");
                            self.print(&annotation_line(text.bytes()));
                        }
                    }
                    if list.car() != values::missing_arg() {
                        self.print(" = ");
                        self.argument = true;
                        self.deparse(list.car());
                    }
                } else {
                    self.print(" = ");
                    if list.car() != values::missing_arg() {
                        self.argument = true;
                        self.deparse(list.car());
                    }
                }
            } else {
                self.argument = true;
                self.deparse(list.car());
            }
            list = list.cdr();
            position += 1;
            if list != nil() {
                self.print(", ");
                self.line_break(&mut broken);
            }
        }
        if broken {
            self.indent -= 1;
        }
    }

    unsafe fn language(&mut self, call: Sexp, left_of: Option<u8>, argument: bool) {
        // `quote()` wraps the outermost call once, and a formula evaluates to itself, so it needs
        // no wrapping at all.
        if self.opts & options::QUOTE_EXPRESSIONS != 0 {
            self.opts &= !options::QUOTE_EXPRESSIONS;
            let formula = call.car() == symbols().tilde;
            if !formula {
                self.print("quote(");
            }
            self.language(call, None, argument);
            if !formula {
                self.print(")");
            }
            self.opts |= options::QUOTE_EXPRESSIONS;
            return;
        }
        let head = call.car();
        let arguments = call.cdr();
        let argument_count = values::pairlist_length(arguments);
        if head.kind() == SexpType::Symbol {
            let name_text = symbol_name(head).into_owned();
            let name = name_text.as_bytes();
            let symbols = symbols();
            if head == symbols.brace {
                self.curly(arguments);
                return;
            }
            // A keyword's call is written in the keyword's form whatever arguments it holds,
            // with `NULL` for each one it lacks.
            let first = argument_at(arguments, 0);
            let second = argument_at(arguments, 1);
            let third = argument_at(arguments, 2);
            if head == symbols.paren {
                self.print("(");
                self.deparse(first);
                self.print(")");
                return;
            }
            if head == symbols.if_ {
                self.if_expression(first, second, (argument_count > 2).then_some(third));
                return;
            }
            if head == symbols.for_ {
                self.print("for (");
                self.deparse(first);
                self.print(" in ");
                self.deparse(second);
                self.print(") ");
                self.deparse(third);
                return;
            }
            if head == symbols.while_ {
                self.print("while (");
                self.deparse(first);
                self.print(") ");
                self.deparse(second);
                return;
            }
            if head == symbols.repeat {
                self.print("repeat ");
                self.deparse(first);
                return;
            }
            if let Some(form) = ry_form(name, arguments) {
                self.ry_call(form, arguments);
                return;
            }
            // GNU R prints the keyword alone whatever arguments the call holds.
            if head == symbols.break_ {
                self.print("break");
                return;
            }
            if head == symbols.next {
                self.print("next");
                return;
            }
            if head == symbols.function {
                if self.opts & options::USE_SOURCE != 0 && third.kind() == SexpType::String {
                    for index in 0..length(third) {
                        self.print(&char_str(third.element(index)));
                        self.write_line();
                    }
                } else {
                    self.print("function(");
                    self.arguments(first, true);
                    self.print(") ");
                    self.deparse(second);
                }
                return;
            }
            if let Some(info) = operator_info(name) {
                match (info.kind, argument_count) {
                    (Kind::Subset, _) => {
                        let (open, close) = if name == b"[" {
                            ("[", "]")
                        } else {
                            ("[[", "]]")
                        };
                        let parens = needs_parens(info, first, true, left_of);
                        if parens {
                            self.print("(");
                        }
                        self.deparse(first);
                        if parens {
                            self.print(")");
                        }
                        self.print(open);
                        if arguments != nil() {
                            self.arguments(arguments.cdr(), false);
                        }
                        self.print(close);
                        return;
                    }
                    // Any other right-hand side is written as a call (`` `$`(a, 1) ``).
                    (Kind::Dollar, 2)
                        if {
                            let member = arguments.cdr().car();
                            member.kind() == SexpType::Symbol
                                || (member.kind() == SexpType::String
                                    && length(member) > 0
                                    && member.element(0) != values::na_string())
                        } =>
                    {
                        let target = arguments.car();
                        let parens = needs_parens(info, target, true, left_of);
                        if parens {
                            self.print("(");
                        } else {
                            self.left_of = Some(info.precedence);
                        }
                        self.deparse(target);
                        if parens {
                            self.print(")");
                        }
                        self.print(&name_text);
                        let member = arguments.cdr().car();
                        if member.kind() == SexpType::String {
                            // A syntactic name reads back the same bare, as GNU R prints it.
                            match std::str::from_utf8(member.element(0).bytes()) {
                                Ok(name) if is_syntactic(name) => self.print(name),
                                _ => self.vector(member),
                            }
                        } else {
                            self.deparse(member);
                        }
                        return;
                    }
                    (Kind::Binary | Kind::Binary2, 2) | (Kind::Assign, _) => {
                        let left = first;
                        let right = second;
                        let outer_parens = argument && name == b"=";
                        if outer_parens {
                            self.print("(");
                        }
                        let left_parens = needs_parens(info, left, true, left_of);
                        if left_parens {
                            self.print("(");
                        } else {
                            self.left_of = Some(info.precedence);
                        }
                        self.deparse(left);
                        if left_parens {
                            self.print(")");
                        }
                        if info.kind == Kind::Binary2 {
                            self.print(&name_text);
                        } else {
                            self.print(" ");
                            self.print(&name_text);
                            self.print(" ");
                        }
                        let mut broken = false;
                        if info.kind == Kind::Binary {
                            self.line_break(&mut broken);
                        }
                        let right_parens = needs_parens(info, right, false, left_of);
                        if right_parens {
                            self.print("(");
                        } else {
                            self.left_of = left_of;
                        }
                        self.deparse(right);
                        if right_parens {
                            self.print(")");
                        }
                        if outer_parens {
                            self.print(")");
                        }
                        if broken {
                            self.indent -= 1;
                        }
                        return;
                    }
                    // Every `PP_BINARY` operator called with one argument deparses as a
                    // prefix, so `` `%*%`(x) `` is `%*%x`, as GNU R prints it.
                    (Kind::Binary, 1) | (Kind::Unary, _) => {
                        let operand = first;
                        let info = if info.precedence == precedence::SUM {
                            OperatorInfo {
                                precedence: precedence::SIGN,
                                ..info
                            }
                        } else {
                            info
                        };
                        self.print(&name_text);
                        let parens = needs_parens(info, operand, false, left_of);
                        if parens {
                            self.print("(");
                        } else {
                            self.left_of = left_of;
                        }
                        self.deparse(operand);
                        if parens {
                            self.print(")");
                        }
                        return;
                    }
                    _ => {}
                }
            }
            let user_binop = is_user_binop(name);
            if user_binop
                && argument_count == 2
                && arguments.tag() == nil()
                && arguments.cdr().tag() == nil()
            {
                let info = OperatorInfo {
                    kind: Kind::Binary,
                    precedence: precedence::PERCENT,
                    right_associative: false,
                };
                let left = arguments.car();
                let right = arguments.cdr().car();
                let left_parens = needs_parens(info, left, true, left_of);
                if left_parens {
                    self.print("(");
                } else {
                    self.left_of = Some(info.precedence);
                }
                self.deparse(left);
                if left_parens {
                    self.print(")");
                }
                self.print(" ");
                self.print(&name_text);
                self.print(" ");
                let mut broken = false;
                self.line_break(&mut broken);
                let right_parens = needs_parens(info, right, false, left_of);
                if right_parens {
                    self.print("(");
                } else {
                    self.left_of = left_of;
                }
                self.deparse(right);
                if right_parens {
                    self.print(")");
                }
                if broken {
                    self.indent -= 1;
                }
                return;
            }
            // A primitive's name and a `%op%` follow `backtick`, as an argument's tag does, and
            // any other function's name is written in backticks.
            let primitive = crate::builtins::primitive(&name_text).is_some();
            let subassign = matches!(name, b"[<-" | b"[[<-" | b"$<-" | b"@<-");
            let quoted = if subassign {
                format!("`{name_text}`")
            } else if primitive || user_binop {
                tag_text(&name_text, self.backtick)
            } else {
                quote_name(&name_text)
            };
            self.plain_call(&quoted, primitive && !subassign, arguments);
            return;
        }
        // A call whose function is itself an expression.
        if parenthesize_caller(head) {
            self.print("(");
            self.deparse(head);
            self.print(")");
        } else {
            self.deparse(head);
        }
        self.print("(");
        self.arguments(arguments, false);
        self.print(")");
    }

    /// A record, tuple or tag value, in the syntax that builds it: `(x = 1, y = 2)`, `(1L,)`,
    /// `()`, `:None` or `:Circle(radius = 2)`.
    unsafe fn native(&mut self, object: Sexp) {
        let layout = records::layout(object);
        if matches!(layout.kind(), NativeKind::Dict | NativeKind::Set) {
            self.collection(object, layout.kind() == NativeKind::Dict);
            return;
        }
        let count = layout.slot_count();
        if let Some(tag) = layout.tag {
            self.print(":");
            self.print(&quote_name(&records::tag_name(tag)));
            if count == 0 {
                return;
            }
        }
        self.print("(");
        self.in_list += 1;
        let mut broken = false;
        for index in 0..count {
            if let Some(name) = layout.names().get(index) {
                self.print(&quote_name(&symbol_name(*name)));
                self.print(" = ");
            }
            match records::slot_value(object, index) {
                Ok(value) => self.deparse(value),
                Err(_) => self.print("<unavailable>"),
            }
            if index + 1 < count {
                self.print(", ");
                self.line_break(&mut broken);
            }
        }
        if broken {
            self.indent -= 1;
        }
        self.in_list -= 1;
        // `(x = 1)` is an assignment and `(1L)` a parenthesized number, so a one-item record or
        // tuple keeps a trailing comma; a tag's payload parentheses are never ambiguous.
        if count == 1 && layout.tag.is_none() {
            self.print(",");
        }
        self.print(")");
    }

    /// An Array as its literal, `[1, 2, 3]`, which is the code that rebuilds it.
    unsafe fn array(&mut self, object: Sexp) {
        let count = values::length(object);
        // `[]` rebuilds as an empty logical Array, so an empty one of another type converts.
        if count == 0 {
            match object.kind() {
                SexpType::Integer => return self.print("List.from_r(integer(0))"),
                SexpType::Real => return self.print("List.from_r(numeric(0))"),
                SexpType::String => return self.print("List.from_r(character(0))"),
                // An empty `List<I64>` is what `[]` gives once a later use types it.
                SexpType::List | SexpType::I64 => return self.print("[]"),
                _ => {}
            }
        }
        self.print("[");
        self.in_list += 1;
        let mut broken = false;
        for index in 0..count {
            let item = match object.kind() {
                SexpType::Logical => values::scalar_logical(values::ints(object)[index]),
                SexpType::Integer => values::scalar_integer(values::ints(object)[index]),
                SexpType::Real => values::scalar_real(values::reals(object)[index]),
                SexpType::I64 => crate::numbers::alloc(object.slice::<i64>()[index]),
                SexpType::String => {
                    values::scalar_string_charsxp(values::string_elt(object, index))
                }
                _ => Ok(values::list_elt(object, index)),
            };
            // The deparser cannot fail, and boxing one item fails only on an exhausted heap.
            match item {
                Ok(value) => self.deparse(value),
                Err(failure) => {
                    panic!("an Array item could not be boxed for deparsing: {failure:?}")
                }
            }
            if index + 1 < count {
                self.print(", ");
                self.line_break(&mut broken);
            }
        }
        if broken {
            self.indent -= 1;
        }
        self.in_list -= 1;
        self.print("]");
    }

    /// A dictionary or set, as the call that rebuilds it: `Dict.from_list([("a", 1)])` or
    /// `Set.empty()`.
    unsafe fn collection(&mut self, object: Sexp, dict: bool) {
        let module = if dict { "Dict" } else { "Set" };
        // The deparser cannot fail, and reading entries fails only on a malformed collection or
        // an exhausted heap, so printing a placeholder would hide a corrupted value.
        let entries = match standard_library::entries(object) {
            Ok(entries) => entries,
            Err(failure) => panic!("a {module} value could not be read for deparsing: {failure:?}"),
        };
        if entries.is_empty() {
            self.print(module);
            self.print(".empty()");
            return;
        }
        // A dictionary's entries are tuples, which a ry list holds; a set's elements need to be
        // single values or ry values for the `[...]` literal to rebuild them.
        let literal = dict
            || entries
                .iter()
                .all(|(key, _)| crate::arrays::is_ry_value(*key) || values::length(*key) == 1);
        self.print(module);
        self.print(if literal {
            ".from_list(["
        } else {
            ".from_list(list("
        });
        self.in_list += 1;
        let mut broken = false;
        let count = entries.len();
        for (index, (key, value)) in entries.into_iter().enumerate() {
            match value {
                Some(value) => {
                    self.print("(");
                    self.deparse(key);
                    self.print(", ");
                    self.deparse(value);
                    self.print(")");
                }
                None => self.deparse(key),
            }
            if index + 1 < count {
                self.print(", ");
                self.line_break(&mut broken);
            }
        }
        if broken {
            self.indent -= 1;
        }
        self.in_list -= 1;
        self.print(if literal { "])" } else { "))" });
    }

    /// The calls ry's own syntax lowers to, printed back in that syntax.
    unsafe fn ry_call(&mut self, form: RyForm, arguments: Sexp) {
        match form {
            RyForm::Elaborated | RyForm::Replayed => self.deparse(arguments.car()),
            RyForm::Record | RyForm::Tuple => {
                self.print("(");
                self.in_list += 1;
                self.arguments(arguments, false);
                self.in_list -= 1;
                if values::pairlist_length(arguments) == 1 {
                    self.print(",");
                }
                self.print(")");
            }
            RyForm::Array => {
                self.print("[");
                self.in_list += 1;
                self.arguments(arguments, false);
                self.in_list -= 1;
                self.print("]");
            }
            RyForm::Tag => {
                self.print(":");
                self.print(&quote_name(&char_str(arguments.car().element(0))));
                let payload = arguments.cdr();
                if payload != nil() {
                    self.print("(");
                    self.in_list += 1;
                    self.arguments(payload, false);
                    self.in_list -= 1;
                    self.print(")");
                }
            }
            RyForm::Match => {
                let scrutinee = arguments.car();
                self.print("match ");
                // `match (a, b) {` puts a tuple scrutinee in the parentheses themselves.
                if matches!(
                    ry_call_form(scrutinee),
                    Some(RyForm::Record | RyForm::Tuple)
                ) && values::pairlist_length(scrutinee.cdr()) > 1
                {
                    self.deparse(scrutinee);
                } else {
                    self.print("(");
                    self.deparse(scrutinee);
                    self.print(")");
                }
                self.print(" {");
                self.in_curly += 1;
                self.indent += 1;
                self.write_line();
                let mut arms = arguments.cdr();
                while arms.kind() == SexpType::Pairlist {
                    self.arm(arms.car());
                    self.write_line();
                    arms = arms.cdr();
                }
                self.indent -= 1;
                self.print("}");
                self.in_curly -= 1;
            }
        }
    }

    /// One `match` arm, `pattern => body` or `pattern if (guard) => body`.
    unsafe fn arm(&mut self, arm: Sexp) {
        let parts: Vec<Sexp> = values::pairlist_items(arm.cdr())
            .into_iter()
            .map(|(_, part)| part)
            .collect();
        let (pattern, guard, body) = match parts.as_slice() {
            [pattern, body] => (*pattern, None, *body),
            [pattern, guard, body] => (*pattern, Some(*guard), *body),
            _ => {
                self.deparse(arm);
                return;
            }
        };
        self.pattern(pattern);
        if let Some(guard) = guard {
            self.print(" if (");
            self.deparse(guard);
            self.print(")");
        }
        self.print(" => ");
        // A brace-less `if` in a block breaks across lines, and a line break ends the arm.
        let flat = !is_curly(body);
        if flat {
            self.in_list += 1;
        }
        self.deparse(body);
        if flat {
            self.in_list -= 1;
        }
    }

    /// A pattern, which shares the call encoding of the values it matches but prints `_` and
    /// `..` bare.
    unsafe fn pattern(&mut self, pattern: Sexp) {
        match pattern.kind() {
            SexpType::Symbol => {
                let name = symbol_name(pattern);
                if name == "_" || name == ".." {
                    self.print(&name);
                } else {
                    self.print(&quote_name(&name));
                }
            }
            SexpType::Language => {
                let head = pattern.car();
                let arguments = pattern.cdr();
                let head_name = if head.kind() == SexpType::Symbol {
                    symbol_name(head).into_owned()
                } else {
                    String::new()
                };
                match (head_name.as_str(), ry_call_form(pattern)) {
                    (".ry_record" | ".ry_tuple", _) => {
                        self.print("(");
                        self.pattern_items(arguments);
                        let items = values::pairlist_items(arguments);
                        let rest = items.last().is_some_and(|(_, item)| {
                            item.kind() == SexpType::Symbol && item.car().bytes() == b".."
                        });
                        if items.len() == 1 && !rest {
                            self.print(",");
                        }
                        self.print(")");
                    }
                    (_, Some(RyForm::Tag)) => {
                        self.print(":");
                        self.print(&quote_name(&char_str(arguments.car().element(0))));
                        if arguments.cdr() != nil() {
                            self.print("(");
                            self.pattern_items(arguments.cdr());
                            self.print(")");
                        }
                    }
                    ("|", _) if values::pairlist_length(arguments) == 2 => {
                        self.pattern(arguments.car());
                        self.print(" | ");
                        self.pattern(arguments.cdr().car());
                    }
                    ("(", _) if values::pairlist_length(arguments) == 1 => {
                        self.print("(");
                        self.pattern(arguments.car());
                        self.print(")");
                    }
                    _ => self.deparse(pattern),
                }
            }
            _ => self.deparse(pattern),
        }
    }

    unsafe fn pattern_items(&mut self, mut items: Sexp) {
        while items.kind() == SexpType::Pairlist {
            let tag = items.tag();
            if tag != nil() && tag.kind() == SexpType::Symbol {
                self.print(&quote_name(&symbol_name(tag)));
                self.print(" = ");
            }
            self.pattern(items.car());
            items = items.cdr();
            if items.kind() == SexpType::Pairlist {
                self.print(", ");
            }
        }
    }

    unsafe fn plain_call(&mut self, name: &str, primitive: bool, arguments: Sexp) {
        self.print(name);
        self.print("(");
        // GNU R keeps a braced `if` on one line inside the arguments of a call to a primitive
        // (`c`, `list`, `quote`), but breaks it inside those of any other call and of `[<-`.
        if primitive {
            self.in_list += 1;
        }
        self.arguments(arguments, false);
        if primitive {
            self.in_list -= 1;
        }
        self.print(")");
    }

    unsafe fn curly(&mut self, mut statements: Sexp) {
        self.print("{");
        self.in_curly += 1;
        self.indent += 1;
        self.write_line();
        while statements.kind() == SexpType::Pairlist {
            self.deparse(statements.car());
            self.write_line();
            statements = statements.cdr();
        }
        self.indent -= 1;
        self.print("}");
        self.in_curly -= 1;
    }

    unsafe fn if_expression(
        &mut self,
        condition: Sexp,
        consequent: Sexp,
        alternative: Option<Sexp>,
    ) {
        self.print("if (");
        self.deparse(condition);
        self.print(") ");
        if self.in_curly > 0 && self.in_list == 0 {
            let curly_ahead = is_curly(consequent);
            if !curly_ahead {
                self.write_line();
                self.indent += 1;
            }
            if let Some(alternative) = alternative {
                self.deparse(consequent);
                self.write_line();
                if !curly_ahead {
                    self.indent -= 1;
                }
                self.print("else ");
                self.deparse(alternative);
            } else {
                self.deparse(consequent);
                if !curly_ahead {
                    self.indent -= 1;
                }
            }
        } else {
            self.deparse(consequent);
            if let Some(alternative) = alternative {
                self.print(" else ");
                self.deparse(alternative);
            }
        }
    }

    unsafe fn list(&mut self, list: Sexp, opener: &str) {
        let count = length(list);
        let names = values::names(list);
        let nice = self.opts & options::NICE_NAMES != 0 && nice_names_ok(list, self.opts);
        self.print(opener);
        let mut broken = false;
        for index in 0..count {
            if index > 0 {
                self.print(", ");
            }
            // GNU R's `vec2buff` checks the cutoff before every element, the first included, so
            // `list(` past the cutoff ends its line and the elements continue indented.
            self.line_break(&mut broken);
            if nice {
                self.name_prefix(names, index);
            }
            self.deparse(list.element(index));
        }
        if broken {
            self.indent -= 1;
        }
        self.print(")");
    }

    unsafe fn name_prefix(&mut self, names: Sexp, index: usize) {
        let name = names.element(index);
        if name == values::na_string() {
            self.print("\"NA\" = ");
            return;
        }
        if let Err(failure) = values::refuse_bytes_in(name) {
            self.failure.get_or_insert(failure);
        }
        // GNU R writes the name as it is between the quotes, with no escapes.
        let text = char_str(name);
        if !text.is_empty() {
            let quote = match (is_syntactic(&text), self.backtick) {
                (true, _) => "",
                (false, true) => "`",
                (false, false) => "\"",
            };
            self.print(quote);
            self.print(&text);
            self.print(quote);
            self.print(" = ");
        }
    }

    unsafe fn vector(&mut self, vector: Sexp) {
        let vector = match values::materialize(vector) {
            Ok(vector) => vector,
            Err(_) => {
                self.print("<ALTREP>");
                return;
            }
        };
        let count = length(vector);
        let kind = vector.kind();
        if count == 0 {
            self.print(match kind {
                SexpType::Logical => "logical(0)",
                SexpType::Integer => "integer(0)",
                SexpType::Real => "numeric(0)",
                SexpType::Complex => "complex(0)",
                SexpType::String => "character(0)",
                SexpType::Raw => "raw(0)",
                _ => "NULL",
            });
            return;
        }
        let names = values::names(vector);
        let nice = self.opts & options::NICE_NAMES != 0 && nice_names_ok(vector, self.opts);
        let keep_integer = self.opts & options::KEEP_INTEGER != 0;
        let keep_na = self.opts & options::KEEP_NA != 0;
        if is_integer_run(vector) {
            let data = values::ints(vector);
            self.print(&format!("{}:{}", data[0], data[count - 1]));
            return;
        }
        let all_na = match kind {
            SexpType::Logical | SexpType::Integer => values::ints(vector)
                .iter()
                .all(|&value| value == NA_INTEGER),
            SexpType::Real => values::reals(vector).iter().all(|&value| is_na_real(value)),
            SexpType::String => {
                (0..count).all(|index| vector.element(index) == values::na_string())
            }
            SexpType::Complex => values::complexes(vector)
                .iter()
                .all(|value| is_na_real(value.r)),
            _ => false,
        };
        let wrap = count > 1 || nice;
        if kind == SexpType::Raw {
            self.print("as.raw(");
        }
        if wrap {
            self.print("c(");
        }
        for index in 0..count {
            // GNU R's vector deparse breaks a line that is past the cutoff before the next element
            // (and before the closing parenthesis), without indenting the continuation.
            if index > 0 && self.length > self.cutoff {
                self.write_line();
            }
            if self.stopped() {
                break;
            }
            if nice {
                self.name_prefix(names, index);
            }
            let text = match kind {
                SexpType::Logical => match values::ints(vector)[index] {
                    NA_LOGICAL => "NA".to_owned(),
                    0 => "FALSE".to_owned(),
                    _ => "TRUE".to_owned(),
                },
                SexpType::Integer => {
                    let value = values::ints(vector)[index];
                    if value == NA_INTEGER {
                        if keep_na && all_na {
                            "NA_integer_".to_owned()
                        } else {
                            "NA".to_owned()
                        }
                    } else if keep_integer {
                        format!("{value}L")
                    } else {
                        value.to_string()
                    }
                }
                SexpType::Real => {
                    let value = values::reals(vector)[index];
                    if is_na_real(value) {
                        if keep_na && all_na {
                            "NA_real_".to_owned()
                        } else {
                            "NA".to_owned()
                        }
                    } else if self.opts & options::HEX_NUMERIC != 0 && value.is_finite() {
                        let sign = if value.is_sign_negative() { "-" } else { "" };
                        format!(
                            "{sign}{}",
                            strings::hexadecimal_form(value.abs(), None, false)
                        )
                    } else if self.opts & options::DIGITS17 != 0 && value.is_finite() {
                        format::c_general(value, 17, false)
                    } else {
                        format::format_real_alone_scipen(
                            value,
                            15,
                            *self
                                .scipen
                                .get_or_insert_with(|| format::Settings::current_scipen()),
                        )
                    }
                }
                SexpType::Complex => {
                    let value = values::complexes(vector)[index];
                    if is_na_real(value.r) && is_na_real(value.i) {
                        if keep_na && all_na {
                            "NA_complex_".to_owned()
                        } else {
                            "NA".to_owned()
                        }
                    } else if value.r.is_nan() || !value.i.is_finite() {
                        // `1+Infi` would not parse back, so a NaN real part or a non-finite
                        // imaginary part needs the call; `Inf+0i` parses. GNU R formats both
                        // parts together, and an `NA` in either leaves no digits for the other,
                        // which is then rounded to an integer.
                        let has_na = is_na_real(value.r) || is_na_real(value.i);
                        let scipen = *self
                            .scipen
                            .get_or_insert_with(|| format::Settings::current_scipen());
                        let part = |part: f64| {
                            if is_na_real(part) {
                                "NA".to_owned()
                            } else if has_na && part.is_finite() {
                                format!("{part:.0}")
                            } else {
                                format::format_real_alone_scipen(part, 15, scipen)
                            }
                        };
                        format!(
                            "complex(real={}, imaginary={})",
                            part(value.r),
                            part(value.i)
                        )
                    } else if self.opts & options::HEX_NUMERIC != 0 && value.r.is_finite() {
                        // GNU R writes `%a + %ai`, so a negative imaginary part keeps its own
                        // sign after the plus.
                        let hexadecimal = |part: f64| {
                            let sign = if part.is_sign_negative() { "-" } else { "" };
                            format!(
                                "{sign}{}",
                                strings::hexadecimal_form(part.abs(), None, false)
                            )
                        };
                        format!("{} + {}i", hexadecimal(value.r), hexadecimal(value.i))
                    } else if self.opts & options::DIGITS17 != 0 && value.r.is_finite() {
                        // GNU R writes each part with `%.17g`, so the value parses back exactly.
                        let imaginary = format::c_general(value.i, 17, false);
                        let sign = if imaginary.starts_with('-') { "" } else { "+" };
                        format!(
                            "{}{sign}{imaginary}i",
                            format::c_general(value.r, 17, false)
                        )
                    } else {
                        format::format_complex_alone(
                            value,
                            15,
                            *self
                                .scipen
                                .get_or_insert_with(|| format::Settings::current_scipen()),
                        )
                    }
                }
                SexpType::String => {
                    let element = vector.element(index);
                    if element == values::na_string() {
                        if keep_na && all_na {
                            "NA_character_".to_owned()
                        } else {
                            "NA".to_owned()
                        }
                    } else {
                        format::encode_element(element, Some('"'))
                    }
                }
                SexpType::Raw => format!("0x{:02x}", values::raws(vector)[index]),
                _ => String::new(),
            };
            self.print(&text);
            if index + 1 < count {
                self.print(", ");
            }
        }
        if wrap {
            if count > 1 && self.length > self.cutoff {
                self.write_line();
            }
            self.print(")");
        }
        if kind == SexpType::Raw {
            self.print(")");
        }
    }

    unsafe fn attributes(&mut self, object: Sexp) {
        let mut cell = object.attrib();
        while cell.kind() == SexpType::Pairlist {
            let tag = cell.tag();
            let skip_names = tag == symbols().names
                && self.opts & options::NICE_NAMES != 0
                && !matches!(object.kind(), SexpType::Language)
                && nice_names_ok(object, self.opts);
            if !skip_names && tag != symbols().srcref {
                self.print(", ");
                let name = symbol_name(tag);
                let shown = match name.as_ref() {
                    "dim" => ".Dim".to_owned(),
                    "dimnames" => ".Dimnames".to_owned(),
                    "names" => ".Names".to_owned(),
                    "tsp" => ".Tsp".to_owned(),
                    "levels" => ".Label".to_owned(),
                    other => {
                        if is_syntactic(other) {
                            other.to_owned()
                        } else if self.backtick {
                            // GNU R quotes the backticked name: `structure(1, "`a b`" = 2)`.
                            format!("\"{}\"", quote_name(other))
                        } else {
                            // The name as it is between the quotes, with no escapes.
                            format!("\"{other}\"")
                        }
                    }
                };
                // GNU R 4 writes the plain names for these, not the old dotted ones.
                let shown = match shown.as_str() {
                    ".Dim" => "dim".to_owned(),
                    ".Dimnames" => "dimnames".to_owned(),
                    ".Names" => "names".to_owned(),
                    ".Tsp" => "tsp".to_owned(),
                    ".Label" => "levels".to_owned(),
                    _ => shown,
                };
                self.print(&shown);
                self.print(" = ");
                self.deparse(cell.car());
            }
            cell = cell.cdr();
        }
    }
}

/// The source text a srcref points at, as `as.character(srcref)` reads it from its srcfile, or
/// `None` when `srcref` is not a srcref or the text cannot be read. GNU R's deparser falls back
/// to deparsing the code in that case too.
pub unsafe fn source_lines(srcref: Sexp) -> Option<Vec<String>> {
    if srcref.kind() != SexpType::Integer || length(srcref) < 6 {
        return None;
    }
    let lines = crate::scope(|| {
        let call = values::call(values::install("as.character")?, &[srcref])?;
        crate::eval::eval(call, values::base_env())
    })
    .ok()?;
    if lines.kind() != SexpType::String {
        return None;
    }
    Some(
        values::strings(lines)
            .into_iter()
            .map(Option::unwrap_or_default)
            .collect(),
    )
}

/// Whether names can be written inline (`c(a = 1)`) rather than as an attribute. A
/// one-dimensional array's names are its dimnames, so GNU R writes them inline as well and keeps
/// the `dimnames` attribute beside them.
unsafe fn nice_names_ok(object: Sexp, opts: u32) -> bool {
    if !object.kind().is_vector() {
        return false;
    }
    let names = values::names(object);
    if names.kind() != SexpType::String || length(names) != length(object) {
        return false;
    }
    // All-empty names need the attribute form, and so does an `NA` name when attributes are
    // shown, because only `structure()` can bring the `NA` back; without them it is written `"NA"`.
    let any_named = (0..length(names)).any(|index| !values::is_blank(names.element(index)));
    let any_na = (0..length(names)).any(|index| names.element(index) == values::na_string());
    // In `c(...)` these names would match `c()`'s own arguments instead of naming elements.
    let names_an_argument = object.kind().is_atomic()
        && (0..length(names)).any(|index| {
            matches!(
                values::string_at(names, index).as_deref(),
                Some("recursive" | "use.names")
            )
        });
    // A run deparses as `from:to`, which has no room for names.
    any_named
        && !(any_na && opts & options::SHOW_ATTRIBUTES != 0)
        && !names_an_argument
        && !is_integer_run(object)
}

/// A run of at least two consecutive integers, increasing or decreasing, which deparses as
/// `from:to`.
unsafe fn is_integer_run(object: Sexp) -> bool {
    if object.kind() != SexpType::Integer || length(object) < 2 {
        return false;
    }
    let data = values::ints(object);
    let step = data[1] as i64 - data[0] as i64;
    data[0] != NA_INTEGER
        && (step == 1 || step == -1)
        && data
            .windows(2)
            .all(|pair| pair[1] != NA_INTEGER && pair[1] as i64 == pair[0] as i64 + step)
}

/// The parts of an S4 object that its `new()` call names.
struct S4Parts {
    class: String,
    slots: Vec<(String, Sexp)>,
    data: Option<Sexp>,
}

/// The class, slots and data part of an S4 object. The slot names come from the class
/// definition's `slots`, as in GNU R: `slotNames()` would dispatch on the object, and for a
/// class representation it names the slots of the class it describes. Without the methods
/// package the object deparses as its plain value. Errors are GNU R's: a class the methods
/// package does not know fails where it reads `slots` from the missing definition, and
/// `getClassDef` or a slot read may fail on their own.
///
/// The R calls made here may fail, and the failure's message deparses its call, which holds this
/// same object. A deparse that starts while another one is reading S4 parts therefore takes the
/// plain value, so a failing class can never recurse until the stack runs out.
unsafe fn s4_parts(object: Sexp, class: Sexp) -> R<Option<S4Parts>> {
    thread_local! {
        static READING: Cell<bool> = const { Cell::new(false) };
    }
    struct Reading;
    impl Drop for Reading {
        fn drop(&mut self) {
            READING.set(false);
        }
    }
    if READING.replace(true) {
        return Ok(None);
    }
    let _reading = Reading;
    let symbols = symbols();
    let Some(class_name) = values::string_at(class, 0).map(|name| name.into_owned()) else {
        return Ok(None);
    };
    let get_class_def = values::call(
        symbols.double_colon,
        &[values::install("methods")?, values::install("getClassDef")?],
    )?;
    let definition_call = values::call(get_class_def, &[class])?;
    let definition = crate::eval::eval(definition_call, values::base_env())?;
    if definition == nil() {
        return Err(error(
            "cannot get a slot (\"slots\") from an object of type \"NULL\"",
        ));
    }
    crate::heap().root(definition);
    let slot_names = values::names(get_attr(definition, values::install("slots")?));
    if slot_names != nil() && slot_names.kind() != SexpType::String {
        return Ok(None);
    }
    crate::heap().root(slot_names);
    let mut slots = Vec::new();
    let mut has_data_slot = false;
    for index in 0..length(slot_names) {
        let Some(name) = values::string_at(slot_names, index).map(|name| name.into_owned()) else {
            return Ok(None);
        };
        has_data_slot |= name == ".Data";
        let symbol = values::install(&name)?;
        let value = crate::subset::get_slot(object, symbol, nil())?;
        crate::heap().root(value);
        slots.push((name, value));
    }
    let data = if has_data_slot || object.kind() == SexpType::Object {
        None
    } else {
        let data = values::shallow_duplicate(object)?;
        crate::heap().root(data);
        values::remove_attr(data, symbols.class);
        for (name, _) in &slots {
            values::remove_attr(data, values::install(name)?);
        }
        data.set_gp_bits(gp::S4_OBJECT, false);
        Some(data)
    };
    Ok(Some(S4Parts {
        class: class_name,
        slots,
        data,
    }))
}

unsafe fn has_shown_attributes(object: Sexp, nice_names: bool) -> bool {
    if matches!(
        object.kind(),
        SexpType::Language | SexpType::Symbol | SexpType::Environment | SexpType::Closure
    ) {
        return false;
    }
    let mut cell = object.attrib();
    while cell.kind() == SexpType::Pairlist {
        let tag = cell.tag();
        if tag == symbols().srcref {
            cell = cell.cdr();
            continue;
        }
        if tag != symbols().names || !nice_names || !nice_names_ok(object, options::SHOW_ATTRIBUTES)
        {
            return true;
        }
        cell = cell.cdr();
    }
    false
}

/// The calls ry's own syntax lowers to.
#[derive(Clone, Copy)]
enum RyForm {
    Array,
    Record,
    Tuple,
    Tag,
    Match,
    /// `.ry_items(x, "F64")`, which the preflight writes around an expression whose type only
    /// the checker knows (`preflight::elaborate` in the `ry` crate): it prints as the `x` the
    /// code's author wrote.
    Elaborated,
    /// `.ry_replay(x, call)`, which a typed call running again in the interpreter evaluates in
    /// place of an R call its native code made (`crate::replay`): it prints as the `x` the code's
    /// author wrote.
    Replayed,
}

/// Which ry form a call of `name` with `arguments` is, when its arguments have that form's
/// shape; any other call of the same name prints as an ordinary call.
unsafe fn ry_form(name: &[u8], arguments: Sexp) -> Option<RyForm> {
    let items = values::pairlist_items(arguments);
    let named = items.iter().filter(|(tag, _)| *tag != nil()).count();
    match name {
        b".ry_record" if !items.is_empty() && named == items.len() => Some(RyForm::Record),
        b".ry_tuple" if named == 0 => Some(RyForm::Tuple),
        b".ry_array" if named == 0 => Some(RyForm::Array),
        b".ry_items"
            if named == 0
                && matches!(items[..], [_, (_, hint)]
                    if hint.kind() == SexpType::String && length(hint) == 1) =>
        {
            Some(RyForm::Elaborated)
        }
        b".ry_replay" if named == 0 && items.len() == 2 => Some(RyForm::Replayed),
        b".ry_tag" => {
            let (first_tag, first) = items.first()?;
            (*first_tag == nil() && first.kind() == SexpType::String && length(*first) == 1)
                .then_some(RyForm::Tag)
        }
        b".ry_match" if !items.is_empty() => {
            let arms_ok = items[1..].iter().all(|(_, arm)| {
                arm.kind() == SexpType::Language
                    && arm.car().kind() == SexpType::Symbol
                    && arm.car().car().bytes() == b"=>"
                    && (2..=3).contains(&values::pairlist_length(arm.cdr()))
            });
            arms_ok.then_some(RyForm::Match)
        }
        _ => None,
    }
}

unsafe fn ry_call_form(expression: Sexp) -> Option<RyForm> {
    if expression.kind() != SexpType::Language || expression.car().kind() != SexpType::Symbol {
        return None;
    }
    ry_form(expression.car().car().bytes(), expression.cdr())
}

/// The argument at `index`, or `NULL` past the end, as GNU R reads the `CAR` of an empty list.
unsafe fn argument_at(mut arguments: Sexp, index: usize) -> Sexp {
    for _ in 0..index {
        if arguments == nil() {
            return nil();
        }
        arguments = arguments.cdr();
    }
    if arguments == nil() {
        nil()
    } else {
        arguments.car()
    }
}

unsafe fn is_curly(expression: Sexp) -> bool {
    expression.kind() == SexpType::Language && expression.car() == symbols().brace
}

/// GNU R's `parenthesizeCaller`: whether a call's function, when it is not a name, is written
/// in parentheses. A call of a plain function name, a subset, `$` or `@`, a namespace access,
/// `(` or `{` is written without them (`f(1)(2)`, `x$f(1)`), and every other call with them
/// (`(f(1)(2))(3)`, `(if (a) f else g)(1)`, `(a + b)(1)`).
unsafe fn parenthesize_caller(head: Sexp) -> bool {
    if head.kind() != SexpType::Language {
        return head.kind() == SexpType::Closure;
    }
    let function = head.car();
    if function.kind() != SexpType::Symbol {
        return true;
    }
    let name = function.car().bytes();
    match operator_info(name) {
        Some(info) => {
            !matches!(info.kind, Kind::Subset | Kind::Dollar)
                && info.precedence != precedence::NAMESPACE
        }
        None => {
            is_user_binop(name)
                || matches!(
                    name,
                    b"if"
                        | b"while"
                        | b"for"
                        | b"repeat"
                        | b"break"
                        | b"next"
                        | b"return"
                        | b"function"
                        | b"[<-"
                        | b"[[<-"
                        | b"$<-"
                        | b"@<-"
                        | b".C"
                        | b".Fortran"
                        | b".External"
                        | b".External2"
                        | b".Call"
                        | b".External.graphics"
                        | b".Call.graphics"
                )
        }
    }
}

/// GNU R's `needsparens`: whether an operand of `main` must be parenthesized. `deep_left` is
/// the precedence of an enclosing operator whose left operand ends with this one, where a
/// looser unary operator or a keyword construct would take in what follows when read back.
unsafe fn needs_parens(
    main: OperatorInfo,
    argument: Sexp,
    left: bool,
    deep_left: Option<u8>,
) -> bool {
    if argument.kind() == SexpType::Complex && length(argument) == 1 {
        return main.precedence > precedence::SUM
            || (main.precedence == precedence::SUM && left == main.right_associative);
    }
    if argument.kind() != SexpType::Language || argument.car().kind() != SexpType::Symbol {
        return false;
    }
    let name = argument.car().car().bytes();
    let binds_looser = |precedence: u8| {
        main.precedence > precedence
            || (main.precedence == precedence && left == main.right_associative)
    };
    if let Some(mut info) = operator_info(name) {
        if matches!(info.kind, Kind::Binary | Kind::Binary2) {
            match values::pairlist_length(argument.cdr()) {
                1 => {
                    if info.precedence == precedence::SUM {
                        info.precedence = precedence::SIGN;
                    }
                    info.kind = Kind::Unary;
                }
                2 => {}
                _ => return false,
            }
        }
        return match info.kind {
            // A unary operand on the right reads back the same bare (`a + !b`, `-!a`).
            Kind::Unary => {
                (left && main.precedence > info.precedence)
                    || deep_left.is_some_and(|outer| outer > info.precedence)
            }
            Kind::Binary | Kind::Binary2
                if main.precedence == precedence::COMPARE
                    && info.precedence == precedence::COMPARE =>
            {
                true
            }
            Kind::Binary | Kind::Binary2 | Kind::Subset | Kind::Assign | Kind::Dollar => {
                binds_looser(info.precedence)
            }
        };
    }
    if matches!(name, b"for" | b"if" | b"while" | b"repeat") {
        return left || deep_left.is_some();
    }
    is_user_binop(name) && binds_looser(precedence::PERCENT)
}

// The internals.

pub(crate) unsafe fn do_deparse(call: &Call<'_>) -> R<Sexp> {
    let object = call.arg(0);
    let cutoff = if call.arg(1) == nil() {
        60
    } else {
        values::as_integer_scalar_warning(call.arg(1))?
    };
    let cutoff = if !(20..=500).contains(&cutoff) {
        crate::conditions::warning("invalid 'cutoff' value for 'deparse', using default")?;
        60
    } else {
        cutoff as usize
    };
    let opts =
        values::as_integer_scalar_warning(call.arg(3))?.max(0) as u32 & !options::TYPED_SIGNATURES;
    let nlines = values::as_integer_scalar_warning(call.arg(4))?;
    let backtick = call.arg(2) == nil() || values::strict_flag(call.arg(2), call.call)?;
    let max_lines = if nlines > 0 {
        nlines as usize
    } else {
        usize::MAX
    };
    let lines = deparse_warning(object, cutoff, opts, backtick, max_lines)?;
    let result = values::alloc(SexpType::String, lines.len())?;
    for (index, line) in lines.iter().enumerate() {
        crate::heap().set_element(result, index, values::mkchar_native(line)?);
    }
    Ok(result)
}

/// `.Internal(dump(list, file, envir, opts, evaluate))`: writes `name <-` and the deparsed value
/// of each object that exists, and returns the names written.
unsafe fn do_dump(call: &Call<'_>) -> R<Sexp> {
    let names = call.arg(0);
    let file = call.arg(1);
    let env = call.arg(2);
    let opts =
        values::as_integer_scalar_warning(call.arg(3))?.max(0) as u32 & !options::TYPED_SIGNATURES;
    let evaluate = values::as_logical_scalar(call.arg(4)) != 0;
    if names.kind() != SexpType::String {
        return Err(call.error("character arguments expected"));
    }
    let mut written = Vec::new();
    let mut text = String::new();
    for index in 0..length(names) {
        let Some(name) = values::string_at(names, index).map(|name| name.into_owned()) else {
            continue;
        };
        let symbol = values::install(&name)?;
        let mut value = crate::eval::find_var(symbol, env)?;
        if value == values::unbound() {
            continue;
        }
        if value.kind() == SexpType::Promise && evaluate {
            value = crate::eval::force_promise(value)?;
        }
        text.push_str(&quote_name(&name));
        text.push_str(" <-\n");
        // GNU R writes each name before deparsing its value, so a value that fails to deparse
        // leaves everything up to its name in the file.
        let lines = match deparse_warning(value, 60, opts, true, usize::MAX) {
            Ok(lines) => lines,
            Err(failure) => {
                crate::connections::write_text(file, &text)?;
                return Err(failure);
            }
        };
        for line in lines {
            text.push_str(&line);
            text.push('\n');
        }
        written.push(name);
    }
    crate::connections::write_text(file, &text)?;
    values::string_vector(&written)
}

unsafe fn do_dput(call: &Call<'_>) -> R<Sexp> {
    let object = call.arg(0);
    let file = call.arg(1);
    let opts =
        values::as_integer_scalar_warning(call.arg(2))?.max(0) as u32 & !options::TYPED_SIGNATURES;
    let lines = deparse_warning(object, 60, opts, true, usize::MAX)?;
    let mut text = lines.join("\n");
    text.push('\n');
    crate::connections::write_text(file, &text)?;
    Ok(object)
}

/// An annotation's source text on one line, because a type written across lines would
/// otherwise break the line it prints on.
fn annotation_line(text: &[u8]) -> String {
    let text = String::from_utf8_lossy(text);
    let mut line = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    line
}
