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
        handles::{self, Args, Tagged, safe},
        interp,
        session::FNV_OFFSET,
        sort,
        system::{DateFromText, date_from_text},
        unwind::{R, Unwind, error},
        values::{self, missing_arg, nil, symbols},
    },
    heap::{
        activity::{self, Counter},
        handle::{
            Atomic, Chars, Closure, Complex, Cx, Enclosing, Environment, Gc, Integer, Language,
            List, Local, Logical, Pairlist, Promise, Real, Step, Str, Symbol,
        },
        object::{NA_INTEGER, NA_LOGICAL, NA_REAL, Sexp, SexpType, gp},
    },
    smallvec::SmallVec,
    std::borrow::Cow,
};

pub const BUILTINS: &[BuiltinDef] = &[
    internal("ryMatchArg", 0, safe!(do_match_arg)).prologue(),
    internal("ryStopifnot", 0, safe!(do_stopifnot)).prologue(),
    internal("rySetdiff", 0, safe!(do_setdiff)).prologue(),
    internal("ryIntersect", 0, safe!(do_intersect)).prologue(),
    internal("ryStructure", 0, safe!(do_structure)).prologue(),
    internal("rySysGetenv", 0, safe!(do_sys_getenv)).prologue(),
    internal("rySysSetenv", 0, safe!(do_sys_setenv)).prologue(),
    internal("rySysWhich", 0, safe!(do_sys_which)).prologue(),
    internal("ryFormatDefault", 0, safe!(do_format_default)).prologue(),
    internal("ryFormatC", 0, safe!(do_format_c)).prologue(),
    internal("ryPmin", 0, safe!(do_pmin)).prologue(),
    internal("ryPmax", 0, safe!(do_pmax)).prologue(),
    internal("ryAsDateCharacter", 0, safe!(do_as_date_character)).prologue(),
    internal("ryDeparse", 0, safe!(do_deparse)).prologue(),
    internal("ryDeparseOpts", 0, safe!(do_deparse_opts)).prologue(),
    internal("ryReduce", 0, safe!(do_reduce)).prologue(),
    internal(
        "ryAssignNativeRoutines",
        0,
        safe!(do_assign_native_routines),
    )
    .prologue(),
    internal("ryMessage", 0, safe!(do_message)).prologue(),
    internal("ryWarning", 0, safe!(do_warning)).prologue(),
    internal("rySignalCondition", 0, safe!(do_signal_condition)).prologue(),
    internal("ryTryCatch", 0, safe!(do_try_catch)).prologue(),
    internal("ryWithCallingHandlers", 0, safe!(do_with_calling_handlers)).prologue(),
    internal("ryWithRestarts", 0, safe!(do_with_restarts)).prologue(),
    internal("ryWithOneRestart", 0, safe!(do_with_one_restart)).prologue(),
    internal("ryDoWithOneRestart", 0, safe!(do_do_with_one_restart)).prologue(),
    internal("ryTryInvokeRestart", 0, safe!(do_try_invoke_restart)).prologue(),
    internal("ryInvokeRestart", 0, safe!(do_invoke_restart_named)).prologue(),
    internal("ryIfelse", 0, safe!(do_ifelse)).prologue(),
    internal("ryIsTrue", 0, safe!(do_is_true)).prologue(),
    internal("ryIsFalse", 0, safe!(do_is_false)).prologue(),
    internal("ryUnname", 0, safe!(do_unname)).prologue(),
    internal("ryIn", 0, safe!(do_in)).prologue(),
    internal("ryUnlist", 0, safe!(do_unlist)).prologue(),
    internal("ryOrder", 0, safe!(do_order_prologue)).prologue(),
    internal("rySortInt", 0, safe!(do_sort_int)).prologue(),
    internal("rySortDefault", 0, safe!(do_sort_default)).prologue(),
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

/// How a registered closure's native code reads the call's arguments. An entry is two words, so
/// a lookup returns it in registers; a routine's plan lives in [`interp::Interp::routine_plans`].
#[derive(Clone, Copy)]
pub enum Entry {
    /// As the closure would receive them, untagged. `inlined` marks a closure GNU R's
    /// compiler inlines (see [`NATIVE_ENTRIES`]).
    Whole { code: NativeEntry, inlined: bool },
    /// Matched to the closure's formals, with the defaults filled in, and passed to the
    /// routine as the closure's body passes them ([`recognize_routine_closure`]).
    Routine(RoutineEntry, PlanIndex),
}

/// The position of a [`RoutinePlan`] in [`interp::Interp::routine_plans`].
#[derive(Clone, Copy)]
pub struct PlanIndex(u16);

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
    if stats && let Some(plan) = plan_index(plan) {
        register(context, function, Entry::Routine(code, plan));
    }
    Ok(())
}

/// The index of `plan` in [`interp::Interp::routine_plans`], added when no equal plan is
/// there yet. The distribution closures share a handful of plans, so the table stays small.
fn plan_index(plan: RoutinePlan) -> Option<PlanIndex> {
    let plans = &mut interp().routine_plans;
    let position = match plans.iter().position(|candidate| *candidate == plan) {
        Some(position) => position,
        None => {
            plans.push(plan);
            plans.len() - 1
        }
    };
    u16::try_from(position).ok().map(PlanIndex)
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
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RoutinePlan {
    sources: [Source; MAX_ROUTINE_ARGUMENTS],
    count: usize,
    /// The formal the closure's body tests with `missing()`, which the call must leave out.
    absent: Option<u8>,
}

/// Where one argument of the routine comes from.
#[derive(Clone, Copy, PartialEq, Eq)]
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
/// the caller has already looked up. Inlined, so the entry and the result stay in registers
/// rather than going through the stack on the by-value path.
#[inline(always)]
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
        Some(Entry::Routine(code, PlanIndex(index))) => {
            let Some(&plan) = interp().routine_plans.get(usize::from(index)) else {
                return Ok(None);
            };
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
        let function = handles::held_closure(context, function);
        let args = handles::tagged(context, &args);
        enter(context, function, entry, args).map(|value| value.map(Local::raw))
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
    let which = match which {
        None => false,
        Some(which)
            if which.r_type() == SexpType::Logical && handles::length(context, which) == 1 =>
        {
            match handles::logical_scalar(context, which) {
                NA_LOGICAL => return Ok(None),
                which => which == 1,
            }
        }
        Some(_) => return Ok(None),
    };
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

// Out of line, or its large frame is set up on every scalar lookup in `positions`.
#[inline(never)]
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

/// The value of the formal `symbol` in `frame`, supplied or defaulted, forced as evaluating the
/// name would; `None` when it has neither a value nor a default.
pub(crate) fn argument<'s>(
    context: &mut Cx<'s>,
    frame: ClosureFrame,
    symbol: Gc<'_, Symbol>,
) -> R<Option<Local<'s>>> {
    let value = match handles::closure_frame_environment(context, frame) {
        Ok(index) => match handles::formal_slots(context, index, [symbol]) {
            Some([(value, _)]) if !handles::is_unbound(value) => value,
            _ => return Ok(None),
        },
        Err(environment) => {
            let Some(environment) = environment.downcast::<Environment>() else {
                return Ok(None);
            };
            let Some(binding) = handles::frame_binding(context, environment, symbol) else {
                return Ok(None);
            };
            let value = binding.content();
            if !handles::is_missing_argument(value)
                && (binding.is_active() || handles::is_unbound(value))
            {
                let symbol = handles::interned_symbol(symbol);
                return eval::symbol_value(context, symbol, environment).map(Some);
            }
            value
        }
    };
    if handles::is_missing_argument(value) {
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
    Ok(Some(value))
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
    let mut items = SmallVec::new();
    let mut item = dots_cells(context, frame);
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

/// The first cell of the frame's `...`, `NULL` when it holds no argument.
fn dots_cells<'c>(context: &'c Cx<'_>, frame: ClosureFrame) -> Gc<'c> {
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
    match list {
        Some(list) if list.r_type() == SexpType::Dots => list,
        _ => handles::null().read(context),
    }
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

fn is_ascii(text: Gc<'_, Chars>) -> bool {
    !handles::is_na(text) && text.bytes().is_ascii()
}

/// `match.arg(arg, choices, several.ok = FALSE)` for one string, or for `arg` left at the
/// choices themselves. With `choices` missing it evaluates the caller's default for `arg` in
/// the caller's frame, as the R body does through `sys.function(sys.parent())`.
fn do_match_arg<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let frame = args.closure_frame();
    if !is_default(
        context,
        frame,
        handles::symbol(|symbols| symbols.several_ok),
    ) {
        return decline();
    }
    // The R body evaluates a missing `choices` before it forces `arg`, and a supplied one after.
    let choices_symbol = handles::symbol(|symbols| symbols.choices);
    let defaulted = if is_supplied(context, frame, choices_symbol)? {
        None
    } else {
        let Some(choices) = default_choices(context, frame)? else {
            return decline();
        };
        Some(choices)
    };
    let Some(arg) = argument(context, frame, handles::symbol(|symbols| symbols.arg))? else {
        return decline();
    };
    let Some(arg) = bare_text(context, arg)? else {
        return decline();
    };
    let choices = match defaulted {
        Some(choices) => choices,
        None => match argument(context, frame, choices_symbol)? {
            Some(choices) => choices,
            None => return decline(),
        },
    };
    let Some(choices) = bare_text(context, choices)? else {
        return decline();
    };
    if !arg.is_empty() && handles::identical(context, arg.value(), choices.value()) {
        let value = one_string(context, arg, 0)?;
        return finish(context, frame, value, true);
    }
    if arg.len() != 1 {
        return decline();
    }
    let target = arg.get(context, 0);
    if !is_ascii(target) || target.bytes().is_empty() {
        return decline();
    }
    let elements = choices.read(context).elements();
    let mut found = None;
    for (index, &choice) in elements.iter().enumerate() {
        if !is_ascii(choice) {
            return decline();
        }
        if choice.bytes() == target.bytes() {
            found = Some(index);
            break;
        }
    }
    if found.is_none() {
        let mut partial = (0..elements.len())
            .filter(|&index| elements[index].bytes().starts_with(target.bytes()));
        if let (Some(index), None) = (partial.next(), partial.next()) {
            found = Some(index);
        }
    }
    let Some(index) = found else {
        return decline();
    };
    let value = one_string(context, choices, index)?;
    finish(context, frame, value, true)
}

/// `value` when it is a character vector without attributes, as `match.arg` takes `arg` and
/// `choices` without dispatch.
fn bare_text<'s>(context: &mut Cx<'s>, value: Local<'s>) -> R<Option<Local<'s, Str>>> {
    if handles::has_attributes(value) {
        return Ok(None);
    }
    handles::dense::<Str>(context, value)
}

/// A new character vector of element `index` of `text`.
fn one_string<'s>(context: &mut Cx<'s>, text: Local<'s, Str>, index: usize) -> R<Local<'s>> {
    let mut result = context.alloc::<Str>(1)?;
    result.set(context, 0, text.get(context, index));
    Ok(result.finish().value())
}

/// The default of the caller's formal that `arg` names, when that default is a character
/// constant or a `c()` of character constants and `c` is base's in the caller's frame. Neither
/// frame needs an environment for it: the constant is built as evaluating it would build it,
/// and a declined fast path lets the R body evaluate it again, which is safe for a constant.
fn default_choices<'s>(context: &mut Cx<'s>, frame: ClosureFrame) -> R<Option<Local<'s>>> {
    let arg = handles::symbol(|symbols| symbols.arg);
    let (own, name) = {
        let (own, value) = match handles::closure_frame_environment(context, frame) {
            Ok(index) => match handles::formal_slots(context, index, [arg]) {
                Some([(value, _)]) => (index, value),
                None => return Ok(None),
            },
            Err(environment) => {
                let (Some(index), Some(binding)) = (
                    crate::envir::frame_of(environment.raw()),
                    environment
                        .downcast::<Environment>()
                        .and_then(|environment| handles::frame_binding(context, environment, arg)),
                ) else {
                    return Ok(None);
                };
                (index, binding.content())
            }
        };
        let Some(name) = value
            .downcast::<Promise>()
            .and_then(|promise| promise.code().downcast::<Symbol>())
        else {
            return Ok(None);
        };
        (own, context.root(name))
    };
    let parent = crate::envir::sys_parent_number(1, Some(own));
    if parent == 0 {
        return Ok(None);
    }
    let caller = parent as usize - 1;
    let (default, count) = {
        let Some(function) = handles::running_closure(context, caller) else {
            return Ok(None);
        };
        let mut formal = function.formals();
        let default = loop {
            let Some(cell) = formal.downcast::<Pairlist>() else {
                return Ok(None);
            };
            if cell.tag().is(name) {
                break cell.head();
            }
            formal = cell.rest();
        };
        if let Some(text) = constant_text(default) {
            return Ok(Some(context.root(text.value())));
        }
        let Some(call) = default
            .downcast::<Language>()
            .filter(|call| call.head().is(handles::symbol(|symbols| symbols.c)))
        else {
            return Ok(None);
        };
        let mut count = 0;
        let mut item = call.rest();
        while let Some(cell) = item.downcast::<Pairlist>() {
            let Some(text) = constant_text(cell.head()) else {
                return Ok(None);
            };
            if cell.tag().r_type() != SexpType::Nil {
                return Ok(None);
            }
            count += text.len();
            item = cell.rest();
        }
        (context.root(call), count)
    };
    if !calls_base_c(context, caller)? {
        return Ok(None);
    }
    let mut choices = context.alloc::<Str>(count)?;
    let mut position = 0;
    let mut item = default.read(context).rest();
    while let Some(cell) = item.downcast::<Pairlist>() {
        if let Some(text) = constant_text(cell.head()) {
            for &element in text.elements() {
                choices.set(context, position, element);
                position += 1;
            }
        }
        item = cell.rest();
    }
    Ok(Some(choices.finish().value()))
}

