//! Native fast paths for hot base R closures. Validation code calls `match.arg`, `stopifnot`,
//! `structure`, `setdiff` and `format()` at every API boundary, and their R bodies spend most of
//! their time in a dozen nested closure calls (`sys.function`, `formals`, `eval`, `identical`,
//! `tryCatch`) that each cost a full call. When base loads, [`install_all`] puts a one-call prologue
//! in front of each body, `.Internal(ryMatchArg())` and so on. The prologue either finishes the
//! call with the result and the effects the R body would have, by returning from the closure's
//! frame as `return()` does, or changes nothing observable and lets the R body run. A prologue
//! forces only arguments the R body forces, in the same order, and a forced promise keeps its
//! value, so the R body that runs after a declined fast path sees the same arguments.
//!
//! Each fast path follows the code of one GNU R release, so it is installed only when the loaded
//! function is exactly that code, recognised by its hash; any other version keeps its own body.

use {
    crate::{
        builtins::{Arg, BuiltinDef, BuiltinFn, Call, internal},
        conditions,
        eval::{self, Reify, Site},
        handles::{self, Args, Tagged},
        interp,
        session::FNV_OFFSET,
        sort::{self, IdenticalFlags},
        system::{DateFromText, date_from_text},
        unwind::{R, Unwind, error},
        values::{self, install, length, missing_arg, nil, symbols},
    },
    heap::{
        activity::{self, Counter},
        handle::{
            Atomic, Chars, Closure, Cx, Enclosing, Environment, Gc, Integer, Language, List, Local,
            Logical, Pairlist, Promise, Real, Str, Symbol,
        },
        object::{NA_INTEGER, NA_LOGICAL, NA_REAL, Sexp, SexpType, gp},
    },
    smallvec::SmallVec,
    std::borrow::Cow,
};

pub const BUILTINS: &[BuiltinDef] = &[
    internal("ryMatchArg", 0, do_match_arg).prologue(),
    internal("ryStopifnot", 0, do_stopifnot).prologue(),
    internal("rySetdiff", 0, do_setdiff).prologue(),
    internal("ryIntersect", 0, do_intersect).prologue(),
    internal("ryStructure", 0, do_structure).prologue(),
    internal("rySysGetenv", 0, do_sys_getenv).prologue(),
    internal("rySysSetenv", 0, do_sys_setenv).prologue(),
    internal("rySysWhich", 0, do_sys_which).prologue(),
    internal("ryFormatDefault", 0, do_format_default).prologue(),
    internal("ryFormatC", 0, do_format_c).prologue(),
    internal("ryPmin", 0, do_pmin).prologue(),
    internal("ryPmax", 0, do_pmax).prologue(),
    internal("ryAsDateCharacter", 0, do_as_date_character).prologue(),
    internal("ryDeparse", 0, do_deparse).prologue(),
    internal("ryDeparseOpts", 0, do_deparse_opts).prologue(),
    internal("ryReduce", 0, do_reduce).prologue(),
    internal("ryAssignNativeRoutines", 0, do_assign_native_routines).prologue(),
    internal("ryMessage", 0, crate::handles::safe!(do_message)).prologue(),
    internal("ryWarning", 0, crate::handles::safe!(do_warning)).prologue(),
    internal(
        "rySignalCondition",
        0,
        crate::handles::safe!(do_signal_condition),
    )
    .prologue(),
    internal("ryTryCatch", 0, crate::handles::safe!(do_try_catch)).prologue(),
    internal(
        "ryWithCallingHandlers",
        0,
        crate::handles::safe!(do_with_calling_handlers),
    )
    .prologue(),
    internal("ryWithRestarts", 0, crate::handles::safe!(do_with_restarts)).prologue(),
    internal(
        "ryWithOneRestart",
        0,
        crate::handles::safe!(do_with_one_restart),
    )
    .prologue(),
    internal(
        "ryDoWithOneRestart",
        0,
        crate::handles::safe!(do_do_with_one_restart),
    )
    .prologue(),
    internal(
        "ryTryInvokeRestart",
        0,
        crate::handles::safe!(do_try_invoke_restart),
    )
    .prologue(),
    internal(
        "ryInvokeRestart",
        0,
        crate::handles::safe!(do_invoke_restart_named),
    )
    .prologue(),
    internal("ryIfelse", 0, do_ifelse).prologue(),
    internal("ryIsTrue", 0, do_is_true).prologue(),
    internal("ryIsFalse", 0, do_is_false).prologue(),
    internal("ryUnname", 0, do_unname).prologue(),
    internal("ryIn", 0, do_in).prologue(),
    internal("ryUnlist", 0, do_unlist).prologue(),
    internal("ryOrder", 0, do_order_prologue).prologue(),
    internal("rySortInt", 0, do_sort_int).prologue(),
    internal("rySortDefault", 0, do_sort_default).prologue(),
];

/// The base functions that get a fast path, with the internal their prologue calls and the
/// [`stable_hash`] of the formals and body each was made from (GNU R 4.6.2). Setting
/// `RY_PRINT_FAST_PATH_HASHES` prints the hashes of the loaded ones.
const FAST_PATHS: &[(&str, &str, u64)] = &[
    ("match.arg", "ryMatchArg", 0x0d569925082b596e),
    ("stopifnot", "ryStopifnot", 0x036d82929ad9613c),
    ("setdiff", "rySetdiff", 0x9f92f07db3152727),
    ("intersect", "ryIntersect", 0xa759f096d9e1805d),
    ("structure", "ryStructure", 0xe1de236049200229),
    ("Sys.getenv", "rySysGetenv", 0xe91342790fcd5c16),
    ("Sys.setenv", "rySysSetenv", 0xb3ad8ec3b2915ce0),
    // Windows base R has its own `Sys.which` (`base/R/windows/system.R`), and the fast path
    // implements the Unix one.
    #[cfg(unix)]
    ("Sys.which", "rySysWhich", 0x17980645114e720c),
    ("format.default", "ryFormatDefault", 0x5eb64c51109fbc94),
    ("formatC", "ryFormatC", 0x85c5e0cf394a6e6d),
    ("pmin", "ryPmin", 0xb6f4eeb91b6ae6a4),
    ("pmax", "ryPmax", 0x80c09180cb181c18),
    ("as.Date.character", "ryAsDateCharacter", 0x308ab91efad05a7e),
    ("deparse", "ryDeparse", 0xe0e6a113b041c11d),
    (".deparseOpts", "ryDeparseOpts", 0xa1d9386db7b3f18c),
    ("Reduce", "ryReduce", 0xd929e4c219983788),
    ("message", "ryMessage", 0x9b452884cddd7ceb),
    ("warning", "ryWarning", 0x919c2fc8a0bd927b),
    ("signalCondition", "rySignalCondition", 0xfb659fdee977c35c),
    ("tryCatch", "ryTryCatch", 0xd94c74ab7d1c9df2),
    (
        "withCallingHandlers",
        "ryWithCallingHandlers",
        0x0c246a7f0b9c191b,
    ),
    ("withRestarts", "ryWithRestarts", 0xcebb374dbd62409d),
    ("tryInvokeRestart", "ryTryInvokeRestart", 0xe95eb95ec8453f49),
    ("invokeRestart", "ryInvokeRestart", 0x76da20c2e48ae6a6),
    ("ifelse", "ryIfelse", 0x6601afdecce51fb7),
    ("order", "ryOrder", 0xb50da83a644da97f),
    ("sort.int", "rySortInt", 0xa29f914f84517bb8),
    ("sort.default", "rySortDefault", 0xfec0937a6bad0205),
    // The closures below also have a native entry, which runs a call whose arguments are values
    // already; the prologue runs the same code once the frame has forced the argument.
    ("isTRUE", "ryIsTrue", 0x092932cb0d38b378),
    ("isFALSE", "ryIsFalse", 0x02a0aba295284434),
    ("unname", "ryUnname", 0x25d7de9ce594cb9f),
    ("%in%", "ryIn", 0x2fb6d82723e3191f),
    ("unlist", "ryUnlist", 0xced9c04c23fb5721),
];

/// The closures that a base function defines in its own body and that get a fast path: the
/// outer function, the inner closure's name, the internal its prologue calls and the
/// [`stable_hash`] of the inner closure's formals and body (GNU R 4.6.2).
const NESTED_FAST_PATHS: &[(&str, &str, &str, u64)] = &[
    (
        "loadNamespace",
        "assignNativeRoutines",
        "ryAssignNativeRoutines",
        0x26c985af62edd0db,
    ),
    (
        "withRestarts",
        "withOneRestart",
        "ryWithOneRestart",
        0x66b61e2fa205a4b4,
    ),
    (
        "withRestarts",
        "doWithOneRestart",
        "ryDoWithOneRestart",
        0x3d98111142c9efce,
    ),
];

/// Puts the fast paths in front of the base namespace's functions, changing each closure in
/// place so that every reference to it gets the fast path. ry builds its bundled base R itself,
/// so the namespace it saved already holds the prologues; on that version every fast path must
/// install, so a mismatch is an error rather than a silent loss of speed.
pub fn install_all<'s>(context: &mut Cx<'s>, namespace: Local<'s, Environment>) -> R<()> {
    let print = std::env::var_os("RY_PRINT_FAST_PATH_HASHES").is_some();
    let bundled =
        crate::system::r_version().number() == crate::methods_core::BUNDLED_VERSION.trim();
    let mut missed = Vec::new();
    for &(name, internal_name, expected) in FAST_PATHS {
        let installed = match bound_value(context, namespace, name)? {
            Some(function) => {
                install_prologue(context, function, name, internal_name, expected, print)?
            }
            None => false,
        };
        if !installed {
            missed.push(name);
        }
    }
    for &(outer, inner, internal_name, expected) in NESTED_FAST_PATHS {
        let installed = match bound_value(context, namespace, outer)? {
            Some(function) => {
                install_nested_prologue(context, function, inner, internal_name, expected, print)?
            }
            None => false,
        };
        if !installed {
            missed.push(inner);
        }
    }
    if bundled && !missed.is_empty() {
        return Err(crate::unwind::error(format!(
            "the native fast paths for {} do not match ry's bundled base R; update FAST_PATHS in \
             base_fast_paths.rs (RY_PRINT_FAST_PATH_HASHES=1 prints the hashes)",
            missed.join(", ")
        )));
    }
    register_native_entries(context, namespace)
}

/// Whether `namespace` binds every function [`install_all`] gives a fast path.
pub fn all_bound(context: &mut Cx<'_>, namespace: Local<'_, Environment>) -> R<bool> {
    let outer = NESTED_FAST_PATHS.iter().map(|&(outer, ..)| outer);
    for name in FAST_PATHS.iter().map(|&(name, ..)| name).chain(outer) {
        let symbol = handles::install_bytes(context, name.as_bytes())?;
        let bound = handles::frame_binding(context, namespace, symbol)
            .is_some_and(|binding| !handles::is_unbound(binding.content()));
        if !bound {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The value `namespace` binds to `name` in its own frame, forced; `None` when it binds none.
fn bound_value<'s>(
    context: &mut Cx<'s>,
    namespace: Local<'s, Environment>,
    name: &str,
) -> R<Option<Local<'s>>> {
    let symbol = handles::install_bytes(context, name.as_bytes())?;
    crate::methods::frame_forced(context, namespace, symbol)
}

/// Whether `body` opens with a fast-path prologue that reads the closure's frame as an
/// environment: it evaluates code there or defines variables in it, so such a closure gets no
/// slot frame, which would be reified on every call. Every other prologue reads its formals and
/// finishes the call through [`ClosureFrame`], which serves a slot frame without reifying it.
pub fn prologue_needs_environment(body: Gc<'_>) -> bool {
    let Some(first) = body
        .downcast::<Language>()
        .and_then(|body| body.rest().downcast::<Pairlist>())
        .and_then(|statements| statements.head().downcast::<Language>())
    else {
        return false;
    };
    if !first
        .head()
        .is(handles::symbol(|symbols| symbols.dot_internal))
    {
        return false;
    }
    let Some(inner) = first
        .rest()
        .downcast::<Pairlist>()
        .and_then(|arguments| arguments.head().downcast::<Language>())
    else {
        return false;
    };
    inner.head().downcast::<Symbol>().is_some_and(|name| {
        [
            "ryMatchArg",
            "ryReduce",
            "ryTraceBack",
            "rySignalCondition",
            "ryWithRestarts",
            "ryWithOneRestart",
            "ryDoWithOneRestart",
        ]
        .iter()
        .any(|internal| internal.as_bytes() == name.name().bytes())
    })
}

/// Puts `.Internal(<internal_name>())` in front of the body of `function` when its formals and
/// body hash to `expected`, changing the closure in place. Returns whether the closure has the
/// prologue, which it may already have when it was saved in an image.
pub(crate) fn install_prologue<'s>(
    context: &mut Cx<'s>,
    function: Local<'s>,
    name: &str,
    internal_name: &str,
    expected: u64,
    print: bool,
) -> R<bool> {
    let Some(function) = function.downcast::<Closure>() else {
        return Ok(false);
    };
    let closure = function.read(context);
    let Some(body) = handles::closure_source(closure) else {
        return Ok(false);
    };
    let formals = context.root(closure.formals());
    let body = context.root(body);
    let Some(block) = with_prologue(context, formals, body, name, internal_name, expected, print)?
    else {
        return Ok(false);
    };
    if !block.is(body) {
        handles::set_closure_body(context, function, block);
    }
    Ok(true)
}

/// `body` with `.Internal(<internal_name>())` in front when `formals` and `body` hash to
/// `expected`, or `body` itself when it opens with that prologue already; `None` otherwise.
pub(crate) fn with_prologue<'s>(
    context: &mut Cx<'s>,
    formals: Local<'s>,
    body: Local<'s>,
    name: &str,
    internal_name: &str,
    expected: u64,
    print: bool,
) -> R<Option<Local<'s>>> {
    let internal = handles::install_bytes(context, internal_name.as_bytes())?;
    let inner = handles::language(
        context,
        handles::interned_symbol(internal).value(),
        handles::null(),
    )?;
    let inner = handles::cons(context, handles::null(), inner.value(), handles::null())?;
    let dot_internal = handles::permanent_symbol(|symbols| symbols.dot_internal);
    let prologue = handles::language(context, dot_internal.value(), inner)?.value();
    let statements = two_statements(body.read(context))
        .map(|(first, second)| (context.root(first), context.root(second)));
    let already = statements.is_some_and(|(first, _)| handles::identical(context, first, prologue));
    let original = match statements {
        Some((_, second)) if already => second,
        _ => body,
    };
    // A base tree keeps the prologues of the build that wrote it, among them ones in front of
    // closures this body defines. The hash is of GNU R's code, and the body goes on without
    // them: `install_all` then gives the inner closures the prologues this build has.
    let plain = without_nested_prologues(context, original)?;
    let hashed = if name == "Sys.which" {
        configured_which_as_bundled(context, plain)?
    } else {
        plain
    };
    let mut hash = FNV_OFFSET;
    handles::stable_hash(context, formals, &mut hash);
    handles::stable_hash(context, hashed, &mut hash);
    if print {
        eprintln!("{name} {hash:#018x}");
    }
    if hash != expected {
        return Ok(None);
    }
    if already && plain.is(original) {
        return Ok(Some(body));
    }
    let rest = handles::cons(context, handles::null(), plain, handles::null())?;
    let rest = handles::cons(context, handles::null(), prologue, rest)?;
    let brace = handles::permanent_symbol(|symbols| symbols.brace);
    Ok(Some(
        handles::language(context, brace.value(), rest)?.value(),
    ))
}

/// The two statements of a block `{ first; second }`, the shape a fast path's prologue gives a
/// body.
fn two_statements(code: Gc<'_>) -> Option<(Gc<'_>, Gc<'_>)> {
    let block = code.downcast::<Language>()?;
    if !block.head().is(handles::symbol(|symbols| symbols.brace)) {
        return None;
    }
    let first = block.rest().downcast::<Pairlist>()?;
    let second = first.rest().downcast::<Pairlist>()?;
    (second.rest().r_type() == SexpType::Nil).then(|| (first.head(), second.head()))
}

/// `body` without the prologues installed in front of the closures it defines: `body` itself
/// when no such closure has one, a copy otherwise.
fn without_nested_prologues<'s>(context: &mut Cx<'s>, body: Local<'s>) -> R<Local<'s>> {
    fn defines_prologue(code: Gc<'_>) -> bool {
        if code.r_type() != SexpType::Language {
            return false;
        }
        let mut rest = code;
        while matches!(rest.r_type(), SexpType::Pairlist | SexpType::Language)
            && let Some((item, _, next)) = handles::cell_fields(rest)
        {
            if prologue_original(item).is_some() || defines_prologue(item) {
                return true;
            }
            rest = next;
        }
        false
    }
    fn strip<'s>(context: &mut Cx<'s>, code: Local<'s>) {
        if code.r_type() != SexpType::Language {
            return;
        }
        let mut rest = code;
        while matches!(rest.r_type(), SexpType::Pairlist | SexpType::Language)
            && let Some((item, _, next)) = handles::cell_fields(rest.read(context))
        {
            let original = prologue_original(item).map(|original| context.root(original));
            let item = context.root(item);
            let next = context.root(next);
            let item = match original {
                Some(original) => {
                    match rest.downcast::<Pairlist>() {
                        Some(cell) => handles::set_head(context, cell, original),
                        None => {
                            if let Some(call) = rest.downcast::<Language>() {
                                handles::set_call_head(context, call, original);
                            }
                        }
                    }
                    original
                }
                None => item,
            };
            strip(context, item);
            rest = next;
        }
    }
    if !defines_prologue(body.read(context)) {
        return Ok(body);
    }
    let copy = handles::deep_copy(context, body)?.finish();
    strip(context, copy);
    Ok(copy)
}

/// The original body of a `{ .Internal(ryX()); original }` block, the shape a fast path's
/// prologue gives a body.
fn prologue_original(code: Gc<'_>) -> Option<Gc<'_>> {
    let (first, original) = two_statements(code)?;
    let call = first.downcast::<Language>()?;
    if !call
        .head()
        .is(handles::symbol(|symbols| symbols.dot_internal))
    {
        return None;
    }
    let inner = call
        .rest()
        .downcast::<Pairlist>()?
        .head()
        .downcast::<Language>()?;
    let name = inner.head().downcast::<Symbol>()?;
    name.name().bytes().starts_with(b"ry").then_some(original)
}

/// `Sys.which`'s `body` as ry's bundled base R has it. GNU R's configure writes the path of the
/// `which` program it found into the body (`which <- "/usr/bin/which"`), so the body differs
/// between builds of one release, and ry's own build writes `"which"`. The fast path never runs
/// that program, so a body that differs only there is the same code to it.
fn configured_which_as_bundled<'s>(context: &mut Cx<'s>, body: Local<'s>) -> R<Local<'s>> {
    /// The cell that holds the path in `which <- "<path>"`.
    fn path_cell<'a>(statement: Gc<'a>, which: Gc<'_, Symbol>) -> Option<Gc<'a, Pairlist>> {
        let assignment = statement.downcast::<Language>()?;
        if !assignment
            .head()
            .is(handles::symbol(|symbols| symbols.assign))
        {
            return None;
        }
        let target = assignment.rest().downcast::<Pairlist>()?;
        let value = target.rest().downcast::<Pairlist>()?;
        let path = value.head().standard::<Str>()?;
        (target.head().is(which) && path.len() == 1).then_some(value)
    }
    /// The statements of the block `body`.
    fn statements(body: Gc<'_>) -> Option<Gc<'_>> {
        let block = body.downcast::<Language>()?;
        block
            .head()
            .is(handles::symbol(|symbols| symbols.brace))
            .then(|| block.rest())
    }
    let which = handles::install_bytes(context, b"which")?;
    let Some(mut statement) = statements(body.read(context)) else {
        return Ok(body);
    };
    let mut position = 0;
    loop {
        let Some(cell) = statement.downcast::<Pairlist>() else {
            return Ok(body);
        };
        if path_cell(cell.head(), which).is_some() {
            break;
        }
        statement = cell.rest();
        position += 1;
    }
    let copy = handles::deep_copy(context, body)?.finish();
    let bundled = handles::text_vector(context, &["which"])?;
    let cell = statements(copy.read(context))
        .and_then(|statements| {
            let mut cell = statements.downcast::<Pairlist>()?;
            for _ in 0..position {
                cell = cell.rest().downcast::<Pairlist>()?;
            }
            path_cell(cell.head(), which)
        })
        .map(|cell| context.root(cell));
    let Some(cell) = cell else {
        return Err(error(
            "internal error: a copy of Sys.which's body lost its statement",
        ));
    };
    handles::set_head(context, cell, bundled.value());
    Ok(copy)
}

/// Puts the prologue in front of the closure that `outer`'s body defines as
/// `inner <- function(...) ...`, by changing that `function` expression, so every closure the
/// outer function makes from it gets the fast path. Returns whether the expression has it.
fn install_nested_prologue<'s>(
    context: &mut Cx<'s>,
    outer: Local<'s>,
    inner: &str,
    internal_name: &str,
    expected: u64,
    print: bool,
) -> R<bool> {
    let Some(outer) = outer.downcast::<Closure>() else {
        return Ok(false);
    };
    let name = handles::install_bytes(context, inner.as_bytes())?;
    // `function(formals, body, srcref)`
    let parts = handles::closure_source(outer.read(context))
        .and_then(|source| find_function_definition(source, name))
        .and_then(|definition| {
            let formals = definition.rest().downcast::<Pairlist>()?;
            let body = formals.rest().downcast::<Pairlist>()?;
            Some((formals.head(), body))
        })
        .map(|(formals, body_cell)| {
            (
                context.root(formals),
                context.root(body_cell.head()),
                context.root(body_cell),
            )
        });
    let Some((formals, body, body_cell)) = parts else {
        return Ok(false);
    };
    let Some(block) = with_prologue(
        context,
        formals,
        body,
        inner,
        internal_name,
        expected,
        print,
    )?
    else {
        return Ok(false);
    };
    if !block.is(body) {
        handles::set_head(context, body_cell, block);
    }
    Ok(true)
}

/// The `function(...)` expression assigned to `name` by an `name <- function(...)` anywhere in
/// `code`.
fn find_function_definition<'a>(code: Gc<'a>, name: Gc<'_, Symbol>) -> Option<Gc<'a, Language>> {
    let call = code.downcast::<Language>()?;
    if call.head().is(handles::symbol(|symbols| symbols.assign))
        && let Some(target) = call.rest().downcast::<Pairlist>()
        && let Some(value) = target.rest().downcast::<Pairlist>()
        && value.rest().r_type() == SexpType::Nil
        && target.head().is(name)
        && let Some(definition) = value.head().downcast::<Language>()
        && definition
            .head()
            .is(handles::symbol(|symbols| symbols.function))
    {
        return Some(definition);
    }
    let mut rest = call.rest();
    while let Some(cell) = rest.downcast::<Pairlist>() {
        if let Some(found) = find_function_definition(cell.head(), name) {
            return Some(found);
        }
        rest = cell.rest();
    }
    None
}

/// The native code for a whole call of a closure: the result, or `None` when the closure is to
/// run as usual.
pub type NativeEntry = for<'s> fn(&mut Cx<'s>, &[Tagged<'s>]) -> R<Option<Local<'s>>>;

/// The native code of a routine a closure's body calls with `.Call`, applied to the routine's
/// arguments: the result, or `None` when the closure is to run as usual.
pub type RoutineEntry = unsafe fn(&[Arg]) -> R<Option<Sexp>>;

/// How a registered closure's native code reads the call's arguments.
#[derive(Clone, Copy)]
pub enum Entry {
    /// As the closure would receive them, untagged. `inlined` marks a closure GNU R's
    /// compiler inlines (see [`NATIVE_ENTRIES`]).
    Whole { code: NativeEntry, inlined: bool },
    /// Matched to the closure's formals, with the defaults filled in, and passed to the
    /// routine as the closure's body passes them ([`recognize_routine_closure`]).
    Routine(RoutineEntry, RoutinePlan),
}

/// The base closures whose whole call runs natively when every argument it needs is already a
/// value, with the [`crate::session::stable_hash`] of their formals and body (GNU R 4.6.2). Each
/// is a one-line body over primitives, so the frame, the promises and the lookups are most of
/// its cost: in testthat-style code `identical`, `isTRUE`, `nrow`, `%in%` and `%||%` each take 1
/// to 2.5% of the run, and `typeof`, `inherits`, `is.factor`, `is.vector` and `isNamespace` are
/// among the closures called most often.
///
/// The last column marks the closures GNU R's byte-code compiler inlines into their `.Internal`
/// call (its "safe base internals"): compiled code evaluates their arguments in the caller and
/// calls the builtin, so no frame of theirs exists while an argument is forced, and
/// [`native_entry_by_value`] forces them from compiled code too.
const NATIVE_ENTRIES: &[(&str, u64, NativeEntry, bool)] = &[
    ("identical", 0x53ecb73e41a5f29e, native_identical, true),
    ("isTRUE", 0x092932cb0d38b378, native_is_true, false),
    ("isFALSE", 0x02a0aba295284434, native_is_false, false),
    ("unname", 0x25d7de9ce594cb9f, native_unname, false),
    ("nrow", 0xaf2f11bd0294734b, native_nrow, false),
    ("ncol", 0xcf3f0da3fff33d98, native_ncol, false),
    ("match", 0x8dee99370571e93c, native_match, true),
    ("%in%", 0x2fb6d82723e3191f, native_in, false),
    ("%||%", 0x3f61ec71bc0d9992, native_or_else, false),
    ("typeof", 0x6fcb4f267ff82404, native_typeof, true),
    ("inherits", 0x5adef86a3b8a8d6a, native_inherits, true),
    ("is.factor", 0x31be66479af8cf70, native_is_factor, false),
    (
        "is.data.frame",
        0x7c700cf6459e2410,
        native_is_data_frame,
        false,
    ),
    ("is.vector", 0xf347f791e9374052, native_is_vector, true),
    (
        "isNamespace",
        0x9dbd26992b319771,
        native_is_namespace,
        false,
    ),
    (
        "Sys.unsetenv",
        0x3bf70db0fa5a60ee,
        native_sys_unsetenv,
        false,
    ),
    ("readRDS", 0x92a81976dbd4c35a, native_read_rds, false),
    ("getOption", 0x2778de423545af25, native_get_option, false),
];

/// Marks the closures of [`NATIVE_ENTRIES`] whose code matches and records them in
/// [`interp::Interp::native_entries`]. The mark lives in the closure and survives the start-up
/// image, the registry does not, so an image start registers again.
pub fn register_native_entries<'s>(
    context: &mut Cx<'s>,
    namespace: Local<'s, Environment>,
) -> R<()> {
    let print = std::env::var_os("RY_PRINT_FAST_PATH_HASHES").is_some();
    let bundled =
        crate::system::r_version().number() == crate::methods_core::BUNDLED_VERSION.trim();
    let mut missed = Vec::new();
    interp().native_entries.clear();
    for &(name, expected, code, inlined) in NATIVE_ENTRIES {
        let Some(function) =
            bound_value(context, namespace, name)?.and_then(|value| value.downcast::<Closure>())
        else {
            missed.push(name);
            continue;
        };
        // A closure with a native entry may also have a prologue, for the calls whose
        // arguments are not values yet, and the entry stands for the R body behind it.
        let closure = function.read(context);
        let Some(body) = handles::closure_source(closure) else {
            missed.push(name);
            continue;
        };
        let formals = context.root(closure.formals());
        let body = context.root(prologue_original(body).unwrap_or(body));
        let mut hash = FNV_OFFSET;
        handles::stable_hash(context, formals, &mut hash);
        handles::stable_hash(context, body, &mut hash);
        if print {
            eprintln!("{name} {hash:#018x}");
        }
        if hash != expected {
            missed.push(name);
            continue;
        }
        register(context, function, Entry::Whole { code, inlined });
    }
    if bundled && !missed.is_empty() {
        return Err(crate::unwind::error(format!(
            "the native entries for {} do not match ry's bundled base R; update NATIVE_ENTRIES \
             in base_fast_paths.rs (RY_PRINT_FAST_PATH_HASHES=1 prints the hashes)",
            missed.join(", ")
        )));
    }
    Ok(())
}

/// Marks `function` and records its entry in the registry, which stays sorted by address so
/// that a call finds its entry by binary search.
fn register(context: &mut Cx<'_>, function: Local<'_, Closure>, entry: Entry) {
    // The registry matches by identity, so the closure must outlive any reassignment of its
    // binding: a collected closure's address could be reused by a copy that carries the mark.
    handles::mark_native_entry(context, function, true);
    let entries = &mut interp().native_entries;
    let address = function.raw().as_ptr() as usize;
    if let Err(position) =
        entries.binary_search_by_key(&address, |(candidate, _)| candidate.as_ptr() as usize)
    {
        entries.insert(position, (function.raw(), entry));
    }
}

/// The registered entry of `function`.
fn registered(function: Sexp) -> Option<Entry> {
    let entries = &interp().native_entries;
    let address = function.as_ptr() as usize;
    let position = entries
        .binary_search_by_key(&address, |(candidate, _)| candidate.as_ptr() as usize)
        .ok()?;
    entries.get(position).map(|&(_, entry)| entry)
}

/// Gives `function` a direct entry when it is one of stats' distribution closures that only
/// pass their arguments to a routine of [`crate::distributions::DIRECT_ROUTINES`]: a body
/// `.Call(C_<routine>, ...)` whose arguments are the formals in order, or `1/<formal>`, every
/// default it uses a constant. A body `if (missing(<formal>)) <that call> else ...` qualifies
/// for the calls that leave that formal out. Such a call is the routine applied to the matched
/// arguments, so the entry calls the routine without building the frame, the promises or the
/// `.Call`; the routine declines whenever it would signal a condition, so a warning or error
/// still reports the closure's call. The shape is the whole contract, so no release hash is
/// needed. The lazy-load fetch calls this for every closure it reads, and an image start for the
/// closures the image holds already forced.
pub fn recognize_routine_closure<'s>(context: &mut Cx<'s>, function: Local<'s>) -> R<()> {
    let Some(function) = function.downcast::<Closure>() else {
        return Ok(());
    };
    let closure = function.read(context);
    if closure.has_flag(gp::NATIVE_ENTRY) {
        return Ok(());
    }
    let Some((code, plan)) = routine_shape(closure) else {
        return Ok(());
    };
    let environment = context.root(closure.environment());
    // A namespace whose name cannot be read is no namespace of stats.
    let stats = matches!(
        crate::envir::namespace_spec_name(context, environment.value()),
        Ok(Some(name)) if name == "stats"
    );
    if stats {
        register(context, function, Entry::Routine(code, plan));
    }
    Ok(())
}

