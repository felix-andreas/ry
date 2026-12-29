//! Native fast paths for hot closures of installed packages, made the way `base_fast_paths.rs`
//! makes them for base: a one-call prologue that runs in front of the closure's body and either
//! finishes the call with exactly the value the R body would return, or changes nothing observable
//! and lets the R body run. Each fast path follows one release of the package, so it is installed
//! only when the loaded function's formals and body hash to the recorded value.
//!
//! `loadNamespace` installs them through `ryPackageFastPaths(package, env)`, which ry's copy of
//! `registerS3methods` calls once the namespace's code is loaded.

use {
    crate::{
        base_fast_paths::{ClosureFrame, argument, decline, finish, install_prologue, kernel},
        builtins::{BuiltinDef, internal},
        envir::{self, frame_of, sys_parent_number},
        eval,
        fast_paths::Definition,
        handles::{self, Args, safe},
        interp,
        unwind::R,
    },
    heap::{
        handle::{
            Chars, Closure, Cx, Environment, Gc, Integer, Language, List, Local, Logical, Owned,
            Pairlist, Promise, Str, Symbol,
        },
        object::{NA_INTEGER, NA_LOGICAL, SexpType},
    },
    smallvec::SmallVec,
};

pub const BUILTINS: &[BuiltinDef] = &[
    internal("ryPackageFastPaths", 2, safe!(do_package_fast_paths)).invisible(),
    internal("ryRunningExpression", 1, safe!(do_running_expression)),
    internal("ryCompilerCompile", 0, safe!(do_compiler_compile)).prologue(),
    internal("ryCompilerCmpfun", 0, safe!(do_compiler_cmpfun)).prologue(),
    internal("ryTraceBack", 0, safe!(do_trace_back)).prologue(),
    internal("ryWithrListCombine", 0, safe!(do_withr_list_combine)).prologue(),
    internal("ryWithrAsEnvvars", 0, safe!(do_withr_as_envvars)).prologue(),
    internal("ryWithrGetEnvvar", 0, safe!(do_withr_get_envvar)).prologue(),
    internal("ryWithrSetEnvvar", 0, safe!(do_withr_set_envvar)).prologue(),
    internal("ryWithrGetOptions", 0, safe!(do_withr_get_options)).prologue(),
    internal("ryWithrSetOptions", 0, safe!(do_withr_set_options)).prologue(),
    internal("ryWithrResetOptions", 0, safe!(do_withr_reset_options)).prologue(),
    internal(
        "ryWithrResetGettextCache",
        0,
        safe!(do_withr_reset_gettext_cache),
    )
    .prologue(),
];

/// The package functions that get a fast path: package, the one release whose code the native
/// version follows, function, the internal the prologue calls, and the
/// [`crate::session::stable_hash`] of that release's formals and body. Any other release hashes
/// differently and keeps its R body; `crates/ry/tests/scenarios/native-package-functions.scenario`
/// fails when the installed release is not the one listed, so an update shows up in the test
/// suite rather than as a silent slowdown. `RY_PRINT_FAST_PATH_HASHES=1` prints the hashes of the
/// loaded functions.
const FAST_PATHS: &[(&str, &str, &str, &str, u64)] = &[
    (
        "compiler",
        "4.6.2",
        "compile",
        "ryCompilerCompile",
        0x9234db8e3ce67b7b,
    ),
    (
        "compiler",
        "4.6.2",
        "cmpfun",
        "ryCompilerCmpfun",
        0xc3f352a43845fbe7,
    ),
    (
        "rlang",
        "1.3.0",
        "trace_back",
        "ryTraceBack",
        0x41ea91d219cd95a7,
    ),
    (
        "withr",
        "3.0.3",
        "list_combine",
        "ryWithrListCombine",
        0x96ded904a19a25c1,
    ),
    (
        "withr",
        "3.0.3",
        "as_envvars",
        "ryWithrAsEnvvars",
        0x40a3abb5a00b5204,
    ),
    (
        "withr",
        "3.0.3",
        "get_envvar",
        "ryWithrGetEnvvar",
        0x885db5dfca63aa94,
    ),
    (
        "withr",
        "3.0.3",
        "set_envvar",
        "ryWithrSetEnvvar",
        0xaa5e7d53355e6593,
    ),
    (
        "withr",
        "3.0.3",
        "get_options",
        "ryWithrGetOptions",
        0xc8cc10869f10f45b,
    ),
    (
        "withr",
        "3.0.3",
        "set_options",
        "ryWithrSetOptions",
        0x84f8ff73c6a4bff0,
    ),
    (
        "withr",
        "3.0.3",
        "reset_options",
        "ryWithrResetOptions",
        0xf18c31a44631e557,
    ),
    (
        "withr",
        "3.0.3",
        "reset_gettext_cache",
        "ryWithrResetGettextCache",
        0xb1b537bb7c8f99b7,
    ),
];

/// `ryPackageFastPaths(package, env)`: installs the fast paths of `package` into its namespace.
fn do_package_fast_paths<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let Some(package) = handles::first_string(context, args.value(0))
        .and_then(|package| FAST_PATHS.iter().find(|entry| entry.0 == package))
        .map(|entry| entry.0)
    else {
        return Ok(handles::null());
    };
    let Some(namespace) = args.value(1).downcast::<Environment>() else {
        return Ok(handles::null());
    };
    for &(owner, _release, name, internal_name, expected) in FAST_PATHS {
        if owner != package {
            continue;
        }
        let symbol = handles::install_bytes(context, name.as_bytes())?;
        let Some(function) = eval::frame_content(context, namespace, symbol)? else {
            continue;
        };
        let function = handles::force(context, function)?;
        let definition = Definition::of(context, function);
        install_prologue(context, definition, name, internal_name, expected)?;
    }
    Ok(handles::null())
}

/// `ryRunningExpression(function)`: the expression that `function` runs in place of its body, or
/// `NULL` for one that runs its body. A function's body never shows a fast path, so this is how
/// a test sees that one is installed.
fn do_running_expression<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let running =
        Definition::of(context, args.value(0)).and_then(|definition| definition.running(context));
    Ok(running.unwrap_or(handles::null()))
}