/// `value` when it is a character constant: a character vector without attributes.
fn constant_text(value: Gc<'_>) -> Option<Gc<'_, Str>> {
    value
        .standard::<Str>()
        .filter(|_| !handles::has_attributes(value))
}

/// Whether `c` names base's `c` in the frame at `index`, found without making the frame's
/// environment. A slot frame that has any local `c` declines, whatever the binding holds.
fn calls_base_c(context: &mut Cx<'_>, index: usize) -> R<bool> {
    let symbol = handles::symbol(|symbols| symbols.c);
    let scope = {
        let frame = handles::live_frame(context, index);
        let scope = if frame.in_slots() {
            let local = frame
                .slot_names()
                .iter()
                .enumerate()
                .any(|(slot, name)| name.is(symbol) && !handles::is_unbound(frame.slot(slot)));
            if local {
                return Ok(false);
            }
            frame.enclosure().value()
        } else {
            frame.recorded_environment()
        };
        let Some(scope) = scope.downcast::<Environment>() else {
            return Ok(false);
        };
        context.root(scope)
    };
    let found = match eval::held_function(context, symbol, scope.read(context)) {
        Some(found) => found.raw(),
        None => {
            let symbol = handles::permanent_symbol(|symbols| symbols.c);
            eval::function_value(context, symbol, scope, None)?.raw()
        }
    };
    // Read after the lookup, which can run R code that rebinds base's `c`.
    let base = handles::frame_binding(context, handles::base_environment(), symbol)
        .map(|base| base.content().raw());
    Ok(base == Some(found))
}

/// `stopifnot(...)` when every expression is all `TRUE`. The first that is not leaves the R body
/// to build the error from its call.
fn do_stopifnot<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let frame = args.closure_frame();
    if is_supplied(context, frame, handles::symbol(|symbols| symbols.exprs))?
        || is_supplied(
            context,
            frame,
            handles::symbol(|symbols| symbols.expr_object),
        )?
    {
        return decline();
    }
    let mut items: SmallVec<[Local<'s>; 8]> = SmallVec::new();
    let mut cell = dots_cells(context, frame);
    while matches!(cell.r_type(), SexpType::Dots | SexpType::Pairlist)
        && let Some((value, _, rest)) = handles::cell_fields(cell)
    {
        if handles::is_missing_argument(value) {
            return decline();
        }
        items.push(context.root(value));
        cell = rest;
    }
    for item in items {
        let value = handles::force(context, item)?;
        if value.r_type() != SexpType::Logical || handles::is_object(value) {
            return decline();
        }
        let Some(value) = handles::dense::<Logical>(context, value)? else {
            return decline();
        };
        if !value.as_slice(context).iter().all(|&element| element == 1) {
            return decline();
        }
    }
    finish(context, frame, handles::null(), false)
}

/// `Reduce(f, x, init, right, accumulate)` over a plain vector and with `f` a closure or a
/// builtin. The R body calls `forceAndCall(2, f, init, x[[i]])` per element, which builds a
/// call and evaluates `x[[i]]` through the evaluator each time; this loop reads the element
/// directly and passes both arguments as forced promises of the same expressions, so `f` sees
/// the same call, the same `substitute()` results and the same frame variables `init` and `i`.
fn do_reduce<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let environment = args.environment(context)?;
    let frame = args.closure_frame();
    let init_symbol = handles::permanent_symbol(|symbols| symbols.init);
    let missing_init = !is_supplied(context, frame, handles::symbol(|symbols| symbols.init))?;
    let Some(x) = argument(context, frame, handles::symbol(|symbols| symbols.x))? else {
        return decline();
    };
    // `is.vector(x) && !is.object(x)`, and `length(x)` cannot dispatch.
    let plain = matches!(
        x.r_type(),
        SexpType::Logical
            | SexpType::Integer
            | SexpType::Real
            | SexpType::Complex
            | SexpType::String
            | SexpType::Raw
            | SexpType::List
    ) && !handles::is_object(x)
        && (x.r_type() != SexpType::List || !handles::is_altrep(x))
        && only_names(context, x);
    let count = handles::length(context, x);
    if !plain || count == 0 {
        return decline();
    }
    // `match.fun(f)` returns a function as it is.
    let Some(function) = argument(context, frame, handles::symbol(|symbols| symbols.f))? else {
        return decline();
    };
    if !matches!(function.r_type(), SexpType::Closure | SexpType::Builtin) {
        return decline();
    }
    // The R body reads `right` before `accumulate` when `init` is missing, and after otherwise.
    // A flag that is not TRUE or FALSE stops the R body with an error before it reads the
    // other one, so the prologue declines before forcing it.
    let right_symbol = handles::symbol(|symbols| symbols.right);
    let accumulate_symbol = handles::symbol(|symbols| symbols.accumulate);
    let (right, accumulate) = if missing_init {
        let Some(right) = flag(context, frame, right_symbol)? else {
            return decline();
        };
        (right, flag(context, frame, accumulate_symbol)?)
    } else {
        let Some(accumulate) = flag(context, frame, accumulate_symbol)? else {
            return decline();
        };
        let Some(right) = flag(context, frame, right_symbol)? else {
            return decline();
        };
        (right, Some(accumulate))
    };
    let Some(accumulate) = accumulate else {
        return decline();
    };
    let i_symbol = handles::permanent_symbol(|symbols| symbols.i);
    let f_symbol = handles::permanent_symbol(|symbols| symbols.f);
    let len_symbol = handles::permanent_symbol(|symbols| symbols.len);
    let out_symbol = handles::permanent_symbol(|symbols| symbols.out);
    let missing = handles::logical_constant(context, missing_init as i32)?;
    eval::define_variable(
        context,
        handles::permanent_symbol(|symbols| symbols.mis),
        missing,
        environment,
    )?;
    let length = handles::integer(context, count as i32)?;
    eval::define_variable(context, len_symbol, length, environment)?;
    eval::define_variable(context, f_symbol, function, environment)?;
    let element_call = handles::call_of(
        context,
        handles::permanent_symbol(|symbols| symbols.bracket2).value(),
        &[
            handles::permanent_symbol(|symbols| symbols.x).value(),
            i_symbol.value(),
        ],
    )?;
    let arguments = if right {
        [element_call.value(), init_symbol.value()]
    } else {
        [init_symbol.value(), element_call.value()]
    };
    let inner_call = handles::call_of(context, f_symbol.value(), &arguments)?;
    let positions = if !missing_init {
        0..count
    } else if right {
        0..count - 1
    } else {
        1..count
    };
    if missing_init {
        let first = if right { count } else { 1 };
        let index = handles::integer(context, first as i32)?;
        let value = crate::subset::subset2_value(
            context,
            x,
            &[index],
            Some(true),
            Some(element_call.value()),
            None,
            None,
        )?;
        eval::define_variable(context, init_symbol, value, environment)?;
    } else if argument(context, frame, handles::symbol(|symbols| symbols.init))?.is_none() {
        return decline();
    }
    // With `accumulate`, `out` holds `len` slots and `out[[slot]] <- init` stores the running
    // value.
    let slots = positions.len() + 1;
    if accumulate {
        let length = handles::integer(context, slots as i32)?;
        eval::define_variable(context, len_symbol, length, environment)?;
        let out = context.alloc::<List>(slots)?.finish();
        eval::define_variable(context, out_symbol, out.value(), environment)?;
        if right {
            store_accumulated(context, environment, slots)?;
        } else if missing_init {
            store_accumulated(context, environment, 1)?;
        }
    }
    // `i` is bound to one integer updated in place, as `lapply` does, until `f` keeps or
    // rebinds it (its reference count changes), and a list's elements are read directly.
    let counter = context.scalar::<Integer>(0)?.finish();
    eval::define_variable(context, i_symbol, counter.value(), environment)?;
    let mut references = handles::reference_count(counter);
    let mut remaining = positions;
    let store_before = accumulate && !missing_init && !right;
    context.scope_loop(counter, |context, enclosing, counter| {
        let next = if right {
            remaining.next_back()
        } else {
            remaining.next()
        };
        let Some(position) = next else {
            return Ok(Step::Done(handles::null()));
        };
        let environment = enclosing.pass(environment);
        let x = enclosing.pass(x);
        let init_symbol = handles::permanent_symbol(|symbols| symbols.init);
        let counter = if handles::advance_counter(context, counter, references, position as i32 + 1)
        {
            counter
        } else {
            let fresh = context.scalar::<Integer>(0)?.finish();
            eval::define_variable(context, i_symbol, fresh.value(), environment)?;
            references = handles::reference_count(fresh);
            if !handles::advance_counter(context, fresh, references, position as i32 + 1) {
                return Err(error("internal error: Reduce lost its index variable"));
            }
            fresh
        };
        // `f` can rebind or remove `x` in this frame, and the body reads `x[[i]]` on every step.
        let x_symbol = handles::permanent_symbol(|symbols| symbols.x);
        let element = match frame_variable(context, environment, x_symbol)? {
            Some(bound) if bound.is(x) && x.r_type() == SexpType::List => {
                handles::item(context, x, position)?
            }
            Some(bound) if bound.is(x) => crate::subset::subset2_value(
                context,
                x,
                &[counter.value()],
                Some(true),
                Some(enclosing.pass(element_call).value()),
                None,
                None,
            )?,
            _ => handles::evaluate(context, enclosing.pass(element_call).value(), environment)?,
        };
        // `for (i in ind) { out[[i]] <- init; init <- f(init, x[[i]]) }` stores before calling.
        if store_before {
            store_accumulated(context, environment, position + 1)?;
        }
        let init = variable_value(context, environment, init_symbol)?;
        let values = if right {
            [element, init]
        } else {
            [init, element]
        };
        let value = handles::call_with_values(
            context,
            enclosing.pass(inner_call),
            enclosing.pass(function),
            &values,
            environment,
        )?;
        eval::define_variable(context, init_symbol, value, environment)?;
        if accumulate && !store_before {
            store_accumulated(context, environment, position + 1)?;
        }
        Ok::<_, Unwind>(Step::Next(counter))
    })?;
    if !accumulate {
        let value = variable_value(context, environment, init_symbol)?;
        return finish(context, frame, value, true);
    }
    if store_before {
        store_accumulated(context, environment, slots)?;
    }
    // `if (all(lengths(out) == 1L) && simplify) out <- unlist(out, recursive = FALSE)`: with no
    // element an object (whose `length` and `unlist` could dispatch) the test reads lengths
    // directly, and `simplify` is forced only when every length is one, as `&&` does.
    let out = frame_variable(context, environment, out_symbol)?;
    let Some(list) = out.and_then(|out| out.standard::<List>()).filter(|&list| {
        !handles::is_object(list.value())
            && list.iter(context).all(|element| {
                (element.r_type().is_atomic() || element.r_type() == SexpType::List)
                    && !handles::is_object(element)
            })
    }) else {
        let value = reduce_tail(context, environment)?;
        return finish(context, frame, value, true);
    };
    let out = list.value();
    for index in 0..list.len() {
        let scalar = context.scope_reading(|context, enclosing| {
            let element = context.root(enclosing.pass(list).get(context, index));
            Ok::<_, Unwind>(handles::length(context, element) == 1)
        })?;
        if !scalar {
            return finish(context, frame, out, true);
        }
    }
    match flag(context, frame, handles::symbol(|symbols| symbols.simplify))? {
        Some(true) => {}
        Some(false) => return finish(context, frame, out, true),
        None => {
            let value = reduce_tail(context, environment)?;
            return finish(context, frame, value, true);
        }
    }
    let no = handles::logical_constant(context, 0)?;
    let yes = handles::logical_constant(context, 1)?;
    let value = kernel(context, crate::combine::do_unlist, &[out, no, yes], frame)?;
    eval::define_variable(context, out_symbol, value, environment)?;
    finish(context, frame, value, true)
}

/// Stores the frame's `init` in slot `slot` of its `out`, as `out[[slot]] <- init`: directly
/// while `out` is an unshared list and `init` is not `NULL` (which deletes the slot), and by
/// evaluating the assignment otherwise.
fn store_accumulated<'s>(
    context: &mut Cx<'s>,
    environment: Local<'s, Environment>,
    slot: usize,
) -> R<()> {
    let init_symbol = handles::permanent_symbol(|symbols| symbols.init);
    let out_symbol = handles::permanent_symbol(|symbols| symbols.out);
    let value = frame_variable(context, environment, init_symbol)?;
    let out = frame_variable(context, environment, out_symbol)?;
    if let (Some(value), Some(out)) = (value, out)
        && value.r_type() != SexpType::Nil
        && out
            .standard::<List>()
            .is_some_and(|list| !list.is_shared() && slot <= list.len())
    {
        // Ending a move copies a moved value, which the binding does not hold; the assignment
        // below then stores as the R body would.
        let owned = handles::unshared(context, out)?;
        if owned.get().is(out)
            && let Ok(mut list) = owned.standard::<List>()
        {
            let mut write = list.write(context);
            let (mut stores, _) = write.split_elements();
            stores.set(slot - 1, value);
            return Ok(());
        }
    }
    let slot = handles::integer(context, slot as i32)?;
    let target = handles::call_of(
        context,
        handles::permanent_symbol(|symbols| symbols.bracket2).value(),
        &[out_symbol.value(), slot],
    )?;
    let assignment = handles::call_of(
        context,
        handles::permanent_symbol(|symbols| symbols.assign).value(),
        &[target.value(), init_symbol.value()],
    )?;
    handles::evaluate(context, assignment.value(), environment).map(drop)
}

/// The value `symbol` has in the frame of `environment` itself, its promise forced, or `None`
/// when the frame does not bind it.
fn frame_variable<'s>(
    context: &mut Cx<'s>,
    environment: Local<'s, Environment>,
    symbol: Local<'_, Symbol>,
) -> R<Option<Local<'s>>> {
    match eval::frame_content(context, environment, symbol)? {
        Some(value) => handles::force(context, value).map(Some),
        None => Ok(None),
    }
}

/// The value of the variable `symbol` as code in `environment` reads it: from the frame itself,
/// or evaluated when `f` removed it there.
fn variable_value<'s>(
    context: &mut Cx<'s>,
    environment: Local<'s, Environment>,
    symbol: Local<'s, Symbol>,
) -> R<Local<'s>> {
    match frame_variable(context, environment, symbol)? {
        Some(value) => Ok(value),
        None => handles::evaluate(context, symbol.value(), environment),
    }
}

/// The rest of the R body after its loop, for an `out` whose lengths or `simplify` the
/// prologue does not read directly.
fn reduce_tail<'s>(context: &mut Cx<'s>, environment: Local<'s, Environment>) -> R<Local<'s>> {
    let tail = handles::parse_text(
        context,
        "if (all(lengths(out) == 1L) && simplify) out <- unlist(out, recursive = FALSE)\nout",
        "<Reduce>",
    )?;
    let mut value = handles::null();
    for position in 0..handles::length(context, tail) {
        let expression = handles::item(context, tail, position)?;
        value = handles::evaluate(context, expression, environment)?;
    }
    Ok(value)
}

/// Whether `value` has no attribute other than `names`, as `is.vector` requires.
fn only_names(context: &Cx<'_>, value: Local<'_>) -> bool {
    let names = handles::symbol(|symbols| symbols.names);
    handles::attribute_cells(context, value).all(|(tag, _)| tag.is(names))
}