/// The routine and the plan of a closure whose body only passes its arguments to a routine of
/// [`crate::distributions::DIRECT_ROUTINES`] ([`recognize_routine_closure`]).
fn routine_shape(closure: Gc<'_, Closure>) -> Option<(RoutineEntry, RoutinePlan)> {
    let mut formals: SmallVec<[(Gc<'_>, Gc<'_>); 6]> = SmallVec::new();
    let mut cell = closure.formals();
    while let Some(pair) = cell.downcast::<Pairlist>() {
        formals.push((pair.tag(), pair.head()));
        cell = pair.rest();
    }
    let position = |symbol: Gc<'_>| formals.iter().position(|&(name, _)| name.is(symbol));
    let mut body = handles::closure_source(closure)?;
    if let Some(block) = body.downcast::<Language>()
        && block.head().is(handles::symbol(|symbols| symbols.brace))
        && let Some(statement) = block.rest().downcast::<Pairlist>()
        && statement.rest().r_type() == SexpType::Nil
    {
        body = statement.head();
    }
    let mut absent = None;
    if let Some(test) = body.downcast::<Language>()
        && test.head().is(handles::symbol(|symbols| symbols.if_))
    {
        let condition_cell = test.rest().downcast::<Pairlist>()?;
        let condition = condition_cell.head().downcast::<Language>()?;
        let tested = condition.rest().downcast::<Pairlist>()?;
        if !condition
            .head()
            .is(handles::symbol(|symbols| symbols.missing))
            || tested.rest().r_type() != SexpType::Nil
        {
            return None;
        }
        absent = Some(position(tested.head())?);
        body = condition_cell.rest().downcast::<Pairlist>()?.head();
    }
    let call = body.downcast::<Language>()?;
    if !is_named(call.head(), b".Call") {
        return None;
    }
    let arguments = call.rest().downcast::<Pairlist>()?;
    let routine_symbol = arguments.head().downcast::<Symbol>()?;
    let routine = routine_symbol.name().bytes().strip_prefix(b"C_")?;
    let &(_, arity, code) = crate::distributions::DIRECT_ROUTINES
        .iter()
        .find(|(candidate, _, _)| candidate.as_bytes() == routine)?;
    let mut plan = RoutinePlan {
        sources: [Source::Formal(0); MAX_ROUTINE_ARGUMENTS],
        count: 0,
        absent: absent.map(|index| index as u8),
    };
    let mut used = 0u32;
    let mut argument = arguments.rest();
    while let Some(cell) = argument.downcast::<Pairlist>() {
        let expression = cell.head();
        let source = if let Some(index) = position(expression) {
            Source::Formal(index as u8)
        } else if let Some(division) = expression.downcast::<Language>()
            && is_named(division.head(), b"/")
            && let Some(numerator) = division.rest().downcast::<Pairlist>()
            && let Some(denominator) = numerator.rest().downcast::<Pairlist>()
            && denominator.rest().r_type() == SexpType::Nil
            && is_real_one(numerator.head())
            && let Some(index) = position(denominator.head())
        {
            Source::Reciprocal(index as u8)
        } else {
            return None;
        };
        let index = match source {
            Source::Formal(index) | Source::Reciprocal(index) => usize::from(index),
        };
        let slot = plan.sources.get_mut(plan.count)?;
        if cell.tag().r_type() != SexpType::Nil || Some(index) == absent || used & (1 << index) != 0
        {
            return None;
        }
        *slot = source;
        plan.count += 1;
        used |= 1 << index;
        argument = cell.rest();
    }
    // Every formal but the absent one reaches the routine, with a default it can read as is.
    let defaults_are_values = formals.iter().enumerate().all(|(index, &(_, default))| {
        Some(index) == absent
            || used & (1 << index) != 0
                && (handles::is_missing_argument(default)
                    || !matches!(
                        default.r_type(),
                        SexpType::Symbol
                            | SexpType::Language
                            | SexpType::Promise
                            | SexpType::Bytecode
                    ))
    });
    (argument.r_type() == SexpType::Nil
        && plan.count == arity
        && formals.len() <= MAX_ROUTINE_ARGUMENTS
        && defaults_are_values)
        .then_some((code, plan))
}

/// Whether `value` is the symbol `name`, compared by name so that a symbol base R does not keep
/// at hand needs no lookup in the symbol table.
fn is_named(value: Gc<'_>, name: &[u8]) -> bool {
    value
        .downcast::<Symbol>()
        .is_some_and(|symbol| symbol.name().bytes() == name)
}

/// The most arguments a direct routine takes, and the most formals its closure has.
const MAX_ROUTINE_ARGUMENTS: usize = 6;

/// How the arguments of a closure with an [`Entry::Routine`] become the routine's.
#[derive(Clone, Copy)]
pub struct RoutinePlan {
    sources: [Source; MAX_ROUTINE_ARGUMENTS],
    count: usize,
    /// The formal the closure's body tests with `missing()`, which the call must leave out.
    absent: Option<u8>,
}

/// Where one argument of the routine comes from.
#[derive(Clone, Copy)]
enum Source {
    /// The value of the formal at this position.
    Formal(u8),
    /// `1/<formal>`, which the routine reads for a rate given as its scale.
    Reciprocal(u8),
}

/// Whether `expression` is the constant `1`, as the parser reads it.
fn is_real_one(expression: Gc<'_>) -> bool {
    expression
        .standard::<Real>()
        .is_some_and(|one| !handles::has_attributes(one.value()) && one.as_slice() == [1.0])
}

/// Recognizes the closures of the stats namespace that an image start holds already forced,
/// whose fetch ran when the image was written ([`recognize_routine_closure`]).
pub fn register_routine_entries(context: &mut Cx<'_>) -> R<()> {
    let stats = handles::install_bytes(context, b"stats")?;
    let namespace = handles::frame_binding(context, handles::namespace_registry(), stats)
        .and_then(|binding| binding.content().downcast::<Environment>())
        .map(|namespace| context.root(namespace));
    let Some(namespace) = namespace else {
        return Ok(());
    };
    for &(name, _, _) in crate::distributions::DIRECT_ROUTINES {
        let symbol = handles::install_bytes(context, name.as_bytes())?;
        let closure = handles::frame_binding(context, namespace, symbol)
            .map(|binding| {
                let value = binding.content();
                value
                    .downcast::<Promise>()
                    .map_or(value, |promise| promise.result())
            })
            .and_then(|value| value.downcast::<Closure>())
            .map(|closure| context.root(closure));
        if let Some(closure) = closure {
            handles::mark_native_entry(context, closure, false);
            recognize_routine_closure(context, closure.value())?;
        }
    }
    Ok(())
}

/// Runs the call of `function`, a closure marked [`gp::NATIVE_ENTRY`], natively when its
/// native code accepts the arguments. The closure's frame is never built, which is
/// unobservable because the native code only reads arguments that are already values: a
/// promise is read only when it is forced or when reading it runs no code
/// ([`eval::settle_without_code`]), so nothing runs that could see the missing frame
/// (`sys.calls()`, a handler, a traceback). A closure being debugged or traced runs as usual.
#[inline]
pub fn native_entry<'s>(
    context: &mut Cx<'s>,
    function: Local<'s, Closure>,
    args: &[Tagged<'s>],
) -> R<Option<Local<'s>>> {
    // The boundary-call recorder sees closure calls only where their frames start.
    if function
        .read(context)
        .has_flag(gp::CLOSURE_DEBUG | gp::CLOSURE_STEP | gp::CLOSURE_TRACE)
        || activity::hooks() & activity::CAPTURE != 0
    {
        return Ok(None);
    }
    enter(context, function, registered(function.raw()), args)
}

/// [`native_entry`] for a closure that is not being debugged or traced, whose registered entry
/// the caller has already looked up.
fn enter<'s>(
    context: &mut Cx<'s>,
    function: Local<'s, Closure>,
    entry: Option<Entry>,
    args: &[Tagged<'s>],
) -> R<Option<Local<'s>>> {
    let tagged = args.iter().any(|arg| !arg.tag.is(handles::null()));
    let value = match entry {
        Some(Entry::Whole { code, .. }) if !tagged => {
            // An entry whose closure returns invisibly clears the flag itself.
            interp().visible = true;
            code(context, args)?
        }
        Some(Entry::Whole { .. }) => return Ok(None),
        Some(Entry::Routine(code, plan)) => {
            let Some(matched) = routine_arguments(context, function, plan, args)? else {
                return Ok(None);
            };
            interp().visible = true;
            handles::call_routine(context, code, &matched)?
        }
        None => return Ok(None),
    };
    if value.is_some() {
        activity::count(Counter::NativeEntries);
        if activity::enabled() {
            handles::count_native_call(context, function, args);
        }
    }
    Ok(value)
}

/// Runs the call of `function`, a closure marked [`gp::NATIVE_ENTRY`], natively from its
/// unevaluated `arguments` when each is a constant or a variable, so the call builds no promise
/// at all. `lookup` gives a variable's binding when reading it runs no R code
/// ([`crate::effects::eager_argument`] in the caller's environment, or the slots of a caller
/// that has none), and the entry reads a promise bound there only when its R body would read
/// the argument and reading runs no code ([`resolved`]). When the native code declines, the
/// caller builds the promises as usual.
///
/// From `compiled` code, the arguments of a closure GNU R's compiler inlines (see
/// [`NATIVE_ENTRIES`]) are forced here, in order, whatever code that runs, because compiled GNU
/// R forces them in the caller before the builtin runs. `lookup`'s second argument says
/// whether such a forcing has run, since its R code can give a slot caller an environment.
pub unsafe fn native_entry_by_value(
    function: Sexp,
    arguments: Sexp,
    compiled: bool,
    lookup: impl Fn(Sexp, bool) -> Option<Sexp>,
) -> R<Option<Sexp>> {
    // The boundary-call recorder sees closure calls only where their frames start.
    if function.has_gp(gp::CLOSURE_DEBUG | gp::CLOSURE_STEP | gp::CLOSURE_TRACE)
        || activity::hooks() & activity::CAPTURE != 0
    {
        return Ok(None);
    }
    let mut tagged = false;
    let mut cell = arguments;
    while cell.kind() == SexpType::Pairlist {
        let expression = cell.car();
        tagged |= cell.tag() != nil();
        if expression == missing_arg()
            || expression == symbols().dots
            || matches!(
                expression.kind(),
                SexpType::Language | SexpType::Promise | SexpType::Bytecode
            )
        {
            return Ok(None);
        }
        cell = cell.cdr();
    }
    let entry = registered(function);
    let forcing = compiled && !tagged && matches!(entry, Some(Entry::Whole { inlined: true, .. }));
    let mut args: SmallVec<[Arg; 4]> = SmallVec::new();
    // How many of `args` a forcing has rooted.
    let mut rooted = 0;
    let mut cell = arguments;
    while cell.kind() == SexpType::Pairlist {
        let expression = cell.car();
        let value = if expression.kind() == SexpType::Symbol {
            match lookup(expression, rooted > 0) {
                Some(value)
                    if forcing
                        && value.kind() == SexpType::Promise
                        && value.car() == values::unbound() =>
                {
                    // A chain that ends without code settles to what forcing would give, and
                    // far more cheaply than an evaluation.
                    match eval::settled_without_code(value)? {
                        Some(value) => value,
                        None => forced_keeping(&args[rooted..], value, &mut rooted)?,
                    }
                }
                // Otherwise the binding goes through as it is: each entry resolves only the
                // arguments its R body would read, so an argument it skips (`getOption`'s
                // `default` when the option is set) stays an unsettled promise.
                Some(value) if value != missing_arg() => value,
                _ => return Ok(None),
            }
        } else {
            expression
        };
        args.push(Arg {
            tag: cell.tag(),
            value,
        });
        cell = cell.cdr();
    }
    // The caller holds the closure, and the bindings and the call hold the arguments, until it
    // releases the handle stack after the call.
    handles::in_caller_scope(|context| {
        let Some(function) = handles::held(context, function).downcast::<Closure>() else {
            return Ok(None);
        };
        let args = handles::tagged(context, &args);
        Ok(enter(context, function, entry, args)?.map(Local::raw))
    })
}

/// The value of `promise`, forced after rooting `gathered`, the arguments read before it that
/// no forcing has rooted yet, and rooted itself. The R code a forcing runs can rebind the
/// variables those values came from (and the promise's own), which would leave them reachable
/// only from the argument list. Only tier 0 forces here, and the instruction releases the
/// handle stack after the call.
#[inline(never)]
unsafe fn forced_keeping(gathered: &[Arg], promise: Sexp, rooted: &mut usize) -> R<Sexp> {
    handles::in_caller_scope(|context| {
        for arg in gathered {
            let value: Gc<'_> = Gc::adopt(arg.value);
            context.root(value);
        }
        *rooted += gathered.len() + 1;
        let promise: Gc<'_> = Gc::adopt(promise);
        let promise = context.root(promise);
        let value: Gc<'_> = Gc::adopt(eval::force_promise(promise.raw())?);
        Ok(context.root(value).raw())
    })
}

/// The routine's arguments for a call of `function`, a closure with an [`Entry::Routine`]: the
/// call's arguments matched to the formals by exact name and then by position, each
/// [`resolved`] or its formal's constant default, and arranged by `plan`. `None` when matching
/// needs more than that, an argument is not a value yet, or the call supplies the formal the
/// body tests with `missing()`.
fn routine_arguments<'s>(
    context: &mut Cx<'s>,
    function: Local<'s, Closure>,
    plan: RoutinePlan,
    args: &[Tagged<'s>],
) -> R<Option<SmallVec<[Tagged<'s>; MAX_ROUTINE_ARGUMENTS]>>> {
    let Some(values) = routine_values(context, function, plan, args) else {
        return Ok(None);
    };
    let mut routine_args = SmallVec::new();
    for (source, value) in plan.sources[..plan.count].iter().zip(values) {
        let value = match source {
            Source::Formal(_) => value,
            Source::Reciprocal(_) => match reciprocal(context, value)? {
                Some(value) => value,
                None => return Ok(None),
            },
        };
        routine_args.push(Tagged {
            tag: handles::null(),
            value,
        });
    }
    Ok(Some(routine_args))
}

