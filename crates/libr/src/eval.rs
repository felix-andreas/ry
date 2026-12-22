//! The C API's evaluation entry points (`Rf_eval`, `R_tryEval`, ...) and the interpreter's link to
//! native code. The interpreter (`crates/interp`) owns evaluation; this module installs it on the
//! runtime's heap and registers the builtins that need this crate: `.Call`, `.External`, `.C`,
//! `.Fortran` and the `dyn.load` family.

use {
    crate::{
        Rboolean, Runtime,
        boundary::{
            ApiResult, DlFunc, Unwind, call_native, enter, error, error_in, report,
            with_native_scope,
        },
        dot_call::{MAX_ARGUMENTS, slot, symbol_address, symbol_arity},
        dynload::{Dll, RoutineKind, find_routine},
        globals::R_NamesSymbol,
        runtime,
        strings::utf8_text,
        vectors::{format_real, xlength},
    },
    heap::{
        handle::{Chars, Cx, Gc, Local, Owned, Value},
        object::{NA_INTEGER, Sexp, SexpType},
        strings::Encoding,
    },
    interp::{
        AltrepSummary, TaskCallbackRoutine, builtin_libraries,
        builtins::{Arg, BuiltinDef, Call, builtin, internal},
        native::{Interface, foreign_context},
        unwind::park,
    },
    std::{
        ffi::{c_char, c_int, c_void},
        path::{Path, PathBuf},
    },
};

/// Roots `raw`, which a hook's native code made, in the hook's scope.
///
/// # Safety
///
/// `raw` is a live object, and nothing has allocated since it was made.
unsafe fn rooted<'s>(context: &Cx<'s>, raw: Sexp) -> Local<'s> {
    // SAFETY: the caller's contract.
    context.root(unsafe { Gc::<Value>::adopt(raw) })
}

/// Runs a graphics callback inside a C context, so that an R error raised from C code in it
/// unwinds to here instead of past Rust frames.
unsafe fn guard_native(body: &mut dyn FnMut()) -> ApiResult<()> {
    unsafe extern "C" fn trampoline(data: *mut c_void) {
        // SAFETY: `data` is the `&mut &mut dyn FnMut()` passed below, alive for the call.
        let body = unsafe { &mut *(data as *mut &mut dyn FnMut()) };
        body();
    }
    let mut body = body;
    crate::boundary::call_void(trampoline, (&mut body as *mut &mut dyn FnMut()).cast())
}

/// An ALTREP string or list element for [`heap::object::Sexp::element`], rooted because a class
/// may build it fresh on every call (nanoarrow's strings do). The accessor cannot fail, so an
/// `Elt` error is parked for the evaluator to raise at its next poll, and the read meanwhile
/// gives `NA` (or `NULL` in a list).
unsafe fn read_altrep_element(object: Sexp, index: usize) -> Sexp {
    let runtime = runtime();
    match crate::altrep::sexp_elt(object, index as crate::R_xlen_t) {
        Ok(element) => {
            runtime.heap.root(element);
            element
        }
        Err(unwind) => {
            park(unwind);
            if object.kind() == SexpType::String {
                runtime.heap.known().na_string
            } else {
                runtime.heap.known().nil
            }
        }
    }
}

/// Stores an ALTREP string or list element through the class's `Set_elt` method; an error is
/// parked, as for [`read_altrep_element`].
unsafe fn write_altrep_element(object: Sexp, index: usize, value: Sexp) {
    if let Err(unwind) = crate::altrep::set_sexp_elt(object, index as crate::R_xlen_t, value) {
        park(unwind);
    }
}

/// Installs the interpreter on the runtime's heap. The runtime must be at its final address.
pub(crate) unsafe fn install_interpreter(runtime: &mut Runtime) {
    let hooks = interp::Hooks {
        write_console: |text, is_error| crate::boundary::write_terminal(text, is_error),
        materialize_altrep: |context, object| unsafe {
            Ok(rooted(context, crate::altrep::materialize(object.raw())?))
        },
        altrep_storage: |context, object| unsafe {
            Ok(rooted(
                context,
                crate::altrep::element_storage(object.raw())?,
            ))
        },
        altrep_length: |_, object| unsafe {
            Ok(crate::altrep::length(object.raw())?.max(0) as usize)
        },
        compact_sequence: |context, kind, length, first, increment| unsafe {
            let length = length as crate::R_xlen_t;
            let sequence = if kind == SexpType::Integer {
                crate::altrep::compact_intseq(length, first as i32, increment as i32)?
            } else {
                crate::altrep::compact_realseq(length, first, increment)?
            };
            Ok(Some(rooted(context, sequence)))
        },
        altrep_dataptr: |_, object| unsafe { crate::altrep::readable_dataptr(object.raw()) },
        altrep_dataptr_or_null: |_, object| unsafe {
            let pointer = crate::altrep::dataptr_or_null(object.raw())?;
            Ok((!pointer.is_null()).then_some(pointer.cast()))
        },
        altrep_int_elt: |_, object, index| unsafe {
            crate::altrep::int_elt(object.raw(), index as crate::R_xlen_t)
        },
        altrep_real_elt: |_, object, index| unsafe {
            crate::altrep::real_elt(object.raw(), index as crate::R_xlen_t)
        },
        altrep_string_elt: |context, object, index| unsafe {
            let element = crate::altrep::sexp_elt(object.raw(), index as crate::R_xlen_t)?;
            Ok(context.root(Gc::<Chars>::adopt(element)))
        },
        defer_strings: |context, object| unsafe {
            let deferred = crate::altrep::deferred_string(object.raw())?;
            Ok(Some(rooted(context, deferred)))
        },
        share_strings: |context, object| unsafe {
            let shared = typed::shared_string_vector(object.raw())?;
            Ok(shared.map(|shared| rooted(context, shared)))
        },
        altrep_wrap: |context, object| unsafe {
            Ok(rooted(context, crate::altrep::try_wrap(object.raw())?))
        },
        // Unwrapping clears the wrapper, which held the data until then.
        altrep_unwrap: |context, object| unsafe {
            rooted(context, crate::altrep::try_unwrap(object.raw()))
        },
        altrep_duplicate: |context, object| unsafe {
            let copy = crate::altrep::duplicate(object.raw(), false)?;
            // The class made the copy for this caller, as GNU R's `duplicate` would.
            Ok(copy.map(|copy| Owned::assume(rooted(context, copy))))
        },
        altrep_extracts_subsets: |object| unsafe {
            crate::altrep::defines_extract_subset(object.raw())
        },
        altrep_extract_subset: |context, object, indices, call| unsafe {
            let subset = crate::altrep::extract_subset(object.raw(), indices.raw(), call.raw())?;
            Ok(subset.map(|subset| rooted(context, subset)))
        },
        altrep_sortedness: |_, object| unsafe {
            Ok((
                crate::altrep::is_sorted(object.raw())?,
                crate::altrep::no_na(object.raw())? != 0,
            ))
        },
        altrep_summary: |context, object, method, remove_na| unsafe {
            let answer = match method {
                AltrepSummary::Sum => crate::altrep::sum(object.raw(), remove_na)?,
                AltrepSummary::Min => crate::altrep::min(object.raw(), remove_na)?,
                AltrepSummary::Max => crate::altrep::max(object.raw(), remove_na)?,
            };
            Ok(answer.map(|answer| rooted(context, answer)))
        },
        run_finalizers: |_| unsafe { crate::boundary::run_pending_finalizers() },
        run_exit_finalizers: |_| unsafe {
            crate::boundary::run_pending_finalizers();
            crate::extptr::R_RunExitFinalizers();
        },
        run_task_callbacks: |_, expression, value, succeeded, visible| unsafe {
            run_task_callbacks(expression.raw(), value.raw(), succeeded, visible)
        },
        task_callback_routine: |context, routine, args| unsafe {
            let args: Vec<Sexp> = args.iter().map(|arg| arg.raw()).collect();
            Ok(rooted(context, task_callback_routine(routine, &args)?))
        },
        connection_method: |con, call| unsafe { crate::connections::call_method(con, call) },
        enter_from_native: |body| unsafe { crate::boundary::enter(body) },
        guard_native: |body| unsafe { guard_native(body) },
        connection_vfprintf: Some(crate::connections::default_vfprintf()),
        find_native_symbol: |name| unsafe { crate::dynload::find_symbol(name, "") },
        serialize: |_, object| unsafe {
            crate::serialize::serialize_to_bytes(
                object.raw(),
                crate::serialize::Format::Xdr,
                3,
                interp::values::nil(),
            )
        },
        unserialize_altrep: |context, info, state, attributes, levels, is_object| unsafe {
            let object = crate::serialize::unserialize_altrep(
                info.raw(),
                state.raw(),
                attributes.raw(),
                levels,
                is_object,
            )?;
            Ok(Some(rooted(context, object)))
        },
    };
    interp::install(&mut runtime.heap, hooks);
    heap::object::install_altrep_elements(heap::object::AltrepElements {
        read: read_altrep_element,
        write: write_altrep_element,
    });
    stats::install();
    ::graphics::install();
    frames::install();
    services::install();
    jit::install();
    crate::altrep::install_string_lists(&mut runtime.heap);
    interp::register_builtins(typed::file::BUILTINS);
    interp::register_builtins(NATIVE_BUILTINS);
    interp::register_builtins(BOOTSTRAP_BUILTINS);
    interp::register_builtins(crate::loader_backend::BUILTINS);
    interp::register_builtins(crate::serialize::BUILTINS);
    interp::register_builtins(crate::inspect::BUILTINS);
    interp::register_builtins(crate::altrep::INTERNALS);
    install_evaluator(&Interpreter);
}

/// ry's interpreter behind the [`Evaluator`] hook.
struct Interpreter;

impl Evaluator for Interpreter {
    unsafe fn eval(&self, expression: Sexp, env: Sexp) -> ApiResult<Sexp> {
        eval(expression, env)
    }

    unsafe fn apply(
        &self,
        call: Sexp,
        function: Sexp,
        arguments: Sexp,
        env: Sexp,
    ) -> ApiResult<Sexp> {
        let args: Vec<Arg> = interp::values::pairlist_items(arguments)
            .into_iter()
            .map(|(tag, value)| Arg { tag, value })
            .collect();
        interp::eval::apply(call, function, &args, env)
    }

    unsafe fn parse(&self, text: Sexp, count: c_int, srcfile: Sexp) -> ApiResult<ParseOutcome> {
        let lines: Vec<String> = interp::values::strings(text)
            .into_iter()
            .map(|line| line.unwrap_or_else(|| "NA".into()))
            .collect();
        let text = lines.join("\n");
        let Ok(expressions) = interp::lower::parse_script(&text, "<text>", srcfile)
            .and_then(|script| interp::lower::lower_script(&script, srcfile))
        else {
            return Ok(ParseOutcome {
                expressions: runtime().nil(),
                status: ParseStatus::Error,
            });
        };
        let expressions = interp::lower::truncate_parse(expressions, count)?;
        Ok(ParseOutcome {
            expressions,
            status: ParseStatus::Ok,
        })
    }