/// compiler's `compile(e, env = .GlobalEnv, options = NULL, srcref = NULL)`: `e` itself. ry
/// keeps only the source expression of GNU R byte code (`mkCode`), which the code buffer holds as
/// its first constant, so the R-level compiler would run in full to return `e`. The arguments are
/// forced in the R body's order (`env`, `options`, `e`, then `srcref`), and it declines when `env` is
/// not an environment or `options` or `srcref` is set, because then the R body raises an error
/// or prints the compiler's notes.
fn do_compiler_compile<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let frame = args.closure_frame();
    let env_symbol = handles::install_bytes(context, b"env")?;
    let environment = argument(context, frame, env_symbol)?;
    if environment.is_none_or(|environment| environment.r_type() != SexpType::Environment)
        || compiler_options_set(context, frame)?
    {
        return decline();
    }
    let expression_symbol = handles::install_bytes(context, b"e")?;
    let Some(expression) = argument(context, frame, expression_symbol)? else {
        return decline();
    };
    let srcref_symbol = handles::symbol(|symbols| symbols.srcref);
    if argument(context, frame, srcref_symbol)?
        .is_some_and(|srcref| srcref.r_type() != SexpType::Nil)
    {
        return decline();
    }
    finish(context, frame, expression, true)
}

/// compiler's `cmpfun(f, options = NULL)`: a builtin or special unchanged, and a closure as a new
/// closure over the same formals, body and environment, compiled through ry's own compiler and
/// carrying `f`'s attributes, as the R body's `bcClose` call makes it. A body that may call
/// `browser()` leaves `f` as it is, as `mayCallBrowser` does in the R body. Anything else, and
/// a call with `options` set, keeps the R body, which raises its error or prints its notes.
fn do_compiler_cmpfun<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let frame = args.closure_frame();
    let Some(function) = argument(context, frame, handles::symbol(|symbols| symbols.f))? else {
        return decline();
    };
    if compiler_options_set(context, frame)? {
        return decline();
    }
    match function.r_type() {
        SexpType::Builtin | SexpType::Special => finish(context, frame, function, true),
        SexpType::Closure => {
            let Some(closure) = function.downcast::<Closure>() else {
                return decline();
            };
            let closure = closure.read(context);
            let Some(body) = handles::closure_source(closure) else {
                return decline();
            };
            let (formals, body, environment) = (
                context.root(closure.formals()),
                context.root(body),
                context.root(closure.environment()),
            );
            if handles::may_call_browser(context, body, environment) {
                return finish(context, frame, function, true);
            }
            let mut compiled = handles::close_compiled(context, formals, body, environment)?;
            handles::copy_most_attributes(context, function, &mut compiled, true)?;
            finish(context, frame, compiled.finish(), true)
        }
        _ => decline(),
    }
}

/// Whether the compiler call's `options` argument is anything but `NULL`. Options such as
/// `suppressAll = FALSE` make GNU R's compiler print notes about the code.
fn compiler_options_set(context: &mut Cx<'_>, frame: ClosureFrame) -> R<bool> {
    let options_symbol = handles::install_bytes(context, b"options")?;
    Ok(argument(context, frame, options_symbol)?
        .is_some_and(|options| options.r_type() != SexpType::Nil))
}