/// The formal `symbol` forced as `if (symbol)` reads it, when it is a single `TRUE` or `FALSE`.
fn flag(context: &mut Cx<'_>, frame: ClosureFrame, symbol: Gc<'_, Symbol>) -> R<Option<bool>> {
    let Some(value) = argument(context, frame, symbol)? else {
        return Ok(None);
    };
    if handles::has_attributes(value) {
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

/// `setdiff(x, y)` of plain vectors: `unique(x)` without names, less the elements `y` has.
fn do_setdiff<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let frame = args.closure_frame();
    let Some(x) = argument(context, frame, handles::symbol(|symbols| symbols.x))? else {
        return decline();
    };
    if x.r_type() == SexpType::Nil {
        return finish(context, frame, handles::null(), true);
    }
    let Some(y) = argument(context, frame, handles::symbol(|symbols| symbols.y))? else {
        return decline();
    };
    if !is_plain_atomic(context, x) || !(y.r_type() == SexpType::Nil || is_plain_atomic(context, y))
    {
        return decline();
    }
    let Some((unique_x, kept)) = unique_matches(context, frame, x, y, |position| position == 0)?
    else {
        return decline();
    };
    let result = if kept.len() == handles::length(context, unique_x) {
        unique_x
    } else {
        crate::subset::select(context, unique_x, &kept)?
    };
    finish(context, frame, result, true)
}

/// `intersect(x, y)` of plain vectors: the elements of `unique(x)` without names that `y` has,
/// in the type `c()` gives `x` and `y` together. R's body asks `.set_ops_need_as_vector()`
/// first, which costs two `tryCatch()` calls, and for plain vectors its answer cannot change the
/// result because `unique()` drops every attribute.
fn do_intersect<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let frame = args.closure_frame();
    let Some(x) = argument(context, frame, handles::symbol(|symbols| symbols.x))? else {
        return decline();
    };
    if x.r_type() == SexpType::Nil {
        return finish(context, frame, handles::null(), true);
    }
    let Some(y) = argument(context, frame, handles::symbol(|symbols| symbols.y))? else {
        return decline();
    };
    if y.r_type() == SexpType::Nil {
        return finish(context, frame, handles::null(), true);
    }
    if !is_plain_atomic(context, x) || !is_plain_atomic(context, y) {
        return decline();
    }
    // `c()` turns numbers into strings with its own formatting, and complex numbers have their
    // own rules; those mixes keep the R body.
    let mixed = x.r_type() != y.r_type();
    let text_or_complex = |kind: SexpType| matches!(kind, SexpType::String | SexpType::Complex);
    if mixed && (text_or_complex(x.r_type()) || text_or_complex(y.r_type())) {
        return decline();
    }
    let Some((unique_x, kept)) = unique_matches(context, frame, x, y, |position| position > 0)?
    else {
        return decline();
    };
    let mut result = if kept.len() == handles::length(context, unique_x) {
        unique_x
    } else {
        crate::subset::select(context, unique_x, &kept)?
    };
    // Logical, integer and double rank in that order for `c()`.
    let rank = |kind: SexpType| match kind {
        SexpType::Logical => 0,
        SexpType::Integer => 1,
        _ => 2,
    };
    if mixed && rank(y.r_type()) > rank(x.r_type()) {
        result = handles::coerce(context, result, y.r_type())?;
    }
    finish(context, frame, result, true)
}

/// `unique(x)` without names, and the positions of its elements whose `match()` in
/// `unique(y)` passes `keep`; `None` when `match()` gives no integer vector.
fn unique_matches<'s>(
    context: &mut Cx<'s>,
    frame: ClosureFrame,
    x: Local<'s>,
    y: Local<'s>,
    keep: impl Fn(i32) -> bool,
) -> R<Option<(Local<'s>, Vec<usize>)>> {
    let no = handles::logical_constant(context, 0)?;
    let none = handles::logical_constant(context, NA_LOGICAL)?;
    let unique_x = kernel(context, sort::do_unique, &[x, no, no, none], frame)?;
    let mut unique_x = match handles::unreferenced(unique_x) {
        Some(owned) => owned,
        None => handles::unshared(context, unique_x)?,
    };
    handles::remove_attribute(
        context,
        &mut unique_x,
        handles::symbol(|symbols| symbols.names),
    );
    let unique_x = unique_x.finish();
    let unique_y = kernel(context, sort::do_unique, &[y, no, no, none], frame)?;
    let zero = handles::integer(context, 0)?;
    let positions = kernel(
        context,
        sort::do_match,
        &[unique_x, unique_y, zero, handles::null()],
        frame,
    )?;
    let Some(positions) = handles::dense::<Integer>(context, positions)? else {
        return Ok(None);
    };
    let kept = positions
        .as_slice(context)
        .iter()
        .enumerate()
        .filter_map(|(index, &position)| keep(position).then_some(index))
        .collect();
    Ok(Some((unique_x, kept)))
}

/// `Sys.getenv(x, unset, names)` of a character vector `x`, a single string or `NA` for
/// `unset`, and a single logical for `names`: the values, named by `x` when `names` asks for
/// it, without the closure's `structure()` call.
fn do_sys_getenv<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let frame = args.closure_frame();
    let Some(x) = argument(context, frame, handles::symbol(|symbols| symbols.x))? else {
        return decline();
    };
    // An empty `x` lists the whole environment, which `structure()` names with `NA`s.
    if x.r_type() != SexpType::String
        || handles::has_attributes(x)
        || handles::length(context, x) == 0
    {
        return decline();
    }
    let Some(unset) = argument(context, frame, handles::symbol(|symbols| symbols.unset))? else {
        return decline();
    };
    if handles::length(context, unset) != 1 || handles::has_attributes(unset) {
        return decline();
    }
    let unset = match unset.r_type() {
        SexpType::String => unset,
        SexpType::Logical if handles::logical_scalar(context, unset) == NA_LOGICAL => {
            let mut text = context.alloc::<Str>(1)?;
            text.set(context, 0, handles::na());
            text.finish().value()
        }
        _ => return decline(),
    };
    let names_symbol = handles::symbol(|symbols| symbols.names);
    let Some(names) = argument(context, frame, names_symbol)? else {
        return decline();
    };
    if names.r_type() != SexpType::Logical
        || handles::length(context, names) != 1
        || handles::has_attributes(names)
    {
        return decline();
    }
    let named = match handles::logical_scalar(context, names) {
        NA_LOGICAL => handles::length(context, x) > 1,
        flag => flag != 0,
    };
    let value = kernel(context, crate::system::do_sys_getenv, &[x, unset], frame)?;
    if !named {
        return finish(context, frame, value, true);
    }
    // The internal's result is new, so it is named where it is.
    let mut value = match handles::unreferenced(value) {
        Some(value) => value,
        None => handles::unshared(context, value)?,
    };
    handles::set_attribute(context, &mut value, names_symbol, x)?;
    finish(context, frame, value.finish(), true)
}

/// Unix `Sys.which(names)` for a character vector without attributes: each name's program as
/// `which` reports it, or "", named by the names. Base R runs `which` through `system()` once per
/// name, which costs a shell each and fails outright where `PATH` holds no `sh`, as when utils'
/// `.onLoad` asks for `uname` on such a `PATH`.
fn do_sys_which<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    if !cfg!(unix) {
        return decline();
    }
    let frame = args.closure_frame();
    let names_symbol = handles::symbol(|symbols| symbols.names);
    let Some(names) = argument(context, frame, names_symbol)? else {
        return decline();
    };
    if names.r_type() != SexpType::String || handles::has_attributes(names) {
        return decline();
    }
    let Some(texts) = handles::dense::<Str>(context, names)? else {
        return decline();
    };
    let count = texts.len();
    if count == 0 {
        return decline();
    }
    let mut result = context.alloc::<Str>(count)?;
    for index in 0..count {
        let path = {
            let name = texts.get(context, index);
            if handles::is_na(name) {
                None
            } else {
                #[cfg(unix)]
                let path = crate::system::which(&handles::text(name));
                #[cfg(not(unix))]
                let path: Option<std::path::PathBuf> = None;
                Some(
                    path.map(|path| path.display().to_string())
                        .unwrap_or_default(),
                )
            }
        };
        match path {
            Some(path) => handles::set_text(context, &mut result, index, &path)?,
            None => result.set(context, index, handles::na()),
        }
    }
    let mut result = result.owned();
    handles::set_attribute(context, &mut result, names_symbol, names)?;
    finish(context, frame, result.finish().value(), true)
}

/// `Sys.setenv(...)` where every argument is named and is a single string, so `unlist()` and
/// `as.character()` leave the values as they are.
fn do_sys_setenv<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let frame = args.closure_frame();
    let Some(items) = rooted_dots(context, frame) else {
        return decline();
    };
    if items.is_empty() || items.iter().any(|&(tag, _)| tag.is_none()) {
        return decline();
    }
    // `list(...)` forces every element before any is looked at.
    let mut forced: SmallVec<[Local<'s>; 8]> = SmallVec::new();
    for &(_, item) in &items {
        forced.push(handles::force(context, item)?);
    }
    let mut new_values: SmallVec<[Local<'s, Str>; 8]> = SmallVec::new();
    for value in forced {
        if value.r_type() != SexpType::String || handles::has_attributes(value) {
            return decline();
        }
        match handles::dense::<Str>(context, value)? {
            Some(string) if string.len() == 1 => new_values.push(string),
            _ => return decline(),
        }
    }
    let mut names = context.alloc::<Str>(items.len())?;
    let mut strings = context.alloc::<Str>(items.len())?;
    for (index, (&(tag, _), &value)) in items.iter().zip(&new_values).enumerate() {
        let Some(tag) = tag else {
            return decline();
        };
        let name = tag.name();
        if name.bytes().is_empty() {
            return decline();
        }
        names.set(context, index, name);
        strings.set(context, index, value.get(context, 0));
    }
    let value = kernel(
        context,
        crate::system::do_sys_setenv,
        &[names.finish().value(), strings.finish().value()],
        frame,
    )?;
    finish(context, frame, value, false)
}

/// The tags and elements of the frame's `...` as [`dots`] reads them, each element rooted so
/// that forcing one leaves the others alive, and each tag a symbol, or `None` for none.
fn rooted_dots<'s>(
    context: &Cx<'s>,
    frame: ClosureFrame,
) -> Option<SmallVec<[(Option<Gc<'static, Symbol>>, Local<'s>); 8]>> {
    let items = dots(context, frame)?;
    Some(
        items
            .iter()
            .map(|&(tag, value)| {
                let tag = tag.downcast::<Symbol>().map(handles::permanent);
                (tag, context.root(value))
            })
            .collect(),
    )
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
fn do_structure<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let frame = args.closure_frame();
    let Some(data) = argument(context, frame, handles::symbol(|symbols| symbols.dot_data))? else {
        return decline();
    };
    if data.r_type() == SexpType::Nil {
        return decline();
    }
    let Some(items) = rooted_dots(context, frame) else {
        return decline();
    };
    if items.is_empty() {
        return finish(context, frame, data, true);
    }
    if items.iter().any(|&(tag, _)| tag.is_none()) {
        return decline();
    }
    // `list(...)` forces every element before any is looked at.
    let mut attributes: SmallVec<[(Gc<'static, Symbol>, Local<'s>); 8]> = SmallVec::new();
    for &(tag, item) in &items {
        let Some(tag) = tag else {
            return decline();
        };
        attributes.push((tag, handles::force(context, item)?));
    }
    for &(tag, value) in &attributes {
        let name = tag.name().bytes();
        if name == b"class" {
            if value.r_type() != SexpType::String || handles::has_attributes(value) {
                return decline();
            }
            let Some(class) = handles::dense::<Str>(context, value)? else {
                return decline();
            };
            // The R body's `any(class == "factor")` fails on an NA element.
            if class
                .iter(context)
                .any(|element| handles::is_na(element) || element.bytes() == b"factor")
            {
                return decline();
            }
        } else if name == b"names" {
            // `names<-` coerces, pads a shorter value with NA and rejects a longer one; a plain
            // character vector of the vector's own length needs none of that.
            let plain = value.r_type() == SexpType::Nil
                || (value.r_type() == SexpType::String
                    && !handles::has_attributes(value)
                    && handles::length(context, value) == handles::length(context, data));
            let vector = matches!(
                data.r_type(),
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
                return decline();
            }
        } else if !sets_unchecked(name) {
            return decline();
        }
    }
    // `attributes(.Data) <- c(attributes(.Data), list(...))` clears the attributes and adds them
    // back with `dim` first, so setting the new ones in place is the same unless that moves an
    // existing `dim`. `attributes()` lists `names` first, so its position cannot be observed.
    let names_symbol = handles::symbol(|symbols| symbols.names);
    let dim_symbol = handles::symbol(|symbols| symbols.dim);
    let mut before_dim = false;
    for (tag, _) in handles::attribute_cells(context, data) {
        if tag.is(dim_symbol) && before_dim {
            return decline();
        }
        before_dim |= !tag.is(names_symbol);
    }
    // The R body's `attributes(.Data) <- ...` copies a shared `.Data` under a wrapper.
    let mut result = handles::attributes_unshared(context, data)?;
    // The R body reinstalls `dimnames` through `attributes<-`, and GNU R's `dimnamesgets` copies
    // a list that something else references, so the result always owns its dimnames list. C
    // code relies on that: xts's `dimnames<-` method clears the row names by writing into the
    // list it is given, which must not reach the object `structure()` was called on.
    let dimnames_symbol = handles::symbol(|symbols| symbols.dimnames);
    let dimnames = handles::get_attribute(context, result.get(), dimnames_symbol);
    if dimnames.r_type() == SexpType::List {
        let dimnames = context.root(dimnames);
        let copy = handles::shallow_copy(context, dimnames)?.finish();
        handles::set_attribute(context, &mut result, dimnames_symbol, copy)?;
    }
    let call = args.expression();
    for &(tag, value) in &attributes {
        crate::subset::assign_attribute(context, &mut result, tag, value, Some(call))?;
    }
    finish(context, frame, result.finish(), true)
}

/// `format.default(x, ...)` of a logical, numeric or complex `x` with every mark, `justify`,
/// `zero.print` and `drop0trailing` left at its default, where `prettyNum()` returns what the
/// `format` internal made unchanged.
fn do_format_default<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let frame = args.closure_frame();
    for symbol in [
        handles::symbol(|symbols| symbols.justify),
        handles::symbol(|symbols| symbols.big_mark),
        handles::symbol(|symbols| symbols.big_interval),
        handles::symbol(|symbols| symbols.small_mark),
        handles::symbol(|symbols| symbols.small_interval),
        handles::symbol(|symbols| symbols.zero_print),
        handles::symbol(|symbols| symbols.drop0trailing),
    ] {
        if !is_default(context, frame, symbol) {
            return decline();
        }
    }
    if !dots(context, frame).is_some_and(|items| items.is_empty()) {
        return decline();
    }
    let Some(x) = argument(context, frame, handles::symbol(|symbols| symbols.x))? else {
        return decline();
    };
    if !matches!(
        x.r_type(),
        SexpType::Logical | SexpType::Integer | SexpType::Real | SexpType::Complex
    ) {
        return decline();
    }
    let mut kernel_args: SmallVec<[Local<'s>; 9]> = SmallVec::new();
    kernel_args.push(x);
    for symbol in [
        handles::symbol(|symbols| symbols.trim),
        handles::symbol(|symbols| symbols.digits),
        handles::symbol(|symbols| symbols.nsmall),
        handles::symbol(|symbols| symbols.width),
    ] {
        let Some(value) = argument(context, frame, symbol)? else {
            return decline();
        };
        // Reading text or a large double as an integer warns, from `prettyNum()`'s call.
        let quiet = match value.r_type() {
            SexpType::Nil | SexpType::Logical | SexpType::Integer => true,
            SexpType::Real => handles::integer_scalar(context, value) != NA_INTEGER,
            _ => false,
        };
        if !quiet {
            return decline();
        }
        kernel_args.push(value);
    }
    kernel_args.push(handles::integer(context, 3)?);
    for symbol in [
        handles::symbol(|symbols| symbols.na_encode),
        handles::symbol(|symbols| symbols.scientific),
        handles::symbol(|symbols| symbols.decimal_mark),
    ] {
        let Some(value) = argument(context, frame, symbol)? else {
            return decline();
        };
        kernel_args.push(value);
    }
    let decimal_mark = kernel_args[8];
    // A mark other than one column warns, and the warning names `prettyNum()`'s call, which only
    // the R body has. An empty mark also makes `prettyNum()` warn that it equals the big mark.
    if decimal_mark.r_type() != SexpType::String
        || handles::is_object(decimal_mark)
        || handles::length(context, decimal_mark) != 1
        || !handles::first_string(context, decimal_mark)
            .is_some_and(|mark| crate::format::display_width(&mark) == 1)
    {
        return decline();
    }
    // A bad argument makes the internal fail; the R body then reports it from its own call.
    let result = match kernel(context, crate::format::do_format, &kernel_args, frame) {
        Ok(result) => result,
        Err(Unwind::Error(_)) => return decline(),
        Err(other) => return Err(other),
    };
    finish(context, frame, result, true)
}