    unsafe fn force_and_call(&self, call: Sexp, count: c_int, env: Sexp) -> ApiResult<Sexp> {
        interp::bytecode::normalize_argument_cells(call)?;
        let function = call.car();
        let function = if function.kind() == SexpType::Symbol {
            interp::eval::find_fun(function, env)?
        } else {
            interp::eval::eval(function, env)?
        };
        let mut args = interp::eval::Args::new();
        interp::eval::promise_args_into(call.cdr(), env, &mut args)?;
        for arg in args.iter().take(count.max(0) as usize) {
            if arg.value.kind() == SexpType::Promise {
                interp::eval::force_promise(arg.value)?;
            }
        }
        interp::eval::apply(call, function, &args, env)
    }

    unsafe fn print_value(&self, value: Sexp, env: Sexp) -> ApiResult<()> {
        interp::print::print_value_top(value, env)
    }

    unsafe fn current_env(&self) -> ApiResult<Sexp> {
        // Handing the environment to native code reifies a slot frame.
        match interp::interp().frames.len() {
            0 => Ok(runtime().heap.known().global_env),
            count => Ok(interp::eval::frame_env(
                count - 1,
                interp::eval::Reify::Site(interp::eval::Site::NativeCode),
            )?),
        }
    }

    unsafe fn current_srcref(&self, skip: c_int) -> ApiResult<Sexp> {
        // The current srcref, then the one each frame recorded when it was called, innermost
        // first; a negative `skip` counts from the outermost.
        let state = interp::interp();
        let count = state.frames.len() + 1;
        let index = if skip >= 0 {
            skip as usize
        } else {
            match count.checked_sub(skip.unsigned_abs() as usize) {
                Some(index) => index,
                None => return Ok(runtime().nil()),
            }
        };
        Ok(match index {
            0 => state.srcref,
            _ => state
                .frames
                .iter()
                .rev()
                .nth(index - 1)
                .map_or(runtime().nil(), |frame| frame.srcref.raw()),
        })
    }

    unsafe fn dot_last(&self) -> ApiResult<()> {
        interp::session::run_last()
    }
}

/// The interpreter's side of evaluation. libR calls it for every evaluation the C API performs;
/// the interpreter in turn calls back into libR (environments, `.Call` through
/// [`native_call`], connections) as ordinary Rust.
///
/// Each method runs inside an API function's `enter`, so it reports a non-local exit as
/// `Err(Unwind)` and must not `longjmp` itself.
pub trait Evaluator: Sync {
    /// Evaluates `expression` in `env`, as `Rf_eval` does.
    unsafe fn eval(&self, expression: Sexp, env: Sexp) -> ApiResult<Sexp>;

    /// Calls `function` with already evaluated arguments, given as a pairlist whose tags are the
    /// argument names. `call` is the call reported in errors and seen by `sys.call()`.
    unsafe fn apply(
        &self,
        call: Sexp,
        function: Sexp,
        arguments: Sexp,
        env: Sexp,
    ) -> ApiResult<Sexp>;

    /// Parses `text` (a character vector) into an expression vector, as `R_ParseVector` does;
    /// `count` is the number of expressions to read, or a negative number for all of them.
    unsafe fn parse(&self, text: Sexp, count: c_int, srcfile: Sexp) -> ApiResult<ParseOutcome>;

    /// Evaluates `call`, forcing the promises of its first `count` arguments before the
    /// function's body runs, as `R_forceAndCall` does.
    unsafe fn force_and_call(&self, call: Sexp, count: c_int, env: Sexp) -> ApiResult<Sexp>;

    /// Prints `value` as auto-printing at top level would, as `Rf_PrintValue` does.
    unsafe fn print_value(&self, value: Sexp, env: Sexp) -> ApiResult<()>;

    /// The environment of the innermost closure call on the stack, or the global environment
    /// at top level, as `R_GetCurrentEnv` reports it.
    unsafe fn current_env(&self) -> ApiResult<Sexp>;

    /// The source reference of a call on the stack, as `R_GetCurrentSrcref(skip)` reports it:
    /// with `skip >= 0`, `skip` frames above the innermost; with `skip < 0`, the `-skip`th frame
    /// from the top level. `R_NilValue` when there is none.
    unsafe fn current_srcref(&self, skip: c_int) -> ApiResult<Sexp>;

    /// Runs `.Last()` and `.Last.sys()` as R's shutdown does, as `R_dot_Last` does.
    unsafe fn dot_last(&self) -> ApiResult<()>;
}

/// `ParseStatus` from `R_ext/Parse.h`, with GNU R's numbering.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseStatus {
    Null = 0,
    Ok = 1,
    Incomplete = 2,
    Error = 3,
    Eof = 4,
}

/// The result of a parse: the expression vector (`R_NilValue` unless the status is
/// `ParseStatus::Ok`) and the status.
#[derive(Clone, Copy, Debug)]
pub struct ParseOutcome {
    pub expressions: Sexp,
    pub status: ParseStatus,
}

static EVALUATOR: crate::Global<Option<&'static dyn Evaluator>> = crate::Global::new(None);

/// Makes `evaluator` the one every evaluation entry point of the C API uses. The interpreter
/// calls this once at startup, before any package code runs.
pub fn install_evaluator(evaluator: &'static dyn Evaluator) {
    EVALUATOR.set(Some(evaluator));
}

pub fn evaluator() -> Option<&'static dyn Evaluator> {
    EVALUATOR.get()
}

unsafe extern "C" {
    fn ry_run_task_callbacks(
        expression: Sexp,
        value: Sexp,
        succeeded: Rboolean,
        visible: Rboolean,
        status: *mut c_int,
    );
}

/// Runs the task callbacks packages registered with `Rf_addTaskCallback`. The interpreter calls
/// this after each top-level task, as GNU R's REPL does; an error a callback raises comes back
/// as `Err`.
pub unsafe fn run_task_callbacks(
    expression: Sexp,
    value: Sexp,
    succeeded: bool,
    visible: bool,
) -> ApiResult<()> {
    with_native_scope(|| {
        let mut status = 0;
        ry_run_task_callbacks(
            expression,
            value,
            succeeded as Rboolean,
            visible as Rboolean,
            &mut status,
        );
        status
    })
}

/// Prints the warnings a task callback left, under GNU R's heading that names the callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ry_print_task_callback_warnings(name: *const c_char) {
    enter(|| {
        let name = std::ffi::CStr::from_ptr(name).to_string_lossy();
        interp::conditions::print_warnings(&format!(
            "warning messages from top-level task callback '{name}'\n"
        ))?;
        Ok(())
    })
}

unsafe extern "C" {
    fn ry_add_r_task_callback(function: Sexp, data: Sexp, use_data: Sexp, name: Sexp) -> Sexp;
    fn R_removeTaskCallback(id: Sexp) -> Sexp;
    fn ry_task_callback_names() -> Sexp;
}

/// Base's task-callback routines. They live in C beside the list that `Rf_addTaskCallback`
/// keeps, so R-level and native callbacks share one list.
unsafe fn task_callback_routine(routine: TaskCallbackRoutine, args: &[Sexp]) -> ApiResult<Sexp> {
    let function: DlFunc = match routine {
        TaskCallbackRoutine::Add => std::mem::transmute::<
            unsafe extern "C" fn(Sexp, Sexp, Sexp, Sexp) -> Sexp,
            DlFunc,
        >(ry_add_r_task_callback),
        TaskCallbackRoutine::Remove => {
            std::mem::transmute::<unsafe extern "C" fn(Sexp) -> Sexp, DlFunc>(R_removeTaskCallback)
        }
        TaskCallbackRoutine::Names => {
            std::mem::transmute::<unsafe extern "C" fn() -> Sexp, DlFunc>(ry_task_callback_names)
        }
    };
    call_native(function, args, ".Call")
}

/// Stand-ins for a few base R closures, so a host that never loads base R (the C API tests) can
/// still drive native code. Loading base R rebinds these names to base R's own closures.
const BOOTSTRAP_BUILTINS: &[BuiltinDef] = &[
    builtin("dyn.load", -1, |call| unsafe { do_dyn_load(call) }),
    builtin("stop", -1, |call| unsafe {
        Err(error_in(runtime().nil(), paste(call.args)?))
    }),
    builtin("warning", -1, |call| unsafe {
        let message = paste(call.args)?;
        interp::conditions::warning_call(runtime().nil(), message.clone())?;
        interp::values::scalar_string(&message)
    }),
    builtin("identity", 1, |call| Ok(call.arg(0))),
];

unsafe fn paste(args: &[Arg]) -> ApiResult<String> {
    let mut message = String::new();
    for arg in args {
        if arg.value.kind().is_atomic() {
            for index in 0..xlength(arg.value)? as usize {
                let charsxp = interp::coerce::element_as_charsxp(arg.value, index)?;
                message.push_str(&utf8_text(charsxp)?);
            }
        }
    }
    Ok(message)
}

pub unsafe fn eval(expression: Sexp, env: Sexp) -> ApiResult<Sexp> {
    if expression.kind() == SexpType::Language {
        return interp::bytecode::run_call(expression, env);
    }
    interp::eval::eval(expression, env)
}

pub unsafe fn force_promise(promise: Sexp) -> ApiResult<Sexp> {
    interp::eval::force_promise(promise)
}

/// Calls a function with already evaluated arguments, as a finalizer call does.
pub unsafe fn apply_closure_or_primitive(
    function: Sexp,
    arguments: &[Sexp],
    env: Sexp,
) -> ApiResult<Sexp> {
    interp::eval::apply(
        runtime().nil(),
        function,
        &interp::eval::value_args(arguments),
        env,
    )
}

/// A call as R prints it in an error message, or `None` for `NULL`.
pub unsafe fn deparse_call(call: Sexp) -> Option<String> {
    if call.kind() == SexpType::Nil {
        return None;
    }
    Some(interp::deparse::deparse_first_line(call))
}