/// rlang 1.3.0's `trace_back(top = NULL, bottom = NULL)`: the backtrace of the calls that led to
/// the caller, as an `rlang_trace` data frame with the columns `call`, `parent`, `visible`,
/// `namespace` and `scope`. testthat records one for every error and warning an expectation
/// catches, and the R body spends most of its time in the closures that classify each frame
/// (`call_trace_context`) and in the data frame slicing that trims frames above the test.
///
/// It declines when one of rlang's debugging options is set, when `bottom` is not `NULL` or a
/// frame on the stack, or when a frame's call is one the R body treats specially (a quosure, a
/// call whose function is an unforced promise, or one the R body would fail on), so that the R
/// body runs and does what it does.
fn do_trace_back<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let environment = args.environment(context)?;
    let Some(namespace) = environment.read(context).enclosure() else {
        return decline();
    };
    let namespace = context.root(namespace);
    if envir::option_named(context, "rlang:::visible_bottom").r_type() != SexpType::Nil {
        return decline();
    }
    let frame = args.closure_frame();
    let Some(own) = frame_of(environment.raw()) else {
        return decline();
    };
    let depth = own + 1;
    let caller = sys_parent_number(1, Some(own)).max(0) as usize;
    let Some(bottom) = argument(context, frame, handles::symbol(|symbols| symbols.bottom))? else {
        return decline();
    };
    let count = if bottom.r_type() == SexpType::Nil {
        caller
    } else if bottom.r_type() == SexpType::Environment {
        match interp().frames[..depth]
            .iter()
            .position(|entry| entry.owns(bottom.raw()))
        {
            Some(index) => index + 1,
            None if bottom.is(handles::global_environment()) => 0,
            None => return decline(),
        }
    } else {
        return decline();
    };
    if envir::option_named(context, "rlang:::error_frame").r_type() != SexpType::Nil {
        return decline();
    }
    for index in 0..count {
        let call = interp().frames[index].call.get(context);
        let unforced = handles::cell_fields(call)
            .and_then(|(head, _, _)| head.downcast::<Promise>())
            .is_some_and(|promise| handles::is_unbound(promise.result()));
        if unforced {
            return decline();
        }
    }

    let mut calls = Vec::with_capacity(count);
    let mut contexts = Vec::with_capacity(count);
    for index in 0..count {
        let function = context.root(interp().frames[index].function.get(context));
        let copy = envir::call_with_srcref(context, index)?;
        if handles::is_object(copy) {
            return decline();
        }
        let Some(copy) = copy.downcast::<Language>() else {
            return decline();
        };
        let head = copy.read(context).head();
        if let Some(promise) = head.downcast::<Promise>() {
            let value = context.root(promise.result());
            handles::set_call_head(context, copy, value);
        }
        let Some(zapped) = zap_call(context, copy.value(), namespace, true)? else {
            return decline();
        };
        let Some(trace) = trace_context(context, zapped, function)? else {
            return decline();
        };
        calls.push(zapped);
        contexts.push(trace);
    }

    let top = match argument(context, frame, handles::symbol(|symbols| symbols.top))? {
        Some(value) if value.r_type() != SexpType::Nil => value,
        _ => handles::option(context, "rlang_trace_top_env"),
    };
    if top.r_type() == SexpType::Nil {
        let knitting = handles::option(context, "knitr.in.progress");
        if is_true(context, knitting)? {
            return decline();
        }
    }
    let start = if top.r_type() == SexpType::Nil {
        0
    } else {
        interp().frames[..count]
            .iter()
            .rposition(|entry| entry.owns(top.raw()))
            .map_or(0, |index| index + 1)
    };

    let kept = count - start;
    let visible_through = caller.min(count);
    let mut call_column = context.alloc::<List>(kept)?;
    for (position, &call) in calls[start..].iter().enumerate() {
        call_column.set(context, position, call);
    }
    let parents = (start..count).map(|index| {
        let parent = sys_parent_number((depth - index) as i64, Some(own));
        let parent = if parent == index as i64 + 1 {
            0
        } else {
            parent
        };
        if parent > start as i64 {
            (parent - start as i64) as i32
        } else {
            0
        }
    });
    let parent_column = context.alloc_unfilled::<Integer>(kept)?.fill(parents);
    let visible = (start..count).map(|index| i32::from(index < visible_through));
    let visible_column = context.alloc_unfilled::<Logical>(kept)?.fill(visible);
    // `do.call(c, ...)` over the per-frame values gives a logical column when every one is `NA`,
    // and trimming keeps the column's type. Without frames the columns are `character(0)`.
    let any_namespace = contexts.iter().any(|context| context.namespace.is_some());
    let any_scope = contexts.iter().any(|context| context.scope.is_some());
    let namespaces = contexts[start..].iter().map(|context| context.namespace);
    let namespace_column = text_column(context, namespaces, kept, any_namespace || count == 0)?;
    let scopes = contexts[start..]
        .iter()
        .map(|context| context.scope.map(|scope| Text::Static(scope.text())));
    let scope_column = text_column(context, scopes, kept, any_scope || count == 0)?;

    let mut trace = handles::named_list(
        context,
        &[
            ("call", call_column.finish().value()),
            ("parent", parent_column.finish().value()),
            ("visible", visible_column.finish().value()),
            ("namespace", namespace_column),
            ("scope", scope_column),
        ],
    )?;
    let row_names: &[i32] = if kept == 0 {
        &[]
    } else {
        &[NA_INTEGER, -(kept as i32)]
    };
    let row_names = context
        .alloc_unfilled::<Integer>(row_names.len())?
        .fill(row_names.iter().copied())
        .finish();
    handles::set_attribute(
        context,
        &mut trace,
        handles::symbol(|symbols| symbols.row_names),
        row_names.value(),
    )?;
    let version = handles::integer(context, 2)?;
    handles::set_attribute(
        context,
        &mut trace,
        handles::symbol(|symbols| symbols.version),
        version,
    )?;
    let class = handles::text_vector(context, &["rlang_trace", "rlib_trace", "tbl", "data.frame"])?;
    handles::set_attribute(
        context,
        &mut trace,
        handles::symbol(|symbols| symbols.class),
        class.value(),
    )?;
    finish(context, frame, trace.finish().value(), true)
}

/// A frame's entry in the `namespace` and `scope` columns; `None` is `NA`.
#[derive(Clone, Copy)]
struct TraceContext<'s> {
    namespace: Option<Text<'s>>,
    scope: Option<Scope>,
}

/// The text of a column entry: a string of the stack, or one the fast path spells.
#[derive(Clone, Copy)]
enum Text<'s> {
    Chars(Local<'s, Chars>),
    Static(&'static str),
}

#[derive(Clone, Copy)]
enum Scope {
    Global,
    Exported,
    Internal,
    Local,
}

impl Scope {
    fn text(self) -> &'static str {
        match self {
            Scope::Global => "global",
            Scope::Exported => "::",
            Scope::Internal => ":::",
            Scope::Local => "local",
        }
    }
}

fn no_context<'s>() -> TraceContext<'s> {
    TraceContext {
        namespace: None,
        scope: None,
    }
}

/// The `namespace` or `scope` column: a character vector of `texts`, or, when `as_text` is
/// false, a logical one of `NA`.
fn text_column<'s, 't>(
    context: &mut Cx<'s>,
    texts: impl Iterator<Item = Option<Text<'t>>>,
    count: usize,
    as_text: bool,
) -> R<Local<'s>> {
    if !as_text {
        let column = context.alloc_unfilled::<Logical>(count)?;
        return Ok(column
            .fill(std::iter::repeat_n(NA_LOGICAL, count))
            .finish()
            .value());
    }
    let mut column = context.alloc::<Str>(count)?;
    for (position, text) in texts.enumerate() {
        match text {
            None => column.set(context, position, handles::na()),
            Some(Text::Chars(chars)) => column.set(context, position, chars),
            Some(Text::Static(text)) => handles::set_text(context, &mut column, position, text)?,
        }
    }
    Ok(column.finish().value())
}