/// `formatC()` on a plain integer or double vector, with no `mode`, a `flag` made of
/// `[0+- #'I]`, any format but `"s"`, and at most a big mark among the marks. The R body checks
/// its arguments, sizes a buffer with `pmax()` that ry's internal does not need, and inserts a
/// big mark through `prettyNum()`'s string surgery in R. The prologue forces the arguments in
/// the order the body and `prettyNum()` force them, computes the same `width` and `digits`,
/// calls the same internal and inserts the mark itself. Every warning and error comes from the
/// R body.
fn do_format_c<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let frame = args.closure_frame();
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
    ) = rooted_formals(
        context,
        frame,
        [
            handles::symbol(|symbols| symbols.x),
            handles::symbol(|symbols| symbols.digits),
            handles::symbol(|symbols| symbols.width),
            handles::symbol(|symbols| symbols.format),
            handles::symbol(|symbols| symbols.flag),
            handles::symbol(|symbols| symbols.mode),
            handles::symbol(|symbols| symbols.big_mark),
            handles::symbol(|symbols| symbols.big_interval),
            handles::symbol(|symbols| symbols.small_mark),
            handles::symbol(|symbols| symbols.decimal_mark),
            handles::symbol(|symbols| symbols.preserve_width),
            handles::symbol(|symbols| symbols.zero_print),
            handles::symbol(|symbols| symbols.drop0trailing),
        ],
    )
    else {
        return decline();
    };
    let RootedFormal::Given(x) = x else {
        return decline();
    };
    let x = handles::force(context, x)?;
    if !matches!(x.r_type(), SexpType::Integer | SexpType::Real) || handles::has_attributes(x) {
        return decline();
    }
    let Some(flag) = given_text(context, flag)? else {
        return decline();
    };
    // The text came from a string, so it is valid UTF-8.
    let flag_text = std::str::from_utf8(&flag).unwrap_or_default();
    if !flag_text.bytes().all(|byte| b"0+- #'I".contains(&byte)) {
        return decline();
    }
    let count = handles::length(context, x);
    if count == 0 {
        let empty = context.alloc::<Str>(0)?.finish();
        return finish(context, frame, empty.value(), true);
    }
    if let RootedFormal::Given(mode) = mode
        && handles::force(context, mode)?.r_type() != SexpType::Nil
    {
        return decline();
    }
    // A format passed on from the caller's own missing formal makes the body's `is.null(format)`
    // fail, and the error is the body's to raise.
    let format = match format {
        RootedFormal::Default(_) => handles::null(),
        RootedFormal::Given(format) if eval::content_is_missing(context, format.read(context))? => {
            return decline();
        }
        RootedFormal::Given(format) => handles::force(context, format)?,
    };
    let format = if format.r_type() == SexpType::Nil {
        if x.r_type() == SexpType::Integer {
            "d"
        } else {
            "g"
        }
    } else {
        match string_scalar(format.read(context)).as_deref() {
            Some("d") => "d",
            Some("f") => "f",
            Some("e") => "e",
            Some("E") => "E",
            Some("g") => "g",
            Some("G") => "G",
            Some("fg") => "fg",
            _ => return decline(),
        }
    };
    let integer = format == "d";
    let x = handles::materialize(context, x)?;
    let Some(FiniteCopy { vector, specials }) = finite_copy(context, x, integer)? else {
        return decline();
    };
    let width = given_or(context, width, handles::null())?;
    let Some(width) = optional_whole_number(width.read(context)) else {
        return decline();
    };
    let digits = given_or(context, digits, handles::null())?;
    let Some(digits) = optional_whole_number(digits.read(context)) else {
        return decline();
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
        Some(digits) if digits > if format == "f" { 324 } else { 50 } => return decline(),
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
    let mut result = handles::format_c_vector(
        context,
        vector,
        if integer { "integer" } else { "double" },
        width,
        internal_digits,
        format,
        flag_text,
    )?;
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
            handles::set_text(context, &mut result, index, &text)?;
        }
    }
    let result = result.finish();
    let Some(big_mark) = given_text(context, big_mark)? else {
        return decline();
    };
    let big_mark = std::str::from_utf8(&big_mark).unwrap_or_default();
    let is_empty = |value: Gc<'_>| string_scalar(value).as_deref() == Some("");
    let is_null = |value: Gc<'_>| value.r_type() == SexpType::Nil;
    if big_mark.is_empty() {
        // The body's `nzchar(big.mark) || nzchar(small.mark) || decimal.mark != "." ||
        // !is.null(zero.print) || drop0trailing`, forced in that order.
        if !given_is(context, small_mark, is_empty)?
            || !decimal_mark_is_point(context, decimal_mark)?
            || !given_is(context, zero_print, is_null)?
            || !given_is(context, drop0trailing, is_false)?
        {
            return decline();
        }
        return finish(context, frame, result.value(), true);
    }
    // `prettyNum()` forces `decimal.mark` (warning when it equals the big mark), `zero.print`,
    // `drop0trailing`, `preserve.width`, `big.interval` and `small.mark`, in that order.
    if !big_mark.is_ascii()
        || big_mark == "."
        || !decimal_mark_is_point(context, decimal_mark)?
        || !given_is(context, zero_print, is_null)?
        || !given_is(context, drop0trailing, is_false)?
    {
        return decline();
    }
    let keep_width = match preserve_width {
        RootedFormal::Default(_) => true,
        RootedFormal::Given(value) => {
            let value = handles::force(context, value)?;
            match string_scalar(value.read(context)).as_deref() {
                Some("individual") => true,
                Some("none") => false,
                _ => return decline(),
            }
        }
    };
    let interval = match big_interval {
        RootedFormal::Default(_) => 3,
        RootedFormal::Given(value) => {
            let value = handles::force(context, value)?;
            match optional_whole_number(value.read(context)) {
                Some(Some(interval)) if (1..=1000).contains(&interval) => interval as usize,
                _ => return decline(),
            }
        }
    };
    if !given_is(context, small_mark, is_empty)? {
        return decline();
    }
    let mut marked = context.alloc::<Str>(count)?;
    for index in 0..count {
        let text = with_big_marks(
            &handles::text(result.get(context, index)),
            big_mark,
            interval,
            keep_width,
        );
        let Some(text) = text else {
            return decline();
        };
        handles::set_text(context, &mut marked, index, &text)?;
    }
    finish(context, frame, marked.finish().value(), true)
}

/// A formal as [`formals`] finds it, rooted so that a prologue may force one formal before it
/// reads the next ([`Formal`]).
#[derive(Clone, Copy)]
enum RootedFormal<'s> {
    Default(Local<'s>),
    Given(Local<'s>),
}

/// [`formals`] with each formal rooted ([`RootedFormal`]).
fn rooted_formals<'s, const N: usize>(
    context: &Cx<'s>,
    frame: ClosureFrame,
    symbols: [Gc<'_, Symbol>; N],
) -> Option<[RootedFormal<'s>; N]> {
    let found = formals(context, frame, symbols)?;
    Some(found.map(|formal| match formal {
        Formal::Default(value) => {
            RootedFormal::Default(handles::root_unless_permanent(context, value))
        }
        Formal::Given(value) => RootedFormal::Given(handles::root_unless_permanent(context, value)),
    }))
}

/// A vector `formatC()`'s internal can take, with the positions of the values that are not
/// finite and the text the R body writes for each (`as.character()` of the value, `"NA"` for a
/// missing one).
struct FiniteCopy<'s> {
    vector: Local<'s>,
    specials: SmallVec<[(usize, &'static str); 4]>,
}

/// `x` as the body leaves it before the internal: converted to integer for format `"d"`
/// (`None` when a value is out of the integer range, which warns), or else read as double, with
/// every value that is not finite replaced by 0. `x` itself when nothing changes.
fn finite_copy<'s>(context: &mut Cx<'s>, x: Local<'s>, integer: bool) -> R<Option<FiniteCopy<'s>>> {
    let mut specials = SmallVec::new();
    if let Some(numbers) = x.standard::<Integer>() {
        for (index, &value) in numbers.as_slice(context).iter().enumerate() {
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
        let count = numbers.len();
        let finite = |value: i32| if value == NA_INTEGER { 0 } else { value };
        let vector = if integer {
            let copy = context.alloc_unfilled::<Integer>(count)?;
            let values = numbers.as_slice(context).iter();
            copy.fill(values.map(|&value| finite(value)))
                .finish()
                .value()
        } else {
            let copy = context.alloc_unfilled::<Real>(count)?;
            let values = numbers.as_slice(context).iter();
            copy.fill(values.map(|&value| f64::from(finite(value))))
                .finish()
                .value()
        };
        return Ok(Some(FiniteCopy { vector, specials }));
    }
    let Some(numbers) = x.standard::<Real>() else {
        return Ok(None);
    };
    for (index, &value) in numbers.as_slice(context).iter().enumerate() {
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
    let count = numbers.len();
    let finite = |value: f64| if value.is_finite() { value } else { 0.0 };
    let vector = if integer {
        let copy = context.alloc_unfilled::<Integer>(count)?;
        let values = numbers.as_slice(context).iter();
        copy.fill(values.map(|&value| finite(value).trunc() as i32))
            .finish()
            .value()
    } else {
        let copy = context.alloc_unfilled::<Real>(count)?;
        let values = numbers.as_slice(context).iter();
        copy.fill(values.map(|&value| finite(value)))
            .finish()
            .value()
    };
    Ok(Some(FiniteCopy { vector, specials }))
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
fn string_scalar(value: Gc<'_>) -> Option<Cow<'_, str>> {
    if handles::has_attributes(value) {
        return None;
    }
    let strings = value.standard::<Str>()?;
    if strings.len() != 1 {
        return None;
    }
    let element = strings.get(0);
    (!handles::is_na(element)).then(|| handles::text(element))
}

/// `None` when `value` is neither `NULL` nor a whole number of at most a million in a plain
/// integer or double scalar; otherwise the number, if any.
fn optional_whole_number(value: Gc<'_>) -> Option<Option<i32>> {
    if value.r_type() == SexpType::Nil {
        return Some(None);
    }
    if handles::has_attributes(value) {
        return None;
    }
    let number = if let Some(numbers) = value.standard::<Integer>() {
        match numbers.as_slice() {
            &[number] if number != NA_INTEGER => f64::from(number),
            _ => return None,
        }
    } else {
        match value.standard::<Real>()?.as_slice() {
            &[number] => number,
            _ => return None,
        }
    };
    (number.fract() == 0.0 && number.abs() <= 1e6).then_some(Some(number as i32))
}

fn is_false(value: Gc<'_>) -> bool {
    !handles::has_attributes(value)
        && value
            .standard::<Logical>()
            .is_some_and(|flags| flags.as_slice() == [0])
}

/// The text of `formal`, a string scalar ([`string_scalar`]) forced when the call gave it, or
/// "" when it holds its own default; `None` when it is no string scalar. The text is copied so
/// that it outlives the read, and a flag or a mark fits the copy's inline capacity.
fn given_text<'s>(context: &mut Cx<'s>, formal: RootedFormal<'s>) -> R<Option<SmallVec<[u8; 16]>>> {
    match formal {
        RootedFormal::Default(_) => Ok(Some(SmallVec::new())),
        RootedFormal::Given(value) => {
            let value = handles::force(context, value)?;
            let text = string_scalar(value.read(context));
            Ok(text.map(|text| SmallVec::from_slice(text.as_bytes())))
        }
    }
}

/// The value of `formal`, forced when the call gave it, or `default` when it holds its own
/// default, which must be a constant.
fn given_or<'s>(
    context: &mut Cx<'s>,
    formal: RootedFormal<'s>,
    default: Local<'s>,
) -> R<Local<'s>> {
    match formal {
        RootedFormal::Default(_) => Ok(default),
        RootedFormal::Given(value) => handles::force(context, value),
    }
}

/// Whether `formal` passes `test`: forced when the call gave it, and true when it holds its own
/// default, for a test its constant default passes.
fn given_is<'s>(
    context: &mut Cx<'s>,
    formal: RootedFormal<'s>,
    test: impl FnOnce(Gc<'_>) -> bool,
) -> R<bool> {
    match formal {
        RootedFormal::Default(_) => Ok(true),
        RootedFormal::Given(value) => {
            let value = handles::force(context, value)?;
            Ok(test(value.read(context)))
        }
    }
}

/// Whether `formatC()`'s `decimal.mark` is `"."`. While it holds its own default promise,
/// unforced, the answer is the `OutDec` option, read as `getOption("OutDec")` reads it, so the
/// promise and the `getOption()` call it would make are skipped; that call has no side effect,
/// and the fast path returns before the body could force the promise.
fn decimal_mark_is_point<'s>(context: &mut Cx<'s>, formal: RootedFormal<'s>) -> R<bool> {
    let value = match formal {
        RootedFormal::Default(value) => {
            let Some(promise) = value.downcast::<Promise>() else {
                return Ok(false);
            };
            let promise = promise.read(context);
            if handles::is_unbound(promise.result()) {
                let out_dec = handles::symbol(|symbols| symbols.out_dec).name();
                crate::envir::option_of(context, out_dec)
            } else {
                promise.result()
            }
        }
        RootedFormal::Given(value) => handles::force(context, value)?.read(context),
    };
    Ok(string_scalar(value).as_deref() == Some("."))
}

/// `ifelse(test, yes, no)` when the R body takes its quick return: `test` is an atomic value of
/// one element without attributes, which `storage.mode(test) <- "logical"` coerces without a
/// warning (a string that is not a logical spelling becomes `NA`), and the branch it picks has
/// one element and no attributes, or is a function whose only attribute is its `srcref`. Only
/// that branch is forced, as in the R body; whatever else declines after it, and the R body
/// reads the forced promise.
fn do_ifelse<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let frame = args.closure_frame();
    let Some(test) = argument(context, frame, handles::symbol(|symbols| symbols.test))? else {
        return decline();
    };
    if !test.r_type().is_atomic()
        || handles::has_attributes(test)
        || handles::is_altrep(test)
        || handles::length(context, test) != 1
    {
        return decline();
    }
    let truth = handles::logical_scalar(context, test);
    if truth == NA_LOGICAL {
        let na = handles::logical_constant(context, NA_LOGICAL)?;
        return finish(context, frame, na, true);
    }
    let branch = handles::symbol(|symbols| if truth != 0 { symbols.yes } else { symbols.no });
    let Some(value) = argument(context, frame, branch)? else {
        return decline();
    };
    if handles::is_object(value) || handles::is_s4(value) {
        return decline();
    }
    let function = matches!(
        value.r_type(),
        SexpType::Closure | SexpType::Builtin | SexpType::Special
    );
    let vector = value.r_type().is_atomic()
        || matches!(value.r_type(), SexpType::List | SexpType::Expression);
    let one = function || vector && handles::length(context, value) == 1;
    let srcref = handles::symbol(|symbols| symbols.srcref);
    let plain = {
        let mut attributes = handles::attribute_cells(context, value);
        match (attributes.next(), attributes.next()) {
            (None, _) => true,
            (Some((tag, _)), None) => function && tag.is(srcref),
            (Some(_), Some(_)) => false,
        }
    };
    if !one || !plain {
        return decline();
    }
    finish(context, frame, value, true)
}

/// `isTRUE(x)` once the frame has forced `x`, for a call whose argument is not a value yet.
fn do_is_true<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    with_forced_x(context, args, native_is_true)
}