/// An unwind as the condition object R handlers receive.
pub unsafe fn make_condition(unwind: &Unwind) -> ApiResult<Sexp> {
    match unwind {
        Unwind::Error(failure) => {
            let call = interp::unwind::resolve_call(failure.call);
            interp::conditions::make_condition(
                &failure.message,
                call,
                &interp::unwind::condition_classes(failure.class),
            )
        }
        Unwind::Interrupt => {
            interp::conditions::make_condition("", runtime().nil(), &["interrupt", "condition"])
        }
        Unwind::Jump(_) => {
            let message = interp::interp().error_message.clone();
            interp::conditions::make_condition(
                message.trim_end(),
                runtime().nil(),
                &["simpleError", "error", "condition"],
            )
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn Rf_eval(expression: Sexp, env: Option<Sexp>) -> Sexp {
    enter(|| {
        let env = c_level_env(expression, env, "eval")?;
        let _recorded = interp::capture::evaluating(|| env);
        eval(expression, env)
    })
}

/// The environment C code passed to `what`. GNU R returns a self-evaluating expression before
/// it checks for a C `NULL`, so such an expression evaluates in the global environment, which it
/// never reads.
unsafe fn c_level_env(expression: Sexp, env: Option<Sexp>, what: &str) -> ApiResult<Sexp> {
    use SexpType::{Any, Bytecode, Char, Dots, Language, Promise, Symbol};
    match env {
        Some(env) => Ok(env),
        None if !matches!(
            expression.kind(),
            Symbol | Promise | Language | Dots | Bytecode | Char | Any
        ) =>
        {
            Ok(runtime().heap.known().global_env)
        }
        None => Err(error(format!(
            "'rho' cannot be C NULL: detected in C-level {what}"
        ))),
    }
}

/// `R_tryEval` runs in a top-level context of its own: handlers established outside it do not
/// see its errors, and an error is reported (unless silent) and becomes a null result.
unsafe fn try_eval(
    expression: Sexp,
    env: Option<Sexp>,
    failed: *mut c_int,
    silent: bool,
) -> Option<Sexp> {
    enter(|| {
        let state = interp::interp();
        let handlers = state.handlers.take();
        let restarts = state.restarts.take();
        let saved = interp::conditions::set_aside(handlers.clone(), restarts.clone());
        let show = std::mem::replace(&mut state.show_error_messages, !silent);
        let frames = state.frames.len();
        // GNU R's `protectedEval` reads a C `NULL` environment as the global one.
        let env = env.unwrap_or(runtime().heap.known().global_env);
        let recorded = interp::capture::evaluating(|| env);
        let result = eval(expression, env);
        drop(recorded);
        drop(saved);
        let state = interp::interp();
        state.handlers = handlers;
        state.restarts = restarts;
        state.show_error_messages = show;
        interp::truncate_frames(state, frames);
        if !failed.is_null() {
            *failed = result.is_err() as c_int;
        }
        match result {
            Ok(value) => Ok(Some(value)),
            Err(unwind) => {
                match &unwind {
                    Unwind::Error(_) | Unwind::Interrupt => {
                        if silent {
                            runtime().error_buffer =
                                interp::interp().error_message.clone().into_bytes();
                        } else {
                            report(&unwind, "Error");
                        }
                    }
                    Unwind::Jump(_) => {
                        runtime().error_buffer =
                            interp::interp().error_message.clone().into_bytes();
                    }
                }
                Ok(None)
            }
        }
    })
}

/// `R_tryEval`: the value, or a null pointer after an error, which is printed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn R_tryEval(
    expression: Sexp,
    env: Option<Sexp>,
    failed: *mut c_int,
) -> Option<Sexp> {
    try_eval(expression, env, failed, false)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn R_tryEvalSilent(
    expression: Sexp,
    env: Option<Sexp>,
    failed: *mut c_int,
) -> Option<Sexp> {
    try_eval(expression, env, failed, true)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn R_forceAndCall(call: Sexp, count: c_int, env: Sexp) -> Sexp {
    enter(|| Interpreter.force_and_call(call, count, env))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn Rf_applyClosure(
    call: Sexp,
    function: Sexp,
    arguments: Sexp,
    env: Option<Sexp>,
    _supplied: Sexp,
) -> Sexp {
    enter(|| {
        let env = env.ok_or_else(|| {
            error_in(
                call,
                "'rho' cannot be C NULL: detected in C-level applyClosure",
            )
        })?;
        let args: Vec<Arg> = interp::values::pairlist_items(arguments)
            .into_iter()
            .map(|(tag, value)| Arg { tag, value })
            .collect();
        interp::eval::apply_closure(call, function, &args, env, None)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn Rf_PrintValue(value: Sexp) {
    enter(|| {
        interp::print::print_value_top(value, runtime().heap.known().global_env)?;
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn R_curErrorBuf() -> *const c_char {
    let runtime = runtime();
    if runtime.error_buffer.last() != Some(&0) {
        runtime.error_buffer.push(0);
    }
    runtime.error_buffer.as_ptr() as *const c_char
}

/// The token `R_UnwindProtect` parks an unwind in.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn R_MakeUnwindCont() -> Sexp {
    enter(|| {
        let nil = runtime().nil();
        Ok(runtime().heap.cons(nil, nil)?)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn R_ShowMessage(message: *const c_char) {
    let mut text = crate::strings::c_bytes(message).to_vec();
    text.push(b'\n');
    crate::boundary::write_console(&text, true);
}

// The builtins the interpreter calls native code through.

const NATIVE_BUILTINS: &[BuiltinDef] = &[
    builtin(".Call", -1, |call| unsafe {
        foreign_context(call.call, || dot_call(call, RoutineKind::Call))
    })
    .direct(crate::dot_call::direct_call)
    .direct_by_position(),
    builtin(".External", -1, |call| unsafe {
        foreign_context(call.call, || dot_call(call, RoutineKind::External))
    }),
    // GNU R lets `.External2` keep whatever visibility its native code last evaluated with,
    // which is how magrittr's pipe forwards `invisible()`.
    builtin(".External2", -1, |call| unsafe {
        foreign_context(call.call, || dot_external2(call))
    })
    .keep_visibility(),
    builtin(".Call.graphics", -1, |call| unsafe {
        foreign_context(call.call, || {
            ::graphics::engine::graphics_call(call, || dot_call(call, RoutineKind::Call))
        })
    }),
    builtin(".External.graphics", -1, |call| unsafe {
        foreign_context(call.call, || {
            ::graphics::engine::graphics_call(call, || dot_call(call, RoutineKind::External))
        })
    }),
    builtin(".C", -1, |call| unsafe {
        foreign_context(call.call, || dot_c(call, RoutineKind::C))
    }),
    builtin(".Fortran", -1, |call| unsafe {
        foreign_context(call.call, || dot_c(call, RoutineKind::Fortran))
    }),
    // The R closure of `R_withCallingErrorHandler` calls its C handler through this, as GNU R's
    // does.
    internal("C_tryCatchHelper", 3, |call| unsafe {
        call_native(
            crate::boundary::ry_try_catch_helper,
            &[call.arg(0), call.arg(1), call.arg(2)],
            "C_tryCatchHelper",
        )
    }),
    internal("dyn.load", 4, |call| unsafe { do_dyn_load(call) }).invisible(),
    internal("dyn.unload", 1, |call| unsafe { do_dyn_unload(call) }).invisible(),
    internal("getLoadedDLLs", 0, |_| unsafe { loaded_dlls() }),
    internal("getRegisteredRoutines", 1, |call| unsafe {
        registered_routines(call.arg(0))
    }),
    internal("getSymbolInfo", 3, |call| unsafe {
        do_get_symbol_info(call)
    }),
    internal("is.loaded", 3, |call| unsafe { do_is_loaded(call) }),
];

/// `.Call` and `.External`. Base R's own routines and the default packages' routines run in
/// Rust; any other routine is native code in a loaded library.
unsafe fn dot_call(call: &Call<'_>, kind: RoutineKind) -> ApiResult<Sexp> {
    if kind == RoutineKind::Call
        && let Some(result) = crate::dot_call::call_registered(call)?
    {
        return Ok(result);
    }
    if kind == RoutineKind::Call
        && let Some(result) = interp::native::call_base_routine(call, Interface::Call)?
    {
        return Ok(result);
    }
    if let Some(value) = builtin_libraries::try_call(call)? {
        return Ok(value);
    }
    native_call(call, kind, false)
}

/// `.External2`, whose routines also receive the call, the primitive and the calling
/// environment.
unsafe fn dot_external2(call: &Call<'_>) -> ApiResult<Sexp> {
    if let Some(value) = builtin_libraries::try_call(call)? {
        return Ok(value);
    }
    native_call(call, RoutineKind::External, true)
}

/// `.C` and `.Fortran`, routed like [`dot_call`].
unsafe fn dot_c(call: &Call<'_>, kind: RoutineKind) -> ApiResult<Sexp> {
    let interface = if kind == RoutineKind::Fortran {
        Interface::Fortran
    } else {
        Interface::C
    };
    if let Some(result) = interp::native::call_base_routine(call, interface)? {
        return Ok(result);
    }
    if let Some(value) = builtin_libraries::try_call(call)? {
        return Ok(value);
    }
    native_call(call, kind, false)
}

/// A native routine through `.Call`, `.External`, `.C` or `.Fortran`, with `external2` for an
/// `.External` routine that `.External2` calls. The first argument is `.NAME`.
unsafe fn native_call(
    builtin_call: &Call<'_>,
    kind: RoutineKind,
    external2: bool,
) -> ApiResult<Sexp> {
    let call = builtin_call.call;
    let what = kind.interface();
    let Some((first, rest)) = builtin_call.args.split_first() else {
        return Err(error_in(call, "'.NAME' is missing"));
    };
    let name = &first.value;
    let mut package = None;
    let mut na_ok = false;
    let mut values = Vec::with_capacity(rest.len());
    for arg in rest {
        let (tag, value) = (arg.tag, arg.value);
        // Most arguments are untagged, so the names are compared only for a tagged one, which
        // keeps a `.Call` from interning four symbols on every call.
        let name = if tag.kind() == SexpType::Symbol {
            tag.car().bytes()
        } else {
            b""
        };
        if matches!(kind, RoutineKind::C | RoutineKind::Fortran)
            && matches!(name, b"NAOK" | b"DUP" | b"ENCODING")
        {
            if name == b"NAOK" {
                na_ok = crate::vectors::as_logical(value)? == 1;
            }
            continue;
        }
        if name == b"PACKAGE" {
            if value.kind() != SexpType::String || xlength(value)? < 1 {
                return Err(error_in(
                    call,
                    "PACKAGE argument must be a single character string",
                ));
            }
            package = Some(utf8_text(crate::vectors::sexp_elt(value, 0)?)?.into_owned());
        } else {
            values.push((tag, value));
        }
    }
    let (function, arity) = match name.kind() {
        SexpType::String if xlength(*name)? >= 1 => {
            let routine_name = utf8_text(crate::vectors::sexp_elt(*name, 0)?)?;
            find_routine(&routine_name, package.as_deref(), kind).map_err(
                |unwind| match unwind {
                    Unwind::Error(error) => error_in(call, error.message),
                    other => other,
                },
            )?
        }
        // A `NativeSymbolInfo` list carries the routine's address in its `address` element.
        SexpType::List if let Some(address) = symbol_address(*name) => {
            let address = address.external_address();
            if address.is_null() {
                return Err(error_in(call, "NULL value passed as symbol address"));
            }
            let arity = symbol_arity(*name);
            (
                std::mem::transmute::<*mut std::ffi::c_void, crate::boundary::DlFunc>(address),
                arity,
            )
        }
        SexpType::ExternalPtr => {
            let address = name.external_address();
            if address.is_null() {
                return Err(error_in(call, "NULL value passed as symbol address"));
            }
            (
                std::mem::transmute::<*mut std::ffi::c_void, crate::boundary::DlFunc>(address),
                None,
            )
        }
        _ => {
            return Err(error_in(
                call,
                "first argument must be a string (of length 1) or native symbol reference",
            ));
        }
    };
    // The routine's name is read only for the arity error, so a call that passes the check
    // converts no strings.
    let arity_error = |count: usize, arity: i32| -> ApiResult<Sexp> {
        let routine_name = match name.kind() {
            SexpType::String => utf8_text(crate::vectors::sexp_elt(*name, 0)?)?.into_owned(),
            SexpType::List => slot(*name, 0, interp::values::symbols().name.car())
                .filter(|value| value.kind() == SexpType::String)
                .and_then(|value| {
                    utf8_text(value.element(0))
                        .ok()
                        .map(|text| text.into_owned())
                })
                .unwrap_or_default(),
            _ => String::new(),
        };
        Err(error_in(
            call,
            format!(
                "Incorrect number of arguments ({count}), expecting {arity} for '{routine_name}'"
            ),
        ))
    };
    match kind {
        RoutineKind::Call => {
            if values.len() > MAX_ARGUMENTS {
                return Err(error_in(call, "too many arguments, sorry"));
            }
            if let Some(arity) = arity
                && arity >= 0
                && arity as usize != values.len()
            {
                return arity_error(values.len(), arity);
            }
            let args: Vec<Sexp> = values.iter().map(|(_, value)| *value).collect();
            call_native(function, &args, what)
        }
        RoutineKind::External => {
            let nil = runtime().nil();
            let mut list = nil;
            for &(tag, value) in values.iter().rev() {
                list = runtime()
                    .heap
                    .alloc_triple(SexpType::Pairlist, value, list, tag)?;
                runtime().heap.root(list);
            }
            let list = runtime()
                .heap
                .alloc_triple(SexpType::Pairlist, *name, list, nil)?;
            runtime().heap.root(list);
            if external2 {
                call_native(
                    function,
                    &[call, builtin_call.op, list, builtin_call.env()?],
                    ".External2",
                )
            } else {
                call_native(function, &[list], what)
            }
        }
        RoutineKind::C | RoutineKind::Fortran => {
            if values.len() > MAX_ARGUMENTS {
                return Err(error_in(call, "too many arguments, sorry"));
            }
            if let Some(arity) = arity
                && arity >= 0
                && arity as usize != values.len()
            {
                return arity_error(values.len(), arity);
            }
            c_call(function, &values, kind, na_ok)
        }
    }
}

/// One `.C` or `.Fortran` argument as native code receives it: a pointer into a fresh copy, so
/// the routine's writes land in the copy that is returned.
enum CArgument {
    Vector(Sexp),
    Strings(Sexp, Vec<*mut c_char>),
    Object(Sexp),
}

/// `.C` and `.Fortran`: each argument is copied, the routine receives pointers to the copies'
/// data, and the result is the list of copies, named as the arguments were.
unsafe fn c_call(
    function: crate::boundary::DlFunc,
    values: &[(Sexp, Sexp)],
    kind: RoutineKind,
    na_ok: bool,
) -> ApiResult<Sexp> {
    let runtime = runtime();
    let mut arguments = Vec::with_capacity(values.len());
    let mut pointers: Vec<*mut std::ffi::c_void> = Vec::with_capacity(values.len());
    for (position, &(_, value)) in values.iter().enumerate() {
        let argument = match value.kind() {
            SexpType::Logical
            | SexpType::Integer
            | SexpType::Real
            | SexpType::Complex
            | SexpType::Raw => {
                // The copy is an ordinary vector even when the argument is ALTREP, so the
                // checks below read its storage directly.
                let copy = crate::memory::plain_duplicate(value, false)?;
                runtime.heap.root(copy);
                // GNU R reports these with `error()`, so against the calling closure.
                if !na_ok && let Some(message) = interp::native::non_finite(copy) {
                    return Err(interp::unwind::error(format!(
                        "{message} (arg {})",
                        position + 1
                    )));
                }
                pointers.push(crate::vectors::data_pointer(copy, true)? as *mut std::ffi::c_void);
                CArgument::Vector(copy)
            }
            SexpType::String => {
                // The routine writes back into the copy, which must be ordinary storage.
                let copy = crate::memory::plain_duplicate(value, false)?;
                runtime.heap.root(copy);
                let length = xlength(copy)? as usize;
                let mut strings = Vec::with_capacity(length);
                for index in 0..length {
                    // GNU R passes `NA` as the text "NA", whatever `NAOK` says.
                    let element = copy.element(index);
                    strings.push(crate::strings::arena_c_string(element.bytes())? as *mut c_char);
                }
                let pointer = if kind == RoutineKind::Fortran {
                    strings.first().copied().unwrap_or(std::ptr::null_mut())
                        as *mut std::ffi::c_void
                } else {
                    strings.as_mut_ptr() as *mut std::ffi::c_void
                };
                pointers.push(pointer);
                CArgument::Strings(copy, strings)
            }
            SexpType::List if kind == RoutineKind::C => {
                let copy = crate::memory::plain_duplicate(value, false)?;
                runtime.heap.root(copy);
                runtime.heap.escape(copy, true);
                pointers.push(copy.data() as *mut std::ffi::c_void);
                CArgument::Vector(copy)
            }
            _ if kind == RoutineKind::C => {
                pointers.push(value.as_ptr() as *mut std::ffi::c_void);
                CArgument::Object(value)
            }
            other => {
                return Err(interp::unwind::error(format!(
                    "invalid mode ({}) to pass to Fortran (arg {})",
                    other.name(),
                    position + 1
                )));
            }
        };
        arguments.push(argument);
    }
    crate::boundary::call_native_pointers(function, &pointers, kind.interface())?;
    let runtime = crate::runtime();
    let result = runtime
        .heap
        .alloc_vector(SexpType::List, values.len() as isize)?;
    runtime.heap.root(result);
    let mut named = false;
    let names = runtime
        .heap
        .alloc_vector(SexpType::String, values.len() as isize)?;
    runtime.heap.root(names);
    for (index, argument) in arguments.iter().enumerate() {
        let value = match argument {
            CArgument::Vector(copy) | CArgument::Object(copy) => *copy,
            CArgument::Strings(copy, strings) => {
                for (element, &pointer) in strings.iter().enumerate() {
                    let text = crate::strings::c_bytes(pointer);
                    let charsxp = runtime.heap.mk_char(text, Encoding::Native)?;
                    runtime.heap.set_element(*copy, element, charsxp);
                }
                *copy
            }
        };
        runtime.heap.set_element(result, index, value);
        let tag = values[index].0;
        if tag.kind() == SexpType::Symbol {
            named = true;
            runtime.heap.set_element(names, index, tag.car());
        }
    }
    if named {
        crate::attributes::install_attribute(result, R_NamesSymbol.get(), names)?;
    }
    Ok(result)
}

/// A `DLLInfo` object: name, path, lookup flags, and the handle and record pointers.
unsafe fn dll_info(dll: *mut Dll) -> ApiResult<Sexp> {
    let info = interp::native::dll_info(&(*dll).name, &(*dll).path, (*dll).forces_symbols())?;
    let record = interp::values::list_get(info, "info");
    record.set_external_address(dll.cast());
    let handle = interp::values::list_get(info, "handle");
    handle.set_external_address((*dll).handle());
    let dynamic = interp::values::scalar_bool((*dll).dynamic_lookup())?;
    let list_index = 2;
    runtime().heap.set_element(info, list_index, dynamic);
    Ok(info)
}

unsafe fn do_dyn_load(call: &Call<'_>) -> ApiResult<Sexp> {
    let path = call.arg(0);
    if path.kind() != SexpType::String || xlength(path)? != 1 {
        return Err(error_in(call.call, "character argument expected"));
    }
    let path = utf8_text(path.element(0))?.into_owned();
    if let Some(package) = builtin_libraries::builtin_library(&path) {
        return builtin_libraries::load(package, &path);
    }
    if let Some(reason) = builtin_libraries::refused_library(&path) {
        return Err(error(reason));
    }
    if let Some(reason) = rcmd::stale_native_build(Path::new(&path)) {
        return Err(error(format!(
            "unable to load shared object '{path}':\n  {reason}"
        )));
    }
    let local = call.arg(1) == runtime().nil() || crate::vectors::as_logical(call.arg(1))? != 0;
    let dll = crate::dynload::load_library(&path, local)?;
    dll_info(dll)
}

unsafe fn do_dyn_unload(call: &Call<'_>) -> ApiResult<Sexp> {
    let path = call.arg(0);
    if path.kind() != SexpType::String || xlength(path)? != 1 {
        return Err(error_in(call.call, "character argument expected"));
    }
    let path = utf8_text(path.element(0))?.into_owned();
    if builtin_libraries::builtin_library(&path).is_none() {
        crate::dynload::unload_library(&path)?;
    }
    Ok(runtime().nil())
}

unsafe fn loaded_dlls() -> ApiResult<Sexp> {
    let mut items = vec![interp::native::base_dll_info()?];
    let mut names = vec!["base".to_owned()];
    for (name, info) in builtin_libraries::loaded()? {
        items.push(info);
        names.push(name);
    }
    let count = runtime().dlls.len();
    for index in 0..count {
        let dll: *mut Dll = &mut *runtime().dlls[index];
        items.push(dll_info(dll)?);
        names.push((*dll).name.clone());
    }
    let list = interp::values::list_vector(&items)?;
    let names = interp::values::string_vector(&names)?;
    interp::values::set_attr(list, interp::values::symbols().names, names)?;
    let class = interp::values::scalar_string("DLLInfoList")?;
    interp::values::set_attr(list, interp::values::symbols().class, class)?;
    Ok(list)
}

unsafe fn registered_routines(info: Sexp) -> ApiResult<Sexp> {
    if let Some(routines) = builtin_libraries::registered_routines(info)? {
        return Ok(routines);
    }
    let dll = if info.kind() == SexpType::ExternalPtr {
        info.external_address() as *mut Dll
    } else if info.kind() == SexpType::List {
        interp::values::list_get(info, "info").external_address() as *mut Dll
    } else {
        std::ptr::null_mut()
    };
    if dll.is_null() {
        return interp::native::base_routines();
    }
    let info_object = dll_info(dll)?;
    let mut tables = Vec::new();
    for (kind, class) in [
        (RoutineKind::C, "CRoutine"),
        (RoutineKind::Call, "CallRoutine"),
        (RoutineKind::Fortran, "FortranRoutine"),
        (RoutineKind::External, "ExternalRoutine"),
    ] {
        let routines: Vec<(String, DlFunc, c_int)> = (*dll)
            .registered(kind)
            .iter()
            .map(|routine| (routine.name.clone(), routine.function, routine.arity))
            .collect();
        let mut entries = Vec::new();
        for (name, function, arity) in &routines {
            entries.push(native_symbol(name, *function, *arity, info_object, class)?);
        }
        let table = interp::values::list_vector(&entries)?;
        let names: Vec<&str> = routines.iter().map(|(name, _, _)| name.as_str()).collect();
        let names = interp::values::string_vector(&names)?;
        interp::values::set_attr(table, interp::values::symbols().names, names)?;
        let list_class = interp::values::scalar_string("NativeRoutineList")?;
        interp::values::set_attr(table, interp::values::symbols().class, list_class)?;
        tables.push(table);
    }
    let result = interp::values::list_vector(&tables)?;
    let names = interp::values::string_vector(&[".C", ".Call", ".Fortran", ".External"])?;
    interp::values::set_attr(result, interp::values::symbols().names, names)?;
    Ok(result)
}

/// A `NativeSymbolInfo` object for a routine.
unsafe fn native_symbol(
    name: &str,
    function: DlFunc,
    arity: c_int,
    dll: Sexp,
    class: &str,
) -> ApiResult<Sexp> {
    let nil = runtime().nil();
    let address = runtime()
        .heap
        .alloc_external_ptr(function as *mut c_void, nil, nil)?;
    runtime().heap.root(address);
    let address_class = interp::values::scalar_string("RegisteredNativeSymbol")?;
    interp::values::set_attr(address, interp::values::symbols().class, address_class)?;
    let entry = interp::values::named_list(&[
        ("name", interp::values::scalar_string(name)?),
        ("address", address),
        ("dll", dll),
        ("numParameters", interp::values::scalar_integer(arity)?),
    ])?;
    let entry_class = interp::values::string_vector(&[class, "NativeSymbolInfo"])?;
    interp::values::set_attr(entry, interp::values::symbols().class, entry_class)?;
    Ok(entry)
}

unsafe fn do_get_symbol_info(call: &Call<'_>) -> ApiResult<Sexp> {
    let name = interp::values::require_str(call.arg(0), "name")?;
    let package = call.arg(1);
    let package_name = if package.kind() == SexpType::String {
        interp::values::first_string(package).map(|text| text.into_owned())
    } else if package.kind() == SexpType::List {
        interp::values::first_string(interp::values::list_get(package, "name"))
            .map(|text| text.into_owned())
    } else if package.kind() == SexpType::ExternalPtr {
        // A `DLLInfoReference`, the `info` pointer `getNativeSymbolInfo` passes for a DLLInfo,
        // as `useDynLib(pkg, symbol)` does. A loaded library's points at its record, and a
        // builtin library's carries its package name instead.
        let address = package.external_address();
        runtime()
            .dlls
            .iter()
            .find(|dll| std::ptr::eq(&***dll, address.cast::<Dll>()))
            .map(|dll| dll.name.clone())
            .or_else(|| {
                interp::values::first_string(package.external_protected())
                    .map(|text| text.into_owned())
            })
    } else {
        None
    };
    if let Some(info) = builtin_libraries::symbol_info(&name, package_name.as_deref())? {
        return Ok(info);
    }
    // Registered routines are found even in a library that forces symbols: that only forbids
    // `.Call("name")` by string, while `useDynLib(pkg, name)` resolves names through here.
    let packages: Vec<String> = match package_name {
        Some(package) => vec![package],
        None => runtime()
            .dlls
            .iter()
            .rev()
            .map(|dll| dll.name.clone())
            .collect(),
    };
    for package in packages {
        let Some((kind, function, arity)) = crate::dynload::registered_routine(&name, &package)
        else {
            continue;
        };
        let dll = runtime()
            .dlls
            .iter_mut()
            .rev()
            .find(|dll| dll.name == package)
            .map(|dll| &mut **dll as *mut Dll);
        let dll_object = match dll {
            Some(dll) => dll_info(dll)?,
            None => runtime().nil(),
        };
        let class = match kind {
            RoutineKind::Call => "CallRoutine",
            RoutineKind::External => "ExternalRoutine",
            RoutineKind::C => "CRoutine",
            RoutineKind::Fortran => "FortranRoutine",
        };
        return native_symbol(&name, function, arity, dll_object, class);
    }
    Ok(runtime().nil())
}

unsafe fn do_is_loaded(call: &Call<'_>) -> ApiResult<Sexp> {
    let name = interp::values::require_str(call.arg(0), "symbol")?;
    let package = interp::values::first_string(call.arg(1)).map(|text| text.into_owned());
    let package = package.filter(|package| !package.is_empty());
    let found = [
        RoutineKind::Call,
        RoutineKind::External,
        RoutineKind::C,
        RoutineKind::Fortran,
    ]
    .into_iter()
    .any(|kind| find_routine(&name, package.as_deref(), kind).is_ok());
    interp::values::scalar_bool(found)
}

/// For tests that build a call by hand.
pub unsafe fn quote_error(message: &str) -> Unwind {
    error(message)
}

/// Starts the R session (base R and the default packages from the GNU R installation) without
/// running a script, for hosts and tests that call R functions directly. Returns 0 once the
/// session runs and nonzero when base R did not load. Starting twice does nothing.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ry_start_session() -> c_int {
    static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    runtime();
    if STARTED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return 0;
    }
    if report_missing_r_home() {
        return 2;
    }
    let embedding_arguments = &*crate::embed::EMBEDDING_ARGUMENTS.as_ptr();
    let options = interp::session::StartOptions {
        command_args: if embedding_arguments.is_empty() {
            vec!["ry".to_owned()]
        } else {
            embedding_arguments.clone()
        },
        site_profile: false,
        user_profile: false,
        environ: false,
        interactive: false,
        image: None,
        build: env!("RY_RUNTIME_ID"),
    };
    match interp::session::start(options) {
        Ok(()) => 0,
        Err(unwind) => {
            interp::session::report_toplevel(unwind);
            1
        }
    }
}

/// The hash of the sources this library was built from, as a NUL-terminated string. The `ry`
/// executable compares it with its own right after loading, because cargo builds `libR.so`
/// separately and a stale one would otherwise run old code without any sign.
#[unsafe(no_mangle)]
pub extern "C" fn ry_runtime_id() -> *const c_char {
    concat!(env!("RY_RUNTIME_ID"), "\0").as_ptr().cast()
}

/// Prints the R call stack for the executable's crash report (`crates/crash`), which calls it
/// from a signal handler and passes the writer and the memory probe it wants used.
///
/// # Safety
/// Both functions are async-signal-safe, as the crash handler's are.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ry_crash_traceback(
    emit: interp::crash::Emit,
    readable: interp::crash::Readable,
) {
    unsafe { interp::crash::write_traceback(emit, readable) }
}

/// Whether the start-up image at the NUL-terminated `path` is one this library loads: 1 when it
/// is, 0 when it is missing, of another format, or written by another build.
///
/// # Safety
/// `path` is a valid NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ry_start_image_current(path: *const c_char) -> c_int {
    let path = unsafe { std::ffi::CStr::from_ptr(path) }.to_string_lossy();
    c_int::from(interp::image::is_current(
        Path::new(&*path),
        env!("RY_RUNTIME_ID"),
    ))
}

/// The text [`ry_run`] runs in place of reading its script, set by [`ry_set_script_source`].
static SCRIPT_SOURCE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Makes the next [`ry_run`] run `source`, NUL-terminated bytes in the script's encoding, as its
/// script instead of reading the file, which still names the script. Invalid UTF-8 is read as
/// the file would be, each byte kept as itself. `ry run` passes the
/// program the checker elaborated: each unsuffixed literal typed `I64` spelled with its suffix,
/// because R would read it as a `double`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ry_set_script_source(source: *const c_char) {
    let text = interp::values::escape_invalid_bytes(crate::strings::c_bytes(source)).into_owned();
    *SCRIPT_SOURCE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(text);
}

/// Where the code file of [`ry_run`]'s script lies, set by [`ry_set_script_code`]: the file
/// holding it, and the code file's offset and length in that file.
static SCRIPT_CODE: std::sync::Mutex<Option<(std::path::PathBuf, u64, u64)>> =
    std::sync::Mutex::new(None);

/// Makes the next [`ry_run`] attach the code of its script's typed top-level functions from the
/// typed code file `length` bytes long at `offset` of the file at the NUL-terminated `path`,
/// instead of compiling them. An executable `ry build --aot --exe` wrote passes itself. The
/// script's source must be the one [`ry_write_script_code`] compiled, set with
/// [`ry_set_script_source`]; a file written for any other text is not used.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ry_set_script_code(path: *const c_char, offset: u64, length: u64) {
    let path = std::path::PathBuf::from(
        std::ffi::CStr::from_ptr(path)
            .to_string_lossy()
            .into_owned(),
    );
    *SCRIPT_CODE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((path, offset, length));
}

/// The stamp a script's code file carries: the length and the hash of the script's text, which
/// is what the code's closures were made from.
fn script_stamp(source: &str) -> interp::code_image::DatabaseStamp {
    interp::code_image::DatabaseStamp {
        length: source.len() as u64,
        modified: interp::code_image::stream_hash(source.as_bytes()),
    }
}

/// Compiles the typed top-level functions of the script the NUL-terminated `path` names, whose
/// text [`ry_set_script_source`] set, and writes their typed code file to the NUL-terminated
/// `output`. `flags` are the [`RUN_FLAGS`] the script will run with. Nothing of the script
/// runs. Returns 0 once written, after printing how many functions it holds, and 1 after
/// reporting why it was not. `ry build --aot --exe` calls this.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ry_write_script_code(
    path: *const c_char,
    output: *const c_char,
    flags: c_int,
) -> c_int {
    apply_flags(flags);
    let path = String::from_utf8_lossy(crate::strings::c_bytes(path)).into_owned();
    let output = std::path::PathBuf::from(
        std::ffi::CStr::from_ptr(output)
            .to_string_lossy()
            .into_owned(),
    );
    let Some(source) = SCRIPT_SOURCE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
    else {
        crate::boundary::write_console(b"ry: no script source to compile\n", true);
        return 1;
    };
    let command_args = vec![
        "ry".to_owned(),
        format!("--file={path}"),
        "--args".to_owned(),
    ];
    if !start_script_session(command_args, flags) {
        return 1;
    }
    let keep_source = interp::session::keep_source();
    let written = interp::ahead::compile_script(&source, keep_source)
        .map_err(|unwind| {
            interp::session::report_toplevel(unwind);
            String::from("the script does not parse")
        })
        .and_then(|definitions| typed::file::write_script(&definitions, script_stamp(&source)))
        .and_then(|(bytes, written)| {
            std::fs::write(&output, bytes)
                .map_err(|failure| format!("cannot write {}: {failure}", output.display()))?;
            Ok(written)
        });
    interp::ahead::finish();
    finish_script_session();
    match written {
        Ok(written) => {
            let mut summary = format!(
                "typed code: closures={} written={}",
                written.closures, written.written
            );
            if !written.skipped.is_empty() {
                let left_out: Vec<String> = written
                    .skipped
                    .iter()
                    .map(|(reason, count)| format!("{reason} ({count})"))
                    .collect();
                summary.push_str(&format!(" (left out: {})", left_out.join(", ")));
            }
            summary.push('\n');
            crate::boundary::write_console(summary.as_bytes(), false);
            0
        }
        Err(reason) => {
            let message = format!("ry: the typed code was not written: {reason}\n");
            crate::boundary::write_console(message.as_bytes(), true);
            1
        }
    }
}

/// Runs R on ry's runtime the way `Rscript` does: starts the session (base R and the default
/// packages from the GNU R installation), attaches the package loader as `tools:ry`, evaluates
/// `input` and then the file at `path` (either may be null, and with both null it reads R code
/// from stdin, running each expression once it is complete), and returns the exit status: 0 on
/// success, 1 after an error, 2 when the session could not start. The `count` `arguments` are
/// the whole command line `commandArgs()` returns, program first, and `flags` are the
/// [`RUN_FLAGS`] bits. This is the entry point of `ry run --runtime ry`, `ry load` and the R
/// front ends of ry's R home.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ry_run(
    path: *const c_char,
    input: *const c_char,
    count: c_int,
    arguments: *const *const c_char,
    flags: c_int,
) -> c_int {
    apply_flags(flags);
    let path = (!path.is_null())
        .then(|| String::from_utf8_lossy(crate::strings::c_bytes(path)).into_owned());
    let input = (!input.is_null())
        .then(|| String::from_utf8_lossy(crate::strings::c_bytes(input)).into_owned());
    let mut command_args = Vec::new();
    for index in 0..count.max(0) as usize {
        let argument = *arguments.add(index);
        command_args.push(String::from_utf8_lossy(crate::strings::c_bytes(argument)).into_owned());
    }
    if flags & RUN_FLAG_GREETING != 0 {
        crate::boundary::write_console(interp::session::greeting().as_bytes(), false);
    }
    if !start_script_session(command_args, flags) {
        return 2;
    }
    let code = SCRIPT_CODE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some((code_path, offset, length)) = code {
        let source = SCRIPT_SOURCE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_deref()
            .map(script_stamp);
        // Without the source it was compiled from, the code has nothing to attach to.
        if let Some(stamp) = source {
            interp::interp().ahead.code = Some(interp::ahead::ScriptCode {
                path: code_path,
                offset,
                length,
                stamp,
            });
        }
    }
    if flags & RUN_FLAG_ECHO != 0 {
        let status = run_echoed(input.as_deref(), path.as_deref());
        finish_script_session();
        return status;
    }
    let mut outcome = interp::session::Outcome::Completed;
    if let Some(input) = &input {
        outcome = interp::session::run_text(input, "<input>");
    } else if path.is_none() {
        // Each expression runs as soon as it is complete, not once stdin ends: callr drives `R`
        // this way, writing a command and waiting for its result before it writes the next.
        let mut stdin = std::io::stdin().lock();
        outcome = interp::session::run_console(|_prompt| read_stdin_line(&mut stdin), true);
    }
    let source = SCRIPT_SOURCE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let (interp::session::Outcome::Completed, Some(path), Some(source)) =
        (&outcome, &path, &source)
    {
        outcome = interp::session::run_text(source, path);
    } else if let (interp::session::Outcome::Completed, Some(path)) = (&outcome, &path) {
        outcome = match std::fs::read(path) {
            Ok(bytes) => {
                interp::session::run_text(&interp::values::escape_invalid_bytes(&bytes), path)
            }
            Err(failure) => {
                let message = format!("Fatal error: cannot open file '{path}': {failure}\n");
                crate::boundary::write_console(message.as_bytes(), true);
                finish_script_session();
                return 2;
            }
        };
    }
    outcome = interp::session::end_script(outcome);
    finish_script_session();
    match outcome {
        interp::session::Outcome::Completed => 0,
        interp::session::Outcome::Failed => 1,
    }
}

/// Runs `input`, else the file at `path`, else stdin as GNU R's `R` does without `--no-echo`:
/// as console input, writing each prompt and the line read after it, so that the output
/// interleaves the code with what it prints. The first error halts, as in any
/// non-interactive console. Returns the exit status.
unsafe fn run_echoed(input: Option<&str>, path: Option<&str>) -> c_int {
    let text = match (input, path) {
        (Some(input), _) => Some(input.to_owned()),
        (None, Some(path)) => match std::fs::read(path) {
            Ok(bytes) => Some(interp::values::escape_invalid_bytes(&bytes).into_owned()),
            Err(failure) => {
                let message = format!("Fatal error: cannot open file '{path}': {failure}\n");
                crate::boundary::write_console(message.as_bytes(), true);
                return 2;
            }
        },
        (None, None) => None,
    };
    let mut lines = text.as_deref().map(|text| text.split_inclusive('\n'));
    let mut stdin = std::io::stdin().lock();
    let outcome = interp::session::run_console(
        |prompt| {
            crate::boundary::write_console(prompt.as_bytes(), false);
            let line = match &mut lines {
                Some(lines) => lines.next().map(str::to_owned),
                None => read_stdin_line(&mut stdin),
            };
            match &line {
                Some(echoed) => {
                    crate::boundary::write_console(echoed.as_bytes(), false);
                    if !echoed.ends_with('\n') {
                        crate::boundary::write_console(b"\n", false);
                    }
                }
                // GNU R ends the last `> ` prompt's line, but leaves a `+ ` prompt open before
                // its "unexpected end of input" error.
                None if prompt == "> " => crate::boundary::write_console(b"\n", false),
                None => {}
            }
            line
        },
        true,
    );
    match interp::session::end_script(outcome) {
        interp::session::Outcome::Completed => 0,
        interp::session::Outcome::Failed => 1,
    }
}

/// The next line of stdin, after flushing stdout so that whoever drives the process sees the
/// output of the previous line before it writes the next.
fn read_stdin_line(stdin: &mut std::io::StdinLock<'_>) -> Option<String> {
    use std::io::{BufRead, Write};
    if let Err(error) = std::io::stdout().flush() {
        let message = format!("ry: cannot write output: {error}\n");
        crate::boundary::write_console(message.as_bytes(), true);
    }
    let mut line = Vec::new();
    match stdin.read_until(b'\n', &mut line) {
        Ok(0) => None,
        Ok(_) => Some(String::from_utf8_lossy(&line).into_owned()),
        Err(error) => {
            let message = format!("ry: cannot read R input from stdin: {error}\n");
            crate::boundary::write_console(message.as_bytes(), true);
            None
        }
    }
}

const IMAGE_HOST: interp::image::ImageHost = interp::image::ImageHost {
    identity: env!("RY_RUNTIME_ID"),
    fixed_objects: crate::altrep::image_objects,
    environment: crate::loader_backend::build,
};

/// Writes the start-up image of the R home `R_HOME` names to the NUL-terminated `path`: starts a
/// session the slow way in this process's environment and saves it. `layout`, when not null,
/// names the directory of the touch profile that lays the image out (`interp::image::write`).
/// Returns 0 once written, and 1 after reporting why it was not. `ry-rcmd write-start-image`
/// calls this when a base tree is built, and when a home is assembled over a tree with no image
/// of this build; nothing else writes an image.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ry_write_start_image(path: *const c_char, layout: *const c_char) -> c_int {
    runtime();
    if report_missing_r_home() {
        return 1;
    }
    let path = std::path::PathBuf::from(
        std::ffi::CStr::from_ptr(path)
            .to_string_lossy()
            .into_owned(),
    );
    let layout = (!layout.is_null()).then(|| {
        std::path::PathBuf::from(
            std::ffi::CStr::from_ptr(layout)
                .to_string_lossy()
                .into_owned(),
        )
    });
    let written = interp::session::write_start_image(IMAGE_HOST, &path, layout.as_deref());
    interp::system::remove_session_temp_dir();
    match written {
        Ok(()) => 0,
        Err(unwind) => {
            interp::session::report_toplevel(unwind);
            1
        }
    }
}

/// Starts the session a script runs in: base R and the default packages, then the package
/// loader as `tools:ry`. Reports why and returns false when either does not load.
unsafe fn start_script_session(command_args: Vec<String>, flags: c_int) -> bool {
    runtime();
    if report_missing_r_home() {
        return false;
    }
    let options = interp::session::StartOptions {
        command_args,
        site_profile: flags & RUN_FLAG_SITE_PROFILE != 0,
        user_profile: flags & RUN_FLAG_USER_PROFILE != 0,
        environ: flags & RUN_FLAG_ENVIRON != 0,
        interactive: false,
        image: Some(IMAGE_HOST),
        build: env!("RY_RUNTIME_ID"),
    };
    if let Err(unwind) = interp::session::start(options) {
        interp::session::report_toplevel(unwind);
        crate::boundary::write_console(b"ry: base R did not load\n", true);
        return false;
    }
    // Attaching the loader runs R code at top level, which the boundary-call recorder would
    // otherwise take for the user's.
    if let Err(unwind) = interp::capture::without_recording(|| crate::loader_backend::attach()) {
        interp::session::report_toplevel(unwind);
        crate::boundary::write_console(b"ry: the package loader did not load\n", true);
        return false;
    }
    if let Some((heap::GcStressStart::Script, stress)) = heap::gc_stress_requested() {
        runtime()
            .heap
            .update_policy(|policy| policy.stress = stress);
    }
    // As under `Rscript`, SIGINT interrupts the script's evaluation, which R code can catch,
    // instead of killing the process.
    install_interrupt_handler();
    true
}

unsafe fn finish_script_session() {
    interp::session::finish();
    use std::io::Write;
    drop(std::io::stdout().flush());
}

/// Reads the client's next message for [`ry_debug_adapter`]: with `wait` nonzero it blocks,
/// otherwise it returns at once. Returns a pointer to the message's JSON text, valid until the
/// next call, and stores its length in `length`; null means no message is waiting, or with
/// `wait`, that the client is gone.
pub type DebugReceive =
    unsafe extern "C" fn(c_int, *mut usize, *mut std::ffi::c_void) -> *const c_char;

/// Sends one message's JSON text, of the given length, to the client.
pub type DebugSend = unsafe extern "C" fn(*const c_char, usize, *mut std::ffi::c_void);

/// Runs a Debug Adapter Protocol server on ry's runtime. `receive` and `send` carry the
/// protocol's messages as JSON text without their wire framing, and `data` is passed back to
/// both. The adapter answers the client until it launches a program, starts the session the
/// way [`ry_run`] does with the launch's arguments, runs the program under the debugger with
/// console output sent as `output` events, and returns the program's exit status once the client
/// disconnects: 2 when the session could not start or no program was launched. `flags` are the
/// [`RUN_FLAGS`] bits. This is the entry point of `ry debug-adapter`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ry_debug_adapter(
    receive: DebugReceive,
    send: DebugSend,
    data: *mut std::ffi::c_void,
    flags: c_int,
) -> c_int {
    apply_flags(flags);
    let channel = DebugChannel {
        receive,
        send,
        data,
        seq: std::rc::Rc::new(std::cell::Cell::new(0)),
    };
    let mut console = channel.clone();
    runtime().console = Box::new(move |text: &[u8], is_error: bool| {
        let category = if is_error { "stderr" } else { "stdout" };
        let output = String::from_utf8_lossy(text);
        interp::debugger::Transport::send(
            &mut console,
            serde_json::json!({
                "type": "event",
                "event": "output",
                "body": { "category": category, "output": output },
            }),
        );
    });
    let mut adapter = Box::new(interp::debugger::Adapter::new(Box::new(channel)));
    let Some(launch) = adapter.configure() else {
        runtime().console = Box::new(crate::boundary::default_console);
        return 2;
    };
    let mut command_args = vec![
        "ry".to_owned(),
        format!("--file={}", launch.program.display()),
        "--args".to_owned(),
    ];
    command_args.extend(launch.args.iter().cloned());
    if !start_script_session(command_args, flags) {
        adapter.fail("ry's runtime did not start");
        runtime().console = Box::new(crate::boundary::default_console);
        return 2;
    }
    let status = adapter.run(&launch);
    finish_script_session();
    // The console wrote through the host's `data`, which is only valid until this returns.
    runtime().console = Box::new(crate::boundary::default_console);
    status
}

/// The host's callbacks as the adapter's transport. Console output is sent through a copy, so
/// the copies share the message numbering.
#[derive(Clone)]
struct DebugChannel {
    receive: DebugReceive,
    send: DebugSend,
    data: *mut std::ffi::c_void,
    seq: std::rc::Rc<std::cell::Cell<u64>>,
}

impl interp::debugger::Transport for DebugChannel {
    fn receive(&mut self, wait: bool) -> Option<serde_json::Value> {
        loop {
            let mut length = 0;
            // SAFETY: the host promised a callback with this contract, valid for the session.
            let text = unsafe { (self.receive)(c_int::from(wait), &mut length, self.data) };
            if text.is_null() {
                return None;
            }
            // SAFETY: the callback returned `length` readable bytes at `text`.
            let bytes = unsafe { std::slice::from_raw_parts(text.cast::<u8>(), length) };
            match serde_json::from_slice(bytes) {
                Ok(message) => return Some(message),
                // A message that is not JSON cannot be answered, since it has no `seq` to
                // answer; the client sees no response, as for any lost message.
                Err(error) => {
                    let message = format!("ry: the debug client sent malformed JSON: {error}\n");
                    crate::boundary::default_console(message.as_bytes(), true);
                    if !wait {
                        return None;
                    }
                }
            }
        }
    }

    fn send(&mut self, mut message: serde_json::Value) {
        let seq = self.seq.get() + 1;
        self.seq.set(seq);
        if let Some(object) = message.as_object_mut() {
            object.insert("seq".to_owned(), serde_json::json!(seq));
        }
        let text = message.to_string();
        // SAFETY: as for `receive`.
        unsafe { (self.send)(text.as_ptr().cast(), text.len(), self.data) }
    }
}

/// Prints why no base R was found, and says whether one is missing. The session sources base
/// R's own R code first, so it cannot start without it.
fn report_missing_r_home() -> bool {
    match interp::system::missing_r_home() {
        Some(message) => {
            crate::boundary::write_console(message.as_bytes(), true);
            true
        }
        None => false,
    }
}

/// `ry_run` and `ry_repl` flag: inline type annotations become checks at function
/// boundaries. Off when the project turns inline annotations off.
pub const RUN_FLAG_ANNOTATION_CHECKS: c_int = 1 << 0;

/// Set when S4, R6 and Reference Class definitions in user code are allowed.
pub const RUN_FLAG_OBJECT_SYSTEMS: c_int = 1 << 1;

/// Set when the project is in strict mode, so the package loader binds pure constants lazily.
pub const RUN_FLAG_STRICT: c_int = 1 << 2;

/// `ry_run` flag: source the site profile, as GNU R does without `--vanilla` or
/// `--no-site-file`. `ry run` leaves it off; ry's R home's `bin/R` and `bin/Rscript` set it.
pub const RUN_FLAG_SITE_PROFILE: c_int = 1 << 3;

/// `ry_run` flag: source the user profile, as GNU R does without `--vanilla` or
/// `--no-init-file`.
pub const RUN_FLAG_USER_PROFILE: c_int = 1 << 4;

/// Set when the project turns the prelude off, so the standard library is reachable only as
/// `std::List.map`. Unlike the other switches it is set for the non-default, so `R CMD` and
/// every host that predates the setting keep the library in scope.
pub const RUN_FLAG_NO_PRELUDE: c_int = 1 << 5;

/// `ry_run` flag: compile the script's definitions before its first expression runs
/// (`ry run --aot`), instead of each at its first call.
pub const RUN_FLAG_AHEAD: c_int = 1 << 6;

/// `ry_run` flag: read the site and user `Renviron` files, as GNU R does without `--vanilla`
/// or `--no-environ`. Like the profiles, `ry run` leaves it off and ry's R home's front ends
/// set it.
pub const RUN_FLAG_ENVIRON: c_int = 1 << 7;

/// `ry_run` flag: run the input as GNU R's `R` does without `--no-echo`, echoing each line after
/// its prompt.
pub const RUN_FLAG_ECHO: c_int = 1 << 8;

/// `ry_run` flag: print GNU R's start-up greeting first, as `R` does without `--quiet` or
/// `--no-echo`.
pub const RUN_FLAG_GREETING: c_int = 1 << 9;

/// Every flag `ry_run` and `ry_repl` understand.
pub const RUN_FLAGS: c_int = RUN_FLAG_ANNOTATION_CHECKS
    | RUN_FLAG_OBJECT_SYSTEMS
    | RUN_FLAG_STRICT
    | RUN_FLAG_SITE_PROFILE
    | RUN_FLAG_USER_PROFILE
    | RUN_FLAG_NO_PRELUDE
    | RUN_FLAG_AHEAD
    | RUN_FLAG_ENVIRON
    | RUN_FLAG_ECHO
    | RUN_FLAG_GREETING;

unsafe fn apply_flags(flags: c_int) {
    runtime();
    interp::interp().annotations.enabled = flags & RUN_FLAG_ANNOTATION_CHECKS != 0;
    interp::set_object_systems(flags & RUN_FLAG_OBJECT_SYSTEMS != 0);
    interp::interp().prelude = flags & RUN_FLAG_NO_PRELUDE == 0;
    interp::interp().ahead.enabled = flags & RUN_FLAG_AHEAD != 0;
    crate::loader_backend::set_strict(flags & RUN_FLAG_STRICT != 0);
}

/// Reads one chunk of console input after showing `prompt`: writes at most `length - 1` bytes
/// and a NUL into `buffer`, and returns 1, or 0 at the end of input. The same contract as
/// GNU R's `R_ReadConsole` hook without its history flag.
pub type ReadConsole = unsafe extern "C" fn(*const c_char, *mut u8, c_int) -> c_int;

/// Runs ry's runtime as an interactive console: starts the session, attaches the package
/// loader as `tools:ry`, evaluates `startup` (null for none; an error in it is reported and the
/// console still opens), then reads input through `read` and evaluates it until the input
/// ends. Returns 0, or 2 when the session could not start. This is `ry run`'s console entry
/// point.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ry_repl(read: ReadConsole, startup: *const c_char, flags: c_int) -> c_int {
    apply_flags(flags);
    if report_missing_r_home() {
        return 2;
    }
    let startup = (!startup.is_null())
        .then(|| String::from_utf8_lossy(crate::strings::c_bytes(startup)).into_owned());
    let options = interp::session::StartOptions {
        command_args: vec!["ry".to_owned()],
        site_profile: flags & RUN_FLAG_SITE_PROFILE != 0,
        user_profile: flags & RUN_FLAG_USER_PROFILE != 0,
        environ: flags & RUN_FLAG_ENVIRON != 0,
        interactive: true,
        image: Some(IMAGE_HOST),
        build: env!("RY_RUNTIME_ID"),
    };
    if let Err(unwind) = interp::session::start(options) {
        interp::session::report_toplevel(unwind);
        crate::boundary::write_console(b"ry: base R did not load\n", true);
        return 2;
    }
    // Attaching the loader runs R code at top level, which the boundary-call recorder would
    // otherwise take for the user's.
    if let Err(unwind) = interp::capture::without_recording(|| crate::loader_backend::attach()) {
        interp::session::report_toplevel(unwind);
        crate::boundary::write_console(b"ry: the package loader did not load\n", true);
        return 2;
    }
    install_interrupt_handler();
    let mut buffer = vec![0u8; 64 * 1024];
    // The reader runs on the console's input thread, so the interpreter's thread answers an
    // editor's requests while the user types.
    let reader = move |prompt: &str| {
        use std::io::Write;
        if let Err(error) = std::io::stdout().flush() {
            crate::boundary::write_console(
                format!("ry: cannot write output: {error}\n").as_bytes(),
                true,
            );
        }
        // A prompt never holds a NUL, so the empty fallback is unreachable.
        let mut prompt = std::ffi::CString::new(prompt).unwrap_or_default();
        let mut input = Vec::new();
        // A line longer than the buffer arrives in several chunks; only the last one ends the
        // line, and the text is decoded once it is whole, so no character is split.
        loop {
            // SAFETY: `read` is the host's reader, which may run on any thread.
            if unsafe { read(prompt.as_ptr(), buffer.as_mut_ptr(), buffer.len() as c_int) } == 0 {
                return (!input.is_empty()).then(|| String::from_utf8_lossy(&input).into_owned());
            }
            let end = buffer
                .iter()
                .position(|&byte| byte == 0)
                .unwrap_or(buffer.len());
            input.extend_from_slice(&buffer[..end]);
            // A reader may stop one byte short of the contract's limit, so a chunk is taken as
            // cut off whenever it comes within two bytes of the buffer's end.
            if end + 2 < buffer.len() || input.ends_with(b"\n") {
                return Some(String::from_utf8_lossy(&input).into_owned());
            }
            prompt = std::ffi::CString::default();
        }
    };
    interp::console_server::install_reader(Box::new(reader));
    interp::console_server::start();
    // The reader is installed first so that `readline()` and `menu()` in the startup text read
    // the terminal, as they do in GNU R's `R -i`.
    if let Some(startup) = &startup {
        // `run_text` reports an error itself, and a failed startup load still leaves a console
        // the user can fix the package from.
        interp::capture::without_recording(|| interp::session::run_text(startup, "<startup>"));
    }
    interp::session::run_console(
        // SAFETY: the console reads on the interpreter's thread, at its top level.
        |prompt| unsafe { interp::console_server::read_line(prompt) },
        false,
    );
    // The console is over, so a failure of `.Last`, which is reported, changes nothing.
    interp::session::end_script(interp::session::Outcome::Completed);
    interp::console_server::finish();
    interp::session::finish();
    0
}

/// Starts analyzing the package at or above `path` (a NUL-terminated path) in the background
/// and returns at once, so a later `load_all()` of it finds the analysis done. `flags` are the
/// `RUN_FLAG_*` bits the session will start with. The console and `ry load` call this before
/// `ry_repl` or `ry_run`, which overlaps the analysis with loading base R.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ry_loader_prepare(path: *const c_char, flags: c_int) {
    if path.is_null() {
        return;
    }
    let path = String::from_utf8_lossy(crate::strings::c_bytes(path)).into_owned();
    crate::loader_backend::prepare(PathBuf::from(path), flags & RUN_FLAG_STRICT != 0);
}

/// Makes the package loader wait for `verdict` before the parts of a load that may have
/// effects, so the host can check the package while the definitions bind (see
/// `crate::loader_backend::set_verdict`). `ry load` calls it once, before [`ry_run`].
#[unsafe(no_mangle)]
pub extern "C" fn ry_loader_set_verdict(verdict: crate::loader_backend::Verdict) {
    crate::loader_backend::set_verdict(verdict);
}

/// Makes the package loader ask `check` before a load of a strict package runs anything,
/// `elaborate` for the text a load of a typed package runs, and `elaborate_source` for the text
/// of a file `source()` reads (see
/// `crate::loader_backend::set_check`). Every command that runs ry's runtime calls it once, before
/// [`ry_run`].
#[unsafe(no_mangle)]
pub extern "C" fn ry_loader_set_check(
    strict_config: crate::loader_backend::Check,
    check: crate::loader_backend::Check,
    elaborate: crate::loader_backend::Elaborate,
    elaborate_source: crate::loader_backend::ElaborateSource,
) {
    crate::loader_backend::set_check(strict_config, check, elaborate, elaborate_source);
}

/// Returns 1 when a package loaded in this session changed on disk since it was loaded, and 0
/// otherwise. ry's console asks before each command and reloads with `.ry_autoreload()`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ry_loader_changed() -> c_int {
    c_int::from(crate::loader_backend::changed())
}