/// rlang's `call_trace_context(call, fn)` for the call of a frame whose function is `function`;
/// `None` when the R body would raise an error.
fn trace_context<'s>(
    context: &mut Cx<'s>,
    call: Local<'s>,
    function: Local<'s>,
) -> R<Option<TraceContext<'s>>> {
    match fine_type(call.read(context)) {
        FineType::Call => {}
        FineType::Other => return Ok(Some(no_context())),
        FineType::Unknown => return Ok(None),
    }
    let Some((head, _, _)) = handles::cell_fields(call.read(context)) else {
        return Ok(None);
    };
    if let Some(operator) = head
        .downcast::<Language>()
        .filter(|&operator| is_namespace_operator(operator))
    {
        let scope = if operator
            .head()
            .is(handles::symbol(|symbols| symbols.double_colon))
        {
            Scope::Exported
        } else {
            Scope::Internal
        };
        let Some((first, _, _)) = handles::cell_fields(operator.rest()) else {
            return Ok(None);
        };
        let first = context.root(first);
        let Some(namespace) = string_of(context, first)? else {
            return Ok(None);
        };
        return Ok(Some(TraceContext {
            namespace: Some(Text::Chars(namespace)),
            scope: Some(scope),
        }));
    }
    let name = match head.downcast::<Symbol>() {
        Some(name) => context.root(name),
        None if matches!(
            head.r_type(),
            SexpType::Language | SexpType::Closure | SexpType::Builtin | SexpType::Special
        ) =>
        {
            return Ok(Some(no_context()));
        }
        None => return Ok(None),
    };
    let environment = match function.downcast::<Closure>() {
        Some(function) => context.root(function.read(context).environment()),
        None => handles::base_namespace(),
    };
    if environment.is(handles::global_environment()) {
        return Ok(Some(TraceContext {
            namespace: None,
            scope: Some(Scope::Global),
        }));
    }
    let target = handles::option(context, "topLevelEnvironment");
    let Some(top) = envir::top_environment(context, environment, target)? else {
        return Ok(Some(no_context()));
    };
    if !envir::is_namespace_environment(context, top.read(context).value()) {
        return Ok(Some(no_context()));
    }
    let Some(namespace) = namespace_name(context, top)? else {
        return Ok(None);
    };
    let scope = if is_exported(context, top, name)? {
        Scope::Exported
    } else if eval::frame_content(context, top, name)?.is_some() {
        Scope::Internal
    } else {
        Scope::Local
    };
    Ok(Some(TraceContext {
        namespace: Some(namespace),
        scope: Some(scope),
    }))
}

/// Whether `call` is a call to `::` or `:::`.
fn is_namespace_operator(call: Gc<'_, Language>) -> bool {
    call.head()
        .downcast::<Symbol>()
        .is_some_and(|head| matches!(head.name().bytes(), b"::" | b":::"))
}

/// rlang's `is_true(x)`: `identical(x, TRUE)`.
fn is_true<'s>(context: &mut Cx<'s>, value: Local<'s>) -> R<bool> {
    if handles::has_attributes(value) {
        return Ok(false);
    }
    Ok(handles::dense::<Logical>(context, value)?
        .is_some_and(|value| value.as_slice(context) == [1]))
}

/// rlang's `as_string()` of a symbol or a single non-`NA` string.
fn string_of<'s>(context: &mut Cx<'s>, value: Local<'s>) -> R<Option<Local<'s, Chars>>> {
    if let Some(symbol) = value.downcast::<Symbol>() {
        return Ok(Some(context.root(symbol.read(context).name())));
    }
    if handles::has_attributes(value) {
        return Ok(None);
    }
    let Some(text) = handles::dense::<Str>(context, value)? else {
        return Ok(None);
    };
    if text.len() != 1 || handles::is_na(text.get(context, 0)) {
        return Ok(None);
    }
    Ok(Some(context.root(text.get(context, 0))))
}

/// `unname(getNamespaceName(top))`.
fn namespace_name<'s>(context: &mut Cx<'s>, top: Local<'s, Environment>) -> R<Option<Text<'s>>> {
    if top.is(handles::base_namespace()) {
        return Ok(Some(Text::Static("base")));
    }
    let Some(info) = namespace_info(context, top)? else {
        return Ok(None);
    };
    let spec_symbol = handles::symbol(|symbols| symbols.spec);
    let Some(spec) = eval::frame_content(context, info, spec_symbol)? else {
        return Ok(None);
    };
    let spec = handles::force(context, spec)?;
    let Some(spec) = handles::dense::<Str>(context, spec)? else {
        return Ok(None);
    };
    if spec.is_empty() {
        return Ok(None);
    }
    Ok(Some(Text::Chars(context.root(spec.get(context, 0)))))
}

/// The information environment `.__NAMESPACE__.` of the namespace `namespace`, forced.
fn namespace_info<'s>(
    context: &mut Cx<'s>,
    namespace: Local<'s, Environment>,
) -> R<Option<Local<'s, Environment>>> {
    let info_symbol = handles::symbol(|symbols| symbols.dot_namespace);
    let Some(binding) = handles::frame_binding(context, namespace, info_symbol) else {
        return Ok(None);
    };
    let info = context.root(binding.content());
    Ok(handles::force(context, info)?.downcast::<Environment>())
}

/// rlang's `ns_exports_has(ns, name)`.
fn is_exported<'s>(
    context: &mut Cx<'s>,
    namespace: Local<'s, Environment>,
    name: Local<'s, Symbol>,
) -> R<bool> {
    let exports = if namespace.is(handles::base_namespace()) {
        handles::base_environment().value()
    } else {
        let Some(info) = namespace_info(context, namespace)? else {
            return Ok(false);
        };
        let exports_symbol = handles::symbol(|symbols| symbols.exports);
        let Some(exports) = eval::frame_content(context, info, exports_symbol)? else {
            return Ok(false);
        };
        handles::force(context, exports)?
    };
    let Some(exports) = exports.downcast::<Environment>() else {
        return Ok(false);
    };
    Ok(eval::frame_content(context, exports, name)?.is_some())
}

enum FineType {
    /// `call_print_fine_type()` is `"call"`.
    Call,
    /// An operator form: the R body gives the frame no context.
    Other,
    /// An operator `call_print_fine_type()` has no entry for, where the R body fails.
    Unknown,
}