/// `isFALSE(x)` once the frame has forced `x`.
fn do_is_false<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    with_forced_x(context, args, native_is_false)
}

/// `x %in% table` once the frame has forced `x` and then `table`. The compiler inlines the
/// body's call of `match()` as its `.Internal`, so GNU R forces both in this frame too.
fn do_in<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let frame = args.closure_frame();
    let Some(x) = argument(context, frame, handles::symbol(|symbols| symbols.x))? else {
        return decline();
    };
    let Some(table) = argument(context, frame, handles::symbol(|symbols| symbols.table))? else {
        return decline();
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
        Some(value) => finish(context, frame, value, true),
        None => decline(),
    }
}

/// `unlist(x, recursive, use.names)` for an `x` that is no object, so the internal does not
/// dispatch, and is not a list of factors, forcing `recursive`, `x` and `use.names` in the
/// order the R body does. A `recursive` or `use.names` that is not `TRUE` or `FALSE` declines,
/// leaving the R body's checks to report it.
fn do_unlist<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let frame = args.closure_frame();
    let flag = |context: &Cx<'_>, value: Local<'_>| {
        !handles::has_attributes(value)
            && value.standard::<Logical>().is_some_and(
                |value| matches!(value.as_slice(context), &[element] if element != NA_LOGICAL),
            )
    };
    let recursive_symbol = handles::symbol(|symbols| symbols.recursive);
    let Some(recursive) = argument(context, frame, recursive_symbol)? else {
        return decline();
    };
    if !flag(context, recursive) {
        return decline();
    }
    let Some(x) = argument(context, frame, handles::symbol(|symbols| symbols.x))? else {
        return decline();
    };
    if handles::is_object(x) {
        return decline();
    }
    let factors = kernel(
        context,
        safe!(crate::subset::do_is_list_factor),
        &[x, recursive],
        frame,
    )?;
    if handles::logical_scalar(context, factors) != 0 {
        return decline();
    }
    let use_names_symbol = handles::symbol(|symbols| symbols.use_names);
    let Some(use_names) = argument(context, frame, use_names_symbol)? else {
        return decline();
    };
    if !flag(context, use_names) {
        return decline();
    }
    let value = kernel(
        context,
        crate::combine::do_unlist,
        &[x, recursive, use_names],
        frame,
    )?;
    finish(context, frame, value, true)
}

/// Finishes the call with what the native entry `code` answers for the frame's `x`, forced as
/// the R body forces it first.
// Inlined into each entry, which is a call layer of its own.
#[inline(always)]
fn with_forced_x<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>, code: NativeEntry) -> R<Local<'s>> {
    let frame = args.closure_frame();
    let Some(x) = argument(context, frame, handles::symbol(|symbols| symbols.x))? else {
        return decline();
    };
    let args = [Tagged {
        tag: handles::null(),
        value: x,
    }];
    match code(context, &args)? {
        Some(value) => finish(context, frame, value, true),
        None => decline(),
    }
}

/// `unname(obj, force)` once the frame has forced `obj`, with `force` left at its default.
fn do_unname<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let frame = args.closure_frame();
    if !is_default(context, frame, handles::symbol(|symbols| symbols.force)) {
        return decline();
    }
    let Some(obj) = argument(context, frame, handles::symbol(|symbols| symbols.obj))? else {
        return decline();
    };
    match unnamed(context, obj)? {
        Some(value) => finish(context, frame, value, true),
        None => decline(),
    }
}

/// `pmin(..., na.rm)`; see [`parallel_extreme`].
fn do_pmin<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    parallel_extreme(context, args, crate::arith::do_parallel_min)
}

/// `pmax(..., na.rm)`; see [`parallel_extreme`].
fn do_pmax<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    parallel_extreme(context, args, crate::arith::do_parallel_max)
}

/// `pmin` and `pmax` when every argument is `NULL` or an atomic vector that is no object, the
/// R body's internal branch. The body checks that with a `vapply()` over a closure and copies the
/// first argument's attributes with `mostattributes<-`, a closure of a dozen calls, around one
/// call of the internal; here the check is a loop and the copy is [`most_attributes_from`].
/// Fractional recycling declines, so its warning comes from the body's internal call.
fn parallel_extreme<'s>(
    context: &mut Cx<'s>,
    args: &Args<'_, 's>,
    internal: BuiltinFn,
) -> R<Local<'s>> {
    if !fast_paths_enabled() {
        return decline();
    }
    let frame = args.closure_frame();
    let items: SmallVec<[Local<'s>; 8]> = match dots(context, frame) {
        Some(items) => items.iter().map(|&(_, item)| context.root(item)).collect(),
        None => return decline(),
    };
    if items.is_empty() {
        return decline();
    }
    let mut values: SmallVec<[Local<'s>; 9]> = SmallVec::new();
    values.push(handles::null());
    for item in items {
        let value = handles::force(context, item)?;
        let atomic = matches!(
            value.r_type(),
            SexpType::Logical
                | SexpType::Integer
                | SexpType::Real
                | SexpType::Complex
                | SexpType::String
                | SexpType::Raw
        );
        if value.r_type() != SexpType::Nil && !(atomic && !handles::is_object(value)) {
            return decline();
        }
        values.push(value);
    }
    let lengths: SmallVec<[usize; 8]> = values[1..]
        .iter()
        .map(|&value| handles::length(context, value))
        .collect();
    let longest = lengths.iter().copied().max().unwrap_or(0);
    if lengths
        .iter()
        .any(|&length| length != 0 && longest % length != 0)
    {
        return decline();
    }
    let Some(na_rm) = argument(context, frame, handles::symbol(|symbols| symbols.na_rm))? else {
        return decline();
    };
    values[0] = na_rm;
    let result = match kernel(context, internal, &values, frame) {
        Ok(result) => result,
        Err(Unwind::Error(_)) => return decline(),
        Err(other) => return Err(other),
    };
    // One argument comes back as itself, whose attributes are already its own.
    if !result.is(values[1]) && !most_attributes_from(context, values[1], result)? {
        return decline();
    }
    finish(context, frame, result, true)
}

/// `mostattributes(result) <- attributes(first)` for a fresh `result` without attributes, or
/// `false` when `first` has an attribute whose replacement the R function would check against
/// `result` (`tsp`, `row.names`), or `names` beside `dim`. Every other attribute is copied in
/// order; then `dim` when `result` has as many elements as it implies, `dimnames` when `dim` was
/// set and each non-empty component matches its extent, and `names` when there is no `dim` and
/// they are as long as `result`, in that order, as the R function sets them. A `result` that
/// something refers to, or an S4 `first`, whose bit the copy would carry over, is `false` too.
fn most_attributes_from<'s>(context: &mut Cx<'s>, first: Local<'s>, result: Local<'s>) -> R<bool> {
    if !handles::has_attributes(first) {
        return Ok(true);
    }
    let Some(mut result) = handles::unreferenced(result) else {
        return Ok(false);
    };
    if handles::is_s4(first) {
        return Ok(false);
    }
    let names_symbol = handles::symbol(|symbols| symbols.names);
    let dim_symbol = handles::symbol(|symbols| symbols.dim);
    let dimnames_symbol = handles::symbol(|symbols| symbols.dimnames);
    let tsp_symbol = handles::symbol(|symbols| symbols.tsp);
    let row_names_symbol = handles::symbol(|symbols| symbols.row_names);
    let (mut names, mut dim, mut dimnames) = (None, None, None);
    for (tag, value) in handles::attribute_cells(context, first) {
        if tag.is(names_symbol) {
            names = Some(context.root(value));
        } else if tag.is(dim_symbol) {
            dim = Some(context.root(value));
        } else if tag.is(dimnames_symbol) {
            dimnames = Some(context.root(value));
        } else if tag.is(tsp_symbol) || tag.is(row_names_symbol) {
            return Ok(false);
        }
    }
    if names.is_some() && dim.is_some() {
        return Ok(false);
    }
    handles::copy_most_attributes(context, first, &mut result, false)?;
    let count = handles::length(context, result.get());
    let mut extents = None;
    if let Some(dim) = dim {
        let Some(sizes) = handles::dense::<Integer>(context, dim)? else {
            return Ok(false);
        };
        let extent: f64 = sizes
            .as_slice(context)
            .iter()
            .map(|&size| f64::from(size))
            .product();
        if extent == count as f64 {
            handles::set_attribute(context, &mut result, dim_symbol, dim)?;
            extents = Some(sizes);
        }
    }
    if let (Some(sizes), Some(dimnames)) = (extents, dimnames) {
        let Some(components) = handles::dense::<List>(context, dimnames)? else {
            return Ok(false);
        };
        if components.len() != sizes.len() {
            return Ok(false);
        }
        let sizes: SmallVec<[i32; 4]> = SmallVec::from_slice(sizes.as_slice(context));
        let mut matches = true;
        for (axis, size) in sizes.into_iter().enumerate() {
            let component = context.root(components.get(context, axis));
            let component = handles::length(context, component);
            if component != 0 && component != size as usize {
                matches = false;
                break;
            }
        }
        if matches {
            handles::set_attribute(context, &mut result, dimnames_symbol, dimnames)?;
        }
    }
    if let Some(names) = names
        && handles::length(context, names) == count
    {
        handles::set_attribute(context, &mut result, names_symbol, names)?;
    }
    Ok(true)
}

/// The value of the formal `symbol` when the call gave it and reading it runs no R code: a value,
/// a forced promise, or a promise [`eval::settle_without_code`] settles. `as.Date.character`'s
/// body forces its arguments inside the closures it calls (`charToDate`, `strptime`), whose
/// frames code run by forcing could see in `sys.calls()`, so such an argument declines instead.
fn given_without_code<'s>(
    context: &Cx<'s>,
    frame: ClosureFrame,
    symbol: Gc<'_, Symbol>,
) -> Option<Local<'s>> {
    let Some([Formal::Given(value)]) = formals(context, frame, [symbol]) else {
        return None;
    };
    let value = match value.downcast::<Promise>() {
        None => value,
        Some(promise) if !handles::is_unbound(promise.result()) => promise.result(),
        Some(promise) => eval::settle_without_code(context, promise)?,
    };
    Some(context.root(value))
}

/// `as.Date.character(x, format, tryFormats, optional)` for a character vector `x` with no
/// attribute but names. The R body tries each of `tryFormats` on the first string that is neither
/// NA nor empty with `strptime()`, `is.na.POSIXlt()` and `as.POSIXct()`, parses every string into
/// a POSIXlt with the format that matched, and reads the dates back with `as.Date.POSIXlt()`;
/// [`date_from_text`] gives each date without the POSIXlt. Arguments are forced as the body forces
/// them: `x`, then `format` when it was given, or else `tryFormats` once a string is found. When
/// no format matches, the call declines, so `optional` and the error are the body's. `...` is
/// never forced, as the body never forces it.
fn do_as_date_character<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    if !fast_paths_enabled() {
        return decline();
    }
    let frame = args.closure_frame();
    let names_symbol = handles::symbol(|symbols| symbols.names);
    let Some(x) = given_without_code(context, frame, handles::symbol(|symbols| symbols.x)) else {
        return decline();
    };
    if x.r_type() != SexpType::String
        || handles::attribute_cells(context, x).any(|(tag, _)| !tag.is(names_symbol))
    {
        return decline();
    }
    // Asked before the strings are read, since their text borrows the context; asking runs no
    // R code, so the order is not observable.
    let format_given = is_supplied(context, frame, handles::symbol(|symbols| symbols.format))?;
    let Some(strings) = handles::dense::<Str>(context, x)? else {
        return decline();
    };
    let Some(days) = date_days(context, frame, strings, format_given) else {
        return decline();
    };
    let mut result = context
        .alloc_unfilled::<Real>(days.len())?
        .fill(days.into_iter())
        .owned();
    let names = handles::get_attribute(context, x, names_symbol);
    if names.r_type() != SexpType::Nil {
        let names = context.root(names);
        handles::set_attribute(context, &mut result, names_symbol, names)?;
    }
    let class = handles::text_vector(context, &["Date"])?;
    let class_symbol = handles::symbol(|symbols| symbols.class);
    handles::set_attribute(context, &mut result, class_symbol, class.value())?;
    finish(context, frame, result.finish().value(), true)
}