/// SIGINT requests a user interrupt, which the evaluator delivers at its next interrupt check. At
/// the console the terminal is raw while it reads input, so Ctrl-C reaches the line editor then.
/// A process started with SIGINT ignored, such as a background job of a non-interactive shell,
/// keeps ignoring it, as GNU R's `init_signal_handlers` does.
#[cfg(unix)]
fn install_interrupt_handler() {
    extern "C" fn request_interrupt(_signal: c_int) {
        interp::unwind::request_interrupt();
    }
    // SAFETY: the handler only performs atomic stores, which are async-signal-safe.
    unsafe {
        let mut current: libc::sigaction = std::mem::zeroed();
        if libc::sigaction(libc::SIGINT, std::ptr::null(), &mut current) == 0
            && current.sa_sigaction == libc::SIG_IGN
        {
            return;
        }
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = request_interrupt as *const () as usize;
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut());
    }
}

#[cfg(not(unix))]
fn install_interrupt_handler() {}

unsafe fn installed_evaluator(what: &str) -> ApiResult<&'static dyn Evaluator> {
    evaluator().ok_or_else(|| {
        error(format!(
            "{what} needs ry's interpreter, which is not loaded"
        ))
    })
}

/// `R_ParseVector(text, n, status, srcfile)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn R_ParseVector(
    text: Sexp,
    count: c_int,
    status: *mut ParseStatus,
    srcfile: Sexp,
) -> Sexp {
    enter(|| {
        let outcome = installed_evaluator("R_ParseVector")?.parse(text, count, srcfile)?;
        if !status.is_null() {
            *status = outcome.status;
        }
        Ok(outcome.expressions)
    })
}