/// Whether rlang's `call_print_fine_type(call)` is `"call"`, following `r_which_operator()` in
/// rlang's `parse.c` and the switch in `call.R`.
fn fine_type(call: Gc<'_>) -> FineType {
    let Some((head, _, mut cell)) = handles::cell_fields(call) else {
        return FineType::Call;
    };
    let Some(head) = head.downcast::<Symbol>() else {
        return FineType::Call;
    };
    let name = head.name().bytes();
    let mut arguments = 0;
    while let Some((_, _, rest)) = handles::cell_fields(cell) {
        arguments += 1;
        cell = rest;
    }
    let unary = arguments < 2;
    // Operators that print in infix form with exactly two arguments and as a call otherwise.
    let binary = || {
        if arguments == 2 {
            FineType::Other
        } else {
            FineType::Call
        }
    };
    match name {
        b"break" | b"next" => FineType::Unknown,
        b"for" | b"function" | b"if" | b"repeat" | b"while" => FineType::Other,
        b"?" | b"~" | b"+" | b"-" => {
            if unary {
                FineType::Other
            } else {
                binary()
            }
        }
        b"<-" | b"<<-" | b"=" | b"::" | b":::" | b"$" | b"@" => FineType::Other,
        b"!" | b"!!" | b"!!!" => FineType::Other,
        b"(" | b"{" | b"[" | b"[[" => FineType::Other,
        b"<" | b"<=" | b">" | b">=" | b"==" | b"!=" | b":" | b":=" | b"|" | b"||" | b"&"
        | b"&&" | b"*" | b"/" | b"^" | b"%%" => binary(),
        _ if name.len() >= 3 && name[0] == b'%' && name[name.len() - 1] == b'%' => binary(),
        _ => FineType::Call,
    }
}

/// rlang's `call_zap_inline()` on a frame's call: every argument that is not a symbol, a call, or
/// a scalar literal without attributes becomes the symbol `call_type_sum()` names, such as
/// `<fn>` or `<df[,3]>`, recursively through nested calls and `function` expressions, whose
/// srcref is dropped. Nested calls and pairlists are copied first, as `r_call_clone()` does, so
/// the frame's own call is left as it was. `fresh` says `call` is already a copy. `None` stands
/// for a `function` expression without the srcref slot, which rlang's C code fails on.
fn zap_call<'s>(
    context: &mut Cx<'s>,
    call: Local<'s>,
    namespace: Local<'s, Environment>,
    fresh: bool,
) -> R<Option<Local<'s>>> {
    let call = if fresh {
        call
    } else {
        handles::shallow_copy(context, call)?.finish()
    };
    let (head, formals_cell) = match handles::cell_fields(call.read(context)) {
        Some((head, _, rest)) => (head, rest),
        None => return Ok(None),
    };
    if !head.is(handles::symbol(|symbols| symbols.function)) {
        return Ok(zap_cells(context, call, namespace)?.then_some(call));
    }
    let Some((formals, _, body_cell)) = handles::cell_fields(formals_cell) else {
        return Ok(None);
    };
    let (formals_cell, formals, body_cell) = (
        context.root(formals_cell),
        context.root(formals),
        context.root(body_cell),
    );
    if formals.r_type() == SexpType::Pairlist {
        let copy = handles::shallow_copy(context, formals)?.finish();
        set_cell_head(context, formals_cell, copy);
        if !zap_cells(context, copy, namespace)? {
            return Ok(None);
        }
    }
    let Some((body, _, srcref_cell)) = handles::cell_fields(body_cell.read(context)) else {
        return Ok(None);
    };
    let (body, srcref_cell) = (context.root(body), context.root(srcref_cell));
    let Some(body) = zap_one(context, body, namespace)? else {
        return Ok(None);
    };
    set_cell_head(context, body_cell, body);
    if handles::cell_fields(srcref_cell.read(context)).is_none() {
        return Ok(None);
    }
    set_cell_head(context, srcref_cell, handles::null());
    Ok(Some(call))
}

fn zap_cells<'s>(
    context: &mut Cx<'s>,
    mut cell: Local<'s>,
    namespace: Local<'s, Environment>,
) -> R<bool> {
    while matches!(cell.r_type(), SexpType::Pairlist | SexpType::Language) {
        let Some((value, _, rest)) = handles::cell_fields(cell.read(context)) else {
            break;
        };
        let (value, rest) = (context.root(value), context.root(rest));
        let Some(value) = zap_one(context, value, namespace)? else {
            return Ok(false);
        };
        set_cell_head(context, cell, value);
        cell = rest;
    }
    Ok(true)
}

fn zap_one<'s>(
    context: &mut Cx<'s>,
    value: Local<'s>,
    namespace: Local<'s, Environment>,
) -> R<Option<Local<'s>>> {
    match value.r_type() {
        SexpType::Language => zap_call(context, value, namespace, false),
        SexpType::Nil | SexpType::Symbol => Ok(Some(value)),
        SexpType::Logical
        | SexpType::Integer
        | SexpType::Real
        | SexpType::String
        | SexpType::Complex
            if !handles::has_attributes(value) && handles::length(context, value) == 1 =>
        {
            Ok(Some(value))
        }
        _ => type_sum(context, value, namespace).map(Some),
    }
}

/// Stores `value` as the head of the pairlist or call cell `cell`.
fn set_cell_head(context: &mut Cx<'_>, cell: Local<'_>, value: Local<'_>) {
    if let Some(call) = cell.downcast::<Language>() {
        handles::set_call_head(context, call, value);
    } else if let Some(list) = cell.downcast::<Pairlist>() {
        handles::set_head(context, list, value);
    }
}

/// `call_type_sum(x)` evaluated in rlang's namespace, as rlang's C code does.
fn type_sum<'s>(
    context: &mut Cx<'s>,
    value: Local<'s>,
    namespace: Local<'s, Environment>,
) -> R<Local<'s>> {
    let environment = handles::new_environment(context, namespace)?;
    let x = handles::permanent_symbol(|symbols| symbols.x);
    handles::define_binding(context, environment, x, value)?;
    let function = handles::install_bytes(context, b"call_type_sum")?;
    let function = handles::interned_symbol(function);
    let arguments = handles::cons(context, handles::null(), x.value(), handles::null())?;
    let call = handles::language(context, function.value(), arguments)?;
    handles::evaluate(context, call.value(), environment)
}

// withr 3.0.3 runs every `local_envvar()`, `local_options()` and `local_language()` through the
// small helpers below, and testthat calls those for every test. `withr::defer()` itself, and the
// `local_*()` functions that call it, keep their R bodies, so each deferred restore registers
// through the usual exit handlers.