/// The value of the formal behind each of `plan`'s sources ([`routine_arguments`]).
fn routine_values<'s>(
    context: &Cx<'s>,
    function: Local<'s, Closure>,
    plan: RoutinePlan,
    args: &[Tagged<'s>],
) -> Option<SmallVec<[Local<'s>; MAX_ROUTINE_ARGUMENTS]>> {
    let mut formals: SmallVec<[(Gc<'_>, Gc<'_>); MAX_ROUTINE_ARGUMENTS]> = SmallVec::new();
    let mut cell = function.read(context).formals();
    while let Some(pair) = cell.downcast::<Pairlist>() {
        formals.push((pair.tag(), pair.head()));
        cell = pair.rest();
    }
    let mut matched: SmallVec<[Option<Local<'s>>; MAX_ROUTINE_ARGUMENTS]> =
        SmallVec::from_elem(None, formals.len());
    for arg in args.iter().filter(|arg| !arg.tag.is(handles::null())) {
        let position = formals.iter().position(|&(name, _)| name.is(arg.tag))?;
        let slot = matched.get_mut(position)?;
        if slot.is_some() {
            return None;
        }
        *slot = Some(arg.value);
    }
    let mut free = 0;
    for arg in args.iter().filter(|arg| arg.tag.is(handles::null())) {
        while matched.get(free).is_some_and(Option::is_some) {
            free += 1;
        }
        *matched.get_mut(free)? = Some(arg.value);
    }
    if let Some(absent) = plan.absent
        && matched
            .get(usize::from(absent))
            .is_some_and(Option::is_some)
    {
        return None;
    }
    let mut values = SmallVec::new();
    for source in &plan.sources[..plan.count] {
        let (Source::Formal(index) | Source::Reciprocal(index)) = *source;
        let index = usize::from(index);
        let (slot, &(_, default)) = (matched.get(index)?, formals.get(index)?);
        let value = match slot {
            Some(argument) => resolved(context, *argument)?,
            None if handles::is_missing_argument(default) => return None,
            None => handles::root_unless_permanent(context, default),
        };
        values.push(value);
    }
    Some(values)
}

/// `1/x` for a logical, integer or double `x` without attributes, which is no object, so `/`
/// does not dispatch and keeps no attributes; `None` for any other `x`.
fn reciprocal<'s>(context: &mut Cx<'s>, x: Local<'s>) -> R<Option<Local<'s>>> {
    if handles::has_attributes(x) {
        return Ok(None);
    }
    if let Some(x) = x.standard::<Real>() {
        let result = context.alloc_unfilled::<Real>(x.len())?;
        let result = result.fill(x.as_slice(context).iter().map(|&value| 1.0 / value));
        return Ok(Some(result.finish().value()));
    }
    let integers = match x.r_type() {
        SexpType::Logical => x.standard::<Logical>().map(|x| x.as_slice(context)),
        SexpType::Integer => x.standard::<Integer>().map(|x| x.as_slice(context)),
        _ => None,
    };
    let Some(integers) = integers else {
        return Ok(None);
    };
    let length = integers.len();
    let result = context.alloc_unfilled::<Real>(length)?;
    let integers = match x.r_type() {
        SexpType::Logical => x.standard::<Logical>().map(|x| x.as_slice(context)),
        _ => x.standard::<Integer>().map(|x| x.as_slice(context)),
    };
    let result = result.fill(integers.unwrap_or_default().iter().map(|&value| {
        if value == NA_INTEGER {
            NA_REAL
        } else {
            1.0 / f64::from(value)
        }
    }));
    Ok(Some(result.finish().value()))
}

/// The value an argument stands for when reading it runs no R code: a value, a forced promise's
/// value, or what [`eval::settle_without_code`] reads from an unforced promise.
#[inline]
fn resolved<'s>(context: &Cx<'s>, argument: Local<'s>) -> Option<Local<'s>> {
    handles::settled_value(context, argument)
}

/// The values of exactly `N` arguments, all [`resolved`].
#[inline]
fn resolved_all<'s, const N: usize>(
    context: &Cx<'s>,
    args: &[Tagged<'s>],
) -> Option<[Local<'s>; N]> {
    if args.len() != N {
        return None;
    }
    let mut values = [handles::null(); N];
    for (slot, arg) in values.iter_mut().zip(args) {
        *slot = resolved(context, arg.value)?;
    }
    Some(values)
}

/// `identical(x, y)` with every flag at its default.
fn native_identical<'s>(context: &mut Cx<'s>, args: &[Tagged<'s>]) -> R<Option<Local<'s>>> {
    let Some([x, y]) = resolved_all::<2>(context, args) else {
        return Ok(None);
    };
    let same = handles::identical(context, x, y);
    handles::logical_constant(context, same as i32).map(Some)
}

/// The one element of a logical scalar `x`, or `Some(None)` when `x` is not one. `is.logical()`
/// does not dispatch, so any other type answers without looking further, but a logical object
/// answers `None` and runs the R body, whose `length()` and `is.na()` could dispatch on it.
fn logical_scalar(context: &Cx<'_>, x: Local<'_>) -> Option<Option<i32>> {
    if x.r_type() != SexpType::Logical {
        return Some(None);
    }
    if handles::is_object(x) {
        return None;
    }
    match x.standard::<Logical>()?.as_slice(context) {
        &[element] => Some(Some(element)),
        _ => Some(None),
    }
}

/// `isTRUE(x)`: `is.logical(x) && length(x) == 1L && !is.na(x) && x`.
fn native_is_true<'s>(context: &mut Cx<'s>, args: &[Tagged<'s>]) -> R<Option<Local<'s>>> {
    let Some([x]) = resolved_all::<1>(context, args) else {
        return Ok(None);
    };
    let Some(element) = logical_scalar(context, x) else {
        return Ok(None);
    };
    let truth = matches!(element, Some(value) if value != NA_LOGICAL && value != 0);
    handles::logical_constant(context, truth as i32).map(Some)
}

/// `isFALSE(x)`: `is.logical(x) && length(x) == 1L && !is.na(x) && !x`.
fn native_is_false<'s>(context: &mut Cx<'s>, args: &[Tagged<'s>]) -> R<Option<Local<'s>>> {
    let Some([x]) = resolved_all::<1>(context, args) else {
        return Ok(None);
    };
    let Some(element) = logical_scalar(context, x) else {
        return Ok(None);
    };
    handles::logical_constant(context, (element == Some(0)) as i32).map(Some)
}

/// `unname(obj)` for a vector or `NULL` that is not an object, so that neither `names()` nor
/// `dimnames()` nor their replacement functions dispatch. A value without names or dimnames is
/// returned as it is, as the R body returns it; otherwise the copy that `names(obj) <- NULL` and
/// `dimnames(obj) <- NULL` make, without those two attributes.
fn native_unname<'s>(context: &mut Cx<'s>, args: &[Tagged<'s>]) -> R<Option<Local<'s>>> {
    let Some([obj]) = resolved_all::<1>(context, args) else {
        return Ok(None);
    };
    unnamed(context, obj)
}

fn unnamed<'s>(context: &mut Cx<'s>, obj: Local<'s>) -> R<Option<Local<'s>>> {
    let vector = matches!(
        obj.r_type(),
        SexpType::Nil
            | SexpType::Logical
            | SexpType::Integer
            | SexpType::Real
            | SexpType::Complex
            | SexpType::String
            | SexpType::Raw
            | SexpType::List
            | SexpType::Expression
    );
    if !vector || handles::is_object(obj) || handles::is_s4(obj) {
        return Ok(None);
    }
    let names_symbol = handles::symbol(|symbols| symbols.names);
    let dimnames_symbol = handles::symbol(|symbols| symbols.dimnames);
    let dim_symbol = handles::symbol(|symbols| symbols.dim);
    let (mut names, mut dimnames) = (false, false);
    for (tag, value) in handles::attribute_cells(context, obj) {
        names |= tag.is(names_symbol);
        dimnames |= tag.is(dimnames_symbol);
        // `names()` of a one-dimensional array reads its dimnames, and `names<-` writes them.
        if tag.is(dim_symbol) && value.standard::<Integer>().is_none_or(|dim| dim.len() == 1) {
            return Ok(None);
        }
    }
    if !names && !dimnames {
        return Ok(Some(obj));
    }
    // The copy `names<-` takes, which shares a long vector's data rather than copying it.
    let mut copy = handles::replacement_copy(context, obj)?;
    handles::remove_attribute(context, &mut copy, names_symbol);
    handles::remove_attribute(context, &mut copy, dimnames_symbol);
    Ok(Some(copy.finish()))
}

/// `dim(x)[position]` for an `x` that is not an object, so `dim()` does not dispatch: `NULL`
/// without a `dim`, `NA` past its end.
fn dimension<'s>(
    context: &mut Cx<'s>,
    args: &[Tagged<'s>],
    position: usize,
) -> R<Option<Local<'s>>> {
    let Some([x]) = resolved_all::<1>(context, args) else {
        return Ok(None);
    };
    if handles::is_object(x) || matches!(x.r_type(), SexpType::Record | SexpType::I64) {
        return Ok(None);
    }
    let dim = handles::get_attribute(context, x, handles::symbol(|symbols| symbols.dim));
    if dim.r_type() == SexpType::Nil {
        return Ok(Some(handles::null()));
    }
    let Some(dim) = dim.standard::<Integer>() else {
        return Ok(None);
    };
    if handles::has_attributes(dim.value()) {
        return Ok(None);
    }
    let extent = dim.as_slice().get(position).copied().unwrap_or(NA_INTEGER);
    handles::integer(context, extent).map(Some)
}

/// `nrow(x)`: `dim(x)[1L]`.
fn native_nrow<'s>(context: &mut Cx<'s>, args: &[Tagged<'s>]) -> R<Option<Local<'s>>> {
    dimension(context, args, 0)
}

/// `ncol(x)`: `dim(x)[2L]`.
fn native_ncol<'s>(context: &mut Cx<'s>, args: &[Tagged<'s>]) -> R<Option<Local<'s>>> {
    dimension(context, args, 1)
}

/// `match(x, table)` with the default `nomatch` and `incomparables`.
fn native_match<'s>(context: &mut Cx<'s>, args: &[Tagged<'s>]) -> R<Option<Local<'s>>> {
    let Some([x, table]) = resolved_all::<2>(context, args) else {
        return Ok(None);
    };
    match positions(context, x, table, NA_INTEGER)? {
        Some(Position::Scalar(position)) => handles::integer(context, position).map(Some),
        Some(Position::Vector(positions)) => Ok(Some(positions)),
        None => Ok(None),
    }
}

/// `x %in% table`: `match(x, table, nomatch = 0L) > 0L`.
fn native_in<'s>(context: &mut Cx<'s>, args: &[Tagged<'s>]) -> R<Option<Local<'s>>> {
    let Some([x, table]) = resolved_all::<2>(context, args) else {
        return Ok(None);
    };
    match positions(context, x, table, 0)? {
        Some(Position::Scalar(position)) => {
            handles::logical_constant(context, (position > 0) as i32).map(Some)
        }
        Some(Position::Vector(positions)) => {
            let Some(positions) = positions.standard::<Integer>() else {
                return Err(error("internal error: match() gave no integer vector"));
            };
            let found = context.alloc_unfilled::<Logical>(positions.len())?;
            let found = found.fill(
                positions
                    .as_slice(context)
                    .iter()
                    .map(|&position| (position > 0) as i32),
            );
            Ok(Some(found.finish().value()))
        }
        None => Ok(None),
    }
}

/// `typeof(x)`: `.Internal(typeof(x))`.
fn native_typeof<'s>(context: &mut Cx<'s>, args: &[Tagged<'s>]) -> R<Option<Local<'s>>> {
    let Some([x]) = resolved_all::<1>(context, args) else {
        return Ok(None);
    };
    handles::type_of(context, x).map(Some)
}

/// `inherits(x, what, which)` for `what` a character vector and an `x` that is not an S4
/// object, whose classes then come from its attributes without running R code.
fn native_inherits<'s>(context: &mut Cx<'s>, args: &[Tagged<'s>]) -> R<Option<Local<'s>>> {
    let (x, what, which) = match args.len() {
        2 => match resolved_all::<2>(context, args) {
            Some([x, what]) => (x, what, None),
            None => return Ok(None),
        },
        3 => match resolved_all::<3>(context, args) {
            Some([x, what, which]) => (x, what, Some(which)),
            None => return Ok(None),
        },
        _ => return Ok(None),
    };
    if handles::is_s4(x) || what.r_type() != SexpType::String {
        return Ok(None);
    }
    let which = which.is_some_and(|which| handles::logical_scalar(context, which) == 1);
    crate::attribute_access::inherits(context, x, what, which).map(Some)
}

/// `inherits(x, class)` for the closures whose whole body is that call, for an `x` that is not
/// an S4 object, whose classes are then those of its `class` attribute: an implicit class is
/// never `"factor"` or `"data.frame"`.
fn has_class<'s>(context: &mut Cx<'s>, args: &[Tagged<'s>], class: &str) -> R<Option<Local<'s>>> {
    let Some([x]) = resolved_all::<1>(context, args) else {
        return Ok(None);
    };
    if handles::is_s4(x) {
        return Ok(None);
    }
    let found = handles::inherits(context, x, class);
    handles::logical_constant(context, found as i32).map(Some)
}

/// `is.factor(x)`: `inherits(x, "factor")`.
fn native_is_factor<'s>(context: &mut Cx<'s>, args: &[Tagged<'s>]) -> R<Option<Local<'s>>> {
    has_class(context, args, "factor")
}

/// `is.data.frame(x)`: `inherits(x, "data.frame")`.
fn native_is_data_frame<'s>(context: &mut Cx<'s>, args: &[Tagged<'s>]) -> R<Option<Local<'s>>> {
    has_class(context, args, "data.frame")
}

/// `is.vector(x, mode)`: `.Internal(is.vector(x, mode))`, for a `mode` that is one string.
fn native_is_vector<'s>(context: &mut Cx<'s>, args: &[Tagged<'s>]) -> R<Option<Local<'s>>> {
    let (x, mode) = match args.len() {
        1 => match resolved_all::<1>(context, args) {
            Some([x]) => (x, handles::text_vector(context, &["any"])?.value()),
            None => return Ok(None),
        },
        2 => match resolved_all::<2>(context, args) {
            Some([x, mode]) => (x, mode),
            None => return Ok(None),
        },
        _ => return Ok(None),
    };
    if mode.r_type() != SexpType::String
        || handles::is_object(mode)
        || handles::length(context, mode) != 1
    {
        return Ok(None);
    }
    kernel(
        context,
        crate::coerce::do_is_vector,
        &[x, mode],
        ClosureFrame::none(),
    )
    .map(Some)
}

/// `isNamespace(ns)`: `.Internal(isNamespaceEnv(ns))`.
fn native_is_namespace<'s>(context: &mut Cx<'s>, args: &[Tagged<'s>]) -> R<Option<Local<'s>>> {
    let Some([ns]) = resolved_all::<1>(context, args) else {
        return Ok(None);
    };
    let namespace = crate::envir::is_namespace_environment(context, ns.read(context));
    handles::logical_constant(context, namespace as i32).map(Some)
}

/// What [`positions`] found.
enum Position<'s> {
    /// The position of a one-element `x`, found without allocating.
    Scalar(i32),
    /// The match kernel's integer vector.
    Vector(Local<'s>),
}

/// `match(x, table, nomatch)` for `x` and `table` atomic vectors that are not objects, so
/// `match` neither calls `mtfrm` nor raises its error. A one-element `x` of `table`'s type is
/// looked up by a scan: an integer or logical by value (`NA` matches `NA`), a string by its
/// interned pointer when it is ASCII or `NA`, because interning gives equal ASCII text one
/// string whatever its declared encoding.
fn positions<'s>(
    context: &mut Cx<'s>,
    x: Local<'s>,
    table: Local<'s>,
    nomatch: i32,
) -> R<Option<Position<'s>>> {
    let atomic = |value: Local<'_>| {
        !handles::is_object(value)
            && matches!(
                value.r_type(),
                SexpType::Logical
                    | SexpType::Integer
                    | SexpType::Real
                    | SexpType::Complex
                    | SexpType::String
            )
    };
    if !atomic(x) || !atomic(table) {
        return Ok(None);
    }
    let found = match x.r_type() {
        kind if kind != table.r_type() => None,
        SexpType::Integer => scalar_position(
            context,
            x.standard::<Integer>(),
            table.standard::<Integer>(),
        ),
        SexpType::Logical => scalar_position(
            context,
            x.standard::<Logical>(),
            table.standard::<Logical>(),
        ),
        SexpType::String => string_position(context, x.standard::<Str>(), table.standard::<Str>()),
        _ => None,
    };
    match found {
        Some(found) => Ok(Some(Position::Scalar(
            found.map_or(nomatch, |index| index as i32 + 1),
        ))),
        None => kernel_positions(context, x, table, nomatch),
    }
}

/// The position of the one element of `x` in `table`, by value, when both are standard vectors
/// and `x` has one element; `None` when the match kernel is to look.
fn scalar_position<T: Atomic>(
    context: &Cx<'_>,
    x: Option<Local<'_, T>>,
    table: Option<Local<'_, T>>,
) -> Option<Option<usize>>
where
    T::Element: PartialEq,
{
    let [wanted] = x?.as_slice(context) else {
        return None;
    };
    Some(
        table?
            .as_slice(context)
            .iter()
            .position(|item| item == wanted),
    )
}

/// [`scalar_position`] for strings, which compares interned pointers, so only for an element
/// that is ASCII or `NA`.
fn string_position(
    context: &Cx<'_>,
    x: Option<Local<'_, Str>>,
    table: Option<Local<'_, Str>>,
) -> Option<Option<usize>> {
    let (x, table) = (x?, table?);
    if x.len() != 1 {
        return None;
    }
    let wanted = x.get(context, 0);
    if !handles::is_na(wanted) && !wanted.has_mark(gp::ASCII) {
        return None;
    }
    Some(
        table
            .iter(context)
            .position(|item| item.raw() == wanted.raw()),
    )
}

fn kernel_positions<'s>(
    context: &mut Cx<'s>,
    x: Local<'s>,
    table: Local<'s>,
    nomatch: i32,
) -> R<Option<Position<'s>>> {
    let nomatch = handles::integer(context, nomatch)?;
    let positions = kernel(
        context,
        sort::do_match,
        &[x, table, nomatch, handles::null()],
        ClosureFrame::none(),
    )?;
    Ok(Some(Position::Vector(positions)))
}

/// `x %||% y`: `if (is.null(x)) y else x`, which reads `y` only when `x` is `NULL`.
fn native_or_else<'s>(context: &mut Cx<'s>, args: &[Tagged<'s>]) -> R<Option<Local<'s>>> {
    let [x, y] = args else {
        return Ok(None);
    };
    let Some(left) = resolved(context, x.value) else {
        return Ok(None);
    };
    if left.r_type() != SexpType::Nil {
        return Ok(Some(left));
    }
    Ok(resolved(context, y.value))
}

/// `getOption(x, default)` of one option name. The R body reads `default` only when the option
/// is unset.
fn native_get_option<'s>(context: &mut Cx<'s>, args: &[Tagged<'s>]) -> R<Option<Local<'s>>> {
    let (x, default) = match args {
        [x] => (x, None),
        [x, default] => (x, Some(default)),
        _ => return Ok(None),
    };
    let Some(name) = resolved(context, x.value).and_then(|name| name.standard::<Str>()) else {
        return Ok(None);
    };
    if name.len() != 1 {
        return Ok(None);
    }
    let name = name.get(context, 0);
    if handles::is_na(name) || name.bytes().is_empty() {
        return Ok(None);
    }
    let value = crate::envir::option_of(context, name);
    match default {
        Some(default) if value.r_type() == SexpType::Nil => Ok(resolved(context, default.value)),
        _ => Ok(Some(handles::root_unless_permanent(context, value))),
    }
}

/// `Sys.unsetenv(x)` of a character vector, which `as.character()` would leave as it is.
fn native_sys_unsetenv<'s>(context: &mut Cx<'s>, args: &[Tagged<'s>]) -> R<Option<Local<'s>>> {
    let Some([x]) = resolved_all::<1>(context, args) else {
        return Ok(None);
    };
    if x.r_type() != SexpType::String || handles::is_object(x) {
        return Ok(None);
    }
    let value = kernel(
        context,
        crate::system::do_sys_unsetenv,
        &[x],
        ClosureFrame::global(),
    )?;
    interp().visible = false;
    Ok(Some(value))
}

/// `readRDS(file)` for a path: the file read whole, inflated in one pass when it is gzip and
/// unserialized from memory. The R body reads through a `gzfile()` connection, which hands the
/// unserializer a few bytes at a time and costs about three times as much on the `Meta/*.rds`
/// and `.rdx` files every namespace load reads. It declines for a path `gzfile()` would expand
/// (`~`), a file it cannot open or read, an xz or bzip2 file, and a stream that does not
/// unserialize, so the R body raises those errors and warnings itself.
fn native_read_rds<'s>(context: &mut Cx<'s>, args: &[Tagged<'s>]) -> R<Option<Local<'s>>> {
    let Some([file]) = resolved_all::<1>(context, args) else {
        return Ok(None);
    };
    if handles::is_object(file) {
        return Ok(None);
    }
    let Some(file) = file.standard::<Str>().filter(|file| file.len() == 1) else {
        return Ok(None);
    };
    let path = file.get(context, 0);
    if handles::is_na(path) {
        return Ok(None);
    }
    let path = path.bytes();
    if path.is_empty() || path.starts_with(b"~") {
        return Ok(None);
    }
    let Ok(path) = std::str::from_utf8(path) else {
        return Ok(None);
    };
    let Ok(bytes) = std::fs::read(path) else {
        return Ok(None);
    };
    let inflated;
    let stream = if bytes.starts_with(&[0x1f, 0x8b]) {
        let mut decoder = flate2::read::MultiGzDecoder::new(bytes.as_slice());
        let mut output = Vec::with_capacity(bytes.len() * 4);
        if std::io::Read::read_to_end(&mut decoder, &mut output).is_err() {
            return Ok(None);
        }
        inflated = output;
        inflated.as_slice()
    } else if bytes.starts_with(b"BZh") || bytes.starts_with(b"\xFD7zXZ") {
        return Ok(None);
    } else {
        bytes.as_slice()
    };
    // `unserialize()` of memory also takes `save()` files, which `readRDS()` rejects.
    if !(stream.starts_with(b"X\n") || stream.starts_with(b"B\n") || stream.starts_with(b"A\n")) {
        return Ok(None);
    }
    match handles::unserialize(context, stream) {
        Ok(value) => {
            interp().visible = true;
            Ok(Some(value))
        }
        // The R body reads the same stream and reports the error against its own call.
        Err(Unwind::Error(_)) => Ok(None),
        Err(other) => Err(other),
    }
}

/// Whether the fast paths that skip R frames may run. Setting `RY_FAST_PATHS=0` turns them off,
/// so a test can compare their output with the R bodies they stand for on the same base R.
pub(crate) fn fast_paths_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("RY_FAST_PATHS").is_none_or(|value| value != "0"))
}

/// The prologue's result when the R body is to run.
#[inline]
pub(crate) fn decline_raw() -> R<Sexp> {
    Ok(nil())
}

/// The prologue's result when the R body is to run.
#[inline]
pub(crate) fn decline<'s>() -> R<Local<'s>> {
    Ok(handles::null())
}

/// The frame of the closure whose prologue is running: its environment, or a slot frame that
/// has none, whose formals the helpers below read from its slots so the frame stays without one.
/// It names a running frame or a permanent environment, which outlives the prologue, so only
/// raw code that knows which makes one.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ClosureFrame(FrameKey);

#[derive(Clone, Copy, PartialEq, Eq)]
enum FrameKey {
    Env(Sexp),
    Slots(usize),
}

impl ClosureFrame {
    /// The frame the builtin `call` was made from.
    ///
    /// # Safety
    ///
    /// `call` is a builtin's call, made from a running frame or a permanent environment.
    pub(crate) unsafe fn of(call: &Call<'_>) -> ClosureFrame {
        ClosureFrame::running(call.rho, call.frame)
    }

    /// The frame of code running with environment `env` and slot owner `slot_owner`, as a
    /// builtin it calls sees it.
    ///
    /// # Safety
    ///
    /// `env` and `slot_owner` are those of a running frame.
    pub(crate) unsafe fn running(env: Sexp, slot_owner: u32) -> ClosureFrame {
        if env != nil() || slot_owner == crate::NO_SLOTS {
            ClosureFrame(FrameKey::Env(env))
        } else {
            ClosureFrame(FrameKey::Slots(slot_owner as usize))
        }
    }

    /// The frame whose environment is `env`.
    ///
    /// # Safety
    ///
    /// `env` is the environment of a running frame, or a permanent one.
    pub(crate) unsafe fn env_raw(env: Sexp) -> ClosureFrame {
        ClosureFrame(FrameKey::Env(env))
    }

    /// No frame at all, for a kernel that reads only its arguments.
    pub(crate) fn none() -> ClosureFrame {
        ClosureFrame(FrameKey::Env(nil()))
    }

    /// The global environment's frame.
    pub(crate) fn global() -> ClosureFrame {
        ClosureFrame(FrameKey::Env(values::global_env()))
    }

    /// The slot frame's position while it has no environment, or the environment it has, which
    /// a slot frame may have made since the call began (forcing an argument can make it).
    pub(crate) fn resolve(self) -> Result<usize, Sexp> {
        match self.0 {
            FrameKey::Env(env) => Err(env),
            FrameKey::Slots(index) => match interp().frames[index].env.raw() {
                env if env == nil() => Ok(index),
                env => Err(env),
            },
        }
    }

    /// The environment and the slot owner a builtin called from this frame finds in its
    /// [`Call`].
    pub(crate) fn call_site(self) -> (Sexp, u32) {
        match self.0 {
            FrameKey::Env(env) => (env, crate::NO_SLOTS),
            FrameKey::Slots(index) => (nil(), index as u32),
        }
    }
}

/// Finishes the call of the closure whose frame is `frame` with `value`, as `return(value)`.
/// A prologue that compiled code runs through [`crate::bytecode::Op::Prologue`] hands the value
/// back to that instruction, which returns it from the activation, so neither a `return()` jump
/// nor the environment a slot frame would need as its target is made.
pub(crate) fn finish<'s>(
    context: &mut Cx<'s>,
    frame: ClosureFrame,
    value: Local<'s>,
    visible: bool,
) -> R<Local<'s>> {
    let state = interp();
    if state
        .prologue
        .is_some_and(|marked| marked.resolve() == frame.resolve())
    {
        state.prologue = None;
        state.visible = visible;
        return Ok(value);
    }
    let jump = match handles::closure_frame_environment(context, frame) {
        Err(environment) => match environment.downcast::<Environment>() {
            Some(environment) => handles::return_jump(environment, value),
            None => return Err(error("internal error: a prologue finished outside a frame")),
        },
        Ok(index) => handles::return_jump(eval::pending_environment(context, index)?, value),
    };
    interp().visible = visible;
    Err(jump)
}

/// [`finish`] for the raw prologues.
pub(crate) unsafe fn finish_raw(frame: ClosureFrame, value: Sexp, visible: bool) -> R<Sexp> {
    handles::in_caller_scope(|context| {
        let value = handles::held(context, value);
        Ok(finish(context, frame, value, visible)?.raw())
    })
}

/// The value of the formal `symbol` in `frame`, supplied or defaulted, forced as evaluating the
/// name would; `None` when it has neither a value nor a default.
pub(crate) fn argument<'s>(
    context: &mut Cx<'s>,
    frame: ClosureFrame,
    symbol: Gc<'_, Symbol>,
) -> R<Option<Local<'s>>> {
    let environment = match handles::closure_frame_environment(context, frame) {
        Err(environment) => environment,
        Ok(index) => {
            let Some([(value, _)]) = handles::formal_slots(context, index, [symbol]) else {
                return Ok(None);
            };
            if handles::is_missing_argument(value) || handles::is_unbound(value) {
                return Ok(None);
            }
            let value = match value.downcast::<Promise>() {
                Some(promise) if handles::is_unbound(promise.result()) => {
                    let promise = context.root(promise);
                    eval::promise_value(context, promise)?
                }
                Some(promise) => context.root(promise.result()),
                None => context.root(value),
            };
            return Ok(Some(value));
        }
    };
    let Some(environment) = environment.downcast::<Environment>() else {
        return Ok(None);
    };
    match handles::frame_binding(context, environment, symbol) {
        Some(binding) if !handles::is_missing_argument(binding.content()) => {}
        _ => return Ok(None),
    }
    let symbol = handles::interned_symbol(symbol);
    eval::symbol_value(context, symbol, environment).map(Some)
}

/// [`argument`] for the raw prologues.
pub(crate) unsafe fn argument_raw(frame: ClosureFrame, symbol: Sexp) -> R<Option<Sexp>> {
    handles::in_caller_scope(|context| {
        Ok(argument(context, frame, Gc::adopt(symbol))?.map(Local::raw))
    })
}

/// A formal as a prologue finds it before forcing anything, read in one scope with no
/// allocation since.
#[derive(Clone, Copy)]
pub(crate) enum Formal<'c> {
    /// Left out by the call, so it holds its own default (as [`is_default`] decides): the
    /// binding's value, a default promise or no value at all. The fast paths run only for base's
    /// own closures, so a default that is a constant is known without forcing it, and forcing
    /// it would have no effect the caller could see.
    Default(Gc<'c>),
    /// Given by the call: the binding's value, usually a promise.
    Given(Gc<'c>),
}

/// The formals `symbols` of `frame`, unforced, which must be listed in the order the closure
/// declares them; `None` when one is not a formal there. A slot frame's formals are read in one
/// walk, where reading each with [`argument`] would walk them once per formal.
pub(crate) fn formals<'c, const N: usize>(
    context: &'c Cx<'_>,
    frame: ClosureFrame,
    symbols: [Gc<'_, Symbol>; N],
) -> Option<[Formal<'c>; N]> {
    let classify = |value: Gc<'c>, missing: bool| {
        if missing || handles::is_missing_argument(value) || handles::is_unbound(value) {
            Formal::Default(value)
        } else {
            Formal::Given(value)
        }
    };
    match handles::closure_frame_environment(context, frame) {
        Ok(index) => {
            let found = handles::formal_slots(context, index, symbols)?;
            Some(found.map(|(value, missing)| classify(value, missing)))
        }
        Err(environment) => {
            let environment = environment.downcast::<Environment>()?;
            let mut found = [Formal::Default(handles::unbound().read(context)); N];
            for (formal, symbol) in found.iter_mut().zip(symbols) {
                let binding = handles::frame_binding(context, environment, symbol)?;
                *formal = classify(binding.content(), binding.has_flag(gp::BINDING_MISSING));
            }
            Some(found)
        }
    }
}

/// A formal as [`formals_raw`] finds it ([`Formal`]).
#[derive(Clone, Copy)]
enum FormalRaw {
    Default(Sexp),
    Given(Sexp),
}

/// [`formals`] for the raw prologues.
unsafe fn formals_raw<const N: usize>(
    frame: ClosureFrame,
    symbols: [Sexp; N],
) -> Option<[FormalRaw; N]> {
    handles::reading(|context| {
        let found = formals(context, frame, symbols.map(|symbol| Gc::adopt(symbol)))?;
        Some(found.map(|formal| match formal {
            Formal::Default(value) => FormalRaw::Default(value.raw()),
            Formal::Given(value) => FormalRaw::Given(value.raw()),
        }))
    })
}

/// The value of a formal the call gave, forced as evaluating its name would ([`handles::force`]
/// on the handle types).
unsafe fn force_given_raw(value: Sexp) -> R<Sexp> {
    handles::in_caller_scope(|context| {
        let value = handles::held(context, value);
        Ok(handles::force(context, value)?.raw())
    })
}

/// Whether the formal `symbol` holds its own default, untouched: no value at all, or the default
/// the call bound because the argument was left out. An argument the caller passed on from its
/// own missing formal is not a default, because forcing it raises an error.
pub(crate) fn is_default(context: &Cx<'_>, frame: ClosureFrame, symbol: Gc<'_, Symbol>) -> bool {
    match handles::closure_frame_environment(context, frame) {
        Ok(index) => handles::formal_slots(context, index, [symbol])
            .is_none_or(|[(value, missing)]| missing || handles::is_missing_argument(value)),
        Err(environment) => environment
            .downcast::<Environment>()
            .and_then(|environment| handles::frame_binding(context, environment, symbol))
            .is_none_or(|binding| {
                handles::is_missing_argument(binding.content())
                    || binding.has_flag(gp::BINDING_MISSING)
            }),
    }
}

/// [`is_default`] for the raw prologues.
unsafe fn is_default_raw(frame: ClosureFrame, symbol: Sexp) -> R<bool> {
    Ok(handles::reading(|context| {
        is_default(context, frame, Gc::adopt(symbol))
    }))
}

/// Whether the call supplied the formal `symbol`, as `missing(symbol)` is false.
pub(crate) fn is_supplied(
    context: &mut Cx<'_>,
    frame: ClosureFrame,
    symbol: Gc<'_, Symbol>,
) -> R<bool> {
    let environment = match handles::closure_frame_environment(context, frame) {
        Ok(index) => {
            if let Some(supplied) = supplied_in_slot(context, (index, symbol)) {
                return supplied;
            }
            eval::frame_environment(context, index, Reify::Site(Site::Missing))?
        }
        Err(environment) => match environment.downcast::<Environment>() {
            Some(environment) => environment,
            None => return Err(error("internal error: a prologue ran outside a frame")),
        },
    };
    Ok(!eval::formal_is_missing(
        context,
        symbol,
        environment.read(context),
    )?)
}

/// [`is_supplied`] for the raw prologues.
unsafe fn is_supplied_raw(frame: ClosureFrame, symbol: Sexp) -> R<bool> {
    handles::in_caller_scope(|context| is_supplied(context, frame, Gc::adopt(symbol)))
}

/// Whether the slot of the formal `symbol` in the slot frame at `index` holds a supplied
/// argument, in one scope with the slot's read; `None` as for [`handles::formal_slots`].
fn supplied_in_slot(context: &Cx<'_>, (index, symbol): (usize, Gc<'_, Symbol>)) -> Option<R<bool>> {
    let [(value, missing)] = handles::formal_slots(context, index, [symbol])?;
    // A formal the call left out holds the missing marker, which needs no call to ask.
    if missing || handles::is_missing_argument(value) {
        return Some(Ok(false));
    }
    Some(eval::content_is_missing(context, value).map(|missing| !missing))
}

/// The tags and elements of the frame's `...`, unforced; `None` when one is an empty argument.
pub(crate) fn dots<'c>(
    context: &'c Cx<'_>,
    frame: ClosureFrame,
) -> Option<SmallVec<[(Gc<'c>, Gc<'c>); 8]>> {
    let list = match handles::closure_frame_environment(context, frame) {
        Ok(index) => eval::frame_dots(context, index),
        Err(environment) => environment
            .downcast::<Environment>()
            .and_then(|environment| {
                let dots = handles::symbol(|symbols| symbols.dots);
                handles::frame_binding(context, environment, dots)
            })
            .map(|binding| binding.content()),
    };
    let mut items = SmallVec::new();
    let Some(mut item) = list.filter(|list| list.r_type() == SexpType::Dots) else {
        return Some(items);
    };
    while matches!(item.r_type(), SexpType::Dots | SexpType::Pairlist)
        && let Some((value, tag, rest)) = handles::cell_fields(item)
    {
        if handles::is_missing_argument(value) {
            return None;
        }
        items.push((tag, value));
        item = rest;
    }
    Some(items)
}

/// [`dots`] for the raw prologues.
unsafe fn dots_raw(frame: ClosureFrame) -> R<Option<SmallVec<[(Sexp, Sexp); 8]>>> {
    Ok(handles::reading(|context| {
        let items = dots(context, frame)?;
        Some(
            items
                .iter()
                .map(|&(tag, value)| (tag.raw(), value.raw()))
                .collect(),
        )
    }))
}

/// Calls the builtin `function` with positional `args` from `frame`, for a kernel that reads
/// only its arguments.
pub(crate) fn kernel<'s>(
    context: &mut Cx<'s>,
    function: BuiltinFn,
    args: &[Local<'s>],
    frame: ClosureFrame,
) -> R<Local<'s>> {
    let args: SmallVec<[Tagged<'s>; 9]> = args
        .iter()
        .map(|&value| Tagged {
            tag: handles::null(),
            value,
        })
        .collect();
    handles::call_kernel(context, function, &args, frame)
}

/// [`kernel`] for the raw prologues.
pub(crate) unsafe fn kernel_raw(
    function: BuiltinFn,
    args: &[Sexp],
    frame: ClosureFrame,
) -> R<Sexp> {
    let args: SmallVec<[Arg; 9]> = args
        .iter()
        .map(|&value| Arg { tag: nil(), value })
        .collect();
    handles::in_caller_scope(|context| {
        let args = handles::tagged(context, &args);
        Ok(handles::call_kernel(context, function, args, frame)?.raw())
    })
}

/// A plain vector: atomic, with no class and no `dim`, which the set operations and `format`
/// treat without dispatch.
fn is_plain_atomic(context: &Cx<'_>, value: Local<'_>) -> bool {
    matches!(
        value.r_type(),
        SexpType::Logical
            | SexpType::Integer
            | SexpType::Real
            | SexpType::Complex
            | SexpType::String
    ) && !handles::is_object(value)
        && handles::get_attribute(context, value, handles::symbol(|symbols| symbols.dim)).r_type()
            == SexpType::Nil
}

/// [`is_plain_atomic`] for the raw prologues.
unsafe fn is_plain_atomic_raw(value: Sexp) -> bool {
    handles::reading(|context| is_plain_atomic(context, handles::held(context, value)))
}

fn is_ascii(text: Gc<'_, Chars>) -> bool {
    !handles::is_na(text) && text.bytes().is_ascii()
}

/// `match.arg(arg, choices, several.ok = FALSE)` for one string, or for `arg` left at the
/// choices themselves. With `choices` missing it evaluates the caller's default for `arg` in
/// the caller's frame, as the R body does through `sys.function(sys.parent())`.
unsafe fn do_match_arg(call: &Call<'_>) -> R<Sexp> {
    let frame = ClosureFrame::of(call);
    if !is_default_raw(frame, symbols().several_ok)? {
        return decline_raw();
    }
    // The R body evaluates a missing `choices` before it forces `arg`, and a supplied one after.
    let defaulted = if is_supplied_raw(frame, symbols().choices)? {
        None
    } else {
        let Some(choices) = default_choices(frame)? else {
            return decline_raw();
        };
        Some(choices)
    };
    let Some(arg) = argument_raw(frame, symbols().arg)? else {
        return decline_raw();
    };
    if arg.kind() != SexpType::String || arg.attrib() != nil() {
        return decline_raw();
    }
    let choices = match defaulted {
        Some(choices) => choices,
        None => match argument_raw(frame, symbols().choices)? {
            Some(choices) => choices,
            None => return decline_raw(),
        },
    };
    if choices.kind() != SexpType::String || choices.attrib() != nil() {
        return decline_raw();
    }
    let result = values::alloc(SexpType::String, 1)?;
    if length(arg) >= 1 && sort::identical(arg, choices, &IdenticalFlags::default()) {
        crate::heap().set_element(result, 0, arg.element(0));
        return finish_raw(frame, result, true);
    }
    if length(arg) != 1 {
        return decline_raw();
    }
    let target = arg.element(0);
    if !is_ascii(Gc::adopt(target)) || target.bytes().is_empty() {
        return decline_raw();
    }
    let count = length(choices);
    let mut found = None;
    for index in 0..count {
        let choice = choices.element(index);
        if !is_ascii(Gc::adopt(choice)) {
            return decline_raw();
        }
        if choice.bytes() == target.bytes() {
            found = Some(index);
            break;
        }
    }
    if found.is_none() {
        let mut partial =
            (0..count).filter(|&index| choices.element(index).bytes().starts_with(target.bytes()));
        if let (Some(index), None) = (partial.next(), partial.next()) {
            found = Some(index);
        }
    }
    let Some(index) = found else {
        return decline_raw();
    };
    crate::heap().set_element(result, 0, choices.element(index));
    finish_raw(frame, result, true)
}

/// The default of the caller's formal that `arg` names, when that default is a character
/// constant or a `c()` of character constants and `c` is base's in the caller's frame. Neither
/// frame needs an environment for it: the constant is built as evaluating it would build it,
/// and a declined fast path lets the R body evaluate it again, which is safe for a constant.
unsafe fn default_choices(frame: ClosureFrame) -> R<Option<Sexp>> {
    let (own, promise) = match frame.resolve() {
        Ok(index) => match eval::slot_formal(index, symbols().arg) {
            Some((value, _)) => (index, value),
            None => return Ok(None),
        },
        Err(env) => {
            let (Some(index), Some(cell)) = (
                crate::envir::frame_of(env),
                crate::heap().frame_cell(env, symbols().arg),
            ) else {
                return Ok(None);
            };
            (index, cell.cdr())
        }
    };
    if promise.kind() != SexpType::Promise || promise.cdr().kind() != SexpType::Symbol {
        return Ok(None);
    }
    let name = promise.cdr();
    let parent = crate::envir::sys_parent_number(1, Some(own));
    if parent == 0 {
        return Ok(None);
    }
    let caller = parent as usize - 1;
    let function = interp().frames[caller].function.raw();
    if function.kind() != SexpType::Closure {
        return Ok(None);
    }
    let mut formal = function.car();
    while formal.kind() == SexpType::Pairlist && formal.tag() != name {
        formal = formal.cdr();
    }
    if formal.kind() != SexpType::Pairlist {
        return Ok(None);
    }
    let default = formal.car();
    let is_text = |value: Sexp| value.kind() == SexpType::String && value.attrib() == nil();
    if is_text(default) {
        return Ok(Some(default));
    }
    if default.kind() != SexpType::Language || default.car() != symbols().c {
        return Ok(None);
    }
    let mut count = 0;
    let mut item = default.cdr();
    while item.kind() == SexpType::Pairlist {
        if item.tag() != nil() || !is_text(item.car()) {
            return Ok(None);
        }
        count += length(item.car());
        item = item.cdr();
    }
    if !calls_base_c(caller)? {
        return Ok(None);
    }
    let choices = values::alloc(SexpType::String, count)?;
    crate::heap().root(choices);
    let mut position = 0;
    let mut item = default.cdr();
    while item.kind() == SexpType::Pairlist {
        let text = item.car();
        for index in 0..length(text) {
            crate::heap().set_element(choices, position, text.element(index));
            position += 1;
        }
        item = item.cdr();
    }
    Ok(Some(choices))
}

/// Whether `c` names base's `c` in the frame at `index`, found without making the frame's
/// environment. A slot frame that has any local `c` declines, whatever the binding holds.
unsafe fn calls_base_c(index: usize) -> R<bool> {
    let heap = crate::heap();
    let symbol = symbols().c;
    let frame = &interp().frames[index];
    let scope = if frame.env.raw() != nil() || frame.slots == crate::NO_SLOTS {
        frame.env.raw()
    } else {
        let names = frame
            .function
            .raw()
            .cdr()
            .cdr()
            .element(crate::bytecode::SLOTS)
            .element(1);
        let header = frame.slots as usize;
        for slot in 0..length(names) {
            if names.element(slot) == symbol
                && *crate::bytecode::register_address(header + 1 + slot) != values::unbound()
            {
                return Ok(false);
            }
        }
        frame.function.raw().tag()
    };
    if scope == nil() {
        return Ok(false);
    }
    let Some(base) = heap.frame_cell(heap.known().base_env, symbol) else {
        return Ok(false);
    };
    Ok(eval::find_fun(symbol, scope)? == base.cdr())
}

/// `stopifnot(...)` when every expression is all `TRUE`. The first that is not leaves the R body
/// to build the error from its call.
unsafe fn do_stopifnot(call: &Call<'_>) -> R<Sexp> {
    let frame = ClosureFrame::of(call);
    if is_supplied_raw(frame, symbols().exprs)? || is_supplied_raw(frame, symbols().expr_object)? {
        return decline_raw();
    }
    let Some(items) = dots_raw(frame)? else {
        return decline_raw();
    };
    for (_, item) in items {
        let value = eval::value_of(item)?;
        if value.kind() != SexpType::Logical || value.is_object() {
            return decline_raw();
        }
        let all_true = values::ints(value).iter().all(|&element| element == 1);
        crate::unwind::raise_parked()?;
        if !all_true {
            return decline_raw();
        }
    }
    finish_raw(frame, nil(), false)
}

/// `Reduce(f, x, init, right, accumulate)` over a plain vector and with `f` a closure or a
/// builtin. The R body calls `forceAndCall(2, f, init, x[[i]])` per element, which builds a
/// call and evaluates `x[[i]]` through the evaluator each time; this loop reads the element
/// directly and passes both arguments as forced promises of the same expressions, so `f` sees
/// the same call, the same `substitute()` results and the same frame variables `init` and `i`.
unsafe fn do_reduce(call: &Call<'_>) -> R<Sexp> {
    let frame = call.env()?;
    let missing_init = !is_supplied_raw(ClosureFrame::env_raw(frame), symbols().init)?;
    let Some(x) = argument_raw(ClosureFrame::env_raw(frame), symbols().x)? else {
        return decline_raw();
    };
    // `is.vector(x) && !is.object(x)`, and `length(x)` cannot dispatch.
    let plain = matches!(
        x.kind(),
        SexpType::Logical
            | SexpType::Integer
            | SexpType::Real
            | SexpType::Complex
            | SexpType::String
            | SexpType::Raw
            | SexpType::List
    ) && !x.is_object()
        && (x.kind() != SexpType::List || !x.is_altrep())
        && only_names(x);
    let count = length(x);
    if !plain || count == 0 {
        return decline_raw();
    }
    // `match.fun(f)` returns a function as it is.
    let Some(function) = argument_raw(ClosureFrame::env_raw(frame), symbols().f)? else {
        return decline_raw();
    };
    if !matches!(function.kind(), SexpType::Closure | SexpType::Builtin) {
        return decline_raw();
    }
    // The R body reads `right` before `accumulate` when `init` is missing, and after otherwise.
    // A flag that is not TRUE or FALSE stops the R body with an error before it reads the
    // other one, so the prologue declines before forcing it.
    let (right, accumulate) = if missing_init {
        let Some(right) = flag(ClosureFrame::env_raw(frame), symbols().right)? else {
            return decline_raw();
        };
        (
            right,
            flag(ClosureFrame::env_raw(frame), symbols().accumulate)?,
        )
    } else {
        let Some(accumulate) = flag(ClosureFrame::env_raw(frame), symbols().accumulate)? else {
            return decline_raw();
        };
        let Some(right) = flag(ClosureFrame::env_raw(frame), symbols().right)? else {
            return decline_raw();
        };
        (right, Some(accumulate))
    };
    let Some(accumulate) = accumulate else {
        return decline_raw();
    };
    let symbols = symbols();
    let heap = crate::heap();
    heap.root(x);
    let init_symbol = symbols.init;
    let i_symbol = symbols.i;
    eval::define(
        symbols.mis,
        values::scalar_logical(missing_init as i32)?,
        frame,
    )?;
    eval::define(symbols.len, values::scalar_integer(count as i32)?, frame)?;
    eval::define(symbols.f, function, frame)?;
    let element_call = values::call(symbols.bracket2, &[symbols.x, i_symbol])?;
    heap.root(element_call);
    let arguments = if right {
        [element_call, init_symbol]
    } else {
        [init_symbol, element_call]
    };
    let inner_call = values::call(symbols.f, &arguments)?;
    heap.root(inner_call);
    let positions = if !missing_init {
        0..count
    } else if right {
        0..count - 1
    } else {
        1..count
    };
    if missing_init {
        let first = if right { count } else { 1 };
        let index = values::scalar_integer(first as i32)?;
        heap.root(index);
        let value = crate::subset::subset2(x, &[index], Some(true), element_call)?;
        eval::define(init_symbol, value, frame)?;
    } else if argument_raw(ClosureFrame::env_raw(frame), symbols.init)?.is_none() {
        return decline_raw();
    }
    // With `accumulate`, `out` holds `len` slots and `out[[slot]] <- init` stores the running
    // value. The store writes the slot directly while `out` is unshared and `init` is not NULL
    // (which deletes the slot), and evaluates the assignment itself otherwise.
    let out_symbol = values::install("out")?;
    let slots = positions.len() + 1;
    let store = |slot: usize| -> R<()> {
        let value = eval::value_of(eval::find_var_in_frame(init_symbol, frame)?)?;
        let out = eval::value_of(eval::find_var_in_frame(out_symbol, frame)?)?;
        if value != nil()
            && out.kind() == SexpType::List
            && !out.is_altrep()
            && !values::maybe_shared(out)
            && slot <= length(out)
        {
            crate::heap().set_element(out, slot - 1, value);
            return Ok(());
        }
        let slot = values::scalar_integer(slot as i32)?;
        crate::heap().root(slot);
        let target = values::call(symbols.bracket2, &[out_symbol, slot])?;
        crate::heap().root(target);
        let assignment = values::call(symbols.assign, &[target, init_symbol])?;
        crate::heap().root(assignment);
        eval::eval(assignment, frame).map(drop)
    };
    if accumulate {
        eval::define(symbols.len, values::scalar_integer(slots as i32)?, frame)?;
        eval::define(out_symbol, values::alloc(SexpType::List, slots)?, frame)?;
        if right {
            store(slots)?;
        } else if missing_init {
            store(1)?;
        }
    }
    // `i` is bound to one integer updated in place, as `lapply` does, until `f` keeps or
    // rebinds it (its reference count changes), and a list's elements are read directly.
    let mut index = values::scalar_integer(0)?;
    heap.root(index);
    eval::define(i_symbol, index, frame)?;
    let mut bound_refcount = index.refcount();
    let mut step = |position: usize| -> R<()> {
        if index.refcount() != bound_refcount {
            index = values::scalar_integer(0)?;
            crate::heap().root(index);
            eval::define(i_symbol, index, frame)?;
            bound_refcount = index.refcount();
        }
        index.slice_mut::<i32>()[0] = position as i32 + 1;
        // `f` can rebind or remove `x` in this frame, and the body reads `x[[i]]` on every step.
        let bound = eval::find_var_in_frame(symbols.x, frame)?;
        let element = if bound == values::unbound() || eval::value_of(bound)? != x {
            eval::eval(element_call, frame)?
        } else if x.kind() == SexpType::List {
            x.element(position)
        } else {
            crate::subset::subset2(x, &[index], Some(true), element_call)?
        };
        crate::heap().root(element);
        // `for (i in ind) { out[[i]] <- init; init <- f(init, x[[i]]) }` stores before calling.
        let store_before = accumulate && !missing_init && !right;
        if store_before {
            store(position + 1)?;
        }
        let init = eval::find_var_in_frame(init_symbol, frame)?;
        let init = eval::value_of(init)?;
        let values = if right {
            [element, init]
        } else {
            [init, element]
        };
        let value = eval::call_with_values(inner_call, function, &values, frame)?;
        eval::define(init_symbol, value, frame)?;
        if accumulate && !store_before {
            store(position + 1)?;
        }
        Ok(())
    };
    if right {
        for position in positions.rev() {
            crate::scope(|| step(position))?;
        }
    } else {
        for position in positions {
            crate::scope(|| step(position))?;
        }
    }
    if !accumulate {
        let value = eval::value_of(eval::find_var_in_frame(init_symbol, frame)?)?;
        return finish_raw(ClosureFrame::env_raw(frame), value, true);
    }
    if !missing_init && !right {
        store(slots)?;
    }
    let out = eval::value_of(eval::find_var_in_frame(out_symbol, frame)?)?;
    // `if (all(lengths(out) == 1L) && simplify) out <- unlist(out, recursive = FALSE)`: with no
    // element an object (whose `length` and `unlist` could dispatch) the test reads lengths
    // directly, and `simplify` is forced only when every length is one, as `&&` does.
    let simplify_symbol = values::install("simplify")?;
    let tail = |frame: Sexp| -> R<Sexp> {
        let tail = crate::lower::parse_text(
            "if (all(lengths(out) == 1L) && simplify) out <- unlist(out, recursive = FALSE)\nout",
            "<Reduce>",
        )?;
        crate::heap().root(tail);
        let mut value = nil();
        for position in 0..length(tail) {
            value = eval::eval(tail.element(position), frame)?;
        }
        Ok(value)
    };
    let plain = out.kind() == SexpType::List
        && !out.is_object()
        && (0..length(out)).all(|position| {
            let element = out.element(position);
            (element.kind().is_atomic() || element.kind() == SexpType::List) && !element.is_object()
        });
    if !plain {
        return finish_raw(ClosureFrame::env_raw(frame), tail(frame)?, true);
    }
    if (0..length(out)).all(|position| length(out.element(position)) == 1) {
        match flag(ClosureFrame::env_raw(frame), simplify_symbol)? {
            Some(true) => {}
            Some(false) => return finish_raw(ClosureFrame::env_raw(frame), out, true),
            None => return finish_raw(ClosureFrame::env_raw(frame), tail(frame)?, true),
        }
        let no = values::scalar_bool(false)?;
        crate::heap().root(no);
        let yes = values::scalar_bool(true)?;
        crate::heap().root(yes);
        let value = kernel_raw(
            crate::combine::do_unlist,
            &[out, no, yes],
            ClosureFrame::env_raw(frame),
        )?;
        eval::define(out_symbol, value, frame)?;
        return finish_raw(ClosureFrame::env_raw(frame), value, true);
    }
    finish_raw(ClosureFrame::env_raw(frame), out, true)
}

/// Whether `value` has no attribute other than `names`, as `is.vector` requires.
unsafe fn only_names(value: Sexp) -> bool {
    let mut cell = value.attrib();
    while cell.kind() == SexpType::Pairlist {
        if cell.tag() != symbols().names {
            return false;
        }
        cell = cell.cdr();
    }
    true
}

/// The formal `name` forced as `if (name)` reads it, when it is a single `TRUE` or `FALSE`.
unsafe fn flag(frame: ClosureFrame, symbol: Sexp) -> R<Option<bool>> {
    let Some(value) = argument_raw(frame, symbol)? else {
        return Ok(None);
    };
    if value.kind() != SexpType::Logical || length(value) != 1 || value.attrib() != nil() {
        return Ok(None);
    }
    Ok(match values::ints(value)[0] {
        NA_LOGICAL => None,
        flag => Some(flag != 0),
    })
}

/// `setdiff(x, y)` of plain vectors: `unique(x)` without names, less the elements `y` has.
unsafe fn do_setdiff(call: &Call<'_>) -> R<Sexp> {
    let frame = ClosureFrame::of(call);
    let Some(x) = argument_raw(frame, symbols().x)? else {
        return decline_raw();
    };
    if x == nil() {
        return finish_raw(frame, nil(), true);
    }
    let Some(y) = argument_raw(frame, symbols().y)? else {
        return decline_raw();
    };
    if !is_plain_atomic_raw(x) || !(y == nil() || is_plain_atomic_raw(y)) {
        return decline_raw();
    }
    let no = values::scalar_bool(false)?;
    crate::heap().root(no);
    let none = values::logical_vector(&[NA_LOGICAL])?;
    crate::heap().root(none);
    let unique_x = kernel_raw(sort::do_unique, &[x, no, no, none], frame)?;
    values::set_attr(unique_x, symbols().names, nil())?;
    let unique_y = kernel_raw(sort::do_unique, &[y, no, no, none], frame)?;
    let zero = values::scalar_integer(0)?;
    crate::heap().root(zero);
    let positions = kernel_raw(sort::do_match, &[unique_x, unique_y, zero, nil()], frame)?;
    let kept: Vec<usize> = values::ints(positions)
        .iter()
        .enumerate()
        .filter_map(|(index, &position)| (position == 0).then_some(index))
        .collect();
    let result = if kept.len() == length(unique_x) {
        unique_x
    } else {
        crate::subset::select_elements(unique_x, &kept)?
    };
    finish_raw(frame, result, true)
}

/// `intersect(x, y)` of plain vectors: the elements of `unique(x)` without names that `y` has,
/// in the type `c()` gives `x` and `y` together. R's body asks `.set_ops_need_as_vector()`
/// first, which costs two `tryCatch()` calls, and for plain vectors its answer cannot change the
/// result because `unique()` drops every attribute.
unsafe fn do_intersect(call: &Call<'_>) -> R<Sexp> {
    let frame = ClosureFrame::of(call);
    let Some(x) = argument_raw(frame, symbols().x)? else {
        return decline_raw();
    };
    if x == nil() {
        return finish_raw(frame, nil(), true);
    }
    let Some(y) = argument_raw(frame, symbols().y)? else {
        return decline_raw();
    };
    if y == nil() {
        return finish_raw(frame, nil(), true);
    }
    if !is_plain_atomic_raw(x) || !is_plain_atomic_raw(y) {
        return decline_raw();
    }
    // `c()` turns numbers into strings with its own formatting, and complex numbers have their
    // own rules; those mixes keep the R body.
    let mixed = x.kind() != y.kind();
    let text_or_complex = |kind: SexpType| matches!(kind, SexpType::String | SexpType::Complex);
    if mixed && (text_or_complex(x.kind()) || text_or_complex(y.kind())) {
        return decline_raw();
    }
    let no = values::scalar_bool(false)?;
    crate::heap().root(no);
    let none = values::logical_vector(&[NA_LOGICAL])?;
    crate::heap().root(none);
    let unique_x = kernel_raw(sort::do_unique, &[x, no, no, none], frame)?;
    values::set_attr(unique_x, symbols().names, nil())?;
    let unique_y = kernel_raw(sort::do_unique, &[y, no, no, none], frame)?;
    let zero = values::scalar_integer(0)?;
    crate::heap().root(zero);
    let positions = kernel_raw(sort::do_match, &[unique_x, unique_y, zero, nil()], frame)?;
    let kept: Vec<usize> = values::ints(positions)
        .iter()
        .enumerate()
        .filter_map(|(index, &position)| (position > 0).then_some(index))
        .collect();
    let mut result = if kept.len() == length(unique_x) {
        unique_x
    } else {
        crate::subset::select_elements(unique_x, &kept)?
    };
    // Logical, integer and double rank in that order for `c()`.
    let rank = |kind: SexpType| match kind {
        SexpType::Logical => 0,
        SexpType::Integer => 1,
        _ => 2,
    };
    if mixed && rank(y.kind()) > rank(x.kind()) {
        crate::heap().root(result);
        result = crate::coerce::coerce_vector(result, y.kind())?;
    }
    finish_raw(frame, result, true)
}

/// `Sys.getenv(x, unset, names)` of a character vector `x`, a single string or `NA` for
/// `unset`, and a single logical for `names`: the values, named by `x` when `names` asks for
/// it, without the closure's `structure()` call.
unsafe fn do_sys_getenv(call: &Call<'_>) -> R<Sexp> {
    let frame = ClosureFrame::of(call);
    let symbols = symbols();
    let Some(x) = argument_raw(frame, symbols.x)? else {
        return decline_raw();
    };
    // An empty `x` lists the whole environment, which `structure()` names with `NA`s.
    if x.kind() != SexpType::String || x.attrib() != nil() || length(x) == 0 {
        return decline_raw();
    }
    let Some(unset) = argument_raw(frame, symbols.unset)? else {
        return decline_raw();
    };
    if length(unset) != 1 || unset.attrib() != nil() {
        return decline_raw();
    }
    let unset = match unset.kind() {
        SexpType::String => unset,
        SexpType::Logical if values::ints(unset)[0] == NA_LOGICAL => {
            let text = values::scalar_string_charsxp(values::na_string())?;
            crate::heap().root(text);
            text
        }
        _ => return decline_raw(),
    };
    let Some(names) = argument_raw(frame, symbols.names)? else {
        return decline_raw();
    };
    if names.kind() != SexpType::Logical || length(names) != 1 || names.attrib() != nil() {
        return decline_raw();
    }
    let named = match values::ints(names)[0] {
        NA_LOGICAL => length(x) > 1,
        flag => flag != 0,
    };
    let value = kernel_raw(crate::system::do_sys_getenv, &[x, unset], frame)?;
    if named {
        values::set_attr(value, symbols.names, x)?;
    }
    finish_raw(frame, value, true)
}

/// Unix `Sys.which(names)` for a character vector without attributes: each name's program as
/// `which` reports it, or "", named by the names. Base R runs `which` through `system()` once per
/// name, which costs a shell each and fails outright where `PATH` holds no `sh`, as when utils'
/// `.onLoad` asks for `uname` on such a `PATH`.
unsafe fn do_sys_which(call: &Call<'_>) -> R<Sexp> {
    if !cfg!(unix) {
        return decline_raw();
    }
    let frame = ClosureFrame::of(call);
    let Some(names) = argument_raw(frame, install("names")?)? else {
        return decline_raw();
    };
    if names.kind() != SexpType::String || names.attrib() != nil() || length(names) == 0 {
        return decline_raw();
    }
    let count = length(names);
    let result = values::alloc(SexpType::String, count)?;
    crate::heap().root(result);
    for index in 0..count {
        let found = match values::string_at(names, index) {
            None => values::na_string(),
            Some(name) => {
                #[cfg(unix)]
                let path = crate::system::which(&name);
                #[cfg(not(unix))]
                let path: Option<std::path::PathBuf> = None;
                values::mkchar(
                    &path
                        .map(|path| path.display().to_string())
                        .unwrap_or_default(),
                )?
            }
        };
        values::set_elt(result, index, found);
    }
    values::set_attr(result, symbols().names, names)?;
    finish_raw(frame, result, true)
}

/// `Sys.setenv(...)` where every argument is named and is a single string, so `unlist()` and
/// `as.character()` leave the values as they are.
unsafe fn do_sys_setenv(call: &Call<'_>) -> R<Sexp> {
    let frame = ClosureFrame::of(call);
    let Some(items) = dots_raw(frame)? else {
        return decline_raw();
    };
    if items.is_empty() || items.iter().any(|&(tag, _)| tag == nil()) {
        return decline_raw();
    }
    let mut new_values: SmallVec<[Sexp; 8]> = SmallVec::new();
    // `list(...)` forces every element before any is looked at.
    for &(_, item) in &items {
        let value = eval::value_of(item)?;
        crate::heap().root(value);
        new_values.push(value);
    }
    if new_values.iter().any(|&value| {
        value.kind() != SexpType::String || length(value) != 1 || value.attrib() != nil()
    }) {
        return decline_raw();
    }
    let names = values::alloc(SexpType::String, items.len())?;
    crate::heap().root(names);
    let strings = values::alloc(SexpType::String, items.len())?;
    crate::heap().root(strings);
    for (index, (&(tag, _), &value)) in items.iter().zip(&new_values).enumerate() {
        let name = tag.car();
        if name.bytes().is_empty() {
            return decline_raw();
        }
        values::set_elt(names, index, name);
        values::set_elt(strings, index, value.element(0));
    }
    let value = kernel_raw(crate::system::do_sys_setenv, &[names, strings], frame)?;
    finish_raw(frame, value, false)
}

/// Attribute names `structure()` sets through `attributes<-` with no check that could fail or
/// convert the object: everything but the attributes R validates.
fn sets_unchecked(name: &[u8]) -> bool {
    !matches!(
        name,
        b".Dim"
            | b".Dimnames"
            | b".Names"
            | b".Tsp"
            | b".Label"
            | b"dim"
            | b"dimnames"
            | b"names"
            | b"tsp"
            | b"levels"
            | b"comment"
            | b"row.names"
            | b"class"
    )
}

/// `structure(.Data, ...)` when every attribute is named and is either a plain one, `names` that
/// need no coercion, or a `class` that is a character vector without `"factor"`.
unsafe fn do_structure(call: &Call<'_>) -> R<Sexp> {
    let frame = ClosureFrame::of(call);
    let Some(data) = argument_raw(frame, symbols().dot_data)? else {
        return decline_raw();
    };
    if data == nil() {
        return decline_raw();
    }
    let Some(items) = dots_raw(frame)? else {
        return decline_raw();
    };
    if items.is_empty() {
        return finish_raw(frame, data, true);
    }
    let mut attributes: SmallVec<[(Sexp, Sexp); 8]> = SmallVec::new();
    for &(tag, _) in &items {
        if tag == nil() {
            return decline_raw();
        }
    }
    // `list(...)` forces every element before any is looked at.
    for &(tag, item) in &items {
        let value = eval::value_of(item)?;
        attributes.push((tag, value));
    }
    for &(tag, value) in &attributes {
        let name = values::symbol_name(tag);
        if name.as_bytes() == b"class" {
            let factor = value.kind() == SexpType::String
                && (0..length(value)).any(|index| value.element(index).bytes() == b"factor");
            // The R body's `any(class == "factor")` fails on an NA element.
            let na = value.kind() == SexpType::String
                && (0..length(value)).any(|index| value.element(index) == values::na_string());
            if value.kind() != SexpType::String || value.attrib() != nil() || factor || na {
                return decline_raw();
            }
        } else if name.as_bytes() == b"names" {
            // `names<-` coerces, pads a shorter value with NA and rejects a longer one; a plain
            // character vector of the vector's own length needs none of that.
            let plain = value == nil()
                || (value.kind() == SexpType::String
                    && value.attrib() == nil()
                    && length(value) == length(data));
            let vector = matches!(
                data.kind(),
                SexpType::Logical
                    | SexpType::Integer
                    | SexpType::Real
                    | SexpType::Complex
                    | SexpType::String
                    | SexpType::Raw
                    | SexpType::List
                    | SexpType::Expression
            );
            if !plain || !vector {
                return decline_raw();
            }
        } else if !sets_unchecked(name.as_bytes()) {
            return decline_raw();
        }
    }
    // `attributes(.Data) <- c(attributes(.Data), list(...))` clears the attributes and adds them
    // back with `dim` first, so setting the new ones in place is the same unless that moves an
    // existing `dim`. `attributes()` lists `names` first, so its position cannot be observed.
    let symbols = symbols();
    let mut before_dim = false;
    let mut cell = data.attrib();
    while cell != nil() {
        if cell.tag() == symbols.dim && before_dim {
            return decline_raw();
        }
        before_dim |= cell.tag() != symbols.names;
        cell = cell.cdr();
    }
    // The R body's `attributes(.Data) <- ...` copies a shared `.Data` under a wrapper.
    let result = crate::subset::modifiable_attributes(data)?;
    crate::heap().root(result);
    // The R body reinstalls `dimnames` through `attributes<-`, and GNU R's `dimnamesgets` copies
    // a list that something else references, so the result always owns its dimnames list. C
    // code relies on that: xts's `dimnames<-` method clears the row names by writing into the
    // list it is given, which must not reach the object `structure()` was called on.
    let dimnames = values::get_attr(result, symbols.dimnames);
    if dimnames.kind() == SexpType::List {
        values::set_attr(
            result,
            symbols.dimnames,
            values::shallow_duplicate(dimnames)?,
        )?;
    }
    for &(tag, value) in &attributes {
        crate::subset::set_attribute_checked(result, tag, value, call.call)?;
    }
    finish_raw(frame, result, true)
}

/// `format.default(x, ...)` of a logical, numeric or complex `x` with every mark, `justify`,
/// `zero.print` and `drop0trailing` left at its default, where `prettyNum()` returns what the
/// `format` internal made unchanged.
unsafe fn do_format_default(call: &Call<'_>) -> R<Sexp> {
    let frame = ClosureFrame::of(call);
    let symbols = symbols();
    for symbol in [
        symbols.justify,
        symbols.big_mark,
        symbols.big_interval,
        symbols.small_mark,
        symbols.small_interval,
        symbols.zero_print,
        symbols.drop0trailing,
    ] {
        if !is_default_raw(frame, symbol)? {
            return decline_raw();
        }
    }
    match dots_raw(frame)? {
        Some(items) if items.is_empty() => {}
        _ => return decline_raw(),
    }
    let Some(x) = argument_raw(frame, symbols.x)? else {
        return decline_raw();
    };
    if !matches!(
        x.kind(),
        SexpType::Logical | SexpType::Integer | SexpType::Real | SexpType::Complex
    ) {
        return decline_raw();
    }
    let mut args: SmallVec<[Sexp; 9]> = SmallVec::new();
    args.push(x);
    for symbol in [symbols.trim, symbols.digits, symbols.nsmall, symbols.width] {
        let Some(value) = argument_raw(frame, symbol)? else {
            return decline_raw();
        };
        args.push(value);
    }
    let justify_none = values::scalar_integer(3)?;
    crate::heap().root(justify_none);
    args.push(justify_none);
    for symbol in [symbols.na_encode, symbols.scientific, symbols.decimal_mark] {
        let Some(value) = argument_raw(frame, symbol)? else {
            return decline_raw();
        };
        args.push(value);
    }
    let decimal_mark = args[8];
    // A mark other than one column warns, and the warning names `prettyNum()`'s call, which only
    // the R body has. An empty mark also makes `prettyNum()` warn that it equals the big mark.
    if decimal_mark.kind() != SexpType::String
        || decimal_mark.is_object()
        || length(decimal_mark) != 1
        || decimal_mark.element(0) == values::na_string()
        || crate::format::display_width(&values::char_str(decimal_mark.element(0))) != 1
    {
        return decline_raw();
    }
    // A bad argument makes the internal fail; the R body then reports it from its own call.
    let result = match kernel_raw(crate::format::do_format, &args, frame) {
        Ok(result) => result,
        Err(Unwind::Error(_)) => return decline_raw(),
        Err(other) => return Err(other),
    };
    finish_raw(frame, result, true)
}

/// `formatC()` on a plain integer or double vector, with no `mode`, a `flag` made of
/// `[0+- #'I]`, any format but `"s"`, and at most a big mark among the marks. The R body checks
/// its arguments, sizes a buffer with `pmax()` that ry's internal does not need, and inserts a
/// big mark through `prettyNum()`'s string surgery in R. The prologue forces the arguments in
/// the order the body and `prettyNum()` force them, computes the same `width` and `digits`,
/// calls the same internal and inserts the mark itself. Every warning and error comes from the
/// R body.
unsafe fn do_format_c(call: &Call<'_>) -> R<Sexp> {
    let frame = ClosureFrame::of(call);
    let symbols = symbols();
    let Some(
        [
            x,
            digits,
            width,
            format,
            flag,
            mode,
            big_mark,
            big_interval,
            small_mark,
            decimal_mark,
            preserve_width,
            zero_print,
            drop0trailing,
        ],
    ) = formals_raw(
        frame,
        [
            symbols.x,
            symbols.digits,
            symbols.width,
            symbols.format,
            symbols.flag,
            symbols.mode,
            symbols.big_mark,
            symbols.big_interval,
            symbols.small_mark,
            symbols.decimal_mark,
            symbols.preserve_width,
            symbols.zero_print,
            symbols.drop0trailing,
        ],
    )
    else {
        return decline_raw();
    };
    let FormalRaw::Given(x) = x else {
        return decline_raw();
    };
    let x = force_given_raw(x)?;
    if !matches!(x.kind(), SexpType::Integer | SexpType::Real) || x.attrib() != nil() {
        return decline_raw();
    }
    let flag_text = match flag {
        FormalRaw::Default(_) => Cow::Borrowed(""),
        FormalRaw::Given(flag) => match string_scalar(force_given_raw(flag)?) {
            Some(text) => text,
            None => return decline_raw(),
        },
    };
    if !flag_text.bytes().all(|byte| b"0+- #'I".contains(&byte)) {
        return decline_raw();
    }
    let count = length(x);
    if count == 0 {
        return finish_raw(frame, values::alloc(SexpType::String, 0)?, true);
    }
    if let FormalRaw::Given(mode) = mode
        && force_given_raw(mode)? != nil()
    {
        return decline_raw();
    }
    // A format passed on from the caller's own missing formal makes the body's `is.null(format)`
    // fail, and the error is the body's to raise.
    let format = match format {
        FormalRaw::Default(_) => nil(),
        FormalRaw::Given(format) if eval::value_is_missing(format)? => return decline_raw(),
        FormalRaw::Given(format) => force_given_raw(format)?,
    };
    let format = if format == nil() {
        if x.kind() == SexpType::Integer {
            "d"
        } else {
            "g"
        }
    } else {
        match string_scalar(format).as_deref() {
            Some("d") => "d",
            Some("f") => "f",
            Some("e") => "e",
            Some("E") => "E",
            Some("g") => "g",
            Some("G") => "G",
            Some("fg") => "fg",
            _ => return decline_raw(),
        }
    };
    let integer = format == "d";
    let Some(vector) = finite_copy(values::materialize(x)?, integer)? else {
        return decline_raw();
    };
    let FiniteCopy { vector, specials } = vector;
    let Some(width) = optional_whole_number(given_or(width, nil())?) else {
        return decline_raw();
    };
    let Some(digits) = optional_whole_number(given_or(digits, nil())?) else {
        return decline_raw();
    };
    let width = if width.is_none() && digits.is_none() {
        Some(1)
    } else {
        width
    };
    let digits = match digits {
        None if integer => 2,
        None => 4,
        Some(digits) if digits < 0 => 6,
        // `digits` above `.Machine`'s limit for the format warns.
        Some(digits) if digits > if format == "f" { 324 } else { 50 } => return decline_raw(),
        Some(digits) => digits,
    };
    let width = match width {
        None => digits + 1,
        Some(0) => digits,
        Some(width) => width,
    };
    let internal_digits = if digits > 0 && flag_text.contains('#') {
        -digits
    } else {
        digits
    };
    let result = crate::format::format_c_vector(
        vector,
        if integer { "integer" } else { "double" },
        width,
        internal_digits,
        format,
        &flag_text,
    )?;
    crate::heap().root(result);
    if !specials.is_empty() {
        let left = width < 0 || flag_text == "-";
        let field = specials
            .iter()
            .map(|(_, label)| label.len())
            .fold(width.unsigned_abs() as usize, usize::max);
        for &(index, label) in &specials {
            let padding = " ".repeat(field - label.len());
            let text = if left {
                format!("{label}{padding}")
            } else {
                format!("{padding}{label}")
            };
            values::set_mkchar(result, index, &text)?;
        }
    }
    let big_mark = match big_mark {
        FormalRaw::Default(_) => Cow::Borrowed(""),
        FormalRaw::Given(mark) => match string_scalar(force_given_raw(mark)?) {
            Some(mark) => mark,
            None => return decline_raw(),
        },
    };
    let is_empty = |value: Sexp| unsafe { string_scalar(value).as_deref() == Some("") };
    let is_null = |value: Sexp| value == nil();
    let is_off = |value: Sexp| unsafe { is_false(value) };
    if big_mark.is_empty() {
        // The body's `nzchar(big.mark) || nzchar(small.mark) || decimal.mark != "." ||
        // !is.null(zero.print) || drop0trailing`, forced in that order.
        if !given_is(small_mark, is_empty)?
            || !decimal_mark_is_point(decimal_mark)?
            || !given_is(zero_print, is_null)?
            || !given_is(drop0trailing, is_off)?
        {
            return decline_raw();
        }
        return finish_raw(frame, result, true);
    }
    // `prettyNum()` forces `decimal.mark` (warning when it equals the big mark), `zero.print`,
    // `drop0trailing`, `preserve.width`, `big.interval` and `small.mark`, in that order.
    if !big_mark.is_ascii()
        || big_mark == "."
        || !decimal_mark_is_point(decimal_mark)?
        || !given_is(zero_print, is_null)?
        || !given_is(drop0trailing, is_off)?
    {
        return decline_raw();
    }
    let keep_width = match preserve_width {
        FormalRaw::Default(_) => true,
        FormalRaw::Given(value) => match string_scalar(force_given_raw(value)?).as_deref() {
            Some("individual") => true,
            Some("none") => false,
            _ => return decline_raw(),
        },
    };
    let interval = match big_interval {
        FormalRaw::Default(_) => 3,
        FormalRaw::Given(value) => match optional_whole_number(force_given_raw(value)?) {
            Some(Some(interval)) if (1..=1000).contains(&interval) => interval as usize,
            _ => return decline_raw(),
        },
    };
    if !given_is(small_mark, is_empty)? {
        return decline_raw();
    }
    let marked = values::alloc(SexpType::String, count)?;
    crate::heap().root(marked);
    for index in 0..count {
        let text = values::char_str(result.element(index));
        let Some(text) = with_big_marks(&text, &big_mark, interval, keep_width) else {
            return decline_raw();
        };
        values::set_mkchar(marked, index, &text)?;
    }
    finish_raw(frame, marked, true)
}

/// A vector `formatC()`'s internal can take, with the positions of the values that are not
/// finite and the text the R body writes for each (`as.character()` of the value, `"NA"` for a
/// missing one).
struct FiniteCopy {
    vector: Sexp,
    specials: SmallVec<[(usize, &'static str); 4]>,
}

/// `x` as the body leaves it before the internal: converted to integer for format `"d"`
/// (`None` when a value is out of the integer range, which warns), or else read as double, with
/// every value that is not finite replaced by 0. `x` itself when nothing changes.
unsafe fn finite_copy(x: Sexp, integer: bool) -> R<Option<FiniteCopy>> {
    let mut specials = SmallVec::new();
    let count = length(x);
    if x.kind() == SexpType::Integer {
        for (index, &value) in values::ints(x).iter().enumerate() {
            if value == NA_INTEGER {
                specials.push((index, "NA"));
            }
        }
        if specials.is_empty() {
            return Ok(Some(FiniteCopy {
                vector: x,
                specials,
            }));
        }
        let kind = if integer {
            SexpType::Integer
        } else {
            SexpType::Real
        };
        let copy = values::alloc_uninit(kind, count)?;
        crate::heap().root(copy);
        for (index, &value) in values::ints(x).iter().enumerate() {
            let value = if value == NA_INTEGER { 0 } else { value };
            if integer {
                values::ints_mut(copy)[index] = value;
            } else {
                values::reals_mut(copy)[index] = f64::from(value);
            }
        }
        return Ok(Some(FiniteCopy {
            vector: copy,
            specials,
        }));
    }
    for (index, &value) in values::reals(x).iter().enumerate() {
        if integer {
            if value.is_nan() {
                specials.push((index, "NA"));
            } else if !(value > -2147483648.0 && value < 2147483648.0) {
                return Ok(None);
            }
        } else if !value.is_finite() {
            let label = if heap::object::is_na_real(value) {
                "NA"
            } else if value.is_nan() {
                "NaN"
            } else if value > 0.0 {
                "Inf"
            } else {
                "-Inf"
            };
            specials.push((index, label));
        }
    }
    if !integer && specials.is_empty() {
        return Ok(Some(FiniteCopy {
            vector: x,
            specials,
        }));
    }
    let kind = if integer {
        SexpType::Integer
    } else {
        SexpType::Real
    };
    let copy = values::alloc_uninit(kind, count)?;
    crate::heap().root(copy);
    for (index, &value) in values::reals(x).iter().enumerate() {
        let value = if value.is_finite() { value } else { 0.0 };
        if integer {
            values::ints_mut(copy)[index] = value.trunc() as i32;
        } else {
            values::reals_mut(copy)[index] = value;
        }
    }
    Ok(Some(FiniteCopy {
        vector: copy,
        specials,
    }))
}

/// One element of `formatC()`'s result through `prettyNum(big.mark = mark, big.interval =
/// interval, input.d.mark = ".")`: the integer part gets `mark` between every `interval` digits
/// counted from its end, as the body's `gsub("([0-9]{interval})\\B", ...)` on the reversed part
/// does, and with `keep_width` (`preserve.width = "individual"`) as many leading blanks as the
/// marks added are dropped. `None` for text with more than one decimal point or non-ASCII text.
fn with_big_marks(text: &str, mark: &str, interval: usize, keep_width: bool) -> Option<String> {
    if !text.is_ascii() || text.bytes().filter(|&byte| byte == b'.').count() > 1 {
        return None;
    }
    let (before, after) = text.split_once('.').unwrap_or((text, ""));
    let longest_run = before
        .split(|c: char| !c.is_ascii_digit())
        .map(str::len)
        .max()
        .unwrap_or(0);
    let mut marked = String::with_capacity(text.len() + mark.len() * (before.len() / interval));
    if longest_run > interval {
        let reversed: Vec<u8> = before.bytes().rev().collect();
        let is_word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
        let mark_reversed: String = mark.chars().rev().collect();
        let mut out: Vec<u8> = Vec::with_capacity(reversed.len() * 2);
        let mut index = 0;
        while index < reversed.len() {
            let end = index + interval;
            if end < reversed.len()
                && reversed[index..end].iter().all(u8::is_ascii_digit)
                && is_word(reversed[end])
            {
                out.extend_from_slice(&reversed[index..end]);
                out.extend_from_slice(mark_reversed.as_bytes());
                index = end;
            } else {
                out.push(reversed[index]);
                index += 1;
            }
        }
        out.reverse();
        marked.push_str(std::str::from_utf8(&out).ok()?);
    } else {
        marked.push_str(before);
    }
    // `strsplit()` drops an empty part after the point, and the body then writes no point.
    if !after.is_empty() {
        marked.push('.');
        marked.push_str(after);
    }
    if keep_width {
        let added = marked.len().saturating_sub(text.len());
        let blanks = marked
            .bytes()
            .take(added)
            .take_while(|&byte| byte == b' ')
            .count();
        marked.drain(..blanks);
    }
    Some(marked)
}

/// A string vector of length one that is no object and not `NA`.
unsafe fn string_scalar<'a>(value: Sexp) -> Option<Cow<'a, str>> {
    if value.kind() != SexpType::String || length(value) != 1 || value.attrib() != nil() {
        return None;
    }
    let element = value.element(0);
    (element != values::na_string()).then(|| values::char_str(element))
}

/// `None` when `value` is neither `NULL` nor a whole number of at most a million in a plain
/// integer or double scalar; otherwise the number, if any.
unsafe fn optional_whole_number(value: Sexp) -> Option<Option<i32>> {
    if value == nil() {
        return Some(None);
    }
    if length(value) != 1 || value.attrib() != nil() {
        return None;
    }
    let number = match value.kind() {
        SexpType::Integer if values::ints(value)[0] != NA_INTEGER => {
            f64::from(values::ints(value)[0])
        }
        SexpType::Real => values::reals(value)[0],
        _ => return None,
    };
    (number.fract() == 0.0 && number.abs() <= 1e6).then_some(Some(number as i32))
}

unsafe fn is_false(value: Sexp) -> bool {
    value.kind() == SexpType::Logical
        && length(value) == 1
        && value.attrib() == nil()
        && values::ints(value)[0] == 0
}

/// The value of `formal`, forced when the call gave it, or `default` when it holds its own
/// default, which must be a constant.
unsafe fn given_or(formal: FormalRaw, default: Sexp) -> R<Sexp> {
    match formal {
        FormalRaw::Default(_) => Ok(default),
        FormalRaw::Given(value) => force_given_raw(value),
    }
}

/// Whether `formal` passes `test`: forced when the call gave it, and true when it holds its own
/// default, for a test its constant default passes.
unsafe fn given_is(formal: FormalRaw, test: impl FnOnce(Sexp) -> bool) -> R<bool> {
    match formal {
        FormalRaw::Default(_) => Ok(true),
        FormalRaw::Given(value) => Ok(test(force_given_raw(value)?)),
    }
}

/// Whether `formatC()`'s `decimal.mark` is `"."`. While it holds its own default promise,
/// unforced, the answer is the `OutDec` option, read as `getOption("OutDec")` reads it, so the
/// promise and the `getOption()` call it would make are skipped; that call has no side effect,
/// and the fast path returns before the body could force the promise.
unsafe fn decimal_mark_is_point(formal: FormalRaw) -> R<bool> {
    let value = match formal {
        FormalRaw::Default(value)
            if value.kind() == SexpType::Promise && value.car() == values::unbound() =>
        {
            crate::envir::option_value(symbols().out_dec.car())
        }
        FormalRaw::Default(value) if value.kind() == SexpType::Promise => value.car(),
        FormalRaw::Default(_) => return Ok(false),
        FormalRaw::Given(value) => force_given_raw(value)?,
    };
    Ok(string_scalar(value).as_deref() == Some("."))
}

/// `ifelse(test, yes, no)` when the R body takes its quick return: `test` is an atomic value of
/// one element without attributes, which `storage.mode(test) <- "logical"` coerces without a
/// warning (a string that is not a logical spelling becomes `NA`), and the branch it picks has
/// one element and no attributes, or is a function whose only attribute is its `srcref`. Only
/// that branch is forced, as in the R body; whatever else declines after it, and the R body
/// reads the forced promise.
unsafe fn do_ifelse(call: &Call<'_>) -> R<Sexp> {
    let frame = ClosureFrame::of(call);
    let symbols = symbols();
    let Some(test) = argument_raw(frame, symbols.test)? else {
        return decline_raw();
    };
    if !test.kind().is_atomic() || test.attrib() != nil() || test.is_altrep() || length(test) != 1 {
        return decline_raw();
    }
    let truth = values::as_logical_scalar(test);
    if truth == NA_LOGICAL {
        let na = values::scalar_logical(NA_LOGICAL)?;
        return finish_raw(frame, na, true);
    }
    let branch = if truth != 0 { symbols.yes } else { symbols.no };
    let Some(value) = argument_raw(frame, branch)? else {
        return decline_raw();
    };
    if value.is_object() || value.has_gp(gp::S4_OBJECT) {
        return decline_raw();
    }
    let function = matches!(
        value.kind(),
        SexpType::Closure | SexpType::Builtin | SexpType::Special
    );
    let vector =
        value.kind().is_atomic() || matches!(value.kind(), SexpType::List | SexpType::Expression);
    let one = function || vector && length(value) == 1;
    let attributes = value.attrib();
    let plain = attributes == nil()
        || function && attributes.tag() == symbols.srcref && attributes.cdr() == nil();
    if !one || !plain {
        return decline_raw();
    }
    finish_raw(frame, value, true)
}

/// `isTRUE(x)` once the frame has forced `x`, for a call whose argument is not a value yet.
unsafe fn do_is_true(call: &Call<'_>) -> R<Sexp> {
    with_forced_x(call, native_is_true)
}

/// `isFALSE(x)` once the frame has forced `x`.
unsafe fn do_is_false(call: &Call<'_>) -> R<Sexp> {
    with_forced_x(call, native_is_false)
}

/// `x %in% table` once the frame has forced `x` and then `table`. The compiler inlines the
/// body's call of `match()` as its `.Internal`, so GNU R forces both in this frame too.
unsafe fn do_in(call: &Call<'_>) -> R<Sexp> {
    let frame = ClosureFrame::of(call);
    handles::in_caller_scope(|context| {
        let Some(x) = argument(context, frame, handles::symbol(|symbols| symbols.x))? else {
            return decline_raw();
        };
        let Some(table) = argument(context, frame, handles::symbol(|symbols| symbols.table))?
        else {
            return decline_raw();
        };
        let args = [
            Tagged {
                tag: handles::null(),
                value: x,
            },
            Tagged {
                tag: handles::null(),
                value: table,
            },
        ];
        match native_in(context, &args)? {
            Some(value) => Ok(finish(context, frame, value, true)?.raw()),
            None => decline_raw(),
        }
    })
}

/// `unlist(x, recursive, use.names)` for an `x` that is no object, so the internal does not
/// dispatch, and is not a list of factors, forcing `recursive`, `x` and `use.names` in the
/// order the R body does. A `recursive` or `use.names` that is not `TRUE` or `FALSE` declines,
/// leaving the R body's checks to report it.
unsafe fn do_unlist(call: &Call<'_>) -> R<Sexp> {
    let frame = ClosureFrame::of(call);
    let symbols = symbols();
    let flag = |value: Sexp| {
        value.kind() == SexpType::Logical
            && value.attrib() == nil()
            && !value.is_altrep()
            && length(value) == 1
            && value.slice::<i32>()[0] != NA_LOGICAL
    };
    let Some(recursive) = argument_raw(frame, symbols.recursive)? else {
        return decline_raw();
    };
    if !flag(recursive) {
        return decline_raw();
    }
    let Some(x) = argument_raw(frame, symbols.x)? else {
        return decline_raw();
    };
    if x.is_object() {
        return decline_raw();
    }
    let factors = kernel_raw(
        crate::handles::safe!(crate::subset::do_is_list_factor),
        &[x, recursive],
        frame,
    )?;
    if values::as_logical_scalar(factors) != 0 {
        return decline_raw();
    }
    let Some(use_names) = argument_raw(frame, symbols.use_names)? else {
        return decline_raw();
    };
    if !flag(use_names) {
        return decline_raw();
    }
    let value = kernel_raw(crate::combine::do_unlist, &[x, recursive, use_names], frame)?;
    finish_raw(frame, value, true)
}

/// Finishes the call with what the native entry `code` answers for the frame's `x`, forced as
/// the R body forces it first.
unsafe fn with_forced_x(call: &Call<'_>, code: NativeEntry) -> R<Sexp> {
    let frame = ClosureFrame::of(call);
    handles::in_caller_scope(|context| {
        let Some(x) = argument(context, frame, handles::symbol(|symbols| symbols.x))? else {
            return decline_raw();
        };
        let args = [Tagged {
            tag: handles::null(),
            value: x,
        }];
        match code(context, &args)? {
            Some(value) => Ok(finish(context, frame, value, true)?.raw()),
            None => decline_raw(),
        }
    })
}

/// `unname(obj, force)` once the frame has forced `obj`, with `force` left at its default.
unsafe fn do_unname(call: &Call<'_>) -> R<Sexp> {
    let frame = ClosureFrame::of(call);
    handles::in_caller_scope(|context| {
        if !is_default(context, frame, handles::symbol(|symbols| symbols.force)) {
            return decline_raw();
        }
        let Some(obj) = argument(context, frame, handles::symbol(|symbols| symbols.obj))? else {
            return decline_raw();
        };
        match unnamed(context, obj)? {
            Some(value) => Ok(finish(context, frame, value, true)?.raw()),
            None => decline_raw(),
        }
    })
}

/// `pmin(..., na.rm)`; see [`parallel_extreme`].
unsafe fn do_pmin(call: &Call<'_>) -> R<Sexp> {
    parallel_extreme(call, crate::arith::do_parallel_min)
}

/// `pmax(..., na.rm)`; see [`parallel_extreme`].
unsafe fn do_pmax(call: &Call<'_>) -> R<Sexp> {
    parallel_extreme(call, crate::arith::do_parallel_max)
}

/// `pmin` and `pmax` when every argument is `NULL` or an atomic vector that is no object, the
/// R body's internal branch. The body checks that with a `vapply()` over a closure and copies the
/// first argument's attributes with `mostattributes<-`, a closure of a dozen calls, around one
/// call of the internal; here the check is a loop and the copy is [`most_attributes_from`].
/// Fractional recycling declines, so its warning comes from the body's internal call.
unsafe fn parallel_extreme(call: &Call<'_>, internal: BuiltinFn) -> R<Sexp> {
    if !fast_paths_enabled() {
        return decline_raw();
    }
    let frame = ClosureFrame::of(call);
    let Some(items) = dots_raw(frame)? else {
        return decline_raw();
    };
    if items.is_empty() {
        return decline_raw();
    }
    let mut args: SmallVec<[Sexp; 9]> = SmallVec::new();
    args.push(nil());
    for (_, item) in items {
        let value = eval::value_of(item)?;
        crate::heap().root(value);
        let atomic = matches!(
            value.kind(),
            SexpType::Logical
                | SexpType::Integer
                | SexpType::Real
                | SexpType::Complex
                | SexpType::String
                | SexpType::Raw
        );
        if value != nil() && !(atomic && !value.is_object()) {
            return decline_raw();
        }
        args.push(value);
    }
    let longest = args[1..]
        .iter()
        .map(|&value| length(value))
        .max()
        .unwrap_or(0);
    if args[1..]
        .iter()
        .any(|&value| length(value) != 0 && longest % length(value) != 0)
    {
        return decline_raw();
    }
    let Some(na_rm) = argument_raw(frame, symbols().na_rm)? else {
        return decline_raw();
    };
    args[0] = na_rm;
    let result = match kernel_raw(internal, &args, frame) {
        Ok(result) => result,
        Err(Unwind::Error(_)) => return decline_raw(),
        Err(other) => return Err(other),
    };
    // One argument comes back as itself, whose attributes are already its own.
    if result != args[1] && !most_attributes_from(args[1], result)? {
        return decline_raw();
    }
    finish_raw(frame, result, true)
}

/// `mostattributes(result) <- attributes(first)` for a fresh `result` without attributes, or
/// `false` when `first` has an attribute whose replacement the R function would check against
/// `result` (`tsp`, `row.names`), or `names` beside `dim`. Every other attribute is copied in
/// order; then `dim` when `result` has as many elements as it implies, `dimnames` when `dim` was
/// set and each non-empty component matches its extent, and `names` when there is no `dim` and
/// they are as long as `result`, in that order, as the R function sets them.
unsafe fn most_attributes_from(first: Sexp, result: Sexp) -> R<bool> {
    let symbols = symbols();
    let (mut names, mut dim, mut dimnames) = (nil(), nil(), nil());
    let mut attribute = first.attrib();
    while attribute.kind() == SexpType::Pairlist {
        let (tag, value) = (attribute.tag(), attribute.car());
        if tag == symbols.names {
            names = value;
        } else if tag == symbols.dim {
            dim = value;
        } else if tag == symbols.dimnames {
            dimnames = value;
        } else if tag == symbols.tsp || tag == symbols.row_names {
            return Ok(false);
        } else {
            values::set_attr(result, tag, value)?;
        }
        attribute = attribute.cdr();
    }
    if names != nil() && dim != nil() {
        return Ok(false);
    }
    let count = length(result);
    let mut has_dim = false;
    if dim != nil() {
        if dim.kind() != SexpType::Integer {
            return Ok(false);
        }
        let extent: f64 = values::ints(dim)
            .iter()
            .map(|&size| f64::from(size))
            .product();
        if extent == count as f64 {
            values::set_attr(result, symbols.dim, dim)?;
            has_dim = true;
        }
    }
    if has_dim && dimnames != nil() {
        if dimnames.kind() != SexpType::List || length(dimnames) != length(dim) {
            return Ok(false);
        }
        let matches = values::ints(dim).iter().enumerate().all(|(axis, &size)| {
            let component = length(dimnames.element(axis));
            component == 0 || component == size as usize
        });
        if matches {
            values::set_attr(result, symbols.dimnames, dimnames)?;
        }
    }
    if names != nil() && length(names) == count {
        values::set_attr(result, symbols.names, names)?;
    }
    Ok(true)
}

/// The value of the formal `symbol` when the call gave it and reading it runs no R code: a value,
/// a forced promise, or a promise [`eval::settled_without_code`] settles. `as.Date.character`'s
/// body forces its arguments inside the closures it calls (`charToDate`, `strptime`), whose
/// frames code run by forcing could see in `sys.calls()`, so such an argument declines instead.
unsafe fn given_without_code(frame: ClosureFrame, symbol: Sexp) -> R<Option<Sexp>> {
    let Some([FormalRaw::Given(value)]) = formals_raw(frame, [symbol]) else {
        return Ok(None);
    };
    if value.kind() != SexpType::Promise {
        return Ok(Some(value));
    }
    if value.car() != values::unbound() {
        return Ok(Some(value.car()));
    }
    let settled = eval::settled_without_code(value)?;
    if let Some(settled) = settled {
        crate::heap().root(settled);
    }
    Ok(settled)
}

/// `as.Date.character(x, format, tryFormats, optional)` for a character vector `x` with no
/// attribute but names. The R body tries each of `tryFormats` on the first string that is neither
/// NA nor empty with `strptime()`, `is.na.POSIXlt()` and `as.POSIXct()`, parses every string into
/// a POSIXlt with the format that matched, and reads the dates back with `as.Date.POSIXlt()`;
/// [`date_from_text`] gives each date without the POSIXlt. Arguments are forced as the body forces
/// them: `x`, then `format` when it was given, or else `tryFormats` once a string is found. When
/// no format matches, the call declines, so `optional` and the error are the body's. `...` is
/// never forced, as the body never forces it.
unsafe fn do_as_date_character(call: &Call<'_>) -> R<Sexp> {
    if !fast_paths_enabled() {
        return decline_raw();
    }
    let frame = ClosureFrame::of(call);
    let symbols = symbols();
    let Some(x) = given_without_code(frame, symbols.x)? else {
        return decline_raw();
    };
    if x.kind() != SexpType::String {
        return decline_raw();
    }
    let mut attribute = x.attrib();
    while attribute.kind() == SexpType::Pairlist {
        if attribute.tag() != symbols.names {
            return decline_raw();
        }
        attribute = attribute.cdr();
    }
    let count = length(x);
    let texts: SmallVec<[Option<Cow<'_, str>>; 4]> = (0..count)
        .map(|index| values::string_at(x, index))
        .collect();
    // `strptime()` turns these into infinite times.
    if texts
        .iter()
        .flatten()
        .any(|text| text == "Inf" || text == "-Inf")
    {
        return decline_raw();
    }
    let mut days: SmallVec<[f64; 4]> = SmallVec::with_capacity(count);
    if is_supplied_raw(frame, symbols.format)? {
        // `strptime(x, format, tz = "GMT")`, which recycles `x` to a longer `format`.
        let Some(format) = given_without_code(frame, symbols.format)? else {
            return decline_raw();
        };
        let formats = length(format);
        if format.kind() != SexpType::String || formats == 0 || (count > 0 && formats > count) {
            return decline_raw();
        }
        for (index, text) in texts.iter().enumerate() {
            let Some(format) = values::string_at(format, index % formats) else {
                return decline_raw();
            };
            days.push(match text {
                None => NA_REAL,
                Some(text) => match date_from_text(text, &format, true) {
                    DateFromText::Day(day) => day,
                    DateFromText::Unmatched => NA_REAL,
                    DateFromText::Unsupported => return decline_raw(),
                },
            });
        }
    } else {
        // `is.na(x) <- !nzchar(x)`: an empty string counts as NA.
        match texts
            .iter()
            .find_map(|text| text.as_deref().filter(|text| !text.is_empty()))
        {
            None => days.resize(count, NA_REAL),
            Some(first) => {
                let Some([try_formats]) = formals_raw(frame, [symbols.try_formats]) else {
                    return decline_raw();
                };
                let value = match try_formats {
                    // While `tryFormats` holds its own unforced default promise, its value is
                    // base's constant `c("%Y-%m-%d", "%Y/%m/%d")`, so the promise and its `c()`
                    // call are skipped: the fast path returns, or declines with the promise
                    // still unforced for the body.
                    FormalRaw::Default(value)
                        if value.kind() == SexpType::Promise
                            && value.car() == values::unbound() =>
                    {
                        None
                    }
                    FormalRaw::Default(value) if value.kind() == SexpType::Promise => {
                        Some(value.car())
                    }
                    FormalRaw::Default(_) => return decline_raw(),
                    FormalRaw::Given(_) => {
                        let Some(value) = given_without_code(frame, symbols.try_formats)? else {
                            return decline_raw();
                        };
                        Some(value)
                    }
                };
                let formats: SmallVec<[Option<Cow<'_, str>>; 2]> = match value {
                    None => [Some("%Y-%m-%d".into()), Some("%Y/%m/%d".into())].into(),
                    Some(value) if value.kind() == SexpType::String => (0..length(value))
                        .map(|index| values::string_at(value, index))
                        .collect(),
                    Some(_) => return decline_raw(),
                };
                let mut chosen = None;
                for format in formats {
                    let Some(format) = format else {
                        return decline_raw();
                    };
                    match date_from_text(first, &format, true) {
                        DateFromText::Day(_) => {
                            chosen = Some(format);
                            break;
                        }
                        DateFromText::Unmatched => {}
                        DateFromText::Unsupported => return decline_raw(),
                    }
                }
                let Some(format) = chosen else {
                    return decline_raw();
                };
                for text in &texts {
                    days.push(match text {
                        Some(text) if !text.is_empty() => {
                            match date_from_text(text, &format, false) {
                                DateFromText::Day(day) => day,
                                DateFromText::Unmatched => NA_REAL,
                                DateFromText::Unsupported => return decline_raw(),
                            }
                        }
                        _ => NA_REAL,
                    });
                }
            }
        }
    }
    let result = values::real_vector(&days)?;
    crate::heap().root(result);
    let names = values::get_attr(x, symbols.names);
    if names != nil() {
        values::set_attr(result, symbols.names, names)?;
    }
    values::set_attr(result, symbols.class, values::scalar_string("Date")?)?;
    finish_raw(frame, result, true)
}

/// `deparse(expr, width.cutoff, backtick, control, nlines)`: the R body's default `backtick`
/// calls `mode()` and `%in%`, and `.deparseOpts(control)` calls `pmatch()`, `unique()` and
/// `sum()`, several closure calls that cost far more than the deparse itself. The arguments are
/// forced in the order the body's `.Internal(deparse())` call forces them, a `backtick` left at
/// its default is computed here, and `control` goes through [`deparse_options`].
unsafe fn do_deparse(call: &Call<'_>) -> R<Sexp> {
    let frame = ClosureFrame::of(call);
    let symbols = symbols();
    let Some(expr) = argument_raw(frame, symbols.expr)? else {
        return decline_raw();
    };
    let Some(width_cutoff) = argument_raw(frame, symbols.width_cutoff)? else {
        return decline_raw();
    };
    let backtick = if is_default_raw(frame, symbols.backtick)? {
        // `mode(expr) %in% c("call", "expression", "(", "function")`: `mode()` answers "call"
        // or "(" for a call, and "function" for a closure, builtin or special.
        let backtick = matches!(
            expr.kind(),
            SexpType::Language
                | SexpType::Expression
                | SexpType::Closure
                | SexpType::Builtin
                | SexpType::Special
        );
        let backtick = values::scalar_logical(i32::from(backtick))?;
        crate::heap().root(backtick);
        backtick
    } else {
        let Some(backtick) = argument_raw(frame, symbols.backtick)? else {
            return decline_raw();
        };
        backtick
    };
    let Some(control) = argument_raw(frame, symbols.control)? else {
        return decline_raw();
    };
    let Some(options) = deparse_options(control)? else {
        return decline_raw();
    };
    let options = values::scalar_real(options)?;
    crate::heap().root(options);
    let Some(nlines) = argument_raw(frame, symbols.nlines)? else {
        return decline_raw();
    };
    // A failing deparse is reported by the R body, from its own call.
    let lines = match kernel_raw(
        crate::deparse::do_deparse,
        &[expr, width_cutoff, backtick, options, nlines],
        frame,
    ) {
        Ok(lines) => lines,
        Err(Unwind::Error(_)) => return decline_raw(),
        Err(other) => return Err(other),
    };
    finish_raw(frame, lines, true)
}

/// `.deparseOpts(control)`, the bit set of deparse options named by `control`.
unsafe fn do_deparse_opts(call: &Call<'_>) -> R<Sexp> {
    let frame = ClosureFrame::of(call);
    let Some(control) = argument_raw(frame, symbols().control)? else {
        return decline_raw();
    };
    match deparse_options(control)? {
        Some(options) => finish_raw(frame, values::scalar_real(options)?, true),
        None => decline_raw(),
    }
}

/// What `.deparseOpts(control)` returns, for `NULL` or a character vector of option names
/// spelled out in full, each at most once; `None` for anything the R body reports as an error
/// or answers through partial matching. A bit's position is the option's 1-based position in
/// `..deparseOpts`, as the R body counts them: 1 is "all", 10 "hexNumeric", 11 "digits17" and
/// 13 "exact".
unsafe fn deparse_options(control: Sexp) -> R<Option<f64>> {
    if control == nil() {
        return Ok(Some(0.0));
    }
    if control.kind() != SexpType::String || values::has_attributes(control) {
        return Ok(None);
    }
    if length(control) == 0 {
        return Ok(Some(0.0));
    }
    let table = eval::value_of(eval::find_var_in_frame(
        symbols().deparse_options,
        values::base_namespace(),
    )?)?;
    if table.kind() != SexpType::String || length(table) > 30 {
        return Ok(None);
    }
    let bit = |position: u32| 1u32 << position;
    let mut named = 0u32;
    for index in 0..length(control) {
        let name = values::string_elt(control, index);
        if name == values::na_string() {
            return Ok(None);
        }
        let Some(position) = (0..length(table))
            .find(|&entry| values::string_elt(table, entry).bytes() == name.bytes())
        else {
            return Ok(None);
        };
        let position = bit(position as u32 + 1);
        // `pmatch()` matches each table entry once, so a repeated name is not recognized.
        if named & position != 0 {
            return Ok(None);
        }
        named |= position;
    }
    if named & bit(1) != 0 {
        if named & bit(13) != 0 {
            return Ok(None);
        }
        let keeps_hex = named & bit(10) != 0;
        named &= !bit(1);
        named |= [2, 3, 4, 5, 6, 8, 12]
            .into_iter()
            .fold(0, |bits, position| bits | bit(position));
        if !keeps_hex {
            named |= bit(11);
        }
    } else if named & bit(13) != 0 {
        named &= !bit(13);
        named |= [2, 3, 4, 5, 6, 8, 10, 12]
            .into_iter()
            .fold(0, |bits, position| bits | bit(position));
    }
    if named & bit(10) != 0 && named & bit(11) != 0 {
        return Ok(None);
    }
    // `sum(2^(opts - 2))`: position p is bit p - 2 of the result.
    Ok(Some(f64::from(named >> 2)))
}

/// `assignNativeRoutines(dll, lib, env, nativeRoutines)`, the closure `loadNamespace()` defines
/// to bind a package's registered native routines in its namespace (`useDynLib(pkg,
/// .registration = TRUE)`): each routine's `NativeSymbolInfo` under its name with the
/// registration prefix and suffix, and as the value the routine names named by those variables.
/// The R body grows both vectors with `c()` once per routine inside two nested `lapply()`
/// calls, about a tenth of a package's load. It declines, before any effect, where the R body
/// warns (a name already bound, or bound twice), and when the namespace file lists symbols by
/// name, which `getNativeSymbolInfo()` resolves.
unsafe fn do_assign_native_routines(call: &Call<'_>) -> R<Sexp> {
    let frame = ClosureFrame::of(call);
    let Some(native_routines) = argument_raw(frame, install("nativeRoutines")?)? else {
        return decline_raw();
    };
    // `parseNamespaceFile()` makes it with the class `NativeRoutineMap`, which has no methods.
    let class = values::class_attr(native_routines);
    if native_routines.kind() != SexpType::List
        || (class != nil()
            && (length(class) != 1 || class.element(0).bytes() != b"NativeRoutineMap"))
    {
        return decline_raw();
    }
    if length(native_routines) == 0 {
        return finish_raw(frame, values::alloc(SexpType::String, 0)?, true);
    }
    let use_registration = values::list_get(native_routines, "useRegistration");
    if use_registration.kind() != SexpType::Logical
        || length(use_registration) != 1
        || values::ints(use_registration)[0] == NA_LOGICAL
        || length(values::list_get(native_routines, "symbolNames")) != 0
    {
        return decline_raw();
    }
    let mut variables: Vec<(Sexp, Sexp)> = Vec::new();
    let mut routine_names: Vec<Sexp> = Vec::new();
    if values::ints(use_registration)[0] != 0 {
        let fixes = values::list_get(native_routines, "registrationFixes");
        if fixes.kind() != SexpType::String
            || length(fixes) != 2
            || (0..2).any(|index| {
                fixes.element(index) == values::na_string()
                    || !fixes.element(index).bytes().is_ascii()
            })
        {
            return decline_raw();
        }
        let Some(dll) = argument_raw(frame, install("dll")?)? else {
            return decline_raw();
        };
        if dll.kind() != SexpType::List || !values::inherits(dll, "DLLInfo") {
            return decline_raw();
        }
        let info = values::list_get(dll, "info");
        let Some(registered) =
            crate::builtins::internal_function(install("getRegisteredRoutines")?)
        else {
            return decline_raw();
        };
        let routines = eval::call_builtin(
            eval::builtin_def(registered)?,
            nil(),
            registered,
            &[Arg {
                tag: nil(),
                value: info,
            }],
            values::global_env(),
        )?;
        crate::heap().root(routines);
        let Some(env) = argument_raw(frame, install("env")?)? else {
            return decline_raw();
        };
        if env.kind() != SexpType::Environment || routines.kind() != SexpType::List {
            return decline_raw();
        }
        let (prefix, suffix) = (fixes.element(0).bytes(), fixes.element(1).bytes());
        for type_index in 0..length(routines) {
            let routines_of_type = routines.element(type_index);
            if routines_of_type.kind() != SexpType::List {
                return decline_raw();
            }
            for index in 0..length(routines_of_type) {
                let symbol_info = routines_of_type.element(index);
                let name = values::list_get(symbol_info, "name");
                if name.kind() != SexpType::String
                    || length(name) != 1
                    || name.element(0) == values::na_string()
                    || !name.element(0).bytes().is_ascii()
                {
                    return decline_raw();
                }
                let mut variable = prefix.to_vec();
                variable.extend_from_slice(name.element(0).bytes());
                variable.extend_from_slice(suffix);
                let variable = values::install_bytes(&variable)?;
                if crate::heap().frame_cell(env, variable).is_some()
                    || variables.iter().any(|&(bound, _)| bound == variable)
                {
                    return decline_raw();
                }
                variables.push((variable, symbol_info));
                routine_names.push(name.element(0));
            }
        }
        for &(variable, symbol_info) in &variables {
            eval::define(variable, symbol_info, env)?;
        }
    }
    let value = values::alloc(SexpType::String, routine_names.len())?;
    crate::heap().root(value);
    let names = values::alloc(SexpType::String, variables.len())?;
    crate::heap().root(names);
    for (index, (&name, &(variable, _))) in routine_names.iter().zip(&variables).enumerate() {
        crate::heap().set_element(value, index, name);
        crate::heap().set_element(names, index, variable.car());
    }
    values::set_attr(value, symbols().names, names)?;
    finish_raw(frame, value, true)
}

/// `message(...)` that no handler takes, with arguments that are plain vectors: the text goes
/// straight to `stderr()`. The R body builds the condition, establishes the `muffleMessage`
/// restart through `withRestarts` and signals the condition, but without a handler for it no R
/// code runs while it is signalled, so none of those frames can be observed. A handler, an
/// argument that needs evaluating, or a `conditionMessage` method of the user's own sends the
/// call to the R body.
fn do_message<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let frame = args.closure_frame();
    if !fast_paths_enabled()
        || handled(context, &[b"simpleMessage", b"message", b"condition"])
        || !is_default(context, frame, handles::symbol(|symbols| symbols.domain))
    {
        return decline();
    }
    let Some(parts) = message_parts(context, frame) else {
        return decline();
    };
    let Some(append_lf) = condition_flag(context, frame, handles::symbol(|s| s.append_lf))? else {
        return decline();
    };
    let base = handles::base_namespace();
    for name in [
        handles::symbol(|symbols| symbols.condition_message_simple_message),
        handles::symbol(|symbols| symbols.condition_message_message),
    ] {
        if handles::lookup_method(context, name, base, base)?.is_some() {
            return decline();
        }
    }
    let Some(mut text) = message_bytes(context, &parts)? else {
        return decline();
    };
    if append_lf {
        text.push(b'\n');
    }
    handles::write_stderr(context, &text)?;
    finish(context, frame, handles::null(), false)
}

/// `warning(...)` with arguments that are plain vectors: the message is built here instead of by
/// `.makeMessage()`, whose `lapply()`, `as.character()` and `gettext()` run no code a handler or a
/// method could observe for such values, and the warning is signalled as
/// `.Internal(warning())` signals it, from the same frame. A condition object, an argument that
/// needs evaluating, a non-default `domain` or an unusual flag sends the call to the R body.
fn do_warning<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let frame = args.closure_frame();
    // Skipping `gettext()` is exact only because ry's `.Internal(gettext())` returns its
    // argument unchanged; once messages are translated, this must decline outside a C or
    // English locale.
    if !fast_paths_enabled()
        || !is_default(context, frame, handles::symbol(|symbols| symbols.domain))
    {
        return decline();
    }
    let Some(parts) = message_parts(context, frame) else {
        return decline();
    };
    let (Some(use_call), Some(immediate)) = (
        condition_flag(context, frame, handles::symbol(|symbols| symbols.call_dot))?,
        condition_flag(
            context,
            frame,
            handles::symbol(|symbols| symbols.immediate_dot),
        )?,
    ) else {
        return decline();
    };
    let Some(text) = message_bytes(context, &parts)? else {
        return decline();
    };
    let Ok(message) = String::from_utf8(text) else {
        return decline();
    };
    conditions::issue_warning(context, args.frame_index(), use_call, immediate, &message)?;
    let value = handles::text_vector(context, &[message.as_str()])?;
    finish(context, frame, value.value(), false)
}

/// Whether a handler on the stack takes a condition of one of `classes`. When none does,
/// signalling such a condition runs no R code, so nothing can observe the frames GNU R pushes to
/// signal it, and a fast path may skip them and go straight to the default handler.
fn handled(context: &Cx<'_>, classes: &[&[u8]]) -> bool {
    handles::handler_entries(context).any(|view| {
        view.class
            .downcast::<Chars>()
            .is_some_and(|class| classes.contains(&class.bytes()))
    })
}

/// The values of the frame's `...` when each is a plain vector that reading runs no R code
/// for; `None` otherwise.
fn message_parts<'s>(context: &Cx<'s>, frame: ClosureFrame) -> Option<SmallVec<[Local<'s>; 8]>> {
    let items = dots(context, frame)?;
    let mut parts = SmallVec::new();
    for &(_, item) in &items {
        let value = resolved(context, context.root(item))?;
        let plain = matches!(
            value.r_type(),
            SexpType::Nil
                | SexpType::Logical
                | SexpType::Integer
                | SexpType::Real
                | SexpType::String
        ) && !handles::is_object(value)
            && !handles::has_attributes(value);
        if !plain {
            return None;
        }
        parts.push(value);
    }
    Some(parts)
}

/// The text of `parts` pasted together as `as.character()` gives each, or `None` when an element
/// is marked latin1 or bytes, which the fast paths leave to the R body.
fn message_bytes<'s>(context: &mut Cx<'s>, parts: &[Local<'s>]) -> R<Option<Vec<u8>>> {
    let mut text = Vec::new();
    for &value in parts {
        let strings = handles::coerce(context, value, SexpType::String)?;
        let Some(strings) = handles::dense::<Str>(context, strings)? else {
            return Ok(None);
        };
        for string in strings.iter(context) {
            if handles::is_na(string) {
                text.extend_from_slice(b"NA");
            } else if string.has_mark(gp::LATIN1 | gp::BYTES) {
                return Ok(None);
            } else {
                text.extend_from_slice(string.bytes());
            }
        }
    }
    Ok(Some(text))
}

/// The formal `symbol` forced as `if (symbol)` reads it, when it is a single `TRUE` or `FALSE`.
fn condition_flag(
    context: &mut Cx<'_>,
    frame: ClosureFrame,
    symbol: Gc<'_, Symbol>,
) -> R<Option<bool>> {
    let Some(value) = argument(context, frame, symbol)? else {
        return Ok(None);
    };
    if value.r_type() != SexpType::Logical || handles::has_attributes(value) {
        return Ok(None);
    }
    let Some(value) = handles::dense::<Logical>(context, value)? else {
        return Ok(None);
    };
    Ok(match value.as_slice(context) {
        [NA_LOGICAL] => None,
        &[flag] => Some(flag != 0),
        _ => None,
    })
}

/// `signalCondition(cond)` for a condition list whose message and call come from base's
/// `conditionMessage.condition` and `conditionCall.condition`. The R body reaches them through
/// `inherits()`, two generics and their methods, which all return before any handler runs, so
/// only the variables they leave in the frame, `msg` and `call`, can be observed.
fn do_signal_condition<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    if !fast_paths_enabled() {
        return decline();
    }
    let environment = args.environment(context)?;
    let frame = args.closure_frame();
    let Some(condition) = argument(context, frame, handles::symbol(|symbols| symbols.cond))? else {
        return decline();
    };
    let class = handles::get_attribute(context, condition, handles::symbol(|s| s.class));
    let class = context.root(class);
    if condition.r_type() != SexpType::List {
        return decline();
    }
    let Some(class) = handles::dense::<Str>(context, class)? else {
        return decline();
    };
    if !class.iter(context).any(|name| name.bytes() == b"condition") {
        return decline();
    }
    let (Some(message), Some(condition_call)) = (
        list_field(context, condition, b"message"),
        list_field(context, condition, b"call"),
    ) else {
        return decline();
    };
    // `conditionMessage(cond)` and `conditionCall(cond)` dispatch on the class, and the base
    // methods read the fields with `$`, which dispatches too: only base's `condition` methods
    // may apply.
    let base = handles::base_namespace();
    let mut method_name: SmallVec<[u8; 64]> = SmallVec::new();
    for index in 0..class.len() {
        if class.get(context, index).bytes() == b"condition" {
            break;
        }
        for generic in [&b"conditionMessage"[..], b"conditionCall", b"$"] {
            method_name.clear();
            method_name.extend_from_slice(generic);
            method_name.push(b'.');
            method_name.extend_from_slice(class.get(context, index).bytes());
            let method = handles::install_bytes(context, &method_name)?;
            if handles::lookup_method(context, method, environment, base)?.is_some() {
                return decline();
            }
        }
    }
    let names = (
        handles::permanent_symbol(|symbols| symbols.msg),
        handles::permanent_symbol(|symbols| symbols.call),
    );
    eval::define_variable(context, names.0, message, environment)?;
    eval::define_variable(context, names.1, condition_call, environment)?;
    let value = conditions::signal(context, condition, condition_call)?;
    finish(context, frame, value, true)
}

/// `list$name` for a list without a `$` method: the element named exactly `name`, or `NULL`
/// when no name begins with `name`. `None` when only a partial match could find it, which the R
/// body resolves (and may warn about under `warnPartialMatchDollar`), and for a list or names
/// without element storage of their own.
fn list_field<'s>(context: &Cx<'s>, list: Local<'s>, name: &[u8]) -> Option<Local<'s>> {
    let names = handles::get_attribute(context, list, handles::symbol(|symbols| symbols.names));
    if names.r_type() != SexpType::String {
        return Some(handles::null());
    }
    let names = names.standard::<Str>()?;
    let list = list.read(context).standard::<List>()?;
    let count = names.len().min(list.len());
    if let Some(index) = (0..count).find(|&index| names.get(index).bytes() == name) {
        return Some(context.root(list.get(index)));
    }
    if (0..count).any(|index| names.get(index).bytes().starts_with(name)) {
        return None;
    }
    Some(handles::null())
}

/// The pairlist or call `list` without its first `count` cells, `NULL` past its end.
fn tail<'a>(context: &'a Cx<'_>, list: Gc<'a>, count: usize) -> Gc<'a> {
    let mut rest = list;
    for _ in 0..count {
        rest = match handles::cell_fields(rest) {
            Some((_, _, next)) => next,
            None => return handles::null().read(context),
        };
    }
    rest
}

/// The element at `position` of the pairlist or call `list`, `NULL` past its end.
fn nth<'a>(context: &'a Cx<'_>, list: Gc<'a>, position: usize) -> Gc<'a> {
    match handles::cell_fields(tail(context, list, position)) {
        Some((element, _, _)) => element,
        None => handles::null().read(context),
    }
}

/// The statements of the R body behind the prologue of the closure running in frame `index`,
/// which is `{ .Internal(ryX()); original }`, so a fast path can run some of them as they are.
fn original_statements<'s>(context: &Cx<'s>, index: usize) -> R<Local<'s>> {
    let Some(body) = handles::closure_source(handles::live_frame(context, index).function()) else {
        return Err(error("internal error: a fast path's closure has no source"));
    };
    Ok(context.root(tail(context, nth(context, body, 2), 1)))
}