/// `R_ParseString(text)`: the single expression `text` holds.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn R_ParseString(text: *const c_char) -> Sexp {
    enter(|| parse_one(text))
}

unsafe fn parse_one(text: *const c_char) -> ApiResult<Sexp> {
    let charsxp = runtime()
        .heap
        .mk_char(crate::strings::c_bytes(text), Encoding::Utf8)?;
    let vector = crate::memory::scalar_string(charsxp)?;
    runtime().heap.root(vector);
    let nil = runtime().nil();
    let outcome = installed_evaluator("R_ParseString")?.parse(vector, -1, nil)?;
    if outcome.status != ParseStatus::Ok {
        return Err(error("parse error"));
    }
    match xlength(outcome.expressions)? {
        0 => Ok(nil),
        1 => Ok(outcome.expressions.element(0)),
        _ => Err(error("parse error: more than one expression")),
    }
}

/// `R_ParseEvalString(text, env)`: parses one expression and evaluates it, or with a C `NULL`
/// environment returns it unevaluated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn R_ParseEvalString(text: *const c_char, env: Option<Sexp>) -> Sexp {
    enter(|| {
        let expression = parse_one(text)?;
        let Some(env) = env else {
            return Ok(expression);
        };
        runtime().heap.root(expression);
        let _recorded = interp::capture::evaluating(|| env);
        eval(expression, env)
    })
}