/// withr's `list_combine(rhs, lhs)` of two plain lists: `rhs[nme] <- lhs[nme]` for each name of
/// `lhs`, which replaces the first element of `rhs` with that name by the first element of `lhs`
/// with it, or appends it.
fn do_withr_list_combine<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let frame = args.closure_frame();
    let rhs = argument(context, frame, handles::symbol(|symbols| symbols.rhs))?;
    let lhs = argument(context, frame, handles::symbol(|symbols| symbols.lhs))?;
    let (Some(rhs), Some(lhs)) = (rhs, lhs) else {
        return decline();
    };
    if !is_plain_list(context, rhs) || !is_plain_list(context, lhs) {
        return decline();
    }
    let lhs_names = handles::names_attribute(context, lhs);
    if lhs_names.r_type() == SexpType::Nil {
        return finish(context, frame, rhs, true);
    }
    let rhs_names = handles::names_attribute(context, rhs);
    let rhs_names = if rhs_names.r_type() == SexpType::Nil {
        None
    } else {
        match handles::dense::<Str>(context, rhs_names)? {
            Some(names) => Some(names),
            None => return decline(),
        }
    };
    let (Some(lhs_names), Some(rhs_values), Some(lhs_values)) = (
        handles::dense::<Str>(context, lhs_names)?,
        handles::dense::<List>(context, rhs)?,
        handles::dense::<List>(context, lhs)?,
    ) else {
        return decline();
    };
    let named = |names: Local<'s, Str>| names.iter(context).all(|name| !handles::is_na(name));
    if rhs_names.is_some_and(|names| !named(names)) || !named(lhs_names) {
        return decline();
    }
    // Each entry is the position of its name and of its value: in `rhs` until `lhs` gives the
    // value, and a name `None` is the blank name of an unnamed `rhs`.
    let mut entries: Vec<(Option<(Side, usize)>, (Side, usize))> = (0..rhs_values.len())
        .map(|index| {
            let name = rhs_names.map(|_| (Side::Rhs, index));
            (name, (Side::Rhs, index))
        })
        .collect();
    let name_of = |name: Option<(Side, usize)>| -> &[u8] {
        match name {
            None => b"",
            Some((Side::Rhs, index)) => {
                rhs_names.map_or(&[], |names| names.get(context, index).bytes())
            }
            Some((Side::Lhs, index)) => lhs_names.get(context, index).bytes(),
        }
    };
    for index in 0..lhs_names.len() {
        let name = lhs_names.get(context, index).bytes();
        if name.is_empty() {
            return decline();
        }
        let Some(first) =
            (0..lhs_values.len()).find(|&other| lhs_names.get(context, other).bytes() == name)
        else {
            return decline();
        };
        match entries
            .iter_mut()
            .find(|(existing, _)| name_of(*existing) == name)
        {
            Some(entry) => entry.1 = (Side::Lhs, first),
            None => entries.push((Some((Side::Lhs, index)), (Side::Lhs, first))),
        }
    }
    let mut result = context.alloc::<List>(entries.len())?;
    let mut names = context.alloc::<Str>(entries.len())?;
    for (position, &(name, (side, index))) in entries.iter().enumerate() {
        let value = match side {
            Side::Rhs => rhs_values.get(context, index),
            Side::Lhs => lhs_values.get(context, index),
        };
        result.set(context, position, value);
        let name = match name {
            None => handles::blank(),
            Some((Side::Rhs, index)) => match rhs_names {
                Some(rhs_names) => rhs_names.get(context, index),
                None => handles::blank(),
            },
            Some((Side::Lhs, index)) => lhs_names.get(context, index),
        };
        names.set(context, position, name);
    }
    let mut result = result.owned();
    handles::set_attribute(
        context,
        &mut result,
        handles::symbol(|symbols| symbols.names),
        names.finish().value(),
    )?;
    finish(context, frame, result.finish().value(), true)
}

/// Which argument of `list_combine` an entry of the result comes from.
#[derive(Clone, Copy)]
enum Side {
    Rhs,
    Lhs,
}

/// withr's `as_envvars(envs)` of a named character vector or plain list: `NULL` elements become
/// `NA` and, of elements with the same name, only the last is kept.
fn do_withr_as_envvars<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let frame = args.closure_frame();
    let Some(envs) = argument(context, frame, handles::symbol(|symbols| symbols.envs))? else {
        return decline();
    };
    match envvars(context, envs)? {
        Some(envs) => finish(context, frame, envs, true),
        None => decline(),
    }
}

/// withr's `get_envvar(envs, action)`: the current values of the variables `envs` names, `NA`
/// for those unset, named by the variables.
fn do_withr_get_envvar<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let frame = args.closure_frame();
    let Some(envs) = argument(context, frame, handles::symbol(|symbols| symbols.envs))? else {
        return decline();
    };
    // `Sys.getenv(NULL)` lists the whole environment instead.
    if handles::length(context, envs) == 0 {
        return decline();
    }
    let Some(envs) = envvars(context, envs)? else {
        return decline();
    };
    let names = handles::names_attribute(context, envs);
    let old = current_envvars(context, names, frame)?;
    finish(context, frame, old, true)
}