/// Runs the R body's `name <- function(...) ...` statement at `position` of `statements` in the
/// frame at `index` as the compiled body does, and returns the closure: it shares the compiled
/// code the outer closure holds for that `function` expression, where a closure made from the
/// expression alone would be compiled again on every call of the outer function.
fn define_inner_closure<'s>(
    context: &mut Cx<'s>,
    index: usize,
    statements: Local<'s>,
    position: usize,
) -> R<Local<'s, Closure>> {
    // `name <- function(formals, body, srcref)`
    let statement = nth(context, statements.read(context), position);
    let definition = context.root(nth(context, statement, 2));
    let closure = handles::inner_closure(context, index, definition)?;
    let statement = nth(context, statements.read(context), position);
    let Some(name) = nth(context, statement, 1).downcast::<Symbol>() else {
        return Err(error(
            "internal error: a fast path's closure assigns no name",
        ));
    };
    let name = handles::interned_symbol(name);
    bind_local(context, index, name, closure.value())?;
    Ok(closure)
}

/// Binds the variable `symbol` of the frame at `index` to `value` as an assignment in its body
/// does: in its slot while the frame keeps its variables there, in its environment otherwise.
fn bind_local(
    context: &mut Cx<'_>,
    index: usize,
    symbol: Local<'_, Symbol>,
    value: Local<'_>,
) -> R<()> {
    let slot = handles::frame_if_live(context, index)
        .filter(|frame| frame.in_slots() && frame.role() != crate::FrameRole::Inlined)
        .and_then(|frame| {
            let position = frame.slot_names().iter().position(|name| name.is(symbol))?;
            Some((frame, position))
        });
    if let Some((frame, position)) = slot {
        frame.store_slot(position, value);
        return Ok(());
    }
    let environment = eval::frame_environment(context, index, Reify::Site(Site::Assignment))?;
    eval::define_variable(context, symbol, value, environment)
}