/// The day of each of `strings` for [`do_as_date_character`], read with the given `format` or
/// with the first of `tryFormats` that reads the first string neither NA nor empty; `None` where
/// the call declines.
fn date_days(
    context: &Cx<'_>,
    frame: ClosureFrame,
    strings: Local<'_, Str>,
    format_given: bool,
) -> Option<SmallVec<[f64; 4]>> {
    let count = strings.len();
    let texts: SmallVec<[Option<Cow<'_, str>>; 4]> = strings
        .iter(context)
        .map(|text| (!handles::is_na(text)).then(|| handles::text(text)))
        .collect();
    // `strptime()` turns the infinities into infinite times, and refuses invalid and long texts.
    if texts
        .iter()
        .flatten()
        .any(|text| text == "Inf" || text == "-Inf" || text.len() > 1000 || !text.is_ascii())
    {
        return None;
    }
    let mut days: SmallVec<[f64; 4]> = SmallVec::with_capacity(count);
    if format_given {
        // `strptime(x, format, tz = "GMT")`, which recycles `x` to a longer `format`.
        let format_symbol = handles::symbol(|symbols| symbols.format);
        let format = given_without_code(context, frame, format_symbol)?.standard::<Str>()?;
        let formats = format.len();
        if formats == 0 || (count > 0 && formats > count) {
            return None;
        }
        for (index, text) in texts.iter().enumerate() {
            let format = format.get(context, index % formats);
            if handles::is_na(format) {
                return None;
            }
            let format = handles::text(format);
            if format.len() > 1000 || !format.is_ascii() {
                return None;
            }
            days.push(match text {
                None => NA_REAL,
                Some(text) => match date_from_text(text, &format, true) {
                    DateFromText::Day(day) => day,
                    DateFromText::Unmatched => NA_REAL,
                    DateFromText::Unsupported => return None,
                },
            });
        }
        return Some(days);
    }
    // `is.na(x) <- !nzchar(x)`: an empty string counts as NA.
    let Some(first) = texts
        .iter()
        .find_map(|text| text.as_deref().filter(|text| !text.is_empty()))
    else {
        days.resize(count, NA_REAL);
        return Some(days);
    };
    let try_formats_symbol = handles::symbol(|symbols| symbols.try_formats);
    let [try_formats] = formals(context, frame, [try_formats_symbol])?;
    let value = match try_formats {
        // While `tryFormats` holds its own unforced default promise, its value is base's
        // constant `c("%Y-%m-%d", "%Y/%m/%d")`, so the promise and its `c()` call are skipped:
        // the fast path returns, or declines with the promise still unforced for the body.
        Formal::Default(value) => match value.downcast::<Promise>() {
            Some(promise) if handles::is_unbound(promise.result()) => None,
            Some(promise) => Some(promise.result()),
            None => return None,
        },
        Formal::Given(_) => {
            Some(given_without_code(context, frame, try_formats_symbol)?.read(context))
        }
    };
    let formats: SmallVec<[Option<Cow<'_, str>>; 2]> = match value {
        None => [Some("%Y-%m-%d".into()), Some("%Y/%m/%d".into())].into(),
        Some(value) => value
            .standard::<Str>()?
            .elements()
            .iter()
            .map(|&format| (!handles::is_na(format)).then(|| handles::text(format)))
            .collect(),
    };
    let mut chosen = None;
    for format in formats {
        let format = format?;
        match date_from_text(first, &format, true) {
            DateFromText::Day(_) => {
                chosen = Some(format);
                break;
            }
            DateFromText::Unmatched => {}
            DateFromText::Unsupported => return None,
        }
    }
    let format = chosen?;
    for text in &texts {
        days.push(match text {
            Some(text) if !text.is_empty() => match date_from_text(text, &format, false) {
                DateFromText::Day(day) => day,
                DateFromText::Unmatched => NA_REAL,
                DateFromText::Unsupported => return None,
            },
            _ => NA_REAL,
        });
    }
    Some(days)
}

/// `deparse(expr, width.cutoff, backtick, control, nlines)`: the R body's default `backtick`
/// calls `mode()` and `%in%`, and `.deparseOpts(control)` calls `pmatch()`, `unique()` and
/// `sum()`, several closure calls that cost far more than the deparse itself. The arguments are
/// forced in the order the body's `.Internal(deparse())` call forces them, a `backtick` left at
/// its default is computed here, and `control` goes through [`deparse_options`].
fn do_deparse<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let frame = args.closure_frame();
    let Some(expr) = argument(context, frame, handles::symbol(|symbols| symbols.expr))? else {
        return decline();
    };
    let width_cutoff_symbol = handles::symbol(|symbols| symbols.width_cutoff);
    let Some(width_cutoff) = argument(context, frame, width_cutoff_symbol)? else {
        return decline();
    };
    let backtick_symbol = handles::symbol(|symbols| symbols.backtick);
    let backtick = if is_default(context, frame, backtick_symbol) {
        // `mode(expr) %in% c("call", "expression", "(", "function")`: `mode()` answers "call"
        // or "(" for a call, and "function" for a closure, builtin or special.
        let backtick = matches!(
            expr.r_type(),
            SexpType::Language
                | SexpType::Expression
                | SexpType::Closure
                | SexpType::Builtin
                | SexpType::Special
        );
        handles::logical_constant(context, i32::from(backtick))?
    } else {
        let Some(backtick) = argument(context, frame, backtick_symbol)? else {
            return decline();
        };
        // The R body raises the error, and the kernel must not warn about the cutoff before it.
        if backtick.r_type() != SexpType::Nil
            && handles::logical_scalar(context, backtick) == NA_LOGICAL
        {
            return decline();
        }
        backtick
    };
    let Some(control) = argument(context, frame, handles::symbol(|symbols| symbols.control))?
    else {
        return decline();
    };
    let Some(options) = deparse_options(context, control)? else {
        return decline();
    };
    let options = context.scalar::<Real>(options)?.finish().value();
    let Some(nlines) = argument(context, frame, handles::symbol(|symbols| symbols.nlines))? else {
        return decline();
    };
    // A failing deparse is reported by the R body, from its own call.
    let lines = match kernel(
        context,
        crate::deparse::do_deparse,
        &[expr, width_cutoff, backtick, options, nlines],
        frame,
    ) {
        Ok(lines) => lines,
        Err(Unwind::Error(_)) => return decline(),
        Err(other) => return Err(other),
    };
    finish(context, frame, lines, true)
}

/// `.deparseOpts(control)`, the bit set of deparse options named by `control`.
fn do_deparse_opts<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let frame = args.closure_frame();
    let Some(control) = argument(context, frame, handles::symbol(|symbols| symbols.control))?
    else {
        return decline();
    };
    match deparse_options(context, control)? {
        Some(options) => {
            let options = context.scalar::<Real>(options)?.finish().value();
            finish(context, frame, options, true)
        }
        None => decline(),
    }
}

/// What `.deparseOpts(control)` returns, for `NULL` or a character vector of option names
/// spelled out in full, each at most once; `None` for anything the R body reports as an error
/// or answers through partial matching. A bit's position is the option's 1-based position in
/// `..deparseOpts`, as the R body counts them: 1 is "all", 10 "hexNumeric", 11 "digits17" and
/// 13 "exact".
fn deparse_options<'s>(context: &mut Cx<'s>, control: Local<'s>) -> R<Option<f64>> {
    if control.r_type() == SexpType::Nil {
        return Ok(Some(0.0));
    }
    if control.r_type() != SexpType::String || handles::has_attributes(control) {
        return Ok(None);
    }
    let Some(control) = handles::dense::<Str>(context, control)? else {
        return Ok(None);
    };
    if control.is_empty() {
        return Ok(Some(0.0));
    }
    let table_symbol = handles::symbol(|symbols| symbols.deparse_options);
    let table = match handles::frame_binding(context, handles::base_namespace(), table_symbol) {
        Some(binding) if !binding.is_active() => context.root(binding.content()),
        _ => return Ok(None),
    };
    let Some(table) = handles::force(context, table)?.standard::<Str>() else {
        return Ok(None);
    };
    if table.len() > 30 {
        return Ok(None);
    }
    let bit = |position: u32| 1u32 << position;
    let mut named = 0u32;
    for name in control.iter(context) {
        if handles::is_na(name) {
            return Ok(None);
        }
        let Some(position) = table
            .iter(context)
            .position(|entry| entry.bytes() == name.bytes())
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
fn do_assign_native_routines<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let frame = args.closure_frame();
    let native_routines_symbol = handles::install_bytes(context, b"nativeRoutines")?;
    let Some(native_routines) = argument(context, frame, native_routines_symbol)? else {
        return decline();
    };
    // `parseNamespaceFile()` makes it with the class `NativeRoutineMap`, which has no methods.
    let class_symbol = handles::symbol(|symbols| symbols.class);
    let class = handles::get_attribute(context, native_routines, class_symbol);
    let routine_map = class.r_type() == SexpType::Nil
        || class
            .standard::<Str>()
            .is_some_and(|class| class.len() == 1 && class.get(0).bytes() == b"NativeRoutineMap");
    let Some(native_routines) = native_routines.standard::<List>() else {
        return decline();
    };
    if !routine_map {
        return decline();
    }
    if native_routines.is_empty() {
        let empty = context.alloc::<Str>(0)?.finish().value();
        return finish(context, frame, empty, true);
    }
    let registration = {
        let routines = native_routines.read(context).value();
        let Some(use_registration) = list_entry(context, routines, b"useRegistration") else {
            return decline();
        };
        match use_registration
            .standard::<Logical>()
            .map(|flag| flag.as_slice())
        {
            Some(&[flag]) if flag != NA_LOGICAL => flag != 0,
            _ => return decline(),
        }
    };
    let symbol_names = match list_entry(
        context,
        native_routines.read(context).value(),
        b"symbolNames",
    ) {
        Some(symbol_names) => context.root(symbol_names),
        None => return decline(),
    };
    if handles::length(context, symbol_names) != 0 {
        return decline();
    }
    let mut variables: Vec<(Gc<'static, Symbol>, Local<'s>)> = Vec::new();
    let mut routine_names: Vec<Local<'s, Chars>> = Vec::new();
    if registration {
        let fixes = list_entry(
            context,
            native_routines.read(context).value(),
            b"registrationFixes",
        )
        .and_then(|fixes| fixes.standard::<Str>())
        .filter(|fixes| {
            fixes.len() == 2
                && fixes
                    .elements()
                    .iter()
                    .all(|&fix| !handles::is_na(fix) && fix.bytes().is_ascii())
        })
        .map(|fixes| context.root(fixes));
        let Some(fixes) = fixes else {
            return decline();
        };
        let dll_symbol = handles::install_bytes(context, b"dll")?;
        let Some(dll) = argument(context, frame, dll_symbol)? else {
            return decline();
        };
        if dll.r_type() != SexpType::List || !handles::inherits(context, dll, "DLLInfo") {
            return decline();
        }
        let Some(info) = list_entry(context, dll.read(context), b"info") else {
            return decline();
        };
        let info = context.root(info);
        let registered_symbol = handles::install_bytes(context, b"getRegisteredRoutines")?;
        let Some(registered) =
            handles::internal_function(context, handles::interned_symbol(registered_symbol))
        else {
            return decline();
        };
        let routines = handles::call_builtin(
            context,
            handles::builtin_definition(registered)?,
            (handles::null(), registered),
            &[info],
            Some(handles::global_environment()),
        )?;
        let env_symbol = handles::install_bytes(context, b"env")?;
        let Some(env) = argument(context, frame, env_symbol)? else {
            return decline();
        };
        let (Some(env), Some(routines)) =
            (env.downcast::<Environment>(), routines.standard::<List>())
        else {
            return decline();
        };
        for type_index in 0..routines.len() {
            let Some(routines_of_type) = routines.get(context, type_index).standard::<List>()
            else {
                return decline();
            };
            let routines_of_type = context.root(routines_of_type);
            for index in 0..routines_of_type.len() {
                let symbol_info = routines_of_type.get(context, index);
                let name = list_entry(context, symbol_info, b"name")
                    .and_then(|name| name.standard::<Str>())
                    .filter(|name| name.len() == 1)
                    .map(|name| name.get(0))
                    .filter(|&name| !handles::is_na(name) && name.bytes().is_ascii());
                let Some(name) = name else {
                    return decline();
                };
                let mut variable = fixes.get(context, 0).bytes().to_vec();
                variable.extend_from_slice(name.bytes());
                variable.extend_from_slice(fixes.get(context, 1).bytes());
                let (symbol_info, name) = (context.root(symbol_info), context.root(name));
                let variable = handles::install_bytes(context, &variable)?;
                if handles::frame_binding(context, env, variable).is_some()
                    || variables.iter().any(|&(bound, _)| bound.is(variable))
                {
                    return decline();
                }
                variables.push((variable, symbol_info));
                routine_names.push(name);
            }
        }
        for &(variable, symbol_info) in &variables {
            let variable = handles::interned_symbol(variable);
            eval::define_variable(context, variable, symbol_info, env)?;
        }
    }
    let mut value = context.alloc::<Str>(routine_names.len())?;
    for (index, &name) in routine_names.iter().enumerate() {
        value.set(context, index, name);
    }
    let mut names = context.alloc::<Str>(variables.len())?;
    for (index, &(variable, _)) in variables.iter().enumerate() {
        names.set(context, index, variable.name());
    }
    let mut value = value.owned();
    let names_symbol = handles::symbol(|symbols| symbols.names);
    handles::set_attribute(context, &mut value, names_symbol, names.finish().value())?;
    finish(context, frame, value.finish().value(), true)
}

/// The element of `list` named `name`, or `NULL` when it has none, as `list$name` reads a list
/// without a class; `None` when the list or its names cannot be read without expanding them.
fn list_entry<'a>(context: &'a Cx<'_>, list: Gc<'a>, name: &[u8]) -> Option<Gc<'a>> {
    let null = handles::null().read(context);
    let Some(list) = list.standard::<List>() else {
        return (list.r_type() != SexpType::List).then_some(null);
    };
    match handles::names(context, list) {
        handles::Names::Standard(names) => Some(
            names
                .elements()
                .iter()
                .position(|entry| entry.bytes() == name)
                .map_or(null, |index| list.get(index)),
        ),
        handles::Names::None => Some(null),
        handles::Names::Other => None,
    }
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
    let mut method_name = [0; 96];
    for index in 0..class.len() {
        if class.get(context, index).bytes() == b"condition" {
            break;
        }
        for generic in [&b"conditionMessage"[..], b"conditionCall", b"$"] {
            let length = {
                let name = class.get(context, index).bytes();
                let length = generic.len() + 1 + name.len();
                // A class name too long for the buffer leaves the lookups to the R body.
                let Some(target) = method_name.get_mut(..length) else {
                    return decline();
                };
                let (head, tail) = target.split_at_mut(generic.len());
                head.copy_from_slice(generic);
                tail[0] = b'.';
                tail[1..].copy_from_slice(name);
                length
            };
            let method = handles::install_bytes(context, &method_name[..length])?;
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
/// frame at `index` as the compiled body does, and returns the closure.
fn define_inner_closure<'s>(
    context: &mut Cx<'s>,
    index: usize,
    statements: Local<'s>,
    position: usize,
) -> R<Local<'s, Closure>> {
    let (name, closure) = handles::inner_closure(context, index, statements, position, None)?;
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
    bind_locals(context, index, [(symbol, value)])
}

/// [`bind_local`] for several variables, which no R code runs between, so binding them together
/// is invisible.
fn bind_locals<const N: usize>(
    context: &mut Cx<'_>,
    index: usize,
    bindings: [(Local<'_, Symbol>, Local<'_>); N],
) -> R<()> {
    let frame = handles::frame_if_live(context, index)
        .filter(|frame| frame.in_slots() && frame.role() != crate::FrameRole::Inlined);
    if let Some(frame) = frame {
        let names = frame.slot_names();
        let mut slots = [0; N];
        let mut start = 0;
        let found = slots.iter_mut().zip(&bindings).all(|(slot, &(symbol, _))| {
            // A body's slots list its variables in the order it first assigns them, which is
            // the order the fast paths bind them in, so each search resumes after the last.
            let position = names
                .get(start..)
                .and_then(|rest| rest.iter().position(|name| name.is(symbol)))
                .map(|position| start + position)
                .or_else(|| names.iter().position(|name| name.is(symbol)));
            position
                .inspect(|&position| {
                    *slot = position;
                    start = position + 1;
                })
                .is_some()
        });
        if found {
            for (slot, (_, value)) in slots.into_iter().zip(bindings) {
                frame.store_slot(slot, value);
            }
            return Ok(());
        }
    }
    for (symbol, value) in bindings {
        let environment = eval::frame_environment(context, index, Reify::Site(Site::Assignment))?;
        eval::define_variable(context, symbol, value, environment)?;
    }
    Ok(())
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

/// Roots the handlers in the frame's `...` into `items`: their tags, each a symbol or `NULL`,
/// and their values, unforced. False when one is an empty argument.
fn rooted_handlers<'s>(
    context: &Cx<'s>,
    frame: ClosureFrame,
    items: &mut SmallVec<[(Local<'s>, Local<'s>); 8]>,
) -> bool {
    let mut item = dots_cells(context, frame);
    while matches!(item.r_type(), SexpType::Dots | SexpType::Pairlist)
        && let Some((value, tag, rest)) = handles::cell_fields(item)
    {
        if handles::is_missing_argument(value) {
            return false;
        }
        items.push((
            handles::root_unless_permanent(context, tag),
            context.root(value),
        ));
        item = rest;
    }
    true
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
    let mut items = SmallVec::new();
    if !rooted_handlers(context, frame, &mut items) {
        return decline();
    }
    // The R body raises the missing-argument error from inside `doTryCatch`.
    if is_default(context, frame, handles::symbol(|symbols| symbols.expr)) {
        return decline();
    }
    let statements = original_statements(context, index)?;
    let list_function = handles::inner_closure(context, index, statements, 0, None)?;
    let one_function = handles::inner_closure(context, index, statements, 1, None)?;
    bind_locals(
        context,
        index,
        [
            (list_function.0, list_function.1.value()),
            (one_function.0, one_function.1.value()),
        ],
    )?;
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
    let chain = try_catch_chain(
        context,
        frame,
        (list_function.1, one_function.1),
        parent_env,
        items.len(),
    );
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
    bind_locals(
        context,
        index,
        [
            (
                handles::permanent_symbol(|symbols| symbols.handlers),
                handlers.value(),
            ),
            (
                handles::permanent_symbol(|symbols| symbols.classes),
                classes,
            ),
            (
                handles::permanent_symbol(|symbols| symbols.parentenv),
                parent_env,
            ),
        ],
    )?;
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
    statements: Local<'_>,
    position: usize,
) -> R<Local<'s>> {
    let site = Reify::Site(Site::UncompiledExpression);
    let environment = eval::frame_environment(context, index, site)?;
    let statement = context.root(nth(context, statements.read(context), position));
    handles::evaluate(context, statement, environment)
}