/// withr's `set_envvar(envs, action = "replace")`: sets each variable `envs` gives a string and
/// unsets each it gives `NA`, returning the old values invisibly as `get_envvar()` does. The
/// prefix and suffix actions, and values other than single strings, keep the R body.
fn do_withr_set_envvar<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let frame = args.closure_frame();
    let Some(envs) = argument(context, frame, handles::symbol(|symbols| symbols.envs))? else {
        return decline();
    };
    let Some(envs) = envvars(context, envs)? else {
        return decline();
    };
    let Some(action) = argument(context, frame, handles::symbol(|symbols| symbols.action))? else {
        return decline();
    };
    if handles::has_attributes(action) {
        return decline();
    }
    let replace = handles::dense::<Str>(context, action)?
        .is_some_and(|action| action.len() == 1 && action.get(context, 0).bytes() == b"replace");
    if !replace {
        return decline();
    }
    let count = handles::length(context, envs);
    if count == 0 {
        return finish(context, frame, handles::null(), true);
    }
    let names = handles::names_attribute(context, envs);
    let Some(name_texts) = handles::dense::<Str>(context, names)? else {
        return decline();
    };
    // `is.na()` of each element decides between setting and unsetting; an entry is the
    // position of its name and the value to set.
    let mut set: SmallVec<[(usize, Local<'s, Chars>); 8]> = SmallVec::new();
    let mut unset: SmallVec<[usize; 8]> = SmallVec::new();
    let texts = handles::dense::<Str>(context, envs)?;
    let elements = handles::dense::<List>(context, envs)?;
    for index in 0..count {
        let value = match (texts, elements) {
            (Some(texts), _) => Some(context.root(texts.get(context, index))),
            (None, Some(elements)) => {
                let element = context.root(elements.get(context, index));
                match envvar_value(context, element)? {
                    Some(value) => value,
                    None => return decline(),
                }
            }
            (None, None) => return decline(),
        };
        match value {
            Some(value) if !handles::is_na(value.read(context)) => set.push((index, value)),
            _ => unset.push(index),
        }
    }
    let old = current_envvars(context, names, frame)?;
    if !set.is_empty() {
        let mut set_names = context.alloc::<Str>(set.len())?;
        let mut set_values = context.alloc::<Str>(set.len())?;
        for (position, &(index, value)) in set.iter().enumerate() {
            set_names.set(context, position, name_texts.get(context, index));
            set_values.set(context, position, value);
        }
        let arguments = [set_names.finish().value(), set_values.finish().value()];
        kernel(context, crate::system::do_sys_setenv, &arguments, frame)?;
    }
    if !unset.is_empty() {
        let mut unset_names = context.alloc::<Str>(unset.len())?;
        for (position, &index) in unset.iter().enumerate() {
            unset_names.set(context, position, name_texts.get(context, index));
        }
        let arguments = [unset_names.finish().value()];
        kernel(context, crate::system::do_sys_unsetenv, &arguments, frame)?;
    }
    finish(context, frame, old, false)
}

/// The value `set_envvar()` sets for a list element: `Some(Some(string))` for a single string,
/// `Some(None)` for a single `NA`, and `None` for anything else, which keeps the R body.
fn envvar_value<'s>(
    context: &mut Cx<'s>,
    element: Local<'s>,
) -> R<Option<Option<Local<'s, Chars>>>> {
    if handles::length(context, element) != 1 {
        return Ok(None);
    }
    let missing = match element.r_type() {
        SexpType::String if !handles::has_attributes(element) => {
            let Some(text) = handles::dense::<Str>(context, element)? else {
                return Ok(None);
            };
            return Ok(Some(Some(context.root(text.get(context, 0)))));
        }
        SexpType::Logical => handles::int_element(context, element, 0)? == NA_LOGICAL,
        SexpType::Integer => handles::int_element(context, element, 0)? == NA_INTEGER,
        SexpType::Real => handles::real_element(context, element, 0)?.is_nan(),
        _ => false,
    };
    Ok(missing.then_some(None))
}

/// withr's `get_options(new_options)`: `options()` of the names of `new_options`, which gives the
/// current value of each.
fn do_withr_get_options<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let frame = args.closure_frame();
    let new_options_symbol = handles::symbol(|symbols| symbols.new_options);
    let Some(new_options) = argument(context, frame, new_options_symbol)? else {
        return decline();
    };
    let vector = matches!(
        new_options.r_type(),
        SexpType::List
            | SexpType::Logical
            | SexpType::Integer
            | SexpType::Real
            | SexpType::Complex
            | SexpType::String
            | SexpType::Raw
    );
    if !vector || handles::is_object(new_options) {
        return decline();
    }
    // Without names, `options()` lists every option instead.
    let names = handles::names_of(context, new_options)?;
    let Some(names) = handles::dense::<Str>(context, names)? else {
        return decline();
    };
    if names.is_empty() {
        return decline();
    }
    // `do.call(options, as.list(names))` passes each name as its own argument; one character
    // vector would make `options()` read only its first name.
    let mut arguments = Vec::with_capacity(names.len());
    for index in 0..names.len() {
        let mut name = context.alloc::<Str>(1)?;
        name.set(context, 0, names.get(context, index));
        arguments.push(name.finish().value());
    }
    let old = kernel(context, envir::OPTIONS, &arguments, frame)?;
    finish(context, frame, old, interp().visible)
}

/// withr's `set_options(new_options)` of a plain list whose elements are all named and set
/// without a condition: `options()` with each element as a named argument.
fn do_withr_set_options<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let frame = args.closure_frame();
    let new_options_symbol = handles::symbol(|symbols| symbols.new_options);
    let Some(new_options) = argument(context, frame, new_options_symbol)? else {
        return decline();
    };
    if !settable_options(context, new_options)? || handles::length(context, new_options) == 0 {
        return decline();
    }
    let old = kernel(context, envir::OPTIONS, &[new_options], frame)?;
    finish(context, frame, old, interp().visible)
}

/// withr's `reset_options(old_options)`, which is `options(old_options)`, for the same lists
/// `set_options()` takes natively.
fn do_withr_reset_options<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let frame = args.closure_frame();
    let old_options_symbol = handles::symbol(|symbols| symbols.old_options);
    let Some(old_options) = argument(context, frame, old_options_symbol)? else {
        return decline();
    };
    if !settable_options(context, old_options)? {
        return decline();
    }
    let old = kernel(context, envir::OPTIONS, &[old_options], frame)?;
    finish(context, frame, old, interp().visible)
}