/// The argument a call made from the frame at `index` passes for `expression`, a variable, for
/// a callee that takes its arguments into slots: an argument reference, which is unforced and
/// allocates nothing.
fn variable_reference<'s>(
    context: &mut Cx<'s>,
    index: usize,
    expression: Local<'_>,
) -> R<Local<'s>> {
    let frame = handles::live_frame(context, index);
    let recorded = frame.recorded_environment();
    if !recorded.is(handles::null()) || !frame.has_slots() {
        let Some(environment) = recorded.downcast::<Environment>() else {
            return Err(error(
                "internal error: a frame of tryCatch has no environment",
            ));
        };
        let environment = context.root(environment);
        let (context, reference) = eval::environment_reference(context, environment, expression)?;
        return Ok(context.root(reference).value());
    }
    let first = frame.header() + 1;
    let slot = expression
        .read(context)
        .downcast::<Symbol>()
        .and_then(|symbol| eval::variable_register(context, index, symbol))
        .map_or(eval::NO_REFERENCE_SLOT, |register| {
            (register - first) as u32
        });
    let (context, reference) = eval::slot_reference(context, index, slot, expression)?;
    Ok(context.root(reference).value())
}

/// `list(...)` over values already forced, in order, with names when any element has a tag.
fn tagged_list<'s>(context: &mut Cx<'s>, items: &[(Local<'s>, Local<'s>)]) -> R<Local<'s, List>> {
    let mut list = context.alloc::<List>(items.len())?;
    for (position, &(_, value)) in items.iter().enumerate() {
        list.set(context, position, value);
    }
    let mut list = list.owned();
    if items.iter().any(|(tag, _)| tag.r_type() != SexpType::Nil) {
        let mut names = context.alloc::<Str>(items.len())?;
        for (position, &(tag, _)) in items.iter().enumerate() {
            if let Some(tag) = tag.downcast::<Symbol>() {
                names.set(context, position, tag.read(context).name());
            }
        }
        let names = names.finish();
        let label = handles::symbol(|symbols| symbols.names);
        handles::set_attribute(context, &mut list, label, names.value())?;
    }
    Ok(list.finish())
}