/// Evaluates `package::function(arguments...)` in the global environment, which loads the
/// package's namespace when needed. The C API uses this for entry points that GNU R implements
/// by calling R code, such as the S4 class functions that call into `methods`.
pub unsafe fn call_namespaced(
    package: &str,
    function: &str,
    arguments: &[Sexp],
) -> ApiResult<Sexp> {
    let runtime = runtime();
    let nil = runtime.nil();
    let mut list = nil;
    for &argument in arguments.iter().rev() {
        list = runtime.heap.cons(argument, list)?;
        runtime.heap.root(list);
    }
    let colons = runtime.heap.install(b"::")?;
    let package = runtime.heap.install(package.as_bytes())?;
    let function = runtime.heap.install(function.as_bytes())?;
    let head = crate::lists::list_of(SexpType::Language, &[colons, package, function])?;
    runtime.heap.root(head);
    let call = runtime
        .heap
        .alloc_triple(SexpType::Language, head, list, nil)?;
    runtime.heap.root(call);
    let global = runtime.heap.known().global_env;
    installed_evaluator(&format!(
        "{}::{}",
        utf8_text(package.car())?,
        utf8_text(function.car())?
    ))?;
    eval(call, global)
}

/// `R_GetCurrentEnv()`: the environment code calling it runs in. Native code is called from a
/// closure's frame, which only the interpreter knows; without one it is the global environment.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn R_GetCurrentEnv() -> Sexp {
    enter(|| match evaluator() {
        Some(evaluator) => evaluator.current_env(),
        None => Ok(runtime().heap.known().global_env),
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn R_GetCurrentSrcref(skip: c_int) -> Sexp {
    enter(|| match evaluator() {
        Some(evaluator) => evaluator.current_srcref(skip),
        None => Ok(runtime().nil()),
    })
}

/// `R_GetSrcFilename(srcref)`: the file name recorded in a source reference's `srcfile`
/// environment, or `""`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn R_GetSrcFilename(srcref: Sexp) -> Sexp {
    enter(|| {
        let srcfile =
            crate::attributes::raw_attribute(srcref, crate::globals::R_SrcfileSymbol.get());
        let empty = || -> ApiResult<Sexp> {
            let blank = runtime().heap.known().blank_string;
            crate::memory::scalar_string(blank)
        };
        if srcfile.kind() != SexpType::Environment {
            return empty();
        }
        let filename = runtime().heap.install(b"filename")?;
        let value = crate::environments::frame_lookup(srcfile, filename)?;
        if value.kind() == SexpType::String {
            Ok(value)
        } else {
            empty()
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn R_dot_Last() {
    enter(|| match evaluator() {
        Some(evaluator) => evaluator.dot_last(),
        None => Ok(()),
    })
}

const INFIX: &[&str] = &[
    "+", "-", "*", "/", "^", "==", "!=", "<", ">", "<=", ">=", "&", "|", "&&", "||", "<-", "<<-",
    "=", "$", "@", ":", "~", "|>",
];

/// A compact deparser for error messages: symbols, constants and calls.
pub unsafe fn deparse(object: Sexp, depth: usize) -> String {
    if depth > 20 {
        return "...".into();
    }
    // The vector arms below read storage directly, so an ALTREP vector is expanded first.
    if object.is_altrep() {
        return match crate::altrep::materialize(object) {
            Ok(expanded) => {
                runtime().heap.root(expanded);
                deparse(expanded, depth)
            }
            Err(_) => format!("<{}>", object.kind().name()),
        };
    }
    match object.kind() {
        SexpType::Nil => "NULL".into(),
        SexpType::Symbol => utf8_text(object.car())
            .map(|text| text.into_owned())
            .unwrap_or_default(),
        SexpType::Language => {
            let head = deparse(object.car(), depth + 1);
            let mut arguments = Vec::new();
            let mut cell = object.cdr();
            while cell.kind() == SexpType::Pairlist {
                let value = deparse(cell.car(), depth + 1);
                if cell.tag().kind() == SexpType::Symbol {
                    let name = utf8_text(cell.tag().car())
                        .map(|text| text.into_owned())
                        .unwrap_or_default();
                    arguments.push(format!("{name} = {value}"));
                } else {
                    arguments.push(value);
                }
                cell = cell.cdr();
            }
            if object.car().kind() == SexpType::Symbol
                && arguments.len() == 2
                && INFIX.contains(&head.as_str())
            {
                let separator = if matches!(head.as_str(), "$" | "@" | ":") {
                    head.clone()
                } else {
                    format!(" {head} ")
                };
                return format!("{}{separator}{}", arguments[0], arguments[1]);
            }
            if head == "[" && !arguments.is_empty() {
                return format!("{}[{}]", arguments[0], arguments[1..].join(", "));
            }
            if head == "[[" && !arguments.is_empty() {
                return format!("{}[[{}]]", arguments[0], arguments[1..].join(", "));
            }
            format!("{head}({})", arguments.join(", "))
        }
        SexpType::String => {
            let elements: Vec<String> = (0..object.length() as usize)
                .map(|index| {
                    let element = object.element(index);
                    if element == runtime().heap.known().na_string {
                        "NA".into()
                    } else {
                        format!("{:?}", utf8_text(element).unwrap_or_default())
                    }
                })
                .collect();
            vector_literal(elements)
        }
        SexpType::Integer => {
            let elements: Vec<String> = object
                .slice::<i32>()
                .iter()
                .map(|&value| {
                    if value == NA_INTEGER {
                        "NA".into()
                    } else {
                        format!("{value}L")
                    }
                })
                .collect();
            vector_literal(elements)
        }
        SexpType::Real => vector_literal(
            object
                .slice::<f64>()
                .iter()
                .map(|&value| format_real(value))
                .collect(),
        ),
        SexpType::Logical => vector_literal(
            object
                .slice::<i32>()
                .iter()
                .map(|&value| match value {
                    NA_INTEGER => "NA".to_owned(),
                    0 => "FALSE".to_owned(),
                    _ => "TRUE".to_owned(),
                })
                .collect(),
        ),
        SexpType::Builtin | SexpType::Special => format!(
            ".Primitive(\"{}\")",
            primitive_name(object.primitive_index())
        ),
        kind => format!("<{}>", kind.name()),
    }
}

fn vector_literal(elements: Vec<String>) -> String {
    if elements.len() == 1 {
        elements.into_iter().next().unwrap_or_default()
    } else {
        format!("c({})", elements.join(", "))
    }
}

/// The name of the interpreter's primitive with this index.
pub unsafe fn primitive_name(index: u32) -> &'static str {
    interp::interp()
        .builtin(index)
        .map_or("<unknown primitive>", |definition| definition.name)
}

/// Whether base R's namespace loader exists. A host that never loads base R (the C API tests)
/// still has the interpreter, but no `loadNamespace` to call.
pub unsafe fn namespaces_loadable() -> ApiResult<bool> {
    let symbol = runtime().heap.install(b"loadNamespace")?;
    let base = runtime().heap.known().base_env;
    Ok(crate::environments::find_var(symbol, base)? != runtime().heap.known().unbound)
}
