//! The strict arguments of a typed function's call: those written in ry.
//!
//! An argument is written in ry when its code is a call of a function of ry's own packages, such
//! as `List.from_r(x)`, a list, record, tuple or tag literal, or a `match`. It is computed at
//! the call, however the body uses it, so the native tier can take its value at the entry.

use {
    crate::{
        bytecode::SOURCE,
        eval,
        handles::{
            self, Bytecode, Closure, Cx, Environment, Gc, Language, Local, Pairlist, Promise,
            Symbol,
        },
        unwind::R,
    },
    heap::object::gp,
    smallvec::SmallVec,
};

/// Computes the arguments of the call `call` of `function` that are written in ry, in the order
/// the call writes them. `environment` binds the arguments. A default is the callee's own code
/// and waits for the body to read it.
pub fn compute<'s>(
    context: &mut Cx<'s>,
    call: Local<'s>,
    function: Local<'s, Closure>,
    environment: Local<'s, Environment>,
) -> R<()> {
    // Rooted, because computing an argument can remove the binding of a later one.
    let mut own: SmallVec<[Local<'s, Promise>; 4]> = SmallVec::new();
    let mut keep = |argument: Gc<'_>| {
        if let Some(promise) = argument.downcast::<Promise>()
            && is_own(context, promise)
        {
            own.push(context.root(promise));
        }
    };
    let dots = handles::symbol(|symbols| symbols.dots);
    let mut formals = function.read(context).formals();
    while let Some(formal) = formals.downcast::<Pairlist>() {
        formals = formal.rest();
        let Some(name) = formal.tag().downcast::<Symbol>() else {
            continue;
        };
        let Some(binding) = handles::frame_binding(context, environment, name) else {
            continue;
        };
        if name.is(dots) {
            let mut rest = binding.content();
            while let Some((argument, _, following)) = handles::cell_fields(rest) {
                keep(argument);
                rest = following;
            }
        } else if !binding.has_flag(gp::BINDING_MISSING) {
            keep(binding.content());
        }
    }
    if own.len() > 1 {
        let written = |promise: &Local<'_, Promise>| {
            let source = source(argument_promise(promise.read(context)));
            let mut rest = call.read(context).downcast::<Language>()?.rest();
            let mut position = 0;
            while let Some((argument, _, following)) = handles::cell_fields(rest) {
                if argument.is(source) {
                    return Some(position);
                }
                position += 1;
                rest = following;
            }
            None
        };
        own.sort_by_key(written);
    }
    for promise in own {
        eval::promise_value(context, promise)?;
    }
    Ok(())
}

/// Whether `argument` is an uncomputed argument written in ry.
pub fn is_own<'c>(context: &'c Cx<'_>, argument: Gc<'c, Promise>) -> bool {
    let promise = argument_promise(argument);
    if !handles::is_unbound(promise.result()) {
        return false;
    }
    let Some(call) = source(promise).downcast::<Language>() else {
        return false;
    };
    let function = if let Some(name) = call.head().downcast::<Symbol>() {
        eval::promised_function(context, promise, name)
    } else {
        call.head()
            .downcast::<Language>()
            .and_then(|head| own_export(context, head))
    };
    function.is_some_and(|function| match function.downcast::<Closure>() {
        Some(closure) => own_namespace(context, handles::symbol(|symbols| symbols.ry))
            .is_some_and(|namespace| closure.environment().is(namespace)),
        None => handles::builtin_definition(function).is_ok_and(|definition| definition.own),
    })
}

/// The promise of the argument's code that `argument` is or stands for: a check that converts
/// binds a promise of the argument's promise (`annotations::enter`).
fn argument_promise(argument: Gc<'_, Promise>) -> Gc<'_, Promise> {
    let mut promise = argument;
    while let Some(inner) = promise.code().downcast::<Promise>() {
        promise = inner;
    }
    promise
}

fn source(promise: Gc<'_, Promise>) -> Gc<'_> {
    let code = promise.code();
    code.downcast::<Bytecode>()
        .and_then(handles::constants)
        .and_then(|constants| constants.get(SOURCE).copied())
        .unwrap_or(code)
}

/// The function that the call head `std::name` or `ry::name` reads.
fn own_export<'c>(context: &'c Cx<'_>, head: Gc<'c, Language>) -> Option<Gc<'c>> {
    if !head
        .head()
        .is(handles::symbol(|symbols| symbols.double_colon))
    {
        return None;
    }
    let (package, _, rest) = handles::cell_fields(head.rest())?;
    let (name, _, _) = handles::cell_fields(rest)?;
    let (package, name) = (package.downcast::<Symbol>()?, name.downcast::<Symbol>()?);
    if !matches!(package.name().bytes(), b"std" | b"ry") {
        return None;
    }
    let namespace = own_namespace(context, package)?;
    Some(handles::frame_binding(context, namespace, name)?.content())
}

/// The namespace of ry's package `name`, once the packages are attached.
fn own_namespace<'c>(context: &'c Cx<'_>, name: Gc<'c, Symbol>) -> Option<Gc<'c, Environment>> {
    handles::frame_binding(context, handles::namespace_registry(), name)?
        .content()
        .downcast()
}