/// The tags of the frame's `...`, each a symbol or `NULL`, and its elements, unforced and
/// rooted; `None` when one is an empty argument.
fn rooted_dots<'s>(
    context: &Cx<'s>,
    frame: ClosureFrame,
) -> Option<SmallVec<[(Local<'s>, Local<'s>); 8]>> {
    let items = dots(context, frame)?;
    Some(
        items
            .iter()
            .map(|&(tag, value)| {
                (
                    handles::root_unless_permanent(context, tag),
                    context.root(value),
                )
            })
            .collect(),
    )
}

/// `tryCatch(expr, ..., finally)` as one native call that leaves GNU R's frames on the stack.
/// The prologue runs the body's statements itself: it defines `tryCatchList` and `tryCatchOne`,
/// registers `finally` with `on.exit`, forces the handlers in order as `list(...)` does, and
/// binds `handlers`, `classes` and `parentenv`. Then [`chain_level`] stands for the body's
/// `tryCatchList(expr, classes, parentenv, handlers)` call.
fn do_try_catch<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    if !fast_paths_enabled() {
        return decline();
    }
    let Some(index) = args.frame_index() else {
        return decline();
    };
    let frame = args.closure_frame();
    let Some(mut items) = rooted_dots(context, frame) else {
        return decline();
    };
    // The R body raises the missing-argument error from inside `doTryCatch`.
    if is_default(context, frame, handles::symbol(|symbols| symbols.expr)) {
        return decline();
    }
    let statements = original_statements(context, index)?;
    let list_function = define_inner_closure(context, index, statements, 0)?;
    let one_function = define_inner_closure(context, index, statements, 1)?;
    if is_supplied(context, frame, handles::symbol(|symbols| symbols.finally))? {
        let finally = handles::permanent_symbol(|symbols| symbols.finally);
        args.register_on_exit(context, finally.value(), false, true);
    }
    let (handlers, classes, parent_env) = bind_handlers(context, index, &mut items)?;
    if class_count(classes) != items.len() {
        // `stop("condition handlers must be specified with a condition class")`
        run_statement(context, index, statements, 6)?;
    }
    let list_call = context.root(nth(context, statements.read(context), 7));
    let chain = try_catch_chain(context, frame, (list_function, one_function), parent_env);
    let value = match chain {
        Some(chain) => {
            let mark = interp().references_used;
            let result = chain_level(context, &chain, list_call, index, classes, handlers);
            eval::return_references(context, mark);
            result?
        }
        None => {
            let site = Reify::Site(Site::UncompiledExpression);
            let environment = eval::frame_environment(context, index, site)?;
            handles::evaluate(context, list_call, environment)?
        }
    };
    finish(context, frame, value, interp().visible)
}