/// What every level of one `tryCatch` call's chain shares: the `tryCatch` frame, its two
/// closures, its `parentenv`, the branches of `tryCatchList`'s body, which hold the calls a
/// level makes, and with a handler what a level reads from `tryCatchOne`.
struct Chain<'s> {
    frame: ClosureFrame,
    list_function: Local<'s, Closure>,
    one_function: Local<'s, Closure>,
    parent_env: Local<'s>,
    list_branches: Local<'s>,
    one: Option<OneLevel<'s>>,
}

/// What a level with a handler reads from `tryCatchOne`: its statements, the `doTryCatch(...)`
/// call in `value <- doTryCatch(return(expr), name, parentenv, handler)`, and the compiled code
/// of `doTryCatch`.
#[derive(Clone, Copy)]
struct OneLevel<'s> {
    statements: Local<'s>,
    run_call: Local<'s>,
    run_code: Local<'s>,
}

/// The chain's handles as handles of a scope it encloses.
fn pass_chain<'s, 'inner>(chain: &Chain<'s>, enclosing: Enclosing<'s, 'inner>) -> Chain<'inner> {
    Chain {
        frame: chain.frame,
        list_function: enclosing.pass(chain.list_function),
        one_function: enclosing.pass(chain.one_function),
        parent_env: enclosing.pass(chain.parent_env),
        list_branches: enclosing.pass(chain.list_branches),
        one: chain.one.map(|one| OneLevel {
            statements: enclosing.pass(one.statements),
            run_call: enclosing.pass(one.run_call),
            run_code: enclosing.pass(one.run_code),
        }),
    }
}

/// The chain of the `tryCatch` call whose frame is `frame`, for `count` handlers, once the
/// closures it pushes frames of have compiled code that runs on slot frames: `tryCatchList`,
/// and with a handler `tryCatchOne` and `doTryCatch` too. `None` while a frame would need the
/// general call path, or before `doTryCatch` has compiled code, which the R body that then
/// runs gives it.
fn try_catch_chain<'s>(
    context: &Cx<'s>,
    frame: ClosureFrame,
    (list_function, one_function): (Local<'s, Closure>, Local<'s, Closure>),
    parent_env: Local<'s>,
    count: usize,
) -> Option<Chain<'s>> {
    let list = list_function.read(context);
    if !eval::enters_slot_frames() {
        return None;
    }
    let list_body = handles::closure_source(list)?;
    handles::slot_table(context, list)?;
    // `if (nh > 1L) <several> else if (nh == 1L) <single> else expr`
    let list_branches = context.root(nth(context, list_body, 2));
    let mut level = None;
    if count > 0 {
        let one = one_function.read(context);
        handles::slot_table(context, one)?;
        let statements = tail(context, handles::closure_source(one)?, 1);
        // `doTryCatch <- function(expr, name, parentenv, handler) ...`
        let run_body = nth(context, nth(context, nth(context, statements, 0), 2), 2);
        let run_code = handles::shared_slot_code(context, one.body(), run_body)?;
        level = Some(OneLevel {
            statements: context.root(statements),
            run_call: context.root(nth(context, nth(context, statements, 1), 2)),
            run_code: context.root(run_code),
        });
    }
    Some(Chain {
        frame,
        list_function,
        one_function,
        parent_env,
        list_branches,
        one: level,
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
            let handler_count = handles::integer(context, count as i32)?;
            let nh = handles::permanent_symbol(|symbols| symbols.nh);
            bind_local(context, list, nh, handler_count)?;
            if count == 0 {
                return chain_expression(context, chain.frame);
            }
            let chain = &pass_chain(chain, enclosing);
            let (classes, handlers) = (enclosing.pass(classes), enclosing.pass(handlers));
            let Some(names) = classes
                .standard::<Str>()
                .filter(|names| names.len() >= count)
            else {
                return Err(error("internal error: a tryCatch handler has no class"));
            };
            let handler = context.root(handlers.get(context, count - 1));
            let branches = chain.list_branches.read(context);
            let (one_call, expression, name) = if count == 1 {
                let single = context.root(nth(context, nth(context, branches, 3), 2));
                let expr = handles::permanent_symbol(|symbols| symbols.expr);
                let expression = variable_reference(context, list, expr.value())?;
                (single, expression, classes)
            } else {
                let several = context.root(nth(context, branches, 2));
                let inner_call = context.root(nth(context, several.read(context), 1));
                let inner = eval::frame_promise(context, list, inner_call)?;
                let mut name = context.alloc::<Str>(1)?;
                name.set(context, 0, names.get(context, count - 1));
                (several, inner.value(), name.finish().value())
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
    let Some(level) = chain.one else {
        return Err(error("internal error: a tryCatch level has no handler"));
    };
    let (run_name, run_function) =
        handles::inner_closure(context, one, level.statements, 0, Some(level.run_code))?;
    bind_local(context, one, run_name, run_function.value())?;
    let call = level.run_call;
    // The target of the level's exiting handler: the `return(expr)` promise `doTryCatch` gets,
    // which only this level holds, so the frame needs no environment to be a target.
    let token_expression = context.root(nth(context, call.read(context), 1));
    let token = eval::frame_promise(context, one, token_expression)?;
    let mut caught = false;
    let arguments = [token.value(), name, chain.parent_env, handler];
    let value = handles::in_slot_frame(
        context,
        call,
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
                Ok(()) if handlers.len() == 1 => chain_expression(context, chain.frame),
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
        return call_exiting_handler(context, one, value, level.statements);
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
    // `tryCatchList(expr, names[-nh], parentenv, handlers[-nh])` in `<several>`
    let branches = chain.list_branches.read(context);
    let call = context.root(nth(context, nth(context, branches, 2), 1));
    chain_level(
        context,
        chain,
        call,
        list,
        rest_classes.value(),
        rest_handlers,
    )
}

/// `expr` forced in the `tryCatch` frame `frame`, as `doTryCatch`'s body reads it at the
/// bottom of the chain.
fn chain_expression<'s>(context: &mut Cx<'s>, frame: ClosureFrame) -> R<Local<'s>> {
    // `doTryCatch`'s body reads `expr` as a variable, which is visible unless the code it
    // forces says otherwise.
    interp().visible = true;
    match argument(context, frame, handles::symbol(|symbols| symbols.expr))? {
        Some(value) => Ok(value),
        None => Err(error("argument \"expr\" is missing, with no default")),
    }
}

/// The rest of `tryCatchOne`'s body, whose statements are `statements`, in the frame at `index`
/// once `doTryCatch` has returned `caught`, the condition, its call and the handler: it
/// rebuilds the condition from `value[[1L]]` (an error message when that is `NULL` or a
/// string) and calls `value[[3L]](cond)`.
fn call_exiting_handler<'s>(
    context: &mut Cx<'s>,
    index: usize,
    caught: Local<'s>,
    statements: Local<'s>,
) -> R<Local<'s>> {
    let value = handles::permanent_symbol(|symbols| symbols.value);
    bind_local(context, index, value, caught)?;
    // The R statements take every shape this code does not: a message in place of the
    // condition, and a frame with an environment, which may bind its own `simpleError`.
    let parts = caught.standard::<List>().filter(|parts| {
        parts.len() == 3 && {
            let first = parts.get(context, 0);
            first.r_type() != SexpType::String
                && (!first.is(handles::null())
                    || handles::live_frame(context, index)
                        .recorded_environment()
                        .is(handles::null()))
        }
    });
    let Some(parts) = parts else {
        run_statement(context, index, statements, 2)?;
        return run_statement(context, index, statements, 3);
    };
    let mut condition = context.root(parts.get(context, 0));
    if condition.is(handles::null()) {
        let text = interp().error_message.clone();
        let message = handles::text_vector(context, &[text.as_str()])?;
        let call = context.root(parts.get(context, 1));
        bind_locals(
            context,
            index,
            [
                (
                    handles::permanent_symbol(|symbols| symbols.msg),
                    message.value(),
                ),
                (handles::permanent_symbol(|symbols| symbols.call), call),
            ],
        )?;
        let classes = conditions::Classes::SimpleError;
        condition = conditions::condition_object(context, &text, call, classes, &[])?;
    }
    let cond = handles::permanent_symbol(|symbols| symbols.cond);
    bind_local(context, index, cond, condition)?;
    let handler = context.root(parts.get(context, 2));
    if handler.r_type() != SexpType::Closure {
        return run_statement(context, index, statements, 3);
    }
    let statement = nth(context, statements.read(context), 3);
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
    let mut items = SmallVec::new();
    if !rooted_handlers(context, frame, &mut items) {
        return decline();
    }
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
fn do_order_prologue<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    if !fast_paths_enabled() {
        return decline();
    }
    let frame = args.closure_frame();
    let items: SmallVec<[Local<'s>; 4]> = match dots(context, frame) {
        Some(items) => items.iter().map(|&(_, item)| context.root(item)).collect(),
        None => return decline(),
    };
    let mut keys: SmallVec<[Local<'s>; 4]> = SmallVec::new();
    for item in items {
        keys.push(handles::force(context, item)?);
    }
    let decreasing_symbol = handles::symbol(|symbols| symbols.decreasing);
    let Some(decreasing) = argument(context, frame, decreasing_symbol)? else {
        return decline();
    };
    if plain_logicals(decreasing.read(context)).is_none() {
        return decline();
    }
    let numeric = |key: Local<'_>| matches!(key.r_type(), SexpType::Integer | SexpType::Real);
    let na_last_symbol = handles::symbol(|symbols| symbols.na_last);
    let mut na_last = None;
    if keys.len() == 1
        && numeric(keys[0])
        && !handles::is_object(keys[0])
        && handles::length(context, keys[0]) > 0
    {
        na_last = argument(context, frame, na_last_symbol)?;
        if na_last.is_none() {
            return decline();
        }
    }
    let Some(method) = sort_method(context, frame) else {
        return decline();
    };
    if keys.iter().any(|&key| handles::is_object(key)) {
        return decline();
    }
    let radix = match method {
        SortMethod::Radix => true,
        SortMethod::Auto => {
            let mut all = true;
            for &key in &keys {
                if !(numeric(key) || key.r_type() == SexpType::Logical)
                    || handles::length(context, key) > i32::MAX as usize
                {
                    all = false;
                    break;
                }
            }
            all
        }
        SortMethod::Shell => false,
        // `order` has no quick sort, so `match.arg` reports the choice.
        SortMethod::Quick => return decline(),
    };
    let na_last = match na_last {
        Some(value) => value,
        None => match argument(context, frame, na_last_symbol)? {
            Some(value) => value,
            None => return decline(),
        },
    };
    let Some(na_last_flag) = plain_flag_or_na(na_last.read(context)) else {
        return decline();
    };
    let readable = |key: Local<'_>| match key.r_type() {
        SexpType::Logical | SexpType::Integer | SexpType::Real | SexpType::String => true,
        SexpType::Complex => !radix,
        _ => false,
    };
    if !keys.iter().all(|&key| readable(key)) {
        return decline();
    }
    if let Some(&first) = keys.first() {
        let extent = handles::length(context, first);
        for &key in &keys {
            if handles::length(context, key) != extent {
                return decline();
            }
        }
    }
    let mut kernel_args: SmallVec<[Local<'s>; 8]> = SmallVec::new();
    let value = if radix {
        let Some(directions) = plain_logicals(decreasing.read(context)) else {
            return decline();
        };
        // `rep_len(decreasing, length(z))` pads an empty `decreasing` with NA.
        if directions.is_empty() && !keys.is_empty() {
            return decline();
        }
        let recycled: SmallVec<[i32; 4]> = (0..keys.len())
            .map(|position| directions[position % directions.len()])
            .collect();
        if recycled.contains(&NA_LOGICAL) {
            return decline();
        }
        let recycled = context
            .alloc_unfilled::<Logical>(recycled.len())?
            .fill(recycled.iter().copied())
            .finish()
            .value();
        kernel_args.extend([
            na_last,
            recycled,
            handles::logical_constant(context, 0)?,
            handles::logical_constant(context, 1)?,
        ]);
        kernel_args.extend(keys.iter().copied());
        kernel(context, sort::do_radixsort, &kernel_args, frame)
    } else {
        let directions = plain_logicals(decreasing.read(context)).unwrap_or_default();
        if na_last_flag == NA_LOGICAL || directions != [0] && directions != [1] {
            return decline();
        }
        kernel_args.extend([na_last, decreasing]);
        kernel_args.extend(keys.iter().copied());
        kernel(context, sort::do_order, &kernel_args, frame)
    };
    match value {
        Ok(value) => finish(context, frame, value, true),
        Err(Unwind::Error(_)) => decline(),
        Err(other) => Err(other),
    }
}