/// withr's `reset_gettext_cache()`, which is `bindtextdomain("reset", local_tempdir())`: binding
/// a domain flushes GNU R's cache of translations. The R body creates a fresh directory under the
/// session's temporary directory and removes it again before it returns, so no R code can see it;
/// binding the domain to the fresh path without creating the directory gives the same result.
/// When the session's temporary directory is missing, the R body's `dir.create(recursive =
/// TRUE)` would create it again, so the R body runs.
fn do_withr_reset_gettext_cache<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let frame = args.closure_frame();
    let Ok(temp) = crate::system::session_temp_dir() else {
        return decline();
    };
    if !std::path::Path::new(temp).is_dir() {
        return decline();
    }
    let pattern = handles::text_vector(context, &["file"])?.value();
    let directory = handles::text_vector(context, &[temp])?.value();
    let extension = handles::text_vector(context, &[""])?.value();
    let path = kernel(
        context,
        crate::system::do_tempfile,
        &[pattern, directory, extension],
        frame,
    )?;
    let domain = handles::text_vector(context, &["reset"])?.value();
    let value = kernel(
        context,
        crate::system::do_bindtextdomain,
        &[domain, path],
        frame,
    )?;
    finish(context, frame, value, true)
}

/// A list with no attribute but its names, which `[` and `[<-` treat without dispatch.
fn is_plain_list(context: &Cx<'_>, value: Local<'_>) -> bool {
    value.r_type() == SexpType::List
        && !handles::is_object(value)
        && handles::has_only_names(context, value)
}

/// withr's `as_envvars(envs)` for a character vector or plain list whose elements all have a
/// name, or an empty one; `None` when the R body is to run.
fn envvars<'s>(context: &mut Cx<'s>, envs: Local<'s>) -> R<Option<Local<'s>>> {
    if handles::length(context, envs) == 0 {
        return Ok(Some(envs));
    }
    if !matches!(envs.r_type(), SexpType::String | SexpType::List)
        || handles::is_object(envs)
        || !handles::has_only_names(context, envs)
    {
        return Ok(None);
    }
    // `stopifnot(is.named(envs))` fails on a missing, empty or `NA` name.
    let names = handles::names_attribute(context, envs);
    let Some(names) = handles::dense::<Str>(context, names)? else {
        return Ok(None);
    };
    if names
        .iter(context)
        .any(|name| handles::is_na(name) || name.bytes().is_empty())
    {
        return Ok(None);
    }
    let count = names.len();
    let kept: Vec<usize> = (0..count)
        .filter(|&index| {
            let name = names.get(context, index).bytes();
            !(index + 1..count).any(|later| names.get(context, later).bytes() == name)
        })
        .collect();
    if let Some(texts) = handles::dense::<Str>(context, envs)? {
        if kept.len() == count {
            return Ok(Some(envs));
        }
        let mut result = context.alloc::<Str>(kept.len())?;
        for (position, &index) in kept.iter().enumerate() {
            result.set(context, position, texts.get(context, index));
        }
        return named_result(context, result.owned().value(), names, &kept).map(Some);
    }
    let Some(elements) = handles::dense::<List>(context, envs)? else {
        return Ok(None);
    };
    let is_null = |index: usize| elements.get(context, index).r_type() == SexpType::Nil;
    let nulls = kept.iter().any(|&index| is_null(index));
    if kept.len() == count && !nulls {
        return Ok(Some(envs));
    }
    let na = if nulls {
        handles::logical_constant(context, NA_LOGICAL)?
    } else {
        handles::null()
    };
    let mut result = context.alloc::<List>(kept.len())?;
    for (position, &index) in kept.iter().enumerate() {
        let element = elements.get(context, index);
        if element.r_type() == SexpType::Nil {
            result.set(context, position, na);
        } else {
            result.set(context, position, element);
        }
    }
    named_result(context, result.owned().value(), names, &kept).map(Some)
}

/// `result` with the names `names` has at the positions `kept`.
fn named_result<'s>(
    context: &mut Cx<'s>,
    mut result: Owned<'s>,
    names: Local<'s, Str>,
    kept: &[usize],
) -> R<Local<'s>> {
    let mut result_names = context.alloc::<Str>(kept.len())?;
    for (position, &index) in kept.iter().enumerate() {
        result_names.set(context, position, names.get(context, index));
    }
    handles::set_attribute(
        context,
        &mut result,
        handles::symbol(|symbols| symbols.names),
        result_names.finish().value(),
    )?;
    Ok(result.finish())
}

/// `Sys.getenv(names, names = TRUE, unset = NA)` for a non-empty character vector `names`.
fn current_envvars<'s>(
    context: &mut Cx<'s>,
    names: Local<'s>,
    frame: ClosureFrame,
) -> R<Local<'s>> {
    let mut unset = context.alloc::<Str>(1)?;
    unset.set(context, 0, handles::na());
    let unset = unset.finish().value();
    let old = kernel(
        context,
        crate::system::do_sys_getenv,
        &[names, unset],
        frame,
    )?;
    let mut old = match handles::unreferenced(old) {
        Some(old) => old,
        None => handles::shallow_copy(context, old)?,
    };
    handles::set_attribute(
        context,
        &mut old,
        handles::symbol(|symbols| symbols.names),
        names,
    )?;
    Ok(old.finish())
}

/// A plain list that `options()` sets element by element, under its names, with no condition:
/// the call `do.call(options, as.list(x))` would make and `options(x)` gives the same result.
fn settable_options<'s>(context: &mut Cx<'s>, options: Local<'s>) -> R<bool> {
    if !is_plain_list(context, options) {
        return Ok(false);
    }
    let Some(elements) = handles::dense::<List>(context, options)? else {
        return Ok(false);
    };
    let names = handles::names_attribute(context, options);
    if names.r_type() == SexpType::Nil {
        return Ok(elements.is_empty());
    }
    let Some(names) = handles::dense::<Str>(context, names)? else {
        return Ok(false);
    };
    for index in 0..elements.len() {
        let name = context.root(names.get(context, index));
        let value = context.root(elements.get(context, index));
        // `do.call()` evaluates a symbol or a call it is given as an argument.
        let settable = !handles::is_na(name.read(context))
            && !name.bytes(context).is_empty()
            && !matches!(
                value.r_type(),
                SexpType::Symbol | SexpType::Language | SexpType::Promise | SexpType::Bytecode
            )
            && handles::option_sets_quietly(context, name, value);
        if !settable {
            return Ok(false);
        }
    }
    Ok(true)
}