/// Forces the handlers `items` in order as `list(...)` does and binds `handlers`, `classes` and
/// `parentenv` in the frame at `index`, as the first statements of `tryCatch` and
/// `withCallingHandlers` do.
fn bind_handlers<'s>(
    context: &mut Cx<'s>,
    index: usize,
    items: &mut [(Local<'s>, Local<'s>)],
) -> R<(Local<'s, List>, Local<'s>, Local<'s>)> {
    for item in items.iter_mut() {
        item.1 = handles::force(context, item.1)?;
    }
    let handlers = tagged_list(context, items)?;
    let label = handles::symbol(|symbols| symbols.names);
    let classes = context.root(handles::get_attribute(context, handlers, label));
    let parent_env = handles::frame_sys_parent(context, index, Reify::Site(Site::ParentFrame))?;
    let names = (
        handles::permanent_symbol(|symbols| symbols.handlers),
        handles::permanent_symbol(|symbols| symbols.classes),
        handles::permanent_symbol(|symbols| symbols.parentenv),
    );
    bind_local(context, index, names.0, handlers.value())?;
    bind_local(context, index, names.1, classes)?;
    bind_local(context, index, names.2, parent_env)?;
    Ok((handlers, classes, parent_env))
}

/// `length(classes)` for the names of a handler list: a character vector or `NULL`.
fn class_count(classes: Local<'_>) -> usize {
    classes.standard::<Str>().map_or(0, |classes| classes.len())
}

/// Evaluates the statement at `position` of `statements` in the frame at `index`.
fn run_statement<'s>(
    context: &mut Cx<'s>,
    index: usize,
    statements: Local<'s>,
    position: usize,
) -> R<Local<'s>> {
    let site = Reify::Site(Site::UncompiledExpression);
    let environment = eval::frame_environment(context, index, site)?;
    let statement = context.root(nth(context, statements.read(context), position));
    handles::evaluate(context, statement, environment)
}

/// What every level of one `tryCatch` call's chain shares: the `tryCatch` frame, its two
/// closures, its `parentenv` and the code of the two closures' bodies that the levels run.
struct Chain<'s> {
    frame: ClosureFrame,
    list_function: Local<'s, Closure>,
    one_function: Local<'s, Closure>,
    parent_env: Local<'s>,
    /// `tryCatchOne(tryCatchList(expr, names[-nh], parentenv, handlers[-nh]), names[nh],
    /// parentenv, handlers[[nh]])`
    several: Local<'s>,
    /// `tryCatchOne(expr, names, parentenv, handlers[[1L]])`
    single: Local<'s>,
    /// `tryCatchList(expr, names[-nh], parentenv, handlers[-nh])`
    inner_call: Local<'s>,
    /// The statements of `tryCatchOne`'s body.
    one_statements: Local<'s>,
    /// `doTryCatch(return(expr), name, parentenv, handler)`
    run_call: Local<'s>,
    /// `return(expr)`
    token_expression: Local<'s>,
}

/// The chain's handles as handles of a scope it encloses.
fn pass_chain<'s, 'inner>(chain: &Chain<'s>, enclosing: Enclosing<'s, 'inner>) -> Chain<'inner> {
    Chain {
        frame: chain.frame,
        list_function: enclosing.pass(chain.list_function),
        one_function: enclosing.pass(chain.one_function),
        parent_env: enclosing.pass(chain.parent_env),
        several: enclosing.pass(chain.several),
        single: enclosing.pass(chain.single),
        inner_call: enclosing.pass(chain.inner_call),
        one_statements: enclosing.pass(chain.one_statements),
        run_call: enclosing.pass(chain.run_call),
        token_expression: enclosing.pass(chain.token_expression),
    }
}

/// The chain of the `tryCatch` call whose frame is `frame`, once both closures and
/// `doTryCatch` have compiled code that runs on slot frames; `None` while a frame would need
/// the general call path, or before `doTryCatch` has compiled code, which the R body that then
/// runs gives it.
fn try_catch_chain<'s>(
    context: &Cx<'s>,
    frame: ClosureFrame,
    (list_function, one_function): (Local<'s, Closure>, Local<'s, Closure>),
    parent_env: Local<'s>,
) -> Option<Chain<'s>> {
    let (list, one) = (list_function.read(context), one_function.read(context));
    let list_statements = tail(context, handles::closure_source(list)?, 1);
    let one_statements = tail(context, handles::closure_source(one)?, 1);
    // `doTryCatch <- function(expr, name, parentenv, handler) ...`
    let run_body = nth(context, nth(context, nth(context, one_statements, 0), 2), 2);
    if !eval::enters_slot_frames()
        || handles::slot_table(context, list).is_none()
        || handles::slot_table(context, one).is_none()
        || !handles::has_shared_slot_code(context, one.body(), run_body)
    {
        return None;
    }
    // `if (nh > 1L) <several> else if (nh == 1L) <single> else expr`
    let branches = nth(context, list_statements, 1);
    let several = nth(context, branches, 2);
    // `value <- doTryCatch(return(expr), name, parentenv, handler)`
    let run_call = nth(context, nth(context, one_statements, 1), 2);
    Some(Chain {
        frame,
        list_function,
        one_function,
        parent_env,
        several: context.root(several),
        single: context.root(nth(context, nth(context, branches, 3), 2)),
        inner_call: context.root(nth(context, several, 1)),
        one_statements: context.root(one_statements),
        run_call: context.root(run_call),
        token_expression: context.root(nth(context, run_call, 1)),
    })
}

/// The `tryCatchList(expr, classes, parentenv, handlers)` call `call`, made from the frame at
/// `caller`, without running R code for it. GNU R's chain is `tryCatchList`, `tryCatchOne` and
/// `doTryCatch` for the last handler, and under `doTryCatch` the same three again for the
/// handlers before it. Each of those frames is pushed as the call that makes it would push it,
/// a slot frame whose arguments are bound, and its body's work is done here: `nh`, the
/// `doTryCatch` closure, the exiting handler. Then `expr` is forced under the innermost frame,
/// so `sys.calls()` and a condition's call read as in GNU R. An argument the body forces before
/// the frame below it runs (`names`, `parentenv`, the handler) is bound to its value, so
/// `substitute` on it in one of these frames gives the value where GNU R gives the argument's
/// code.
///
/// The frames are left innermost first as `expr` ends. A condition that a level's exiting
/// handler caught arrives as a jump to the level's token: `doTryCatch` returns the jump's value,
/// and `tryCatchOne` goes on to call the handler. Every other result passes through the level,
/// as the `return(expr)` that `doTryCatch` was given returns it from `tryCatchOne`.
fn chain_level<'s>(
    context: &mut Cx<'s>,
    chain: &Chain<'s>,
    call: Local<'s>,
    caller: usize,
    classes: Local<'s>,
    handlers: Local<'s, List>,
) -> R<Local<'s>> {
    let count = handlers.len();
    let expression = handles::root_unless_permanent(context, nth(context, call.read(context), 1));
    let reference = variable_reference(context, caller, expression)?;
    let arguments = [reference, classes, chain.parent_env, handlers.value()];
    let list_function = chain.list_function;
    handles::in_slot_frame(
        context,
        call,
        list_function,
        caller,
        arguments,
        |context, enclosing, list| {
            let chain = &pass_chain(chain, enclosing);
            let (classes, handlers) = (enclosing.pass(classes), enclosing.pass(handlers));
            let handler_count = handles::integer(context, count as i32)?;
            let nh = handles::permanent_symbol(|symbols| symbols.nh);
            bind_local(context, list, nh, handler_count)?;
            if count == 0 {
                return chain_expression(context, chain);
            }
            let Some(names) = classes
                .standard::<Str>()
                .filter(|names| names.len() >= count)
            else {
                return Err(error("internal error: a tryCatch handler has no class"));
            };
            let handler = context.root(handlers.get(context, count - 1));
            let (one_call, expression, name) = if count == 1 {
                let expr = handles::permanent_symbol(|symbols| symbols.expr);
                let expression = variable_reference(context, list, expr.value())?;
                (chain.single, expression, classes)
            } else {
                let inner = eval::frame_promise(context, list, chain.inner_call)?;
                let mut name = context.alloc::<Str>(1)?;
                name.set(context, 0, names.get(context, count - 1));
                (chain.several, inner.value(), name.finish().value())
            };
            let arguments = [expression, name, chain.parent_env, handler];
            let one_function = chain.one_function;
            handles::in_slot_frame(
                context,
                one_call,
                one_function,
                list,
                arguments,
                |context, enclosing, one| {
                    let chain = &pass_chain(chain, enclosing);
                    let (classes, handlers) = (enclosing.pass(classes), enclosing.pass(handlers));
                    let (name, handler) = (enclosing.pass(name), enclosing.pass(handler));
                    run_level(
                        context,
                        chain,
                        (list, one),
                        (classes, handlers),
                        name,
                        handler,
                    )
                },
            )
        },
    )
}

/// The `tryCatchOne` level in the frame at `one`, whose `tryCatchList` frame is at `list`: it
/// defines `doTryCatch`, pushes its frame with the exiting handler for `name` established,
/// runs the levels below it, and calls the handler when the condition it takes arrives.
fn run_level<'s>(
    context: &mut Cx<'s>,
    chain: &Chain<'s>,
    (list, one): (usize, usize),
    (classes, handlers): (Local<'s>, Local<'s, List>),
    name: Local<'s>,
    handler: Local<'s>,
) -> R<Local<'s>> {
    let run_function = define_inner_closure(context, one, chain.one_statements, 0)?;
    // The target of the level's exiting handler: the `return(expr)` promise `doTryCatch` gets,
    // which only this level holds, so the frame needs no environment to be a target.
    let token = eval::frame_promise(context, one, chain.token_expression)?;
    let mut caught = false;
    let arguments = [token.value(), name, chain.parent_env, handler];
    let value = handles::in_slot_frame(
        context,
        chain.run_call,
        run_function,
        one,
        arguments,
        |context, enclosing, _| {
            let chain = &pass_chain(chain, enclosing);
            let token = enclosing.pass(token);
            let (classes, handlers) = (enclosing.pass(classes), enclosing.pass(handlers));
            let (name, handler) = (enclosing.pass(name), enclosing.pass(handler));
            // `doTryCatch` forces `return(expr)`, which never returns to it, so the promise
            // reads as under evaluation while the level runs and as interrupted afterwards.
            token.read(context).set_flags(eval::PROMISE_SEEN, true);
            let result = match establish_exiting_handler(context, chain, name, handler, token) {
                Ok(()) if handlers.len() == 1 => chain_expression(context, chain),
                Ok(()) => inner_levels(context, chain, list, classes, handlers),
                Err(unwind) => Err(unwind),
            };
            let promise = token.read(context);
            promise.set_flags(eval::PROMISE_SEEN, false);
            promise.set_flags(eval::PROMISE_INTERRUPTED, true);
            match result {
                Err(unwind) => match handles::returned_value(context, &unwind, token.value()) {
                    Some(value) => {
                        caught = true;
                        Ok(value)
                    }
                    None => Err(unwind),
                },
                value => value,
            }
        },
    )?;
    if caught {
        return call_exiting_handler(context, one, value, chain);
    }
    Ok(value)
}

/// `.Internal(.addCondHands(name, list(handler), parentenv, environment(), FALSE))` in
/// `doTryCatch`'s frame, whose target is the level's `token`.
fn establish_exiting_handler<'s>(
    context: &Cx<'s>,
    chain: &Chain<'s>,
    name: Local<'s>,
    handler: Local<'s>,
    token: Local<'s, Promise>,
) -> R<()> {
    let Some(class) = name.standard::<Str>().filter(|name| !name.is_empty()) else {
        return Err(error("internal error: a tryCatch handler has no class"));
    };
    activity::count(Counter::HandlersEstablished);
    let state = interp();
    let below = state.handlers.clone();
    // The stack is traced, so the entry keeps what it holds once it is on it.
    state.handlers = Some(conditions::new_handler(conditions::Handler {
        class: class.get(context, 0).raw(),
        handler: handler.raw(),
        calling: false,
        calling_below: conditions::calling_established(&below),
        parent_env: chain.parent_env.raw(),
        target: token.raw(),
        next: below,
    }));
    Ok(())
}

/// The levels for the handlers before the last one, `names[-nh]` and `handlers[-nh]`, called
/// from the `tryCatchList` frame at `list`.
fn inner_levels<'s>(
    context: &mut Cx<'s>,
    chain: &Chain<'s>,
    list: usize,
    classes: Local<'s>,
    handlers: Local<'s, List>,
) -> R<Local<'s>> {
    let Some(classes) = classes.standard::<Str>() else {
        return Err(error("internal error: a tryCatch handler has no class"));
    };
    let count = handlers.len() - 1;
    let mut rest_classes = context.alloc::<Str>(count)?;
    let mut rest_handlers = context.alloc::<List>(count)?;
    for item in 0..count {
        rest_classes.set(context, item, classes.get(context, item));
        rest_handlers.set(context, item, handlers.get(context, item));
    }
    let rest_classes = rest_classes.finish();
    let mut rest_handlers = rest_handlers.owned();
    let label = handles::symbol(|symbols| symbols.names);
    handles::set_attribute(context, &mut rest_handlers, label, rest_classes.value())?;
    let rest_handlers = rest_handlers.finish();
    let call = chain.inner_call;
    chain_level(
        context,
        chain,
        call,
        list,
        rest_classes.value(),
        rest_handlers,
    )
}

/// `expr` forced in the `tryCatch` frame, as `doTryCatch`'s body reads it at the bottom of the
/// chain.
fn chain_expression<'s>(context: &mut Cx<'s>, chain: &Chain<'_>) -> R<Local<'s>> {
    // `doTryCatch`'s body reads `expr` as a variable, which is visible unless the code it
    // forces says otherwise.
    interp().visible = true;
    match argument(
        context,
        chain.frame,
        handles::symbol(|symbols| symbols.expr),
    )? {
        Some(value) => Ok(value),
        None => Err(error("argument \"expr\" is missing, with no default")),
    }
}

/// The rest of `tryCatchOne`'s body in the frame at `index` once `doTryCatch` has returned
/// `caught`, the condition, its call and the handler: it rebuilds the condition from
/// `value[[1L]]` (an error message when that is `NULL` or a string) and calls
/// `value[[3L]](cond)`.
fn call_exiting_handler<'s>(
    context: &mut Cx<'s>,
    index: usize,
    caught: Local<'s>,
    chain: &Chain<'s>,
) -> R<Local<'s>> {
    let value = handles::permanent_symbol(|symbols| symbols.value);
    bind_local(context, index, value, caught)?;
    // The R statements take every shape this code does not: a message in place of the
    // condition, and a frame with an environment, which may bind its own `simpleError`.
    let parts = caught.standard::<List>().filter(|parts| {
        let first = parts.get(context, 0);
        parts.len() == 3
            && first.r_type() != SexpType::String
            && (!first.is(handles::null())
                || handles::live_frame(context, index)
                    .recorded_environment()
                    .is(handles::null()))
    });
    let Some(parts) = parts else {
        run_statement(context, index, chain.one_statements, 2)?;
        return run_statement(context, index, chain.one_statements, 3);
    };
    let mut condition = context.root(parts.get(context, 0));
    if condition.is(handles::null()) {
        let text = interp().error_message.clone();
        let message = handles::text_vector(context, &[text.as_str()])?;
        let call = context.root(parts.get(context, 1));
        let names = (
            handles::permanent_symbol(|symbols| symbols.msg),
            handles::permanent_symbol(|symbols| symbols.call),
        );
        bind_local(context, index, names.0, message.value())?;
        bind_local(context, index, names.1, call)?;
        let classes = ["simpleError", "error", "condition"];
        condition = conditions::condition_object(context, &text, call, &classes, &[])?;
    }
    let cond = handles::permanent_symbol(|symbols| symbols.cond);
    bind_local(context, index, cond, condition)?;
    let handler = context.root(parts.get(context, 2));
    if handler.r_type() != SexpType::Closure {
        return run_statement(context, index, chain.one_statements, 3);
    }
    let statement = nth(context, chain.one_statements.read(context), 3);
    let Some(handler_call) = statement.downcast::<Language>() else {
        return Err(error("internal error: tryCatchOne calls no handler"));
    };
    let handler_call = context.root(handler_call);
    let mark = interp().references_used;
    let argument = variable_reference(context, index, cond.value())?;
    let recorded = handles::live_frame(context, index).recorded_environment();
    let caller = match recorded.downcast::<Environment>() {
        Some(environment) => Some(context.root(environment)),
        None => {
            interp().slot_owner = index as u32;
            None
        }
    };
    let result = handles::apply_closure(
        context,
        handler_call,
        handler,
        std::iter::once(argument),
        caller,
    );
    eval::return_references(context, mark);
    result
}

/// `withCallingHandlers(expr, ...)`. The prologue runs the R body's statements before `expr`:
/// it forces the handlers in order as `list(...)` does, binds `handlers`, `classes` and
/// `parentenv` in the frame, and establishes the handlers. Then it forces `expr`, as the R
/// body's last statement does, so the frame and its contents read as in GNU R.
fn do_with_calling_handlers<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    if !fast_paths_enabled() {
        return decline();
    }
    let Some(index) = args.frame_index() else {
        return decline();
    };
    let frame = args.closure_frame();
    let Some(mut items) = rooted_dots(context, frame) else {
        return decline();
    };
    // The R body raises the missing-argument error with the handlers established.
    if is_default(context, frame, handles::symbol(|symbols| symbols.expr)) {
        return decline();
    }
    let (handlers, classes, parent_env) = bind_handlers(context, index, &mut items)?;
    if class_count(classes) != items.len() {
        // `stop("condition handlers must be specified with a condition class")`
        let statements = original_statements(context, index)?;
        run_statement(context, index, statements, 3)?;
    }
    let calling = handles::logical_constant(context, 1)?;
    kernel(
        context,
        conditions::ADD_HANDLERS,
        &[
            classes,
            handlers.value(),
            parent_env,
            handles::null(),
            calling,
        ],
        frame,
    )?;
    let Some(value) = argument(context, frame, handles::symbol(|symbols| symbols.expr))? else {
        return Err(error("argument \"expr\" is missing, with no default"));
    };
    finish(context, frame, value, interp().visible)
}

/// `withRestarts(expr, ...)` for restarts given as functions or descriptions, as the warning
/// and message signals establish `muffleWarning` and `muffleMessage`. The prologue builds the
/// restart list `makeRestartList(...)` would: its frame returns before `expr` runs, and
/// forcing a spec written as a `function` expression runs no code, so nothing sees the
/// difference. `withOneRestart` and the frames below run as in GNU R.
fn do_with_restarts<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    if !fast_paths_enabled() {
        return decline();
    }
    let Some(index) = args.frame_index() else {
        return decline();
    };
    let environment = args.environment(context)?;
    let frame = args.closure_frame();
    let Some(mut specs) = restart_specs(context, frame) else {
        return decline();
    };
    for spec in specs.iter_mut() {
        spec.1 = handles::force(context, spec.1)?;
        let is_function = matches!(
            spec.1.r_type(),
            SexpType::Closure | SexpType::Builtin | SexpType::Special
        );
        if !is_function && spec.1.r_type() != SexpType::String {
            return decline();
        }
    }
    let statements = original_statements(context, index)?;
    for position in 0..5 {
        define_inner_closure(context, index, statements, position)?;
    }
    let make_restart = handles::symbol(|symbols| symbols.make_restart);
    let make_restart = eval::frame_value(context, environment, make_restart)?;
    let Some(make_restart) = make_restart.and_then(|value| value.downcast::<Closure>()) else {
        return decline();
    };
    let mut restarts = context.alloc::<List>(specs.len())?;
    for (position, &(name, spec)) in specs.iter().enumerate() {
        let restart = make_restart_for(context, make_restart, name, spec)?;
        restarts.set(context, position, restart);
    }
    let restarts_name = handles::permanent_symbol(|symbols| symbols.restarts);
    eval::define_variable(
        context,
        restarts_name,
        restarts.finish().value(),
        environment,
    )?;
    let statement = context.root(nth(context, statements.read(context), 6));
    let value = handles::evaluate(context, statement, environment)?;
    finish(context, frame, value, interp().visible)
}

/// The names and the unforced specs of the frame's `...`, when each has a name and forcing it
/// runs no code: it is a value, a forced promise or a promise of a `function` expression.
fn restart_specs<'s>(
    context: &Cx<'s>,
    frame: ClosureFrame,
) -> Option<SmallVec<[(Local<'s, Symbol>, Local<'s>); 4]>> {
    let function = handles::symbol(|symbols| symbols.function);
    let runs_no_code = |item: Gc<'_>| {
        item.downcast::<Promise>().is_none_or(|promise| {
            !handles::is_unbound(promise.result())
                || promise
                    .code()
                    .downcast::<Language>()
                    .is_some_and(|code| code.head().is(function))
        })
    };
    let mut specs = SmallVec::new();
    for &(tag, item) in &dots(context, frame)? {
        let name = tag.downcast::<Symbol>()?;
        if name.name().bytes().is_empty() || !runs_no_code(item) {
            return None;
        }
        specs.push((handles::interned_symbol(name), context.root(item)));
    }
    Some(specs)
}