/// `sort.int(x, partial, na.last, decreasing, method, index.return)` for a plain vector `x`; see
/// [`sorted_vector`]. The body forces `decreasing`, `partial`, `index.return` and `x` in that
/// order, `method` inside `match.arg`, and `na.last` in its own frame except on the radix path
/// of a vector that is not numeric without `index.return`, where `order()` forces it.
fn do_sort_int<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    if !fast_paths_enabled() {
        return decline();
    }
    let frame = args.closure_frame();
    let decreasing_symbol = handles::symbol(|symbols| symbols.decreasing);
    let Some(decreasing) = argument(context, frame, decreasing_symbol)? else {
        return decline();
    };
    let Some(decreasing) = plain_flag(decreasing.read(context)) else {
        return decline();
    };
    let partial = argument(context, frame, handles::symbol(|symbols| symbols.partial))?;
    if !partial.is_some_and(|partial| partial.r_type() == SexpType::Nil) {
        return decline();
    }
    let index_return_symbol = handles::symbol(|symbols| symbols.index_return);
    let Some(index_return) = argument(context, frame, index_return_symbol)? else {
        return decline();
    };
    let Some(index_return) = plain_flag(index_return.read(context)) else {
        return decline();
    };
    let Some(method) = sort_method(context, frame) else {
        return decline();
    };
    if !matches!(method, SortMethod::Auto | SortMethod::Radix) {
        return decline();
    }
    let na_last_symbol = handles::symbol(|symbols| symbols.na_last);
    // With `index.return` and an explicit radix method, `is.na(na.last)` comes before `x`.
    let mut na_last = None;
    if index_return && method == SortMethod::Radix {
        na_last = argument(context, frame, na_last_symbol)?;
        if na_last.is_none() {
            return decline();
        }
    }
    let Some(x) = argument(context, frame, handles::symbol(|symbols| symbols.x))? else {
        return decline();
    };
    if x.r_type() == SexpType::Nil && method == SortMethod::Auto {
        return finish(context, frame, handles::null(), true);
    }
    if !is_sortable_vector(context, x) {
        return decline();
    }
    let numeric = matches!(x.r_type(), SexpType::Integer | SexpType::Real);
    let na_last = match na_last {
        Some(value) => plain_flag_or_na(value.read(context)),
        None if index_return || numeric || method_is_shell(method, x) => {
            match argument(context, frame, na_last_symbol)? {
                Some(value) => plain_flag_or_na(value.read(context)),
                None => None,
            }
        }
        None => quiet_flag(context, frame, na_last_symbol, NA_LOGICAL),
    };
    let Some(na_last) = na_last else {
        return decline();
    };
    match sorted_vector(context, frame, x, decreasing, na_last, method, index_return)? {
        Some(value) => finish(context, frame, value, true),
        None => decline(),
    }
}

/// `sort.default(x, decreasing, na.last, ...)` for an `x` that is no object, which the body
/// passes to `sort.int()` with its other arguments; see [`sorted_vector`]. `sort.int` forces
/// them in its own frame, so each must be left out or read without running code, and `...`
/// may name only `partial` (as `NULL`), `method` and `index.return`, each once and in full.
fn do_sort_default<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    if !fast_paths_enabled() {
        return decline();
    }
    let frame = args.closure_frame();
    let Some(x) = argument(context, frame, handles::symbol(|symbols| symbols.x))? else {
        return decline();
    };
    if handles::is_object(x) {
        return decline();
    }
    let decreasing_symbol = handles::symbol(|symbols| symbols.decreasing);
    let decreasing = match quiet_flag(context, frame, decreasing_symbol, 0) {
        Some(NA_LOGICAL) | None => return decline(),
        Some(flag) => flag != 0,
    };
    let na_last_symbol = handles::symbol(|symbols| symbols.na_last);
    let Some(na_last) = quiet_flag(context, frame, na_last_symbol, NA_LOGICAL) else {
        return decline();
    };
    let (mut method, mut index_return, mut partial) = (None, None, false);
    {
        let Some(items) = dots(context, frame) else {
            return decline();
        };
        let symbols = values::symbols();
        for &(tag, item) in &items {
            let Some(value) = quiet_value(context, item) else {
                return decline();
            };
            if tag.raw() == symbols.method && method.is_none() {
                method = Some(method_choice(value));
            } else if tag.raw() == symbols.index_return && index_return.is_none() {
                index_return = Some(plain_flag(value));
            } else if tag.raw() == symbols.partial && !partial && value.r_type() == SexpType::Nil {
                partial = true;
            } else {
                return decline();
            }
        }
    }
    let Some(method) = method.unwrap_or(Some(SortMethod::Auto)) else {
        return decline();
    };
    let Some(index_return) = index_return.unwrap_or(Some(false)) else {
        return decline();
    };
    if x.r_type() == SexpType::Nil && method == SortMethod::Auto {
        return finish(context, frame, handles::null(), true);
    }
    if !matches!(method, SortMethod::Auto | SortMethod::Radix) || !is_sortable_vector(context, x) {
        return decline();
    }
    match sorted_vector(context, frame, x, decreasing, na_last, method, index_return)? {
        Some(value) => finish(context, frame, value, true),
        None => decline(),
    }
}

/// What `sort.int` returns for a plain vector `x` (see [`is_sortable_vector`]) with `partial`
/// left `NULL` and `method` `"auto"` or `"radix"`. On the radix path that is `x[order(x, ...)]`.
/// On the shell path (strings and complex numbers under `"auto"`) it is the values without NAs
/// sorted by `.Internal(sort())`, or with names `x[order(x)]`, and then the NAs where `na.last`
/// puts them. Only names survive either way. `None` where the body would report an error, and
/// for `index.return` on the shell path.
fn sorted_vector<'s>(
    context: &mut Cx<'s>,
    frame: ClosureFrame,
    x: Local<'s>,
    decreasing: bool,
    na_last: i32,
    method: SortMethod,
    index_return: bool,
) -> R<Option<Local<'s>>> {
    let attempt = |result: R<Local<'s>>| match result {
        Ok(value) => Ok(Some(value)),
        Err(Unwind::Error(_)) => Ok(None),
        Err(other) => Err(other),
    };
    if !method_is_shell(method, x) {
        if x.r_type() == SexpType::Complex {
            return Ok(None);
        }
        // `x[!is.na(x)]` with `na.last = TRUE`, so that `ix` indexes the vector without NAs.
        let (source, na_last) = if index_return && na_last == NA_LOGICAL {
            let missing = na_positions(context, x)?;
            if missing.is_empty() {
                (x, 1)
            } else {
                let extent = handles::length(context, x);
                (take(context, x, &without(extent, &missing))?, 1)
            }
        } else {
            (x, na_last)
        };
        let args = [
            handles::logical_constant(context, na_last)?,
            handles::logical_constant(context, i32::from(decreasing))?,
            handles::logical_constant(context, 0)?,
            handles::logical_constant(context, 1)?,
            source,
        ];
        let Some(order) = attempt(kernel(context, sort::do_radixsort, &args, frame))? else {
            return Ok(None);
        };
        let Some(order) = handles::dense::<Integer>(context, order)? else {
            return Ok(None);
        };
        let positions: Vec<usize> = order
            .as_slice(context)
            .iter()
            .map(|&position| position as usize - 1)
            .collect();
        let sorted = take(context, source, &positions)?;
        if !index_return {
            return Ok(Some(sorted));
        }
        let result = handles::named_list(context, &[("x", sorted), ("ix", order.value())])?;
        return Ok(Some(result.finish().value()));
    }
    if index_return {
        return Ok(None);
    }
    let missing = na_positions(context, x)?;
    let extent = handles::length(context, x);
    let present = without(extent, &missing);
    let rest = if missing.is_empty() {
        x
    } else {
        take(context, x, &present)?
    };
    let decreasing = handles::logical_constant(context, i32::from(decreasing))?;
    if handles::names_attribute(context, x).r_type() != SexpType::Nil {
        let yes = handles::logical_constant(context, 1)?;
        let order = kernel(context, sort::do_order, &[yes, decreasing, rest], frame);
        let Some(order) = attempt(order)? else {
            return Ok(None);
        };
        let Some(order) = handles::dense::<Integer>(context, order)? else {
            return Ok(None);
        };
        let mut positions: Vec<usize> = order
            .as_slice(context)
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
        return take(context, x, &positions).map(Some);
    }
    let Some(sorted) = attempt(kernel(context, sort::do_sort, &[rest, decreasing], frame))? else {
        return Ok(None);
    };
    if missing.is_empty() || na_last == NA_LOGICAL {
        return Ok(Some(sorted));
    }
    let missing = take(context, x, &missing)?;
    if na_last == 0 {
        concatenated(context, missing, sorted)
    } else {
        concatenated(context, sorted, missing)
    }
}

/// Whether `sort.int` takes the shell path for `x` under `method`: `"auto"` for a vector that is
/// neither numeric nor logical.
fn method_is_shell(method: SortMethod, x: Local<'_>) -> bool {
    method == SortMethod::Auto
        && !matches!(
            x.r_type(),
            SexpType::Logical | SexpType::Integer | SexpType::Real
        )
}

/// A vector `sort.int` sorts without dispatch or a step the port leaves to the body: atomic of
/// a sortable type, no object, no attribute but names, and of a length `is.integer(length(x))`
/// accepts.
fn is_sortable_vector(context: &mut Cx<'_>, x: Local<'_>) -> bool {
    matches!(
        x.r_type(),
        SexpType::Logical
            | SexpType::Integer
            | SexpType::Real
            | SexpType::String
            | SexpType::Complex
    ) && !handles::is_object(x)
        && handles::length(context, x) <= i32::MAX as usize
        && handles::has_only_names(context, x)
}

/// The zero-based positions where `is.na(x)` is true, in order.
fn na_positions<'s>(context: &mut Cx<'s>, x: Local<'s>) -> R<Vec<usize>> {
    fn positions_where<T: Atomic>(
        context: &Cx<'_>,
        x: Local<'_>,
        missing: impl Fn(&T::Element) -> bool,
    ) -> Vec<usize> {
        x.standard::<T>().map_or_else(Vec::new, |x| {
            x.as_slice(context)
                .iter()
                .enumerate()
                .filter_map(|(position, value)| missing(value).then_some(position))
                .collect()
        })
    }
    let x = handles::materialize(context, x)?;
    let positions = match x.r_type() {
        SexpType::Logical => positions_where::<Logical>(context, x, |&value| value == NA_LOGICAL),
        SexpType::Integer => positions_where::<Integer>(context, x, |&value| value == NA_INTEGER),
        SexpType::Real => positions_where::<Real>(context, x, |value| value.is_nan()),
        SexpType::Complex => {
            positions_where::<Complex>(context, x, |value| value.r.is_nan() || value.i.is_nan())
        }
        SexpType::String => x.standard::<Str>().map_or_else(Vec::new, |x| {
            x.iter(context)
                .enumerate()
                .filter_map(|(position, text)| handles::is_na(text).then_some(position))
                .collect()
        }),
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
fn take<'s>(context: &mut Cx<'s>, x: Local<'s>, positions: &[usize]) -> R<Local<'s>> {
    let result = crate::subset::select(context, x, positions)?;
    let names = handles::names_attribute(context, x);
    if names.r_type() == SexpType::Nil {
        return Ok(result);
    }
    let selected = crate::subset::select(context, names, positions)?;
    let mut result = match handles::unreferenced(result) {
        Some(result) => result,
        None => handles::shallow_copy(context, result)?,
    };
    handles::set_attribute(
        context,
        &mut result,
        handles::symbol(|symbols| symbols.names),
        selected,
    )?;
    Ok(result.finish())
}

/// The elements of `first` and then those of `second`, two plain vectors of the same atomic
/// type, in a new vector; `None` for a vector without element storage.
fn concatenated<'s>(
    context: &mut Cx<'s>,
    first: Local<'s>,
    second: Local<'s>,
) -> R<Option<Local<'s>>> {
    fn joined<'s, T: Atomic>(
        context: &mut Cx<'s>,
        first: Local<'s>,
        second: Local<'s>,
    ) -> R<Option<Local<'s>>> {
        let (Some(first), Some(second)) = (first.standard::<T>(), second.standard::<T>()) else {
            return Ok(None);
        };
        let result = context.alloc_unfilled::<T>(first.len() + second.len())?;
        let elements = first
            .as_slice(context)
            .iter()
            .chain(second.as_slice(context));
        Ok(Some(result.fill(elements.copied()).finish().value()))
    }
    match first.r_type() {
        SexpType::Logical => joined::<Logical>(context, first, second),
        SexpType::Integer => joined::<Integer>(context, first, second),
        SexpType::Real => joined::<Real>(context, first, second),
        SexpType::Complex => joined::<Complex>(context, first, second),
        SexpType::String => {
            let (Some(first), Some(second)) = (first.standard::<Str>(), second.standard::<Str>())
            else {
                return Ok(None);
            };
            let mut result = context.alloc::<Str>(first.len() + second.len())?;
            for (index, text) in first.iter(context).chain(second.iter(context)).enumerate() {
                result.set(context, index, text);
            }
            Ok(Some(result.finish().value()))
        }
        _ => Ok(None),
    }
}

/// The `method` formal as `match.arg` resolves it, when the call left it out or gave one of the
/// choices in full in a value read without running code; `None` otherwise.
fn sort_method(context: &Cx<'_>, frame: ClosureFrame) -> Option<SortMethod> {
    match formals(context, frame, [handles::symbol(|symbols| symbols.method)])? {
        [Formal::Default(_)] => Some(SortMethod::Auto),
        [Formal::Given(value)] => method_choice(quiet_value(context, value)?),
    }
}

/// The method a string names in full; `None` for anything `match.arg` would complete, reject
/// or take as the whole vector of choices.
fn method_choice(value: Gc<'_>) -> Option<SortMethod> {
    let text = value.standard::<Str>()?;
    if handles::has_attributes(value) || text.len() != 1 || handles::is_na(text.get(0)) {
        return None;
    }
    match text.get(0).bytes() {
        b"auto" => Some(SortMethod::Auto),
        b"shell" => Some(SortMethod::Shell),
        b"quick" => Some(SortMethod::Quick),
        b"radix" => Some(SortMethod::Radix),
        _ => None,
    }
}

/// The formal `symbol` as [`plain_flag_or_na`] reads it, when the body forces it inside a
/// closure it calls: `default` when the call left it out, else its flag when reading it runs no
/// code; `None` otherwise.
fn quiet_flag(
    context: &Cx<'_>,
    frame: ClosureFrame,
    symbol: Gc<'_, Symbol>,
    default: i32,
) -> Option<i32> {
    match formals(context, frame, [symbol])? {
        [Formal::Default(_)] => Some(default),
        [Formal::Given(value)] => plain_flag_or_na(quiet_value(context, value)?),
    }
}

/// The value of a formal or a `...` element when reading it runs no code: a value, a forced
/// promise's, or that of a promise [`eval::settle_without_code`] settles.
fn quiet_value<'c>(context: &'c Cx<'_>, item: Gc<'c>) -> Option<Gc<'c>> {
    let Some(promise) = item.downcast::<Promise>() else {
        return Some(item);
    };
    let result = promise.result();
    if !handles::is_unbound(result) {
        return Some(result);
    }
    eval::settle_without_code(context, promise)
}

/// The elements of a logical vector without attributes, as `as.logical()` leaves it.
fn plain_logicals(value: Gc<'_>) -> Option<&[i32]> {
    let logicals = value.standard::<Logical>()?;
    (!handles::has_attributes(value)).then(|| logicals.as_slice())
}

/// `TRUE` or `FALSE` as a logical vector of length one without attributes.
fn plain_flag(value: Gc<'_>) -> Option<bool> {
    match plain_flag_or_na(value)? {
        NA_LOGICAL => None,
        flag => Some(flag != 0),
    }
}

/// `TRUE`, `FALSE` or `NA` as a logical vector of length one without attributes.
fn plain_flag_or_na(value: Gc<'_>) -> Option<i32> {
    match plain_logicals(value)? {
        [flag] => Some(*flag),
        _ => None,
    }
}