/// `makeRestart(handler = spec)` or `makeRestart(description = spec)` with its `name` set to
/// `name`: the frame `makeRestart` would leave holds its arguments, and the defaults it forces,
/// `function(...) NULL` and `function(c) TRUE`, are closures over that frame.
fn make_restart_for<'s>(
    context: &mut Cx<'s>,
    make_restart: Local<'s, Closure>,
    name: Local<'s, Symbol>,
    spec: Local<'s>,
) -> R<Local<'s>> {
    let enclosure = context.root(make_restart.read(context).environment());
    let environment = handles::new_environment(context, enclosure)?;
    // name, handler, description, test, interactive
    let mut formals: SmallVec<[(Local<'s, Symbol>, Local<'s>); 6]> = SmallVec::new();
    let mut formal = make_restart.read(context).formals();
    while formal.r_type() == SexpType::Pairlist
        && let Some((default, tag, rest)) = handles::cell_fields(formal)
    {
        let Some(symbol) = tag.downcast::<Symbol>() else {
            return Err(error("makeRestart has unexpected formals"));
        };
        let default = handles::root_unless_permanent(context, default);
        formals.push((handles::interned_symbol(symbol), default));
        formal = rest;
    }
    let spec_is_text = spec.r_type() == SexpType::String;
    let (handler, description) = (
        handles::symbol(|symbols| symbols.handler),
        handles::symbol(|symbols| symbols.description),
    );
    let mut fields = [handles::null(); 6];
    for (position, &(symbol, default)) in formals.iter().enumerate() {
        let value =
            if (symbol.is(handler) && !spec_is_text) || (symbol.is(description) && spec_is_text) {
                spec
            } else {
                handles::evaluate(context, default, environment)?
            };
        eval::define_variable(context, symbol, value, environment)?;
        let field = if position == 0 { 0 } else { position + 1 };
        if field >= fields.len() {
            return Err(error("makeRestart has unexpected formals"));
        }
        fields[field] = value;
    }
    let mut label = context.alloc::<Str>(1)?;
    label.set(context, 0, name.read(context).name());
    fields[0] = label.finish().value();
    let mut restart = context.alloc::<List>(fields.len())?;
    for (position, &field) in fields.iter().enumerate() {
        restart.set(context, position, field);
    }
    let mut restart = restart.owned();
    let field_names = handles::text_vector(
        context,
        &[
            "name",
            "exit",
            "handler",
            "description",
            "test",
            "interactive",
        ],
    )?;
    let names = handles::symbol(|symbols| symbols.names);
    handles::set_attribute(context, &mut restart, names, field_names.value())?;
    let class = handles::text_vector(context, &["restart"])?;
    let class_name = handles::symbol(|symbols| symbols.class);
    handles::set_attribute(context, &mut restart, class_name, class.value())?;
    Ok(restart.finish().value())
}

/// `doWithOneRestart(expr, restart)`: sets the restart's `exit` to the frame, establishes it
/// and evaluates `expr`, whose `return(expr)` returns from `withOneRestart`.
fn do_do_with_one_restart<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    if !fast_paths_enabled() {
        return decline();
    }
    let environment = args.environment(context)?;
    let frame = args.closure_frame();
    let Some(restart) = argument(context, frame, handles::symbol(|s| s.restart))? else {
        return decline();
    };
    let Some(list) = restart.standard::<List>() else {
        return decline();
    };
    if !is_plain_restart(context, restart, environment)? {
        return decline();
    }
    let label = handles::symbol(|symbols| symbols.names);
    let field_names = handles::get_attribute(context, restart, label);
    let exit = field_names.standard::<Str>().and_then(|field_names| {
        (0..field_names.len().min(list.len()))
            .find(|&position| field_names.get(position).bytes() == b"exit")
    });
    let Some(exit) = exit else {
        return decline();
    };
    let mut copy = handles::shallow_duplicate(context, list)?;
    copy.set(context, exit, environment.value());
    let copy = copy.finish().value();
    let restart_name = handles::permanent_symbol(|symbols| symbols.restart);
    eval::define_variable(context, restart_name, copy, environment)?;
    kernel(context, conditions::ADD_RESTART, &[copy], frame)?;
    let expr = handles::permanent_symbol(|symbols| symbols.expr);
    let value = handles::evaluate(context, expr.value(), environment)?;
    finish(context, frame, value, interp().visible)
}

/// Whether `restart` is a list of class `restart` alone, whose `$` and `$<-` no method
/// visible from `environment` takes over.
fn is_plain_restart<'s>(
    context: &mut Cx<'s>,
    restart: Local<'s>,
    environment: Local<'s, Environment>,
) -> R<bool> {
    let class = handles::get_attribute(context, restart, handles::symbol(|s| s.class));
    let plain = class
        .standard::<Str>()
        .is_some_and(|class| class.len() == 1 && class.get(0).bytes() == b"restart");
    if !plain {
        return Ok(false);
    }
    let base = handles::base_namespace();
    for method in [
        handles::symbol(|symbols| symbols.dollar_restart),
        handles::symbol(|symbols| symbols.dollar_assign_restart),
    ] {
        if handles::lookup_method(context, method, environment, base)?.is_some() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `withOneRestart(expr, restart)`. After the restart is invoked, a handler that takes no
/// arguments and whose body is a constant, as `muffleWarning`'s `function() NULL`, returns
/// that constant without the `docall()` and `do.call()` frames, where no code would run.
fn do_with_one_restart<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    if !fast_paths_enabled() {
        return decline();
    }
    let Some(index) = args.frame_index() else {
        return decline();
    };
    let environment = args.environment(context)?;
    let frame = args.closure_frame();
    let statements = original_statements(context, index)?;
    define_inner_closure(context, index, statements, 0)?;
    // Returns from this frame unless the restart is invoked.
    let statement = context.root(nth(context, statements.read(context), 1));
    handles::evaluate(context, statement, environment)?;
    let restart_args = handles::symbol(|symbols| symbols.restart_args);
    let restart_args = eval::frame_value(context, environment, restart_args)?;
    let Some(restart) = argument(context, frame, handles::symbol(|s| s.restart))? else {
        return decline_after(context, frame, statements, 2, environment);
    };
    let no_arguments = restart_args
        .and_then(|arguments| arguments.standard::<List>())
        .is_some_and(|arguments| arguments.is_empty());
    if !no_arguments
        || restart.r_type() != SexpType::List
        || !is_plain_restart(context, restart, environment)?
    {
        return decline_after(context, frame, statements, 2, environment);
    }
    let body = list_field(context, restart, b"handler")
        .and_then(|handler| handler.downcast::<Closure>())
        .map(|handler| handler.read(context))
        .filter(|handler| handler.formals().is(handles::null()))
        .and_then(handles::closure_source)
        .filter(|body| {
            !matches!(
                body.r_type(),
                SexpType::Language | SexpType::Symbol | SexpType::Promise | SexpType::Bytecode
            )
        })
        .map(|body| context.root(body));
    let Some(body) = body else {
        return decline_after(context, frame, statements, 2, environment);
    };
    finish(context, frame, body, true)
}

/// Runs the R body's statements from `position` on, for a fast path that has done the ones
/// before it exactly as the R body would, and finishes the call with the last value.
fn decline_after<'s>(
    context: &mut Cx<'s>,
    frame: ClosureFrame,
    statements: Local<'s>,
    position: usize,
    environment: Local<'s, Environment>,
) -> R<Local<'s>> {
    let mut value = handles::null();
    for position in position.. {
        let rest = tail(context, statements.read(context), position);
        let Some((statement, _, _)) = handles::cell_fields(rest) else {
            break;
        };
        let statement = context.root(statement);
        value = handles::evaluate(context, statement, environment)?;
    }
    finish(context, frame, value, interp().visible)
}

/// `tryInvokeRestart(r)` and `invokeRestart(r)` for a restart named by a string and given no
/// arguments, as `suppressWarnings()` and `suppressMessages()` call them. `findRestart()`
/// would scan the restarts with no condition to test, so its frames run no other code and the
/// restart is invoked from the same frame as in GNU R.
fn invoke_restart_by_name<'s>(
    context: &mut Cx<'s>,
    args: &Args<'_, 's>,
    quiet_when_missing: bool,
) -> R<Local<'s>> {
    if !fast_paths_enabled() {
        return decline();
    }
    let frame = args.closure_frame();
    let Some(name) = argument(context, frame, handles::symbol(|symbols| symbols.r))? else {
        return decline();
    };
    let Some(name) = name.standard::<Str>().filter(|text| {
        !handles::is_object(name) && text.len() == 1 && !handles::is_na(text.get(context, 0))
    }) else {
        return decline();
    };
    if dots(context, frame).is_none_or(|items| !items.is_empty()) {
        return decline();
    }
    let wanted = name.get(context, 0).bytes();
    let mut chosen = None;
    for (_, restart) in handles::restart_entries(context) {
        let Some(restart_name) = restart
            .standard::<List>()
            .filter(|restart| restart.len() >= 2)
            .and_then(|restart| restart.get(0).standard::<Str>())
            .filter(|text| text.len() == 1 && !handles::is_na(text.get(0)))
        else {
            return decline();
        };
        if restart_name.get(0).bytes() == wanted {
            chosen = Some(context.root(restart));
            break;
        }
    }
    // Below the established restarts sits top level's `abort`, and a missing restart is an
    // error for `invokeRestart()`; the R body handles both.
    let is_abort = wanted == b"abort";
    if let Some(restart) = chosen {
        let arguments = context.alloc::<List>(0)?.finish().value();
        return kernel(
            context,
            conditions::INVOKE_RESTART,
            &[restart, arguments],
            frame,
        );
    }
    if !quiet_when_missing || is_abort {
        return decline();
    }
    finish(context, frame, handles::null(), false)
}

fn do_try_invoke_restart<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    invoke_restart_by_name(context, args, true)
}

fn do_invoke_restart_named<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    invoke_restart_by_name(context, args, false)
}

/// The algorithm `match.arg(method)` picks in `order` and `sort.int`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SortMethod {
    Auto,
    Shell,
    Quick,
    Radix,
}

/// `order(..., na.last, decreasing, method)` for keys that are no objects, in the branches the
/// R body hands to `.Internal(radixsort())` or `.Internal(order())`. The body checks every key
/// with two `vapply()` calls over closures and calls `match.arg`; here the checks are loops.
/// Arguments are forced as the body forces them: the keys, `decreasing`, `na.last` where the
/// sortedness pass reads it, then `na.last` before the internal. `method` is forced inside
/// `match.arg`'s frame, so it must be left out or read without running code. An `na.last = NA`
/// outside the radix sort, a `decreasing` the internals would reject, keys of differing lengths
/// or of a type a kernel reports, and any kernel error decline, so the body reports them.
unsafe fn do_order_prologue(call: &Call<'_>) -> R<Sexp> {
    if !fast_paths_enabled() {
        return decline_raw();
    }
    let frame = ClosureFrame::of(call);
    let symbols = symbols();
    let Some(items) = dots_raw(frame)? else {
        return decline_raw();
    };
    let mut keys: SmallVec<[Sexp; 4]> = SmallVec::new();
    for (_, item) in items {
        let value = eval::value_of(item)?;
        crate::heap().root(value);
        keys.push(value);
    }
    let Some(decreasing) = argument_raw(frame, symbols.decreasing)? else {
        return decline_raw();
    };
    let Some(directions) = plain_logicals(decreasing) else {
        return decline_raw();
    };
    let numeric = |key: Sexp| matches!(key.kind(), SexpType::Integer | SexpType::Real);
    let mut na_last = None;
    if keys.len() == 1 && numeric(keys[0]) && !keys[0].is_object() && length(keys[0]) > 0 {
        na_last = argument_raw(frame, symbols.na_last)?;
        if na_last.is_none() {
            return decline_raw();
        }
    }
    let Some(method) = sort_method(frame)? else {
        return decline_raw();
    };
    if keys.iter().any(|key| key.is_object()) {
        return decline_raw();
    }
    let radix = match method {
        SortMethod::Radix => true,
        SortMethod::Auto => keys.iter().all(|&key| {
            (numeric(key) || key.kind() == SexpType::Logical) && length(key) <= i32::MAX as usize
        }),
        SortMethod::Shell => false,
        // `order` has no quick sort, so `match.arg` reports the choice.
        SortMethod::Quick => return decline_raw(),
    };
    let na_last = match na_last {
        Some(value) => value,
        None => match argument_raw(frame, symbols.na_last)? {
            Some(value) => value,
            None => return decline_raw(),
        },
    };
    let Some(na_last_flag) = plain_flag_or_na(na_last) else {
        return decline_raw();
    };
    let readable = |key: Sexp| match key.kind() {
        SexpType::Logical | SexpType::Integer | SexpType::Real | SexpType::String => true,
        SexpType::Complex => !radix,
        _ => false,
    };
    if !keys.iter().all(|&key| readable(key))
        || keys.iter().any(|&key| length(key) != length(keys[0]))
    {
        return decline_raw();
    }
    let mut args: SmallVec<[Sexp; 8]> = SmallVec::new();
    let value = if radix {
        // `rep_len(decreasing, length(z))` pads an empty `decreasing` with NA.
        if directions.is_empty() && !keys.is_empty() {
            return decline_raw();
        }
        let recycled: SmallVec<[i32; 4]> = (0..keys.len())
            .map(|position| directions[position % directions.len()])
            .collect();
        if recycled.contains(&NA_LOGICAL) {
            return decline_raw();
        }
        let recycled = values::logical_vector(&recycled)?;
        crate::heap().root(recycled);
        args.extend([
            na_last,
            recycled,
            values::scalar_bool(false)?,
            values::scalar_bool(true)?,
        ]);
        args.extend(keys.iter().copied());
        kernel_raw(sort::do_radixsort, &args, frame)
    } else {
        if na_last_flag == NA_LOGICAL || directions != [0] && directions != [1] {
            return decline_raw();
        }
        args.extend([na_last, decreasing]);
        args.extend(keys.iter().copied());
        kernel_raw(sort::do_order, &args, frame)
    };
    match value {
        Ok(value) => finish_raw(frame, value, true),
        Err(Unwind::Error(_)) => decline_raw(),
        Err(other) => Err(other),
    }
}

/// `sort.int(x, partial, na.last, decreasing, method, index.return)` for a plain vector `x`; see
/// [`sorted_vector`]. The body forces `decreasing`, `partial`, `index.return` and `x` in that
/// order, `method` inside `match.arg`, and `na.last` in its own frame except on the radix path
/// of a vector that is not numeric without `index.return`, where `order()` forces it.
unsafe fn do_sort_int(call: &Call<'_>) -> R<Sexp> {
    if !fast_paths_enabled() {
        return decline_raw();
    }
    let frame = ClosureFrame::of(call);
    let symbols = symbols();
    let Some(decreasing) = argument_raw(frame, symbols.decreasing)? else {
        return decline_raw();
    };
    let Some(decreasing) = plain_flag(decreasing) else {
        return decline_raw();
    };
    if argument_raw(frame, symbols.partial)? != Some(nil()) {
        return decline_raw();
    }
    let Some(index_return) = argument_raw(frame, symbols.index_return)? else {
        return decline_raw();
    };
    let Some(index_return) = plain_flag(index_return) else {
        return decline_raw();
    };
    let Some(method) = sort_method(frame)? else {
        return decline_raw();
    };
    if !matches!(method, SortMethod::Auto | SortMethod::Radix) {
        return decline_raw();
    }
    // With `index.return` and an explicit radix method, `is.na(na.last)` comes before `x`.
    let mut na_last = None;
    if index_return && method == SortMethod::Radix {
        na_last = argument_raw(frame, symbols.na_last)?;
        if na_last.is_none() {
            return decline_raw();
        }
    }
    let Some(x) = argument_raw(frame, symbols.x)? else {
        return decline_raw();
    };
    if x == nil() && method == SortMethod::Auto {
        return finish_raw(frame, nil(), true);
    }
    if !is_sortable_vector(x) {
        return decline_raw();
    }
    let numeric = matches!(x.kind(), SexpType::Integer | SexpType::Real);
    let na_last = match na_last {
        Some(value) => Some(value),
        None if index_return || numeric || method_is_shell(method, x) => {
            argument_raw(frame, symbols.na_last)?
        }
        None => quiet_formal(frame, symbols.na_last, || {
            values::scalar_logical(NA_LOGICAL)
        })?,
    };
    let Some(na_last) = na_last.and_then(|value| plain_flag_or_na(value)) else {
        return decline_raw();
    };
    match sorted_vector(frame, x, decreasing, na_last, method, index_return)? {
        Some(value) => finish_raw(frame, value, true),
        None => decline_raw(),
    }
}

/// `sort.default(x, decreasing, na.last, ...)` for an `x` that is no object, which the body
/// passes to `sort.int()` with its other arguments; see [`sorted_vector`]. `sort.int` forces
/// them in its own frame, so each must be left out or read without running code, and `...`
/// may name only `partial` (as `NULL`), `method` and `index.return`, each once and in full.
unsafe fn do_sort_default(call: &Call<'_>) -> R<Sexp> {
    if !fast_paths_enabled() {
        return decline_raw();
    }
    let frame = ClosureFrame::of(call);
    let symbols = symbols();
    let Some(x) = argument_raw(frame, symbols.x)? else {
        return decline_raw();
    };
    if x.is_object() {
        return decline_raw();
    }
    let decreasing = quiet_formal(frame, symbols.decreasing, || values::scalar_bool(false))?;
    let Some(decreasing) = decreasing.and_then(|value| plain_flag(value)) else {
        return decline_raw();
    };
    let na_last = quiet_formal(frame, symbols.na_last, || {
        values::scalar_logical(NA_LOGICAL)
    })?;
    let Some(na_last) = na_last.and_then(|value| plain_flag_or_na(value)) else {
        return decline_raw();
    };
    let Some(items) = dots_raw(frame)? else {
        return decline_raw();
    };
    let (mut method, mut index_return, mut partial) = (None, None, false);
    for (tag, item) in items {
        let Some(value) = quiet_value(item)? else {
            return decline_raw();
        };
        if tag == symbols.method && method.is_none() {
            method = Some(method_choice(value));
        } else if tag == symbols.index_return && index_return.is_none() {
            index_return = Some(plain_flag(value));
        } else if tag == symbols.partial && !partial && value == nil() {
            partial = true;
        } else {
            return decline_raw();
        }
    }
    let Some(method) = method.unwrap_or(Some(SortMethod::Auto)) else {
        return decline_raw();
    };
    let Some(index_return) = index_return.unwrap_or(Some(false)) else {
        return decline_raw();
    };
    if x == nil() && method == SortMethod::Auto {
        return finish_raw(frame, nil(), true);
    }
    if !matches!(method, SortMethod::Auto | SortMethod::Radix) || !is_sortable_vector(x) {
        return decline_raw();
    }
    match sorted_vector(frame, x, decreasing, na_last, method, index_return)? {
        Some(value) => finish_raw(frame, value, true),
        None => decline_raw(),
    }
}

/// What `sort.int` returns for a plain vector `x` (see [`is_sortable_vector`]) with `partial`
/// left `NULL` and `method` `"auto"` or `"radix"`. On the radix path that is `x[order(x, ...)]`.
/// On the shell path (strings and complex numbers under `"auto"`) it is the values without NAs
/// sorted by `.Internal(sort())`, or with names `x[order(x)]`, and then the NAs where `na.last`
/// puts them. Only names survive either way. `None` where the body would report an error, and
/// for `index.return` on the shell path.
unsafe fn sorted_vector(
    frame: ClosureFrame,
    x: Sexp,
    decreasing: bool,
    na_last: i32,
    method: SortMethod,
    index_return: bool,
) -> R<Option<Sexp>> {
    let attempt = |result: R<Sexp>| match result {
        Ok(value) => Ok(Some(value)),
        Err(Unwind::Error(_)) => Ok(None),
        Err(other) => Err(other),
    };
    if !method_is_shell(method, x) {
        if x.kind() == SexpType::Complex {
            return Ok(None);
        }
        // `x[!is.na(x)]` with `na.last = TRUE`, so that `ix` indexes the vector without NAs.
        let (source, na_last) = if index_return && na_last == NA_LOGICAL {
            let missing = na_positions(x)?;
            if missing.is_empty() {
                (x, 1)
            } else {
                (take(x, &without(length(x), &missing))?, 1)
            }
        } else {
            (x, na_last)
        };
        let args = [
            values::scalar_logical(na_last)?,
            values::scalar_bool(decreasing)?,
            values::scalar_bool(false)?,
            values::scalar_bool(true)?,
            source,
        ];
        let Some(order) = attempt(kernel_raw(sort::do_radixsort, &args, frame))? else {
            return Ok(None);
        };
        let positions: Vec<usize> = values::ints(order)
            .iter()
            .map(|&position| position as usize - 1)
            .collect();
        let sorted = take(source, &positions)?;
        if !index_return {
            return Ok(Some(sorted));
        }
        let result = values::list_vector(&[sorted, order])?;
        crate::heap().root(result);
        values::set_attr(
            result,
            symbols().names,
            values::string_vector(&["x", "ix"])?,
        )?;
        return Ok(Some(result));
    }
    if index_return {
        return Ok(None);
    }
    let missing = na_positions(x)?;
    let present = without(length(x), &missing);
    let rest = if missing.is_empty() {
        x
    } else {
        take(x, &present)?
    };
    let decreasing = values::scalar_bool(decreasing)?;
    if values::names(x) != nil() {
        let yes = values::scalar_bool(true)?;
        let Some(order) = attempt(kernel_raw(sort::do_order, &[yes, decreasing, rest], frame))?
        else {
            return Ok(None);
        };
        let mut positions: Vec<usize> = values::ints(order)
            .iter()
            .map(|&position| present[position as usize - 1])
            .collect();
        match na_last {
            NA_LOGICAL => {}
            0 => {
                positions.splice(0..0, missing.iter().copied());
            }
            _ => positions.extend(missing.iter().copied()),
        }
        return take(x, &positions).map(Some);
    }
    let Some(sorted) = attempt(kernel_raw(sort::do_sort, &[rest, decreasing], frame))? else {
        return Ok(None);
    };
    if missing.is_empty() || na_last == NA_LOGICAL {
        return Ok(Some(sorted));
    }
    let missing = take(x, &missing)?;
    let (first, second) = if na_last == 0 {
        (missing, sorted)
    } else {
        (sorted, missing)
    };
    let combined = values::alloc(x.kind(), length(first) + length(second))?;
    for index in 0..length(first) {
        copy_element(first, index, combined, index);
    }
    for index in 0..length(second) {
        copy_element(second, index, combined, length(first) + index);
    }
    Ok(Some(combined))
}

/// Whether `sort.int` takes the shell path for `x` under `method`: `"auto"` for a vector that is
/// neither numeric nor logical.
unsafe fn method_is_shell(method: SortMethod, x: Sexp) -> bool {
    method == SortMethod::Auto
        && !matches!(
            x.kind(),
            SexpType::Logical | SexpType::Integer | SexpType::Real
        )
}

/// A vector `sort.int` sorts without dispatch or a step the port leaves to the body: atomic of
/// a sortable type, no object, no attribute but names, and of a length `is.integer(length(x))`
/// accepts.
unsafe fn is_sortable_vector(x: Sexp) -> bool {
    if !matches!(
        x.kind(),
        SexpType::Logical
            | SexpType::Integer
            | SexpType::Real
            | SexpType::String
            | SexpType::Complex
    ) || x.is_object()
        || length(x) > i32::MAX as usize
    {
        return false;
    }
    let attributes = x.attrib();
    attributes == nil() || (attributes.tag() == symbols().names && attributes.cdr() == nil())
}

/// The zero-based positions where `is.na(x)` is true, in order.
unsafe fn na_positions(x: Sexp) -> R<Vec<usize>> {
    let x = values::materialize(x)?;
    let positions = match x.kind() {
        SexpType::Logical | SexpType::Integer => values::ints(x)
            .iter()
            .enumerate()
            .filter_map(|(position, &value)| (value == NA_INTEGER).then_some(position))
            .collect(),
        SexpType::Real => values::reals(x)
            .iter()
            .enumerate()
            .filter_map(|(position, value)| value.is_nan().then_some(position))
            .collect(),
        SexpType::Complex => values::complexes(x)
            .iter()
            .enumerate()
            .filter_map(|(position, value)| {
                (value.r.is_nan() || value.i.is_nan()).then_some(position)
            })
            .collect(),
        SexpType::String => (0..length(x))
            .filter(|&position| x.element(position) == values::na_string())
            .collect(),
        _ => Vec::new(),
    };
    Ok(positions)
}

/// The positions below `count` that are not in the sorted `excluded`.
fn without(count: usize, excluded: &[usize]) -> Vec<usize> {
    (0..count)
        .filter(|position| excluded.binary_search(position).is_err())
        .collect()
}

/// `x[positions + 1]` for in-range positions: the elements and, when `x` has them, their names.
unsafe fn take(x: Sexp, positions: &[usize]) -> R<Sexp> {
    let result = crate::subset::select_elements(x, positions)?;
    crate::heap().root(result);
    let names = values::names(x);
    if names != nil() {
        let selected = crate::subset::select_elements(names, positions)?;
        values::set_attr(result, symbols().names, selected)?;
    }
    Ok(result)
}

/// Copies element `index` of `source` into slot `slot` of `target`, a fresh vector of the same
/// atomic type.
unsafe fn copy_element(source: Sexp, index: usize, target: Sexp, slot: usize) {
    match source.kind() {
        SexpType::Logical | SexpType::Integer => {
            values::ints_mut(target)[slot] = values::ints(source)[index];
        }
        SexpType::Real => values::reals_mut(target)[slot] = values::reals(source)[index],
        SexpType::Complex => {
            values::complexes_mut(target)[slot] = values::complexes(source)[index];
        }
        _ => values::set_elt(target, slot, source.element(index)),
    }
}

/// The `method` formal as `match.arg` resolves it, when the call left it out or gave one of the
/// choices in full in a value read without running code; `None` otherwise.
unsafe fn sort_method(frame: ClosureFrame) -> R<Option<SortMethod>> {
    let method = symbols().method;
    match formals_raw(frame, [method]) {
        Some([FormalRaw::Default(_)]) => Ok(Some(SortMethod::Auto)),
        Some([FormalRaw::Given(_)]) => {
            Ok(given_without_code(frame, method)?.and_then(|value| method_choice(value)))
        }
        None => Ok(None),
    }
}

/// The method a string names in full; `None` for anything `match.arg` would complete, reject
/// or take as the whole vector of choices.
unsafe fn method_choice(value: Sexp) -> Option<SortMethod> {
    if value.kind() != SexpType::String
        || value.attrib() != nil()
        || length(value) != 1
        || value.element(0) == values::na_string()
    {
        return None;
    }
    match value.element(0).bytes() {
        b"auto" => Some(SortMethod::Auto),
        b"shell" => Some(SortMethod::Shell),
        b"quick" => Some(SortMethod::Quick),
        b"radix" => Some(SortMethod::Radix),
        _ => None,
    }
}

/// The formal `symbol` when the body forces it inside a closure it calls: `default()` when the
/// call left it out, else its value when reading it runs no code; `None` otherwise.
unsafe fn quiet_formal(
    frame: ClosureFrame,
    symbol: Sexp,
    default: impl FnOnce() -> R<Sexp>,
) -> R<Option<Sexp>> {
    match formals_raw(frame, [symbol]) {
        Some([FormalRaw::Default(_)]) => default().map(Some),
        Some([FormalRaw::Given(_)]) => given_without_code(frame, symbol),
        None => Ok(None),
    }
}

/// The value of a `...` element when reading it runs no code.
unsafe fn quiet_value(item: Sexp) -> R<Option<Sexp>> {
    if item.kind() != SexpType::Promise {
        return Ok(Some(item));
    }
    if item.car() != values::unbound() {
        return Ok(Some(item.car()));
    }
    let settled = eval::settled_without_code(item)?;
    if let Some(settled) = settled {
        crate::heap().root(settled);
    }
    Ok(settled)
}

/// The elements of a logical vector without attributes, as `as.logical()` leaves it.
unsafe fn plain_logicals<'a>(value: Sexp) -> Option<&'a [i32]> {
    (value.kind() == SexpType::Logical && value.attrib() == nil() && !value.is_altrep())
        .then(|| values::ints(value))
}

/// `TRUE` or `FALSE` as a logical vector of length one without attributes.
unsafe fn plain_flag(value: Sexp) -> Option<bool> {
    match plain_flag_or_na(value)? {
        NA_LOGICAL => None,
        flag => Some(flag != 0),
    }
}

/// `TRUE`, `FALSE` or `NA` as a logical vector of length one without attributes.
unsafe fn plain_flag_or_na(value: Sexp) -> Option<i32> {
    match plain_logicals(value)? {
        [flag] => Some(*flag),
        _ => None,
    }
}
