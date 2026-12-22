//! The interpreter's side of [`heap::handle`]: how a builtin written in safe Rust is entered, how
//! its arguments become handles, and safe forms of the value helpers such a builtin calls.
//!
//! A helper here wraps its raw counterpart in `values` or `coerce` and states why the handle
//! types make the call sound. `docs/src/content/docs/development/design/memory-safety.md` is
//! the design.

#![deny(unsafe_op_in_unsafe_fn)]

pub use heap::handle::{
    Alt, Atomic, Binding, Bytecode, Chars, Closure, Complex, Cx, Elements, Enclosing, Environment,
    Exact, Expression, Fresh, Gc, Held, I64, Identity, Integer, Item, Kind, Language, List, Local,
    LocalBinding, Logical, Owned, Pairlist, Pointer, Promise, Raw, Real, Step, Str, Symbol,
    Unfilled, Value, Vector,
};
use {
    crate::{
        PooledReference, TaskCallbackRoutine,
        base_fast_paths::{ClosureFrame, RoutineEntry},
        builtin_libraries::NativeCall,
        builtins::{Arg, BuiltinFn, Call},
        bytecode,
        coerce::coerce_vector,
        conditions, connections,
        unwind::{R, Unwind, error},
        values,
    },
    heap::{
        Heap,
        handle::Reroot,
        object::{NA_INTEGER, NA_LOGICAL, Sexp, SexpType, gp},
        strings::Encoding,
    },
    smallvec::SmallVec,
    std::{borrow::Cow, marker::PhantomData, ops::Range, ptr::NonNull, rc::Rc},
};

/// A builtin in safe Rust: it reaches the heap only through the context, and its arguments and
/// result are handles of the call's scope.
pub type SafeFn = for<'s> fn(&mut Cx<'s>, &Args<'_, 's>) -> R<Local<'s>>;

/// The raw entry of the safe builtin `$function`, for the builtin table, or with `native` of the
/// safe native routine `$function`, for a builtin library's routine table.
#[macro_export]
macro_rules! safe {
    (native $function:path) => {
        $crate::safe!(@entry $crate::builtin_libraries::NativeCall<'_>, $function)
    };
    ($function:path) => {
        $crate::safe!(@entry $crate::builtins::Call<'_>, $function)
    };
    (@entry $call:ty, $function:path) => {{
        unsafe fn entry(call: &$call) -> $crate::unwind::R<::heap::object::Sexp> {
            // SAFETY: the evaluator calls a builtin, and a foreign call a native routine, on
            // the interpreter's thread, with the call's arguments rooted.
            unsafe { $crate::handles::enter(call, $function) }
        }
        entry
    }};
}
/// The methods package's templates list, once the package has cached it.
pub fn methods_templates<'s>(context: &Cx<'s>) -> Local<'s> {
    // SAFETY: the interpreter's globals are traced, so the list they name is live, and the root
    // keeps it alive if they change.
    context.root(unsafe { Gc::<Value>::adopt(crate::interp().globals.methods_templates) })
}

/// Whether `x` and `y` are `identical()` under `flags`.
pub fn identical_with(
    _context: &mut Cx<'_>,
    x: Local<'_>,
    y: Local<'_>,
    flags: &crate::sort::IdenticalFlags,
) -> bool {
    // SAFETY: both are rooted, and comparing may expand an ALTREP object, which `&mut Cx`
    // permits.
    unsafe { crate::sort::identical(x.raw(), y.raw(), flags) }
}

pub use safe;

/// The arguments of the foreign call a safe native routine runs for.
pub type NativeArgs<'a, 's> = Args<'a, 's, NativeCall<'a>>;

/// Runs the safe builtin or native routine `body` for `call`.
///
/// # Safety
///
/// The caller is on the interpreter's thread, holds no reference into the heap, and keeps the
/// call's arguments rooted until this returns.
#[inline]
pub unsafe fn enter<'a, C: Invocation>(
    call: &'a C,
    body: impl for<'s> FnOnce(&mut Cx<'s>, &Args<'a, 's, C>) -> R<Local<'s>>,
) -> R<Sexp> {
    // SAFETY: the interpreter's heap lives as long as the process, and `body` cannot keep the
    // context or anything of its scope, because it must accept every `'s`.
    let mut context = unsafe { Cx::enter(NonNull::from(crate::heap())) };
    let arguments = Args {
        call,
        scope: PhantomData,
    };
    body(&mut context, &arguments).map(Local::raw)
}

/// The call a safe routine runs for: a builtin's, or the foreign call of a native routine,
/// whose arguments are the ones after `.NAME` and whose errors name the calling closure, as
/// GNU R's do.
pub trait Invocation {
    fn arguments(&self) -> &[Arg];
    fn error(&self, message: String) -> Unwind;
}

impl Invocation for Call<'_> {
    fn arguments(&self) -> &[Arg] {
        self.args
    }

    fn error(&self, message: String) -> Unwind {
        Call::error(self, message)
    }
}

impl Invocation for NativeCall<'_> {
    fn arguments(&self) -> &[Arg] {
        self.args
    }

    fn error(&self, message: String) -> Unwind {
        NativeCall::error(self, message)
    }
}

/// The arguments of the call a safe builtin or native routine runs for.
pub struct Args<'a, 's, C = Call<'a>> {
    call: &'a C,
    scope: PhantomData<fn(&'s ()) -> &'s ()>,
}

impl<'s, C: Invocation> Args<'_, 's, C> {
    pub fn len(&self) -> usize {
        self.call.arguments().len()
    }

    pub fn is_empty(&self) -> bool {
        self.call.arguments().is_empty()
    }

    /// The argument at `index`, or `NULL` past the last one.
    #[inline]
    pub fn value(&self, index: usize) -> Local<'s> {
        self.part(index, Part::Value)
    }

    /// The tag of the argument at `index`, `NULL` for an untagged one or past the last one.
    #[inline]
    pub fn tag(&self, index: usize) -> Local<'s> {
        self.part(index, Part::Tag)
    }

    /// An error reported against the call.
    pub fn error(&self, message: impl Into<String>) -> Unwind {
        self.call.error(message.into())
    }

    #[inline]
    fn part(&self, index: usize, part: Part) -> Local<'s> {
        let raw = match (self.call.arguments().get(index), part) {
            (None, _) => values::nil(),
            (Some(argument), Part::Value) => argument.value,
            (Some(argument), Part::Tag) => argument.tag,
        };
        // SAFETY: `enter`'s caller keeps every argument rooted for the call, which outlasts
        // `'s`, and a tag is a symbol or `NULL`, which the heap keeps for as long as it lives.
        unsafe { Local::adopt(raw) }
    }
}

#[derive(Clone, Copy)]
enum Part {
    Value,
    Tag,
}

/// Writes `bytes` to the standard output connection, or to the sink that diverts it.
pub fn write_output(_context: &mut Cx<'_>, bytes: &[u8]) {
    // SAFETY: writing to a sink may allocate or run a connection's methods, which `&mut Cx`
    // permits.
    unsafe { connections::write_output(bytes) }
}

/// Whether `value` is the empty argument, as an empty symbol in a call evaluates.
#[inline]
pub fn is_missing_argument(value: impl Pointer<Value>) -> bool {
    value.raw() == values::missing_arg()
}

// SAFETY: `Unwind::root` roots the call an error names and every value a jump carries.
unsafe impl Reroot for Unwind {
    fn reroot(&self, _heap: &mut Heap) {
        self.root();
    }
}

/// Roots the result of a raw call in the context's scope.
///
/// # Safety
///
/// `raw` is a live object, and nothing has allocated since the raw call returned it.
#[inline]
unsafe fn rooted<'s>(context: &Cx<'s>, raw: Sexp) -> Local<'s> {
    // SAFETY: the caller's contract, and a `Value` handle admits every object.
    context.root(unsafe { Gc::<Value>::adopt(raw) })
}

/// Whether the class attribute of `value` names `class`.
#[inline]
pub fn inherits(_context: &Cx<'_>, value: impl Pointer<Value>, class: &str) -> bool {
    // SAFETY: the handle is a live object, and the test only reads its class attribute.
    unsafe { values::inherits(value.raw(), class) }
}

/// The first element of a character vector as text, or `None` for `NA`, an empty vector and
/// any other type. The text borrows the context mutably because an ALTREP class may compute
/// the element, and then only the borrow keeps it alive.
#[inline]
pub fn first_string<'a>(_context: &'a mut Cx<'_>, value: Local<'_>) -> Option<Cow<'a, str>> {
    // SAFETY: the vector is rooted, an element read may run its class's method, which
    // `&mut Cx` permits, and nothing collects while the text borrows the context.
    unsafe { values::first_string(value.raw()) }
}

/// [`values::require_flag`]: an argument that must be `TRUE` or `FALSE`, named in the error.
pub fn required_flag(context: &mut Cx<'_>, value: Local<'_>, name: &str) -> R<bool> {
    match logical_scalar(context, value) {
        NA_LOGICAL => Err(error(format!("invalid '{name}' argument"))),
        flag => Ok(flag != 0),
    }
}

/// [`values::strict_flag`] of a builtin's argument.
pub fn strict_flag(_context: &mut Cx<'_>, arguments: &Args<'_, '_>, index: usize) -> R<bool> {
    // SAFETY: as for `logical_scalar`, and the call is rooted for as long as its arguments.
    unsafe { values::strict_flag(arguments.value(index).raw(), arguments.expression().raw()) }
}

/// The first element as a logical: `NA` for an empty vector or a type with no logical reading.
#[inline]
pub fn logical_scalar(_context: &mut Cx<'_>, value: Local<'_>) -> i32 {
    // SAFETY: the value is rooted, and reading an ALTREP's first element may allocate, which
    // `&mut Cx` permits.
    unsafe { values::as_logical_scalar(value.raw()) }
}

/// `value` as a standard vector of kind `T`: itself when it is one, its ALTREP class's
/// standard form when it is an ALTREP object of that type, and `None` for any other type.
#[inline(always)]
pub fn dense<'s, T: Vector>(context: &mut Cx<'s>, value: Local<'s>) -> R<Option<Local<'s, T>>> {
    if value.r_type() != T::TYPE {
        return Ok(None);
    }
    match value.standard::<T>() {
        Some(vector) => Ok(Some(vector)),
        None => expanded(context, value),
    }
}

/// The standard form of an ALTREP object of `T`'s type. It is compiled apart so that the test
/// for a standard vector inlines into each caller.
#[cold]
#[inline(never)]
fn expanded<'s, T: Vector>(context: &mut Cx<'s>, value: Local<'s>) -> R<Option<Local<'s, T>>> {
    Ok(materialize(context, value)?.standard::<T>())
}

/// A standard vector of `T` to read the elements of `value` from: itself when it is one, and
/// for an ALTREP object the vector its class keeps them in, or a copy when it keeps none. A
/// class's vector carries attributes that are not the object's, and the class writes it in
/// place later, so the caller reads its elements and neither writes nor keeps it. `None` for
/// any other type.
#[inline(always)]
pub fn elements_of<'s, T: Vector>(
    context: &mut Cx<'s>,
    value: Local<'s>,
) -> R<Option<Local<'s, T>>> {
    if value.r_type() != T::TYPE {
        return Ok(None);
    }
    match value.standard::<T>() {
        Some(vector) => Ok(Some(vector)),
        None => stored(context, value),
    }
}

/// [`elements_of`] for an ALTREP object of `T`'s type.
#[cold]
#[inline(never)]
fn stored<'s, T: Vector>(context: &mut Cx<'s>, value: Local<'s>) -> R<Option<Local<'s, T>>> {
    let Some(object) = value.downcast::<Alt>() else {
        return Ok(None);
    };
    let vector = (crate::interp().hooks.altrep_storage)(context, object)?;
    Ok(vector.standard::<T>())
}

/// Whether the class of an ALTREP vector holds its elements in memory already, as a wrapper
/// does, so reading them expands and copies nothing.
pub fn holds_elements(context: &mut Cx<'_>, vector: Local<'_, Alt>) -> R<bool> {
    Ok((crate::interp().hooks.altrep_dataptr_or_null)(context, vector)?.is_some())
}

/// `value` as a standard character vector, coerced as `as.character` coerces when it is of
/// another type.
#[inline(always)]
pub fn character_vector<'s>(context: &mut Cx<'s>, value: Local<'s>) -> R<Local<'s, Str>> {
    coerced(context, value)
}

/// `value` as a standard integer vector, coerced as `as.integer` coerces when it is of another
/// type.
#[inline(always)]
pub fn integer_vector<'s>(context: &mut Cx<'s>, value: Local<'s>) -> R<Local<'s, Integer>> {
    coerced(context, value)
}

#[inline(always)]
fn coerced<'s, T: Vector>(context: &mut Cx<'s>, value: Local<'s>) -> R<Local<'s, T>> {
    let vector = if value.r_type() == T::TYPE {
        value
    } else {
        // SAFETY: the value is rooted, and coercion allocates, which `&mut Cx` permits.
        let coerced = unsafe { coerce_vector(value.raw(), T::TYPE)? };
        // SAFETY: coercion returned a live object and nothing has allocated since.
        unsafe { rooted(context, coerced) }
    };
    dense::<T>(context, vector)?
        .ok_or_else(|| error("internal error: a coerced vector has no standard form"))
}

/// The first element as an integer: `NA` for an empty vector or a type with no integer reading.
#[inline]
pub fn integer_scalar(_context: &mut Cx<'_>, value: Local<'_>) -> i32 {
    // SAFETY: the value is rooted, and reading an ALTREP's first element may allocate, which
    // `&mut Cx` permits.
    unsafe { values::as_integer_scalar(value.raw()) }
}

/// [`integer_scalar`] with the coercion warnings of GNU R's `asInteger`: text that is no number
/// and a double outside the integer range warn.
#[inline]
pub fn integer_scalar_warning(_context: &mut Cx<'_>, value: Local<'_>) -> R<i32> {
    // SAFETY: the value is rooted, and a warning may run a calling handler, which `&mut Cx`
    // permits.
    unsafe { values::as_integer_scalar_warning(value.raw()) }
}

/// GNU R's `asVecSize`: a vector length from the first element of a number or string, or -1 for
/// any other value, which the caller refuses.
pub fn vector_size(_context: &mut Cx<'_>, value: Local<'_>) -> R<i64> {
    // SAFETY: the value is rooted, and a warning may run a calling handler, which `&mut Cx`
    // permits.
    unsafe { crate::random::vector_size(value.raw()) }
}

/// The shared `TRUE`, `FALSE` or `NA` the heap keeps for as long as it lives.
#[inline]
pub fn logical_constant<'s>(_context: &Cx<'s>, value: i32) -> R<Local<'s>> {
    // SAFETY: the shared logical values are permanent roots of the heap.
    Ok(unsafe { Local::adopt(values::scalar_logical(value)?) })
}

/// A new integer vector of one element.
#[inline]
pub fn integer<'s>(context: &mut Cx<'s>, value: i32) -> R<Local<'s>> {
    Ok(context.scalar::<Integer>(value)?.finish().value())
}

/// A copy of `vector` with its own element storage, which the caller may fill or change. List
/// elements and attribute values are shared with the original.
pub fn shallow_duplicate<'s, T: Vector>(
    context: &mut Cx<'s>,
    vector: Local<'_, T>,
) -> R<Fresh<'s, T>> {
    let copy = copy_storage(context, vector.value(), false)?;
    finish_copy(context, vector.value(), copy, false, false)?;
    // SAFETY: the copy of a standard vector is a new standard vector of its type that only
    // this handle reaches.
    Ok(unsafe { Fresh::adopt(copy.raw()) })
}

/// A copy of `vector` all the way down: its own element storage, and its own copies of the
/// vectors and pairlists its elements and attributes hold.
pub fn duplicate<'s, T: Vector>(context: &mut Cx<'s>, vector: Local<'_, T>) -> R<Fresh<'s, T>> {
    let copy = copy_storage(context, vector.value(), true)?;
    finish_copy(context, vector.value(), copy, true, false)?;
    // SAFETY: as for `shallow_duplicate`.
    Ok(unsafe { Fresh::adopt(copy.raw()) })
}

/// A copy of `value` for a caller that changes only its attributes. For a long vector it is
/// an ALTREP wrapper that shares the elements, so the result is a plain value: reaching element
/// storage takes `dense`, and writing elements takes `shallow_duplicate`.
pub fn attribute_copy<'s>(context: &mut Cx<'s>, value: Local<'_>) -> R<Owned<'s>> {
    let wrappable = matches!(
        value.r_type(),
        SexpType::Integer
            | SexpType::Logical
            | SexpType::Real
            | SexpType::Complex
            | SexpType::Raw
            | SexpType::String
            | SexpType::List
    );
    // An Array's kernels read its storage directly, which a wrapper does not have.
    if !wrappable || is_array(value) || length(context, value) < values::WRAP_THRESHOLD {
        return shallow_copy(context, value);
    }
    let value = inner(context, value);
    let wrapper = (crate::interp().hooks.altrep_wrap)(context, value)?;
    // SAFETY: the wrapper is new, so only this handle reaches it whatever reference count it
    // reports, and clearing a header bit allocates nothing.
    unsafe {
        wrapper.raw().set_array(false);
        Ok(Owned::assume(wrapper))
    }
}

/// A copy of `value` all the way down, as GNU R's `duplicate` makes it: vectors and pairlists
/// are copied to the bottom, while environments, symbols, promises and external objects are
/// shared. One of ry's Arrays becomes a plain R vector, because whoever copies is about to
/// write, and a builtin or C code may write a missing value or an attribute that an Array
/// cannot hold; Arrays nested inside a copied list keep the bit, since nothing writes into
/// them. An object that is never copied is itself, as for [`shallow_copy`].
pub fn deep_copy<'s>(context: &mut Cx<'s>, value: Local<'_>) -> R<Owned<'s>> {
    let copy = match copy_of(context, value, true, false)? {
        Some(copy) => copy,
        None => inner(context, value),
    };
    // SAFETY: as for `shallow_copy`.
    Ok(unsafe { Owned::assume(copy) })
}

/// The copy a replacement function such as `attr<-` or `[<-` works on when its target is
/// shared: [`attribute_copy`], except that an ALTREP instance only a variable holds becomes a new
/// instance of its class over the same data. Every package instance counts as shared, so that an
/// element write copies it into ordinary storage, which means GNU R's in-place change of an
/// unshared instance's attributes is a copy here, and it must keep the class, and with it
/// methods such as `Serialized_state`. A shared instance is copied as GNU R copies it: through
/// the class's `Duplicate` or into ordinary storage below 64 elements, under a wrapper from 64.
pub fn replacement_copy<'s>(context: &mut Cx<'s>, value: Local<'_>) -> R<Owned<'s>> {
    let Some(instance) = value.downcast::<Alt>() else {
        return attribute_copy(context, value);
    };
    if instance
        .references()
        .is_none_or(|references| references > 1)
    {
        if length(context, value) < values::WRAP_THRESHOLD
            && let Some(copy) = (crate::interp().hooks.altrep_duplicate)(context, instance)?
        {
            return Ok(copy);
        }
        return attribute_copy(context, value);
    }
    // SAFETY: the instance is rooted, so its class and data, which the new instance shares,
    // stay alive while it allocates, as `&mut Cx` permits, and it is rooted before anything
    // else allocates.
    let twin = unsafe {
        let raw = instance.raw();
        let twin = crate::heap().alloc_altrep(raw.kind(), raw.tag(), raw.car(), raw.cdr())?;
        twin.mark_always_shared();
        rooted(context, twin)
    };
    let attributes = instance.value().attributes(context);
    if attributes.r_type() != SexpType::Nil {
        let attributes = context.root(attributes);
        let copied = copy_of(context, attributes, false, true)?.unwrap_or(attributes);
        // SAFETY: the instance is new, so only this handle reaches it, and the list is rooted.
        unsafe { crate::heap().set_attrib(twin.raw(), copied.raw()) };
    }
    // SAFETY: as above, setting header bits allocates nothing, and the instance is new, so only
    // this handle reaches it.
    unsafe {
        let raw = instance.raw();
        twin.raw().set_object(raw.is_object());
        twin.raw().set_gp(raw.gp() & gp::S4_OBJECT);
        Ok(Owned::assume(twin))
    }
}

/// The copy GNU R's `duplicate` (`deep`) or `shallow_duplicate` makes of `value`, or `None` for
/// an object that is never copied (an environment, a symbol, a promise, a string, an external
/// pointer, compiled code), which is shared as it is. `keep_array` keeps the Array bit, which a
/// copy drops at the top level only ([`deep_copy`] says why).
fn copy_of<'s>(
    context: &mut Cx<'s>,
    value: Local<'_>,
    deep: bool,
    keep_array: bool,
) -> R<Option<Local<'s>>> {
    let copy = match value.r_type() {
        SexpType::Nil
        | SexpType::Symbol
        | SexpType::Environment
        | SexpType::Special
        | SexpType::Builtin
        | SexpType::Promise
        | SexpType::ExternalPtr
        | SexpType::WeakRef
        | SexpType::Char
        | SexpType::Binding
        | SexpType::Bytecode => return Ok(None),
        SexpType::Pairlist | SexpType::Language | SexpType::Dots => {
            copy_cells(context, value, deep)?
        }
        SexpType::Closure => copy_closure(context, value)?,
        // SAFETY: a new S4 object holds nothing, and it is rooted before anything else
        // allocates.
        SexpType::Object => unsafe {
            let nil = values::nil();
            rooted(
                context,
                crate::heap().alloc_triple(SexpType::Object, nil, nil, nil)?,
            )
        },
        kind if kind.is_vector() => copy_storage(context, value, deep)?,
        _ => return Ok(None),
    };
    finish_copy(context, value, copy, deep, keep_array)?;
    Ok(Some(copy))
}

/// Gives the new `copy` the attributes of `value`, copied as deep as the copy is, and its
/// object and S4 bits, with its Array bit under `keep_array`.
#[inline]
fn finish_copy(
    context: &mut Cx<'_>,
    value: Local<'_>,
    copy: Local<'_>,
    deep: bool,
    keep_array: bool,
) -> R<()> {
    let attributes = value.attributes(context);
    let copied = if attributes.r_type() == SexpType::Nil {
        None
    } else {
        let attributes = context.root(attributes);
        Some(copy_of(context, attributes, deep, true)?.unwrap_or(attributes))
    };
    // SAFETY: the copy is new, so only its handle reaches it, the list is rooted, and setting
    // the attributes and header bits allocates nothing.
    unsafe {
        let (from, to) = (value.raw(), copy.raw());
        if let Some(copied) = copied {
            crate::heap().set_attrib(to, copied.raw());
        }
        to.set_object(from.is_object());
        to.set_array(keep_array && from.is_array());
        to.set_gp(from.gp() & gp::S4_OBJECT);
    }
    Ok(())
}

/// A new vector of `value`'s type with its elements, which for a list under `deep` are copies
/// of its elements. An ALTREP vector's elements are those of its expanded form.
#[inline]
fn copy_storage<'s>(context: &mut Cx<'s>, value: Local<'_>, deep: bool) -> R<Local<'s>> {
    let value = inner(context, value);
    let source = materialize(context, value)?;
    let kind = source.r_type();
    let deep = deep && matches!(kind, SexpType::List | SexpType::Expression);
    // SAFETY: the source is a rooted standard vector of `kind`, the copy is a new one of its
    // length that is rooted before anything else allocates, and the copied slots are in
    // bounds of both. A list's or character vector's slots are counted as references once.
    let copy = unsafe {
        let heap = crate::heap();
        let raw = source.raw();
        let count = raw.length() as usize;
        match kind {
            SexpType::String | SexpType::List | SexpType::Expression => {
                let copy = rooted(context, heap.alloc_vector(kind, count as isize)?);
                if !deep {
                    heap.copy_elements(copy.raw(), 0, raw, 0, count);
                }
                copy
            }
            _ => {
                let size = kind.element_size().unwrap_or(0);
                let copy = rooted(context, heap.alloc_vector_uninit(kind, count)?);
                std::ptr::copy_nonoverlapping(
                    raw.data().cast_const(),
                    copy.raw().data(),
                    count * size,
                );
                copy
            }
        }
    };
    if deep {
        match (source.standard::<List>(), source.standard::<Expression>()) {
            (Some(source), _) => copy_elements_deep(context, source, copy)?,
            (_, Some(source)) => copy_elements_deep(context, source, copy)?,
            _ => return Err(error("internal error: a list without a standard form")),
        }
    }
    Ok(copy)
}

/// Stores a deep copy of each element of `source` in the new vector `copy`, one scope per
/// element, so that a long list holds no root for the elements it has stored.
fn copy_elements_deep<'s, T: Elements<Element = Value>>(
    context: &mut Cx<'s>,
    source: Local<'s, T>,
    copy: Local<'s>,
) -> R<()> {
    // SAFETY: the copy is a new standard vector of `T` that only this function writes.
    let mut copy = unsafe { Fresh::<T>::adopt(copy.raw()) };
    for index in 0..source.len() {
        context.scope_reading(|context, enclosing| {
            let element = context.root(enclosing.pass(source).get(context, index));
            let element = copy_of(context, element, true, true)?.unwrap_or(element);
            copy.set(context, index, element);
            Ok::<(), Unwind>(())
        })?;
    }
    Ok(())
}

/// A copy of the cells of the pairlist or call `list`, each holding its value, or under `deep`
/// a copy of it, with its tag. A cell's attributes come along with it, but the first cell's are
/// the list's own, which [`finish_copy`] copies.
fn copy_cells<'s>(context: &mut Cx<'s>, list: Local<'_>, deep: bool) -> R<Local<'s>> {
    let mut cells = Cells::new(list.r_type());
    let mut cell = inner(context, list);
    let mut first = true;
    while let Some((head, tag, rest)) = cell_fields(cell.read(context)) {
        let rest = context.root(rest);
        if deep {
            let (head, tag) = (context.root(head), context.root(tag));
            let value = copy_of(context, head, true, true)?.unwrap_or(head);
            cells.push(context, tag, value)?;
        } else {
            cells.push_cell(context, cell)?;
        }
        let attributes = cell.attributes(context);
        if !first && attributes.r_type() != SexpType::Nil {
            let attributes = context.root(attributes);
            let attributes = if deep {
                copy_of(context, attributes, true, true)?.unwrap_or(attributes)
            } else {
                attributes
            };
            cells.set_last_attributes(context, attributes);
        }
        first = false;
        cell = rest;
    }
    Ok(cells
        .finish()
        .ok_or_else(|| error("internal error: a copy of a pairlist without cells"))?
        .finish())
}

/// GNU R's `getAttrib(list, R_NamesSymbol)` for a pairlist, call or `...`: its cells' tags as a
/// character vector, blank where a cell has none, or `NULL` when no cell has a tag.
pub fn pairlist_names<'s>(context: &mut Cx<'s>, list: Local<'_>) -> R<Local<'s>> {
    let (count, tagged) = cell_entries(list.read(context))
        .fold((0, false), |(count, tagged), (_, tag)| {
            (count + 1, tagged || tag.r_type() != SexpType::Nil)
        });
    if !tagged {
        return Ok(null());
    }
    let names = context.alloc_unfilled::<Str>(count)?;
    let names = names.fill_elements(
        context,
        cell_entries(list.read(context)).map(|(_, tag)| match tag.downcast::<Symbol>() {
            Some(symbol) => symbol.name(),
            None => blank(),
        }),
    );
    Ok(names.finish().value())
}

/// Whether `value` is a double `c(NA, n)`, the form `.set_row_names(n)` computes, which GNU R's
/// `row_names_gets` stores as the integer compact form.
fn is_compact_row_names(context: &mut Cx<'_>, value: Local<'_>) -> R<bool> {
    if value.r_type() != SexpType::Real {
        return Ok(false);
    }
    let value = inner(context, value);
    Ok(dense::<Real>(context, value)?
        .is_some_and(|real| matches!(real.as_slice(context), &[first, _] if first.is_nan())))
}

/// The new vector `vector` as a value handle, for the attribute helpers that also change the
/// objects a caller owns.
#[inline(always)]
fn fresh_value<'s, T: Vector>(vector: &Fresh<'s, T>) -> Local<'s> {
    // SAFETY: a new vector is rooted for its scope, and the caller holds it mutably.
    unsafe { Local::adopt(vector.raw()) }
}

/// A copy of a closure over the same formals, body (its shared compiled form, when it has
/// one) and environment.
fn copy_closure<'s>(context: &mut Cx<'s>, closure: Local<'_>) -> R<Local<'s>> {
    // SAFETY: the closure is rooted, which keeps its formals, body and environment alive, and
    // the shared compiled body is kept by the table of bodies. The copy is rooted before
    // anything else allocates, and counting it in a move may allocate, which `&mut Cx`
    // permits.
    unsafe {
        let raw = closure.raw();
        let body = crate::bytecode::body_to_copy(raw)?;
        let copy = rooted(
            context,
            crate::heap().alloc_triple(SexpType::Closure, raw.car(), body, raw.tag())?,
        );
        // The copy captures the same frame, so a move must count it as it counts the original.
        crate::moves::created_closure(copy.raw())?;
        Ok(copy)
    }
}

/// `value` as a value of the context's scope, which its own scope encloses: scopes nest, and
/// only the innermost one's context can be used, so the scope of every handle in reach stays
/// open until the context's ends.
#[inline(always)]
fn inner<'s>(_context: &Cx<'s>, value: Local<'_>) -> Local<'s> {
    // SAFETY: the reasoning above.
    unsafe { Local::adopt(value.raw()) }
}

/// The value, tag and rest of a pairlist, call or `...` cell, or `None` for any other object.
#[inline]
pub fn cell_fields(cell: Gc<'_>) -> Option<(Gc<'_>, Gc<'_>, Gc<'_>)> {
    if !matches!(
        cell.r_type(),
        SexpType::Pairlist | SexpType::Language | SexpType::Dots
    ) {
        return None;
    }
    let raw = cell.raw();
    // SAFETY: the cell is live for the borrow, so are its fields, and reading them allocates
    // nothing.
    unsafe {
        Some((
            Gc::adopt(raw.car()),
            Gc::adopt(raw.tag()),
            Gc::adopt(raw.cdr()),
        ))
    }
}

/// The value and tag of each cell of a pairlist, call or `...`, in order.
fn cell_entries(list: Gc<'_>) -> impl Iterator<Item = (Gc<'_>, Gc<'_>)> {
    let mut cell = list;
    std::iter::from_fn(move || {
        let (head, tag, rest) = cell_fields(cell)?;
        cell = rest;
        Some((head, tag))
    })
}

/// A pairlist, call or `...` built front to back, so that its items need not be collected
/// first.
pub struct Cells<'s> {
    kind: SexpType,
    head: Option<Owned<'s>>,
    /// The cell pushed last, which the rooted head reaches.
    last: Sexp,
}

impl<'s> Cells<'s> {
    pub fn new(kind: SexpType) -> Self {
        assert!(
            matches!(
                kind,
                SexpType::Pairlist | SexpType::Language | SexpType::Dots
            ),
            "a pairlist kind"
        );
        Self {
            kind,
            head: None,
            last: values::nil(),
        }
    }

    /// Appends a cell that holds `value` with the tag `tag`.
    #[inline]
    pub fn push(&mut self, context: &mut Cx<'s>, tag: Local<'_>, value: Local<'_>) -> R<()> {
        let heap = crate::heap();
        let nil = values::nil();
        // SAFETY: the tag and value are rooted while the cell allocates, as `&mut Cx` permits.
        // The first cell is rooted as the head, and each later one is linked to the cell
        // before it, which the head reaches, before anything else allocates. Only this builder
        // reaches the cells.
        unsafe {
            if self.head.is_none() {
                let cell = heap.alloc_triple(self.kind, value.raw(), nil, tag.raw())?;
                self.head = Some(Owned::assume(rooted(context, cell)));
                self.last = cell;
            } else {
                let cell = heap.alloc_triple(SexpType::Pairlist, value.raw(), nil, tag.raw())?;
                heap.set_cdr(self.last, cell);
                self.last = cell;
            }
        }
        Ok(())
    }

    /// Appends a cell that holds the value of the cell `source` with its tag. The rooted cell
    /// keeps both alive, so they need no roots of their own.
    pub fn push_cell(&mut self, context: &mut Cx<'s>, source: Local<'_>) -> R<()> {
        let Some((value, tag, _)) = cell_fields(source.read(context)) else {
            return Err(error(
                "internal error: a cell to copy that is not a pairlist cell",
            ));
        };
        // SAFETY: the source cell holds the value and the tag through the allocation, and the
        // new cell is linked as in `push`.
        let (value, tag) = unsafe { (Local::adopt(value.raw()), Local::adopt(tag.raw())) };
        self.push(context, tag, value)
    }

    /// Gives the first cell the attribute list `attributes`, as a call's attributes sit on its
    /// first cell.
    /// An empty list has no cell to carry them, so they are dropped.
    pub fn set_first_attributes(&mut self, _context: &mut Cx<'s>, attributes: Local<'_>) {
        let Some(head) = &self.head else {
            return;
        };
        // SAFETY: the cell is one of the builder's, which only it reaches, and the list is
        // rooted.
        unsafe { crate::heap().set_attrib(head.get().raw(), attributes.raw()) }
    }

    /// Gives the cell pushed last the attribute list `attributes`.
    pub fn set_last_attributes(&mut self, _context: &mut Cx<'s>, attributes: Local<'_>) {
        assert!(
            self.head.is_some(),
            "attributes for a cell before the first push"
        );
        // SAFETY: the cell is one of the builder's, which only it reaches, and the list is
        // rooted.
        unsafe { crate::heap().set_attrib(self.last, attributes.raw()) }
    }

    /// The first cell, which reaches the others, or `None` before the first push.
    pub fn finish(self) -> Option<Owned<'s>> {
        self.head
    }
}

/// The symbol a string names, as GNU R's `installTrChar` gives it: a string in another
/// encoding names the symbol of its UTF-8 text. Two names are the same name exactly when their
/// symbols are the same object.
#[inline]
pub fn install<'s>(context: &mut Cx<'s>, name: Local<'_, Chars>) -> R<Local<'s, Symbol>> {
    // SAFETY: the string is rooted.
    unsafe { install_raw(context, name.raw()) }
}

/// [`install`] for element `at` of `names`, which the rooted vector keeps alive, so the name
/// needs no root of its own.
#[inline(always)]
pub fn install_element<'s>(
    context: &mut Cx<'s>,
    names: Local<'_, Str>,
    at: usize,
) -> R<Local<'s, Symbol>> {
    let name = names.get(context, at).raw();
    // SAFETY: the vector is rooted and holds the string.
    unsafe { install_raw(context, name) }
}

/// # Safety
///
/// `name` is a `CHARSXP` that stays alive through an allocation.
#[inline(always)]
unsafe fn install_raw<'s>(_context: &mut Cx<'s>, name: Sexp) -> R<Local<'s, Symbol>> {
    // SAFETY: interning a symbol may allocate, which `&mut Cx` permits. A cached ASCII string
    // names its symbol as it is, so the common name skips the translation.
    let symbol = unsafe {
        if name.has_gp(gp::ASCII) && name.has_gp(gp::CACHED) && name.length() > 0 {
            crate::heap().install_char(name)?
        } else if name == values::na_string() {
            values::install("NA")?
        } else {
            values::refuse_bytes_in(name)?;
            values::install(&values::char_str(name))?
        }
    };
    // SAFETY: both calls return a symbol, and the symbol table keeps every symbol alive.
    Ok(unsafe { Local::adopt(symbol) })
}

/// Whether two strings hold the same text, whatever their encoding marks. `NA` equals only
/// `NA`.
#[inline]
pub fn same_text(left: Gc<'_, Chars>, right: Gc<'_, Chars>) -> bool {
    // SAFETY: both strings are live, and the comparison only reads them.
    unsafe { values::same_string(left.raw(), right.raw()) }
}

/// Whether `==` holds for two strings, neither of them `NA`: they are one object, or their text
/// is the same under different encoding marks and neither is marked as bytes.
///
/// Strings intern by bytes and encoding, so a native string and a UTF-8 one with the same bytes
/// are distinct objects, and so are a latin1 string and its UTF-8 translation. GNU R's `Seql`
/// calls both pairs equal because it compares their UTF-8 translations.
#[inline]
pub fn equal_strings(left: Gc<'_, Chars>, right: Gc<'_, Chars>) -> bool {
    left.raw() == right.raw() || same_text_under_marks(left, right)
}

/// [`equal_strings`] for two distinct objects.
fn same_text_under_marks(left: Gc<'_, Chars>, right: Gc<'_, Chars>) -> bool {
    if left.has_mark(gp::BYTES) || right.has_mark(gp::BYTES) {
        return false;
    }
    // Two distinct strings of the same encoding differ in their bytes, which keeps `x == "a"`
    // from decoding every element.
    if [gp::LATIN1, gp::UTF8]
        .iter()
        .all(|&mark| left.has_mark(mark) == right.has_mark(mark))
    {
        return false;
    }
    // Outside a UTF-8 locale, GNU R reads a non-ASCII string of unknown encoding as native bytes
    // that do not translate to the text of a marked string.
    let native_non_ascii = |string: Gc<'_, Chars>| {
        !string.has_mark(gp::LATIN1 | gp::UTF8) && !string.bytes().is_ascii()
    };
    if (native_non_ascii(left) || native_non_ascii(right))
        && !crate::platform::native_codeset().eq_ignore_ascii_case("UTF-8")
    {
        return false;
    }
    text(left) == text(right)
}

/// The cross-check behind [`values::same_string`]'s identity rule: a cached ASCII string is the
/// only string that holds its text, so a different string with the same text means some path
/// made a `CHARSXP` without the string cache. `NA` is uncached and spells "NA".
#[cold]
#[inline(never)]
pub fn assert_distinct_text(left: Gc<'_, Chars>, right: Gc<'_, Chars>) {
    assert!(
        is_na(left) || is_na(right) || text(left) != text(right),
        "two CHARSXPs hold the text {:?}, one of them cached ASCII: a string was made outside the \
         string cache",
        text(left)
    );
}

/// A string's text, decoded when it is marked latin1 or bytes.
#[inline]
pub fn text<'a>(chars: Gc<'a, Chars>) -> Cow<'a, str> {
    // SAFETY: the string is live for `'a`, which bounds the text borrowed from it.
    unsafe { values::char_str(chars.raw()) }
}

/// `NA_character_`, which the heap keeps for as long as it lives.
#[inline]
pub fn na() -> Gc<'static, Chars> {
    // SAFETY: the `NA` string is a permanent root of the heap.
    unsafe { Gc::adopt(values::na_string()) }
}

/// Stores `text` as element `index` of a new character vector.
#[inline]
pub fn set_text(
    _context: &mut Cx<'_>,
    vector: &mut Fresh<'_, Str>,
    index: usize,
    text: &str,
) -> R<()> {
    assert!(index < vector.len(), "element index out of bounds");
    // SAFETY: the vector is rooted and a standard character vector, the index is in bounds,
    // and making the string allocates, which `&mut Cx` permits.
    unsafe { values::set_mkchar(vector.raw(), index, text) }
}

/// Stores a string of `bytes` with the encoding mark `encoding` as element `index` of a new
/// character vector.
#[inline]
pub fn set_bytes(
    _context: &mut Cx<'_>,
    vector: &mut Fresh<'_, Str>,
    index: usize,
    bytes: &[u8],
    encoding: Encoding,
) -> R<()> {
    assert!(index < vector.len(), "element index out of bounds");
    // SAFETY: as for `set_text`.
    unsafe { values::set_mkchar_bytes(vector.raw(), index, bytes, encoding) }
}

/// [`set_bytes`] with the bytes `range` of the raw vector `source`, which a slice could not lend
/// across the allocation.
pub fn set_raw_bytes(
    _context: &mut Cx<'_>,
    vector: &mut Fresh<'_, Str>,
    index: usize,
    source: Local<'_, Raw>,
    range: Range<usize>,
    encoding: Encoding,
) -> R<()> {
    assert!(index < vector.len(), "element index out of bounds");
    assert!(range.end <= source.len(), "byte range out of bounds");
    // SAFETY: the source is rooted, and making a string writes into no raw vector, so its bytes
    // stay valid through the allocation; the rest is as for `set_text`.
    unsafe {
        let bytes = &source.raw().slice::<u8>()[range];
        values::set_mkchar_bytes(vector.raw(), index, bytes, encoding)
    }
}

/// [`set_text`] with the bytes `range` of element `at` of `source`, whose text a borrow could
/// not lend across the allocation.
pub fn set_text_range(
    _context: &mut Cx<'_>,
    vector: &mut Fresh<'_, Str>,
    index: usize,
    source: Local<'_, Str>,
    at: usize,
    range: Range<usize>,
) -> R<()> {
    assert!(index < vector.len(), "element index out of bounds");
    assert!(at < source.len(), "source index out of bounds");
    // SAFETY: the source is rooted and holds its element, which making a string neither moves
    // nor writes into, until the store, the last use of the text; the rest is as for
    // `set_text`.
    unsafe {
        let text = values::char_str(source.raw().element(at));
        values::set_mkchar(vector.raw(), index, &text[range])
    }
}

/// A new character vector filled in order, each element once. Since no element is overwritten,
/// a string stored earlier lives as long as the vector, which lets the fill hand out that string
/// again for the same bytes instead of probing the heap's string table
/// ([`values::StringMemo`]).
pub struct StringFill<'s> {
    vector: Fresh<'s, Str>,
    next: usize,
    memo: values::StringMemo<'s>,
}

impl<'s> StringFill<'s> {
    pub fn new(context: &mut Cx<'s>, length: usize) -> R<StringFill<'s>> {
        Ok(StringFill {
            vector: context.alloc::<Str>(length)?,
            next: 0,
            memo: values::StringMemo::default(),
        })
    }

    #[inline]
    pub fn push(&mut self, context: &Cx<'_>, chars: impl Pointer<Chars>) {
        self.vector.set(context, self.next, chars);
        self.next += 1;
    }

    #[inline]
    pub fn push_text(&mut self, context: &mut Cx<'_>, text: &str) -> R<()> {
        set_text(context, &mut self.vector, self.next, text)?;
        self.next += 1;
        Ok(())
    }

    /// Pushes the string of the bytes `range` of element `index` of `source`, marked
    /// `encoding`. A native string goes through the memo.
    pub fn push_part(
        &mut self,
        context: &mut Cx<'_>,
        source: Local<'_, Str>,
        index: usize,
        range: Range<usize>,
        encoding: Encoding,
    ) -> R<()> {
        assert!(self.next < self.vector.len(), "element index out of bounds");
        let chars = source.get(context, index).raw();
        // SAFETY: the source is rooted, so its element lives through the allocation, which
        // moves no string. The new string is stored before anything else allocates, and a
        // string the memo hands out was stored at an earlier index of this vector, which is
        // rooted for `'s` and never overwritten.
        unsafe {
            let bytes = &chars.bytes()[range];
            let made = if encoding == Encoding::Native {
                self.memo.mk_char(bytes)?
            } else {
                crate::heap().mk_char(bytes, encoding)?
            };
            crate::heap().set_element(self.vector.raw(), self.next, made);
        }
        self.next += 1;
        Ok(())
    }

    #[inline]
    pub fn finish(self) -> Fresh<'s, Str> {
        self.vector
    }
}

/// A new list of new character vectors, each started and filled in order, as `strsplit` makes
/// its pieces. A vector is stored in the list as it starts, and neither a vector nor a string is
/// overwritten, so the list holds every one of them: no element needs a handle of its own, which
/// would grow the handle stack with the input, and a string stored earlier is handed out again
/// for the same bytes ([`values::StringMemo`]).
pub struct StringLists<'s> {
    list: Fresh<'s, List>,
    /// The next element of `list` to start.
    next_vector: usize,
    /// The vector being filled, which `list` holds, or nil before the first starts.
    vector: Sexp,
    length: usize,
    next: usize,
    memo: values::StringMemo<'s>,
}

impl<'s> StringLists<'s> {
    pub fn new(context: &mut Cx<'s>, length: usize) -> R<StringLists<'s>> {
        Ok(StringLists {
            list: context.alloc::<List>(length)?,
            next_vector: 0,
            vector: values::nil(),
            length: 0,
            next: 0,
            memo: values::StringMemo::default(),
        })
    }

    /// Starts the next element as a new character vector of `length` empty strings.
    pub fn start(&mut self, _context: &mut Cx<'_>, length: usize) -> R<()> {
        assert!(
            self.next_vector < self.list.len(),
            "element index out of bounds"
        );
        // SAFETY: the list is rooted and a standard list, and the index is in bounds; the new
        // vector is stored before anything else allocates, which `&mut Cx` permits.
        unsafe {
            let heap = crate::heap();
            let vector = heap.alloc_vector(SexpType::String, length as isize)?;
            heap.set_element(self.list.raw(), self.next_vector, vector);
            self.vector = vector;
        }
        self.next_vector += 1;
        self.length = length;
        self.next = 0;
        Ok(())
    }

    /// Pushes a string of `bytes` marked `encoding` onto the vector last started. A native
    /// string goes through the memo.
    pub fn push_bytes(&mut self, _context: &mut Cx<'_>, bytes: &[u8], encoding: Encoding) -> R<()> {
        assert!(self.next < self.length, "element index out of bounds");
        // SAFETY: `start` ran, since `length` is not zero, so the list holds `self.vector`, a
        // character vector of `length` elements. The new string is stored before anything else
        // allocates, and a string the memo hands out is stored earlier in a vector the list
        // holds, which is rooted for `'s` and never overwritten.
        unsafe {
            let made = if encoding == Encoding::Native {
                self.memo.mk_char(bytes)?
            } else {
                crate::heap().mk_char(bytes, encoding)?
            };
            crate::heap().set_element(self.vector, self.next, made);
        }
        self.next += 1;
        Ok(())
    }

    /// Pushes `NA` onto the vector last started.
    pub fn push_na(&mut self, _context: &Cx<'_>) {
        assert!(self.next < self.length, "element index out of bounds");
        // SAFETY: as in `push_bytes`; `NA` is permanent.
        unsafe { crate::heap().set_element(self.vector, self.next, values::na_string()) };
        self.next += 1;
    }

    #[inline]
    pub fn finish(self) -> Fresh<'s, List> {
        self.list
    }
}

/// The encoding `chars` is marked with, as `Rf_getCharCE` reports it.
#[inline]
pub fn encoding(chars: Gc<'_, Chars>) -> Encoding {
    if chars.has_mark(gp::UTF8) {
        Encoding::Utf8
    } else if chars.has_mark(gp::LATIN1) {
        Encoding::Latin1
    } else if chars.has_mark(gp::BYTES) {
        Encoding::Bytes
    } else {
        Encoding::Native
    }
}

/// Whether `chars` is `NA_character_`.
#[inline]
pub fn is_na(chars: Gc<'_, Chars>) -> bool {
    chars.raw() == values::na_string()
}

/// Whether `chars` is marked as bytes, which have no character reading.
#[inline]
pub fn is_bytes(chars: Gc<'_, Chars>) -> bool {
    chars.has_mark(gp::BYTES)
}

/// Fails as GNU R does when a builtin that needs the characters of `strings` finds one declared
/// as bytes and not ASCII. A value that is no character vector passes.
pub fn refuse_bytes(_context: &Cx<'_>, strings: Local<'_>) -> R<()> {
    // SAFETY: the vector is rooted, and reading its strings allocates nothing the caller holds.
    unsafe { values::refuse_bytes(strings.raw()) }
}

/// The truelength of `chars`, which code such as data.table's C uses to mark the strings it has
/// seen, and `make.unique` too.
#[inline]
pub fn char_truelength(chars: Gc<'_, Chars>) -> i32 {
    // SAFETY: the string is live, and the read is of its header.
    unsafe { chars.raw().char_truelength() }
}

/// Sets the truelength of `chars` ([`char_truelength`]).
#[inline]
pub fn set_char_truelength(_context: &Cx<'_>, chars: Gc<'_, Chars>, truelength: i32) {
    // SAFETY: the string is live, and the write changes a header field no collection reads.
    unsafe { chars.raw().set_char_truelength(truelength) }
}

/// Whether `chars` is marked latin1.
#[inline]
pub fn is_latin1(chars: Gc<'_, Chars>) -> bool {
    chars.has_mark(gp::LATIN1)
}

/// Copies the names, dim and dimnames of `from` onto the new vector `to`.
#[inline(always)]
pub fn copy_shape<T: Vector>(
    context: &mut Cx<'_>,
    from: Local<'_>,
    to: &mut Fresh<'_, T>,
) -> R<()> {
    if is_bare(context, from) {
        return Ok(());
    }
    copy_named(
        context,
        from,
        to,
        &[
            symbol(|symbols| symbols.names),
            symbol(|symbols| symbols.dim),
            symbol(|symbols| symbols.dimnames),
        ],
    )
}

/// Copies the names of `from` onto the new vector `to`.
#[inline(always)]
pub fn copy_names<T: Vector>(
    context: &mut Cx<'_>,
    from: Local<'_>,
    to: &mut Fresh<'_, T>,
) -> R<()> {
    if is_bare(context, from) {
        return Ok(());
    }
    copy_named(context, from, to, &[symbol(|symbols| symbols.names)])
}

/// Copies every attribute of `from` onto the new vector `to`, with the object and S4 bits.
#[inline]
pub fn copy_attributes<T: Vector>(
    context: &mut Cx<'_>,
    from: Local<'_>,
    to: &mut Fresh<'_, T>,
) -> R<()> {
    // Both bits follow the class attribute, so an object without attributes has neither.
    if from.attributes(context).r_type() == SexpType::Nil {
        return Ok(());
    }
    copied_attributes(context, from, to)
}

#[inline(never)]
fn copied_attributes<T: Vector>(
    context: &mut Cx<'_>,
    from: Local<'_>,
    to: &mut Fresh<'_, T>,
) -> R<()> {
    copy_attribute_cells(context, from, fresh_value(to), true)
}

/// The names attribute of a vector, or `NULL`.
#[inline]
pub fn names_attribute<'s>(context: &Cx<'s>, value: Local<'_>) -> Local<'s> {
    context.root(get_attribute(
        context,
        value,
        symbol(|symbols| symbols.names),
    ))
}

/// Sets the attribute called `name` of the new vector `to` to `value`.
pub fn set_attribute_named<T: Vector>(
    context: &mut Cx<'_>,
    to: &mut Fresh<'_, T>,
    name: &str,
    value: Local<'_>,
) -> R<()> {
    let name = install_bytes(context, name.as_bytes())?;
    store_attribute(context, fresh_value(to), name, value)
}

/// Whether `value` has no attribute and no tags that read as names, which is the common case
/// a caller tests inline before it pays the call to [`copy_named`].
#[inline]
pub fn is_bare(context: &Cx<'_>, value: Local<'_>) -> bool {
    !matches!(value.r_type(), SexpType::Pairlist | SexpType::Language)
        && value.attributes(context).r_type() == SexpType::Nil
}

#[inline(never)]
fn copy_named<T: Vector>(
    context: &mut Cx<'_>,
    from: Local<'_>,
    to: &mut Fresh<'_, T>,
    attributes: &[Gc<'static, Symbol>],
) -> R<()> {
    let names = symbol(|symbols| symbols.names);
    let tagged = matches!(from.r_type(), SexpType::Pairlist | SexpType::Language);
    let to = fresh_value(to);
    for &name in attributes {
        // GNU R reads the names through `getAttrib`, which turns a pairlist's tags into names.
        let value = if name.is(names) && tagged {
            pairlist_names(context, from)?
        } else {
            context.root(get_attribute(context, from, name))
        };
        if value.r_type() != SexpType::Nil {
            store_attribute(context, to, name, value)?;
        }
    }
    Ok(())
}

/// Whether R code dispatches on `value`, which its class attribute decides.
#[inline]
pub fn is_object(value: impl Pointer<Value>) -> bool {
    // SAFETY: the handle is a live object, and the test reads its header.
    unsafe { value.raw().is_object() }
}

/// Whether `value` is an ALTREP instance, whose contents its class computes.
#[inline]
pub fn is_altrep(value: impl Pointer<Value>) -> bool {
    // SAFETY: as for `is_object`.
    unsafe { value.raw().is_altrep() }
}

/// Whether `value` is one of ry's Arrays, whose stores go through the checks in `arrays`.
#[inline]
pub fn is_array(value: impl Pointer<Value>) -> bool {
    // SAFETY: as for `is_object`.
    unsafe { value.raw().is_array() }
}

/// The rows and columns of a matrix: a vector whose `dim` attribute is two integers.
#[inline]
pub fn matrix_extent<T: Vector>(_context: &Cx<'_>, vector: impl Pointer<T>) -> Option<(i32, i32)> {
    // SAFETY: the handle is a live vector, whose attributes are a pairlist this only reads,
    // and the test admits a `dim` only as a standard integer vector of two elements.
    unsafe {
        let dim = values::get_attr(vector.raw(), values::symbols().dim);
        (dim.kind() == SexpType::Integer && !dim.is_altrep() && values::length(dim) == 2)
            .then(|| (dim.slice::<i32>()[0], dim.slice::<i32>()[1]))
    }
}

/// The names of a vector.
pub enum Names<'a> {
    None,
    Standard(Gc<'a, Str>),
    /// Names in a form with no direct element access, such as an ALTREP character vector.
    Other,
}

/// The `names` attribute of `vector`, read without a safepoint.
#[inline]
pub fn names<'a, T: Vector>(_context: &'a Cx<'_>, vector: impl Pointer<T>) -> Names<'a> {
    // SAFETY: the handle is a live vector, whose attributes are a pairlist this only reads,
    // and the borrow of the context keeps the attribute's value alive.
    let names =
        unsafe { Gc::<Value>::adopt(values::get_attr(vector.raw(), values::symbols().names)) };
    if names.r_type() == SexpType::Nil {
        return Names::None;
    }
    names
        .standard::<Str>()
        .map_or(Names::Other, Names::Standard)
}

/// Ends every move of `value`, which base R code is about to change where it is.
#[inline]
pub fn modifying(_context: &mut Cx<'_>, value: Local<'_>) -> R<()> {
    // SAFETY: the value is rooted, and ending a move may run R code, which `&mut Cx` permits.
    unsafe { crate::moves::modifying(value.raw()) }
}

/// The vector an element store into `vector` writes: `owned`, the vector itself under its
/// holder's claim, or else a copy with its own storage for the holder to bind.
#[inline(always)]
pub fn writable<'s, T: Vector>(
    context: &mut Cx<'s>,
    vector: Local<'s, T>,
    owned: Option<Owned<'s>>,
) -> R<Owned<'s, T>> {
    if let Some(owned) = owned
        && owned.get().is(vector.value())
        && let Ok(owned) = owned.standard::<T>()
    {
        return Ok(owned);
    }
    let copy = shallow_duplicate(context, vector)?;
    // SAFETY: both are live objects. The copy drops the Array flag, which an element store
    // keeps: it changes no type, length or attribute.
    unsafe { copy.raw().set_array(vector.raw().is_array()) };
    Ok(copy.owned())
}

/// The position of the first element of `vector` that repeats an earlier one, compared as
/// `anyDuplicated` compares: strings by text, list elements with `identical`.
#[inline]
pub fn first_duplicate(context: &mut Cx<'_>, vector: Local<'_>) -> R<Option<usize>> {
    // A few strings compare pairwise in less time than a hash table takes to set up.
    if let Some(strings) = vector.standard::<Str>()
        && strings.len() <= 8
    {
        let strings = strings.read(context);
        return Ok((1..strings.len()).find(|&index| {
            (0..index).any(|earlier| same_text(strings.get(earlier), strings.get(index)))
        }));
    }
    // SAFETY: the vector is rooted, and reading an ALTREP vector may allocate, which `&mut Cx`
    // permits.
    let duplicated = unsafe {
        crate::sort::duplicated_elements(vector.raw(), values::nil(), false, true, "anyDuplicated")?
    };
    Ok(duplicated.first())
}

/// Whether `value` has no attribute but names.
#[inline]
pub fn has_only_names(_context: &Cx<'_>, value: impl Pointer<Value>) -> bool {
    // SAFETY: the handle is a live object, whose attribute list this only reads.
    unsafe {
        let attributes = value.raw().attrib();
        attributes == values::nil()
            || (attributes.tag() == values::symbols().names && attributes.cdr() == values::nil())
    }
}

/// `environment$name <- value` where it binds the name and nothing else happens: false, having
/// changed nothing, for the empty environment, a locked frame that lacks the name, and a locked
/// or active binding, whose assignment raises an error or runs a function.
#[inline(always)]
pub fn bind<'s>(
    _context: &mut Cx<'s>,
    environment: Local<'s, Environment>,
    name: Local<'s, Symbol>,
    value: Local<'s>,
) -> R<bool> {
    let heap = crate::heap();
    let (environment, name) = (environment.raw(), name.raw());
    // SAFETY: the three handles are rooted live objects of the kinds `define` expects, and
    // `&mut Cx` permits the allocation of a new binding and the R code that ending a move runs.
    unsafe {
        let writable = environment != heap.known().empty_env
            && match heap.frame_cell(environment, name) {
                Some(cell) => !cell.has_gp(gp::ACTIVE_BINDING | gp::BINDING_LOCKED),
                None => !environment.has_gp(gp::FRAME_LOCKED),
            };
        if writable {
            crate::moves::reaching_environment()?;
            heap.define(environment, name, value.raw())?;
        }
        Ok(writable)
    }
}

/// Runs `body`, which reaches the heap only through its context, for raw code that is not a
/// builtin's entry. Whatever `body` roots is released on return, so a loop over such calls does
/// not grow the handle stack.
///
/// # Safety
///
/// The caller is on the interpreter's thread and holds no reference into the heap. A raw
/// pointer in the result is rooted by nothing this call did: the caller stores or roots it
/// before anything allocates.
#[inline]
pub unsafe fn with<T>(body: impl for<'s> FnOnce(&mut Cx<'s>) -> R<T>) -> R<T> {
    let heap = crate::heap();
    let mark = heap.handle_mark();
    // SAFETY: the interpreter's heap lives as long as the process, and `body` cannot keep the
    // context or anything of its scope, because it must accept every `'s`.
    let mut context = unsafe { Cx::enter(NonNull::from(&mut *heap)) };
    // Each arm releases for itself, which lets an answer go straight to the caller's result.
    match body(&mut context) {
        Ok(answer) => {
            heap.release_handles(mark);
            Ok(answer)
        }
        Err(unwind) => {
            heap.release_handles(mark);
            unwind.root();
            Err(unwind)
        }
    }
}

/// [`with`] for a body that cannot fail and whose answer holds no heap reference.
///
/// # Safety
///
/// As for [`with`].
pub unsafe fn scoped<T>(body: impl for<'s> FnOnce(&mut Cx<'s>) -> T) -> T {
    let heap = crate::heap();
    let mark = heap.handle_mark();
    // SAFETY: as in `with`.
    let mut context = unsafe { Cx::enter(NonNull::from(&mut *heap)) };
    let answer = body(&mut context);
    heap.release_handles(mark);
    answer
}

/// The host's task-callback `routine` called with the `.Call` arguments `args`.
///
/// # Safety
///
/// The caller keeps `args` alive until this returns.
pub unsafe fn task_callback(routine: TaskCallbackRoutine, args: &[Sexp]) -> R<Sexp> {
    // SAFETY: the caller keeps the arguments alive, and the hook's result is read before
    // anything else allocates.
    unsafe {
        with_result(|context| {
            let args: SmallVec<[Local<'_>; 4]> =
                args.iter().map(|&arg| adopt(context, arg)).collect();
            Ok((crate::interp().hooks.task_callback_routine)(context, routine, &args)?.raw())
        })
    }
}

/// Runs `body` as a builtin's fast-path entry in the handle scope of its caller, which releases
/// the handle stack once the entry returns: tier 0 after the instruction, compiled code and the
/// evaluator's direct call around the entry. A scope of the entry's own would mark and release
/// a second time on every call.
///
/// # Safety
///
/// As for [`with`], and the caller releases what `body` roots.
#[inline(always)]
pub unsafe fn in_caller_scope<T>(body: impl for<'s> FnOnce(&mut Cx<'s>) -> R<T>) -> R<T> {
    // SAFETY: as in `with`. The scope `body` sees ends no later than the caller's, which it
    // cannot outlive, because it must accept every `'s`.
    let mut context = unsafe { Cx::enter(NonNull::from(&mut *crate::heap())) };
    body(&mut context)
}

/// [`in_caller_scope`] for a raw entry that allocates nothing a collection could see: it reads
/// the heap, stores into a promise a value it found without running code (`Cx::settle_promise`,
/// which frees nothing), or moves a slot frame's variable into a binding cell with collection
/// inhibited.
///
/// # Safety
///
/// As for [`with`].
#[inline(always)]
pub unsafe fn reading<T>(body: impl for<'s> FnOnce(&Cx<'s>) -> T) -> T {
    // SAFETY: as in `with`, and a shared context roots and frees nothing.
    let context = unsafe { Cx::enter(NonNull::from(&mut *crate::heap())) };
    body(&context)
}

/// [`reading`] for a function `body` that takes its operands as `data`, which inlines where a
/// closure that inlines a larger body would stay out of line ([`in_caller_scope_with`]).
///
/// # Safety
///
/// As for [`with`].
#[inline(always)]
pub unsafe fn reading_with<D, T>(data: D, body: for<'s> fn(&Cx<'s>, D) -> T) -> T {
    // SAFETY: as in `with`, and a shared context roots and frees nothing.
    let context = unsafe { Cx::enter(NonNull::from(&mut *crate::heap())) };
    body(&context, data)
}

/// [`in_caller_scope`] for a function `body` that takes its operands as `data`. Tier 0
/// compiles each handler twice, for running and for stepping, so a closure or a generic shim
/// a handler calls has two callers and LLVM keeps a large one out of line; a call through a
/// constant function pointer to an `#[inline(always)]` function inlines into both.
///
/// # Safety
///
/// As for [`in_caller_scope`].
#[inline(always)]
pub unsafe fn in_caller_scope_with<D, T>(
    data: D,
    body: for<'s> fn(&mut Cx<'s>, D) -> R<T>,
) -> R<T> {
    // SAFETY: as in `with`. The scope `body` sees ends no later than the caller's, which it
    // cannot outlive, because it must accept every `'s` and `data` was made before it began.
    let mut context = unsafe { Cx::enter(NonNull::from(&mut *crate::heap())) };
    body(&mut context, data)
}

/// [`in_caller_scope_with`] for a raw entry that reads one object its caller holds, which
/// `body` receives as a value of the scope ([`held`]).
///
/// # Safety
///
/// As for [`in_caller_scope`], and the caller keeps `object` alive until this returns.
#[inline(always)]
pub unsafe fn held_in_caller_scope<T>(
    object: Sexp,
    body: for<'s> fn(&mut Cx<'s>, Local<'s>) -> R<T>,
) -> R<T> {
    // SAFETY: as in `in_caller_scope_with`, and the caller's contract keeps `object` alive.
    let mut context = unsafe { Cx::enter(NonNull::from(&mut *crate::heap())) };
    let object = unsafe { Local::adopt(object) };
    body(&mut context, object)
}

/// Roots `raw` in the context's scope.
///
/// # Safety
///
/// `raw` is a live object.
#[inline]
pub unsafe fn adopt<'s>(context: &Cx<'s>, raw: Sexp) -> Local<'s> {
    // SAFETY: the caller's contract, and nothing allocates before the root.
    unsafe { rooted(context, raw) }
}

/// `raw` as a value of the context's scope, without a root of the scope's own: the frame
/// holds an instruction's operands until the instruction ends, and a second root for each
/// would cost every store and every builtin fast path.
///
/// # Safety
///
/// `raw` is a live object, and a root of the caller's keeps it alive until the context's scope
/// ends, whatever R code runs in between.
#[inline]
pub unsafe fn held<'s>(_context: &Cx<'s>, raw: Sexp) -> Local<'s> {
    // SAFETY: the caller's contract.
    unsafe { Local::adopt(raw) }
}

/// [`held`] for a closure, without the type test, for a caller that knows `raw` is one.
///
/// # Safety
///
/// As for [`held`], and `raw` is a closure.
#[inline]
pub unsafe fn held_closure<'s>(_context: &Cx<'s>, raw: Sexp) -> Local<'s, Closure> {
    // SAFETY: the caller's contract.
    unsafe { Local::adopt(raw) }
}

/// A closure of `formals` and `body` over `environment`, with no attributes, built directly as
/// `formals<-` and the methods package's method rematching build one, without the bookkeeping of
/// evaluating a `function` expression ([`closure`]).
pub fn plain_closure<'s>(
    context: &mut Cx<'s>,
    formals: Local<'_>,
    body: Local<'_>,
    environment: Local<'_, Environment>,
) -> R<Local<'s, Closure>> {
    // SAFETY: the three are rooted, and the closure allocates, which `&mut Cx` permits, and is
    // rooted at once.
    unsafe {
        let closure = values::triple(
            SexpType::Closure,
            formals.raw(),
            body.raw(),
            environment.raw(),
        )?;
        Ok(context.root(Gc::<Closure>::adopt(closure)))
    }
}

/// The raw unary entry (`builtins::UnaryFn`) of `$function`, a safe fast path that answers for
/// one argument value or declines with `None`. The answer borrows the context, so the fast
/// path returns a value it read from the heap without rooting it.
macro_rules! safe_unary {
    ($function:path) => {{
        unsafe fn entry(
            value: heap::object::Sexp,
        ) -> $crate::unwind::R<Option<heap::object::Sexp>> {
            // SAFETY: the evaluator calls a unary entry on the interpreter's thread with an
            // argument one of its registers holds until the entry returns, stores or roots
            // the result before it allocates again, and releases the handle stack after the
            // call.
            unsafe {
                $crate::handles::in_caller_scope(|context| {
                    let value = $crate::handles::held(context, value);
                    Ok($function(context, value)?.map($crate::handles::Gc::raw))
                })
            }
        }
        entry
    }};
}
pub(crate) use safe_unary;

/// The raw direct entry (`builtins::DirectFn`) of `$function`, a safe fast path over the
/// argument values in formal order that answers or declines with `None`, as a unary one does.
/// `safe_direct!(call f)` also passes `f` the call, for an entry that reads the arguments'
/// names from it.
macro_rules! safe_direct {
    (@entry |$context:ident, $call:ident, $values:ident| $result:expr) => {{
        unsafe fn entry(
            $call: heap::object::Sexp,
            $values: &[heap::object::Sexp],
        ) -> $crate::unwind::R<Option<heap::object::Sexp>> {
            // SAFETY: as for `safe_unary`: the caller's registers, or its root for a
            // replacement's target, hold every argument value, and its code holds the call.
            unsafe {
                $crate::handles::in_caller_scope(|$context| {
                    let $values = $crate::handles::Local::adopt_slice($values);
                    Ok($result?.map($crate::handles::Gc::raw))
                })
            }
        }
        entry
    }};
    (call $function:path) => {
        $crate::handles::safe_direct!(@entry |context, call, values| $function(
            context,
            $crate::handles::Local::adopt(call),
            values
        ))
    };
    ($function:path) => {
        $crate::handles::safe_direct!(@entry |context, _call, values| $function(context, values))
    };
}
pub(crate) use safe_direct;

impl<'a, 's> Args<'a, 's, NativeCall<'a>> {
    /// The foreign call expression, which errors name: `NULL` while a graphics device replays
    /// its display list.
    #[inline]
    pub fn expression(&self) -> Local<'s> {
        // SAFETY: the evaluator keeps the foreign call it is evaluating rooted, and `NULL` is
        // permanent.
        unsafe { Local::adopt(self.call.call) }
    }
}

impl<'s> Args<'_, 's> {
    /// The call expression, which errors and warnings name.
    #[inline]
    pub fn expression(&self) -> Local<'s> {
        // SAFETY: the evaluator keeps the call it is evaluating rooted.
        unsafe { Local::adopt(self.call.call) }
    }

    /// GNU R's error for a call with other than `count` arguments.
    pub fn check_arity(&self, count: usize) -> R<()> {
        self.call.check_arity(count)
    }

    /// The frame of the closure whose prologue made the call.
    #[inline]
    pub fn closure_frame(&self) -> ClosureFrame {
        // SAFETY: the evaluator calls a builtin from a running frame or a permanent environment.
        unsafe { ClosureFrame::of(self.call) }
    }

    /// The arguments matched to `formals` as a closure matches them, `None` where an argument
    /// is absent or missing.
    pub fn matched<const N: usize>(
        &self,
        context: &mut Cx<'s>,
        formals: [&str; N],
    ) -> R<[Option<Local<'s>>; N]> {
        let matched = self.matched_as_passed(context, formals)?;
        Ok(matched.map(|value| value.filter(|&value| !is_missing_argument(value))))
    }

    /// [`Args::matched`] that keeps the empty argument a call passed, for the builtins GNU R
    /// lets read one as a value.
    #[inline(always)]
    pub fn matched_as_passed<const N: usize>(
        &self,
        _context: &mut Cx<'s>,
        formals: [&str; N],
    ) -> R<[Option<Local<'s>>; N]> {
        // SAFETY: matching reads the call's argument list and may allocate an error, which
        // `&mut Cx` permits. Each matched value is one of the call's rooted arguments.
        unsafe {
            let (matched, _) = self.call.match_args(&formals)?;
            Ok(std::array::from_fn(|index| {
                matched[index].map(|value| Local::adopt(value))
            }))
        }
    }

    /// The environment the call was made from, which a slot frame makes on demand.
    #[inline]
    pub fn environment(&self, _context: &mut Cx<'s>) -> R<Local<'s, Environment>> {
        // SAFETY: making the frame's environment allocates, which `&mut Cx` permits. The
        // environment is the evaluator's, which holds it for the call, or the calling frame's,
        // which keeps the one it made, and either outlives the call's scope.
        let environment: Local<'s> = unsafe { Local::adopt(self.call.env()?) };
        environment
            .downcast::<Environment>()
            .ok_or_else(|| error("internal error: a call has no environment"))
    }

    /// Raises a warning that names the call.
    pub fn warning(&self, context: &mut Cx<'s>, message: impl Into<String>) -> R<()> {
        conditions::warn_in(context, self.expression(), message)
    }

    /// The name of the primitive called, which an error from a shared body such as `&&` and
    /// `||` names.
    #[inline]
    pub fn name(&self) -> &'static str {
        self.call.name()
    }

    /// Whether the call was made from a closure's frame, which a `return` leaves.
    pub fn in_function(&self, _context: &Cx<'s>) -> bool {
        self.call.frame_index().is_some()
    }

    /// The position in the frame stack of the closure frame the call was made from, without
    /// giving a slot frame its environment; `None` when it was made from no closure frame.
    pub fn frame_index(&self) -> Option<usize> {
        self.call.frame_index()
    }

    /// What the calling slot frame's `...` slot holds, when the call was made from a slot frame
    /// that has no environment and a `...` formal; `None` otherwise, and then `...` in the
    /// caller's environment answers.
    pub fn slot_dots<'c>(&self, context: &'c Cx<'s>) -> Option<Gc<'c>> {
        self.call
            .slot_frame()
            .and_then(|frame| crate::eval::frame_dots(context, frame))
    }

    /// `nargs()` for the call: the number of arguments the closure it was made from was
    /// called with, or `NA` outside any closure.
    pub fn frame_argument_count(&self, _context: &Cx<'s>) -> i32 {
        let state = crate::interp();
        // SAFETY: finding the frame reads the frame stack and the environment's frame mark,
        // and the frame's function is live while it runs.
        unsafe {
            self.call.frame_index().map_or(NA_INTEGER, |index| {
                // `eval`'s own frame counts its three arguments, as GNU R's context for it
                // keeps them, so `nargs()` in code that `eval` or `source` runs at top level
                // answers 3.
                if state.frames[index].function.raw().kind() != SexpType::Closure {
                    return 3;
                }
                crate::frame_args(state, index).len() as i32
            })
        }
    }

    /// Registers `expression` to run when the closure the call was made from exits, after the
    /// expressions registered before it or, unless `after`, before them; unless `add`, it
    /// replaces them. Outside any closure the registration does nothing.
    #[inline]
    pub fn register_on_exit(
        &self,
        _context: &mut Cx<'s>,
        expression: Local<'_>,
        add: bool,
        after: bool,
    ) {
        let Some(index) = self.call.frame_index() else {
            return;
        };
        let frame = &mut crate::interp().frames[index];
        if !add {
            frame.on_exit.clear();
        }
        if expression.r_type() != SexpType::Nil {
            // SAFETY: the expression is rooted, and the frame's `on.exit` list is marked with
            // the frame.
            let expression = unsafe { Held::adopt(expression.raw()) };
            if after {
                frame.on_exit.push(expression);
            } else {
                frame.on_exit.insert(0, expression);
            }
        }
    }

    /// The primitive the call runs.
    #[inline]
    pub fn function(&self) -> Local<'s> {
        // SAFETY: the evaluator keeps the function it calls rooted for the call.
        unsafe { Local::adopt(self.call.op) }
    }

    /// What `Recall` calls again, made from the closure that runs the call: that closure's own
    /// arguments, unforced, for the call and the function of the frame that called it, with
    /// that frame's caller as the new frame's parent. `None` outside a closure called from
    /// another one.
    pub fn recalled(&self, context: &mut Cx<'s>) -> R<Option<Recalled<'s>>> {
        // SAFETY: the frame stack holds each frame's call, function and arguments until the
        // frame ends, which is after the context's scope. Detaching the argument references
        // and making the parent's environment allocate, which `&mut Cx` permits, and each
        // object is rooted before the next allocation.
        unsafe {
            let Some(own) = self.call.frame_index() else {
                return Ok(None);
            };
            let Some(caller) = crate::envir::caller_index(own) else {
                return Ok(None);
            };
            let frame = &crate::interp().frames[caller];
            let (call, function) = (
                rooted(context, frame.call.raw()),
                rooted(context, frame.function.raw()),
            );
            crate::eval::materialize_references(own)?;
            let arguments = crate::frame_args(crate::interp(), own)
                .iter()
                .map(|argument| Tagged {
                    tag: Local::adopt(argument.tag),
                    value: rooted(context, argument.value),
                })
                .collect();
            let parent = crate::eval::frame_sys_parent(
                caller,
                crate::eval::Reify::Site(crate::eval::Site::ParentFrame),
            )?;
            let parent = rooted(context, parent)
                .downcast::<Environment>()
                .ok_or_else(|| error("internal error: a frame without an environment"))?;
            Ok(Some(Recalled {
                call,
                function,
                arguments,
                parent,
            }))
        }
    }

    /// The call of the closure the call was made from, or the call itself outside a closure:
    /// the call GNU R names in a warning from an internal.
    pub fn closure_call(&self, _context: &Cx<'s>) -> Local<'s> {
        // SAFETY: the frame stack holds each running closure's call, and the evaluator the call
        // it is evaluating, until the builtin returns.
        unsafe {
            let raw = self.call.frame_index().map_or(self.call.call, |position| {
                crate::interp().frames[position].call.raw()
            });
            Local::adopt(raw)
        }
    }
}

/// The call `Recall` makes ([`Args::recalled`]).
pub struct Recalled<'s> {
    pub call: Local<'s>,
    pub function: Local<'s>,
    pub arguments: SmallVec<[Tagged<'s>; 8]>,
    pub parent: Local<'s, Environment>,
}

/// An error that names the call `call`.
pub fn error_in(call: Local<'_>, message: impl Into<String>) -> Unwind {
    crate::unwind::error_in(call.raw(), message)
}

/// `NULL`, which the heap keeps for as long as it lives.
#[inline]
pub fn null<'s>() -> Local<'s> {
    // SAFETY: `NULL` is a permanent root of the heap.
    unsafe { Local::adopt(values::nil()) }
}

/// The marker of an unbound variable and of an unforced promise's value, which the heap keeps
/// for as long as it lives.
#[inline]
pub fn unbound<'s>() -> Local<'s> {
    // SAFETY: the marker is a permanent root of the heap.
    unsafe { Local::adopt(values::unbound()) }
}

/// The base namespace, which the heap keeps for as long as it lives.
#[inline]
pub fn base_namespace<'s>() -> Local<'s, Environment> {
    // SAFETY: the base namespace is a permanent root of the heap.
    unsafe { Local::adopt(values::base_namespace()) }
}

/// The global environment, which the heap keeps for as long as it lives.
#[inline]
pub fn global_environment<'s>() -> Local<'s, Environment> {
    // SAFETY: the global environment is a permanent root of the heap.
    unsafe { Local::adopt(values::global_env()) }
}

/// The base environment, which the heap keeps for as long as it lives.
#[inline]
pub fn base_environment<'s>() -> Local<'s, Environment> {
    // SAFETY: the base environment is a permanent root of the heap.
    unsafe { Local::adopt(values::base_env()) }
}

/// A new environment with an empty frame, enclosed by `enclosure`.
pub fn new_environment<'s>(
    context: &mut Cx<'s>,
    enclosure: Local<'_, Environment>,
) -> R<Local<'s, Environment>> {
    // SAFETY: the enclosure is rooted while the environment allocates, which `&mut Cx`
    // permits, and the new environment is rooted at once.
    unsafe {
        let environment = values::new_env(enclosure.raw())?;
        Ok(Local::adopt(rooted(context, environment).raw()))
    }
}

/// The empty environment, which the heap keeps for as long as it lives.
#[inline]
pub fn empty_environment<'s>() -> Local<'s, Environment> {
    // SAFETY: the empty environment is a permanent root of the heap.
    unsafe { Local::adopt(values::empty_env()) }
}

/// One of the interpreter's well-known symbols, such as `symbol(|symbols| symbols.names)`.
#[inline]
pub fn symbol(pick: impl FnOnce(&values::Symbols) -> Sexp) -> Gc<'static, Symbol> {
    // SAFETY: the symbols of `values::symbols` are installed at start-up, and the heap's symbol
    // table keeps every symbol alive for as long as it lives.
    unsafe { Gc::adopt(pick(values::symbols())) }
}

/// [`symbol`] as a handle of any scope, which needs no root of its own: the heap's symbol
/// table keeps the symbol.
#[inline(always)]
pub fn permanent_symbol<'s>(pick: impl FnOnce(&values::Symbols) -> Sexp) -> Local<'s, Symbol> {
    // SAFETY: as in `symbol`.
    unsafe { Local::adopt(pick(values::symbols())) }
}

/// The attribute `name` of `object`, or `NULL`.
#[inline]
pub fn get_attribute<'a, 's: 'a, T: Kind>(
    context: &'a Cx<'_>,
    object: Local<'s, T>,
    name: Gc<'_, Symbol>,
) -> Gc<'a> {
    attribute_cells(context, object)
        .find(|&(tag, _)| tag.is(name))
        .map_or_else(|| null().read(context), |(_, value)| value)
}

/// The tag and value of each attribute of `object`, in order.
#[inline]
pub fn attribute_cells<'a, 's: 'a, T: Kind>(
    context: &'a Cx<'_>,
    object: Local<'s, T>,
) -> impl Iterator<Item = (Gc<'a>, Gc<'a>)> {
    let mut cell = object.value().attributes(context);
    std::iter::from_fn(move || {
        let pair = cell.downcast::<Pairlist>()?;
        cell = pair.rest();
        Some((pair.tag(), pair.head()))
    })
}

/// The `dim` attribute as extents, when there is one.
#[inline]
pub fn dims(_context: &mut Cx<'_>, object: Local<'_>) -> Option<values::Dims> {
    // SAFETY: the object is rooted, and reading an ALTREP `dim` may run its class's method,
    // which `&mut Cx` permits.
    unsafe { values::dims(object.raw()) }
}

/// R's `length()` without dispatch, for any object.
#[inline]
pub fn length(_context: &mut Cx<'_>, object: Local<'_>) -> usize {
    // SAFETY: the object is rooted, and an ALTREP length may run its class's method, which
    // `&mut Cx` permits.
    unsafe { values::length(object.raw()) }
}

/// Whether `object` is an S4 object.
#[inline]
pub fn is_s4(object: impl Pointer<Value>) -> bool {
    // SAFETY: the handle is a live object, and the test reads its header.
    unsafe { object.raw().has_gp(gp::S4_OBJECT) }
}

/// GNU R's `getAttrib(x, R_NamesSymbol)`: a pairlist's or call's tags, the `names`
/// attribute, or a one-dimensional array's dimnames.
pub fn names_of<'s>(context: &mut Cx<'s>, object: Local<'s>) -> R<Local<'s>> {
    if matches!(
        object.r_type(),
        SexpType::Pairlist | SexpType::Language | SexpType::Dots
    ) {
        return pairlist_names(context, object);
    }
    if let Some(names) = stored_names(context, object) {
        return Ok(context.root(names));
    }
    let dim = context.root(get_attribute(
        context,
        object,
        symbol(|symbols| symbols.dim),
    ));
    if length(context, dim) != 1 {
        return Ok(null());
    }
    let dimnames = context.root(get_attribute(
        context,
        object,
        symbol(|symbols| symbols.dimnames),
    ));
    match dense::<List>(context, dimnames)? {
        Some(dimnames) if dimnames.len() == 1 => Ok(context.root(dimnames.get(context, 0))),
        _ => Ok(null()),
    }
}

/// [`names_of`] for an object whose names are not a pairlist's tags, read where they are
/// stored. It is `None` when only a safepoint can tell: the `dim` or the `dimnames` is an
/// ALTREP vector, whose length its class's method reports.
#[inline(always)]
pub fn stored_names<'a, 's: 'a>(context: &'a Cx<'_>, object: Local<'s>) -> Option<Gc<'a>> {
    if object.r_type() == SexpType::Environment {
        return Some(null().read(context));
    }
    let names = get_attribute(context, object, symbol(|symbols| symbols.names));
    if names.r_type() != SexpType::Nil {
        return Some(names);
    }
    let dim = get_attribute(context, object, symbol(|symbols| symbols.dim));
    match dim.standard::<Integer>() {
        Some(dim) if dim.len() == 1 => array_names(context, object),
        Some(_) => Some(null().read(context)),
        None if dim.r_type() == SexpType::Integer => None,
        None => Some(null().read(context)),
    }
}

/// The names of a one-dimensional array, which are its dimnames, or `None` when the dimnames
/// are an ALTREP list.
fn array_names<'a, 's: 'a>(context: &'a Cx<'_>, object: Local<'s>) -> Option<Gc<'a>> {
    let dimnames = get_attribute(context, object, symbol(|symbols| symbols.dimnames));
    match dimnames.standard::<List>() {
        Some(dimnames) if dimnames.len() == 1 => Some(dimnames.get(0)),
        None if dimnames.r_type() == SexpType::List => None,
        _ => Some(null().read(context)),
    }
}

/// `object` to change where it is, as base R's replacement functions do: itself when nothing
/// else refers to it, and otherwise a copy with its own storage.
#[inline]
pub fn unshared<'s>(context: &mut Cx<'s>, object: Local<'s>) -> R<Owned<'s>> {
    // SAFETY: the object is rooted, and ending a move or copying may run R code or allocate,
    // which `&mut Cx` permits. `modifiable` returns the object itself only when its reference
    // count is at most one, the binding the caller replaces, and otherwise a new copy that
    // nothing else refers to.
    unsafe {
        let unshared = crate::subset::modifiable(object.raw())?;
        // The object's own root serves when it is not copied.
        Ok(Owned::assume(if unshared == object.raw() {
            object
        } else {
            rooted(context, unshared)
        }))
    }
}

/// [`unshared`] for a change of attributes only: the copy of a long vector is an ALTREP
/// wrapper that shares the elements, so the result has no element access.
#[inline(always)]
pub fn attributes_unshared<'s>(context: &mut Cx<'s>, object: Local<'s>) -> R<Owned<'s>> {
    // SAFETY: as for `unshared`, with `modifiable_attributes`, whose copy is a new wrapper or
    // vector that nothing else refers to.
    unsafe {
        let unshared = crate::subset::modifiable_attributes(object.raw())?;
        // The object's own root serves when it is not copied.
        Ok(Owned::assume(if unshared == object.raw() {
            object
        } else {
            rooted(context, unshared)
        }))
    }
}

/// `vector` to change where it is when no object refers to it, as GNU R reuses an
/// unreferenced value that C code built and then set as an attribute.
pub fn unreferenced<'s, T: Kind>(vector: Local<'s, T>) -> Option<Owned<'s, T>> {
    // SAFETY: a reference count of zero means no variable or object holds the vector, so only
    // the caller's handle reaches it.
    unsafe { (vector.raw().refcount() == 0).then(|| Owned::assume(vector)) }
}

/// Sets the attribute `name` of `object` to `value`, or removes it when `value` is `NULL`,
/// without checking the value.
pub fn set_attribute<'s, T: Kind>(
    context: &mut Cx<'s>,
    object: &mut Owned<'s, T>,
    name: Gc<'_, Symbol>,
    value: Local<'_>,
) -> R<()> {
    store_attribute(context, object.get().value(), name, value)
}

/// [`set_attribute`] on an object the caller may change, which is rooted.
fn store_attribute<'s, N: Kind>(
    context: &mut Cx<'s>,
    object: Local<'_>,
    name: impl Pointer<N>,
    value: Local<'_>,
) -> R<()> {
    if value.r_type() == SexpType::Nil {
        unlink_attribute(object, name);
        return Ok(());
    }
    values::check_attributable(object.r_type())?;
    let symbols = values::symbols();
    let value = inner(context, value);
    let value = if value.is(object) {
        // An object cannot carry itself as an attribute: the cycle would make `serialize`,
        // `identical` and printing recurse forever, so GNU R's `R_FixupRHS` attaches a copy.
        deep_copy(context, value)?.finish()
    } else if name.raw() == symbols.row_names && is_compact_row_names(context, value)? {
        // `.set_row_names(n)` computes `c(NA_integer_, -n)` with a double `n`, so GNU R's
        // `row_names_gets` stores a double `c(NA, n)` as the integer compact form that
        // `.row_names_info` and `dim.data.frame` read.
        coerce(context, value, SexpType::Integer)?
    } else {
        value
    };
    let class = name.raw() == symbols.class;
    // SAFETY: the caller may change the object, which is rooted with the value while the new
    // cell allocates, as `&mut Cx` permits, and the cell is linked before anything else
    // allocates. The cells walked are the object's own attribute list.
    unsafe {
        let heap = crate::heap();
        let (object, name, value) = (object.raw(), name.raw(), value.raw());
        let nil = values::nil();
        let mut cell = object.attrib();
        let mut last = nil;
        while cell.kind() == SexpType::Pairlist {
            if cell.tag() == name {
                heap.set_car(cell, value);
                if class {
                    object.set_object(true);
                }
                return Ok(());
            }
            last = cell;
            cell = cell.cdr();
        }
        let fresh = heap.alloc_triple(SexpType::Pairlist, value, nil, name)?;
        if last == nil {
            heap.set_attrib(object, fresh);
        } else {
            heap.set_cdr(last, fresh);
        }
        if class {
            object.set_object(true);
        }
    }
    Ok(())
}

/// Removes the attribute `name` of `object`, if it has one.
pub fn remove_attribute<'s, T: Kind>(
    _context: &mut Cx<'s>,
    object: &mut Owned<'s, T>,
    name: Gc<'_, Symbol>,
) {
    unlink_attribute(object.get().value(), name);
}

/// Removes the attribute `name` of `object`, which the caller may change, if it has one.
#[inline]
fn unlink_attribute<N: Kind>(object: Local<'_>, name: impl Pointer<N>) {
    // SAFETY: the caller may change the object, and unlinking a cell allocates nothing.
    unsafe { values::remove_attr(object.raw(), name.raw()) }
}

/// Removes every attribute of `object` with its object and S4 bits, keeping the S4 bit when
/// `keep_s4` asks.
pub fn clear_attributes<'s, T: Kind>(
    _context: &mut Cx<'s>,
    object: &mut Owned<'s, T>,
    keep_s4: bool,
) {
    // SAFETY: the caller owns `object`, and dropping its attribute list allocates nothing.
    unsafe {
        let raw = object.get().raw();
        values::clear_attributes(raw);
        if keep_s4 {
            raw.set_gp_bits(gp::S4_OBJECT, true);
        }
    }
}

/// `value` coerced to another type `kind` for an assignment, held alone by the caller. An
/// assignment that turns an atomic vector into a list drops its class and keeps the object bit,
/// as in GNU R, where `is.object` of the list is true.
pub fn coerce_target<'s>(context: &mut Cx<'s>, value: Local<'s>, kind: SexpType) -> R<Owned<'s>> {
    let converted = coerce(context, value, kind)?;
    let converted = match unreferenced(converted) {
        Some(converted) if !converted.get().is(value) => converted,
        _ => shallow_copy(context, converted)?,
    };
    // SAFETY: the caller owns the copy, and the write changes one flag of its header.
    unsafe {
        let mark = value.raw().is_object();
        converted.get().raw().set_object(mark);
    }
    Ok(converted)
}

/// Sets the S4 bit of `object`, which `isS4` reads.
pub fn mark_s4<T: Kind>(_context: &mut Cx<'_>, object: &mut Owned<'_, T>) {
    // SAFETY: the caller owns `object`, and the write changes one flag of its header.
    unsafe { object.get().raw().set_gp_bits(gp::S4_OBJECT, true) }
}

/// Sets the class attribute, or removes it for `NULL` or an empty vector, with the object bit
/// in step.
pub fn set_class<'s, T: Kind>(
    _context: &mut Cx<'s>,
    object: &mut Owned<'s, T>,
    class: Local<'_>,
) -> R<()> {
    // SAFETY: as for `set_attribute`.
    unsafe { crate::dispatch::set_class_attribute(object.get().raw(), class.raw()) }
}

/// Tags each cell of the pairlist or call `object` with the symbol of the matching name, or
/// with none for `NA`, an empty name or a cell past the names; `None` clears every tag.
pub fn set_tags<'s>(
    _context: &mut Cx<'s>,
    object: &mut Owned<'s>,
    names: Option<Local<'s, Str>>,
) -> R<()> {
    let heap = crate::heap();
    let mut index = 0;
    let mut cell = object.get().raw();
    // SAFETY: the caller owns the list, whose cells it reaches, and `names` is a rooted
    // standard vector. Installing a symbol allocates, which `&mut Cx` permits, and moves no
    // cell.
    unsafe {
        while matches!(cell.kind(), SexpType::Pairlist | SexpType::Language) {
            let tag = match names {
                Some(names) if index < names.len() => {
                    let name = names.raw().element(index);
                    if name != values::na_string() && !name.bytes().is_empty() {
                        heap.install_char(name)?
                    } else {
                        values::nil()
                    }
                }
                _ => values::nil(),
            };
            heap.set_tag(cell, tag);
            cell = cell.cdr();
            index += 1;
        }
    }
    Ok(())
}

/// The symbol a string names, as GNU R's `installTrChar` gives it for an attribute name.
#[inline]
pub fn install_name(_context: &mut Cx<'_>, name: Local<'_, Chars>) -> R<Gc<'static, Symbol>> {
    // SAFETY: the string is rooted and interning may allocate, which `&mut Cx` permits; a
    // symbol lives as long as the heap.
    unsafe { Ok(Gc::adopt(values::install_charsxp(name.raw())?)) }
}

/// [`install_name`] for element `at` of `names`, which the rooted vector keeps alive, so the
/// name needs no root of its own.
#[inline(always)]
pub fn install_name_at(
    context: &mut Cx<'_>,
    names: Local<'_, Str>,
    at: usize,
) -> R<Gc<'static, Symbol>> {
    let name = names.get(context, at).raw();
    // SAFETY: as for `install_name`, and the vector holds the string.
    unsafe { Ok(Gc::adopt(values::install_charsxp(name)?)) }
}

/// The symbol of a string as the heap's `install_char` gives it, which installs `NA` as `NA`.
#[inline]
pub fn install_interned(_context: &mut Cx<'_>, name: Local<'_, Chars>) -> R<Gc<'static, Symbol>> {
    // SAFETY: as for `install_name`.
    unsafe { Ok(Gc::adopt(crate::heap().install_char(name.raw())?)) }
}

/// `value` coerced to `kind` as `coerceVector` does, keeping its attributes; itself when it
/// already has that type, ALTREP or not.
#[inline]
pub fn coerce<'s>(context: &mut Cx<'s>, value: Local<'s>, kind: SexpType) -> R<Local<'s>> {
    if value.r_type() == kind {
        return Ok(value);
    }
    // SAFETY: the value is rooted, and coercion allocates, which `&mut Cx` permits.
    Ok(unsafe { rooted(context, coerce_vector(value.raw(), kind)?) })
}

/// `value` coerced to another type `kind` with no attributes, as a dimnames component is
/// stored.
#[inline]
pub fn coerce_bare<'s>(context: &mut Cx<'s>, value: Local<'s>, kind: SexpType) -> R<Local<'s>> {
    assert!(value.r_type() != kind, "a coercion to the value's own type");
    let converted = coerce(context, value, kind)?;
    // SAFETY: a coercion to another type is a new vector that only this handle reaches.
    unsafe { values::clear_attributes(converted.raw()) };
    Ok(converted)
}

/// A factor's labels as a character vector.
#[inline]
pub fn factor_as_character<'s>(context: &mut Cx<'s>, factor: Local<'s>) -> R<Local<'s>> {
    // SAFETY: the factor is rooted, and the result allocates, which `&mut Cx` permits.
    Ok(unsafe { rooted(context, crate::coerce::factor_as_character(factor.raw())?) })
}

/// `object` as an ordinary object: an ALTREP instance's expanded form, anything else itself.
#[inline]
pub fn materialize<'s>(context: &mut Cx<'s>, object: Local<'s>) -> R<Local<'s>> {
    match object.downcast::<Alt>() {
        Some(instance) => (crate::interp().hooks.materialize_altrep)(context, instance),
        None => Ok(object),
    }
}

/// Evaluates the call `function(arguments...)` in `environment`, with the arguments in the
/// call as they are, so a symbol or call among them is evaluated there.
pub fn call_function<'s>(
    context: &mut Cx<'s>,
    function: &str,
    arguments: &[Local<'s>],
    environment: Local<'s, Environment>,
) -> R<Local<'s>> {
    let arguments: SmallVec<[Sexp; 4]> = arguments.iter().map(|argument| argument.raw()).collect();
    // SAFETY: the arguments and the environment are rooted, and the call is rooted before the
    // evaluation, which may run any R code, as `&mut Cx` permits.
    unsafe {
        let function = values::install(function)?;
        let call = rooted(context, values::call(function, &arguments)?);
        Ok(rooted(
            context,
            crate::eval::eval(call.raw(), environment.raw())?,
        ))
    }
}

/// The call `quote(value)`, which evaluates to `value` itself.
#[inline]
pub fn quoted<'s>(context: &mut Cx<'s>, value: Local<'s>) -> R<Local<'s>> {
    // SAFETY: the value is rooted, and the call allocates, which `&mut Cx` permits.
    Ok(unsafe {
        rooted(
            context,
            values::call(values::symbols().quote, &[value.raw()])?,
        )
    })
}

/// `value` as an argument of a call that evaluates to it: quoted when it is a symbol, a call, a
/// promise or `...`, which evaluating would change, and as it is otherwise.
pub fn quoted_value<'s>(context: &mut Cx<'s>, value: Local<'s>) -> R<Local<'s>> {
    match value.r_type() {
        SexpType::Symbol | SexpType::Language | SexpType::Promise | SexpType::Dots => {
            quoted(context, value)
        }
        _ => Ok(value),
    }
}

/// `1:count` as a compact sequence, when the host provides one.
#[inline]
pub fn integer_sequence<'s>(context: &mut Cx<'s>, count: usize) -> R<Option<Local<'s>>> {
    (crate::interp().hooks.compact_sequence)(context, SexpType::Integer, count, 1.0, 1.0)
}

/// The first `count` cells of the pairlist `list` as a new pairlist with their tags, padded
/// with untagged `NULL`s.
pub fn pairlist_prefix<'s>(context: &mut Cx<'s>, list: Local<'s>, count: usize) -> R<Local<'s>> {
    let mut items = Vec::with_capacity(count);
    let mut cell = list.read(context).downcast::<Pairlist>();
    while items.len() < count {
        match cell {
            Some(pair) => {
                items.push((pair.tag().raw(), pair.head().raw()));
                cell = pair.rest().downcast();
            }
            None => items.push((values::nil(), values::nil())),
        }
    }
    // SAFETY: the items are the fields of the rooted `list`'s cells, which keep them alive
    // while the new cells allocate, as `&mut Cx` permits.
    Ok(unsafe { rooted(context, values::pairlist(&items, SexpType::Pairlist)?) })
}

/// Copies the first `count` elements of `from` into the new vector `to` in one bulk copy, which
/// for a list or a character vector counts its references once.
pub fn copy_prefix<T: Vector>(
    _context: &mut Cx<'_>,
    from: Local<'_, T>,
    to: &mut Fresh<'_, T>,
    count: usize,
) -> R<()> {
    assert!(
        count <= from.len() && count <= to.len(),
        "element index out of bounds"
    );
    // SAFETY: both are rooted standard vectors of one type, `to` is new and visible to nothing
    // else, and the count is in bounds of both.
    unsafe {
        match T::TYPE {
            SexpType::String | SexpType::List | SexpType::Expression => {
                crate::heap().copy_elements(to.raw(), 0, from.raw(), 0, count);
                Ok(())
            }
            kind => {
                let size = kind
                    .element_size()
                    .ok_or_else(|| error("internal error: a copy of a vector without elements"))?;
                std::ptr::copy_nonoverlapping(
                    from.raw().data().cast_const(),
                    to.raw().data(),
                    count * size,
                );
                Ok(())
            }
        }
    }
}

/// The empty string, which the heap keeps for as long as it lives.
#[inline]
pub fn blank() -> Gc<'static, Chars> {
    // SAFETY: the empty string is a permanent root of the heap.
    unsafe { Gc::adopt(values::blank_string()) }
}

/// The first element as a double: `NA` for an empty vector or a type with no numeric reading.
#[inline]
pub fn real_scalar(_context: &mut Cx<'_>, value: Local<'_>) -> f64 {
    // SAFETY: the value is rooted, and reading an ALTREP's first element may allocate, which
    // `&mut Cx` permits.
    unsafe { values::as_real_scalar(value.raw()) }
}

/// Element `index` of a logical or integer vector, through its ALTREP class's `Elt` method
/// when it has one.
#[inline]
pub fn int_element(_context: &mut Cx<'_>, vector: Local<'_>, index: usize) -> R<i32> {
    // SAFETY: the vector is rooted and of an integer type, the index is in bounds, and an
    // ALTREP class's method may allocate, which `&mut Cx` permits.
    unsafe {
        let raw = vector.raw();
        assert!(
            matches!(raw.kind(), SexpType::Logical | SexpType::Integer)
                && index < values::length(raw),
            "element index out of bounds"
        );
        values::int_elt(raw, index)
    }
}

/// Element `index` of a double vector, through its ALTREP class's `Elt` method when it has
/// one.
#[inline]
pub fn real_element(_context: &mut Cx<'_>, vector: Local<'_>, index: usize) -> R<f64> {
    // SAFETY: as for `int_element`, for a double vector.
    unsafe {
        let raw = vector.raw();
        assert!(
            raw.kind() == SexpType::Real && index < values::length(raw),
            "element index out of bounds"
        );
        values::real_elt(raw, index)
    }
}

/// Element `index` of a character vector, list or expression vector, read through its ALTREP
/// class's `Elt` method when it has one.
#[inline]
pub fn item<'s>(context: &mut Cx<'s>, vector: Local<'s>, index: usize) -> R<Local<'s>> {
    // SAFETY: the vector is rooted and holds pointers, the index is in bounds, and the method
    // may allocate, which `&mut Cx` permits. The element is rooted before anything else runs.
    unsafe {
        let raw = vector.raw();
        assert!(
            matches!(
                raw.kind(),
                SexpType::String | SexpType::List | SexpType::Expression
            ) && index < values::length(raw),
            "element index out of bounds"
        );
        let element = raw.element(index);
        crate::unwind::raise_parked()?;
        Ok(rooted(context, element))
    }
}

/// Stores element `index` of `from`, a character vector or list of `to`'s type read as
/// [`item`] reads it, in slot `slot` of the new vector `to`, without a root of its own.
#[inline]
pub fn store_item<T: Elements>(
    _context: &mut Cx<'_>,
    from: Local<'_>,
    index: usize,
    to: &mut Fresh<'_, T>,
    slot: usize,
) -> R<()> {
    // SAFETY: `from` is rooted, of `to`'s type, and in bounds; `to` is new and rooted, and the
    // element goes into it before anything else allocates.
    unsafe {
        let raw = from.raw();
        assert!(
            raw.kind() == T::TYPE && index < values::length(raw) && slot < to.len(),
            "element index out of bounds"
        );
        let element = raw.element(index);
        crate::unwind::raise_parked()?;
        values::set_elt(to.raw(), slot, element);
    }
    Ok(())
}

/// The length, first value and increment of a compact integer or double sequence.
#[inline]
pub fn compact_sequence(vector: impl Pointer<Value>) -> Option<(usize, f64, f64)> {
    // SAFETY: the handle is a live object, and the test reads its class and its stored info.
    unsafe { values::compact_sequence(vector.raw()) }
}

/// A pairlist or call as a list with the cells' tags as names.
#[inline]
pub fn pairlist_to_list<'s>(context: &mut Cx<'s>, list: Local<'_>) -> R<Local<'s>> {
    let (count, tagged) = cell_entries(list.read(context))
        .fold((0, false), |(count, tagged), (_, tag)| {
            (count + 1, tagged || tag.r_type() != SexpType::Nil)
        });
    let result = context.alloc_unfilled::<List>(count)?;
    let mut result = result
        .fill_elements(
            context,
            cell_entries(list.read(context)).map(|(head, _)| head),
        )
        .owned();
    copy_attributes_to(context, list, &mut result)?;
    if tagged {
        let names = context.alloc_unfilled::<Str>(count)?;
        let names = names.fill_elements(
            context,
            cell_entries(list.read(context)).map(|(_, tag)| match tag.downcast::<Symbol>() {
                Some(symbol) => symbol.name(),
                None => blank(),
            }),
        );
        let names = names.finish().value();
        set_attribute(context, &mut result, symbol(|symbols| symbols.names), names)?;
    }
    Ok(result.finish().value())
}

/// A list as a pairlist or call of `kind`, its names as the cells' tags. `tag_na` makes an `NA`
/// name the tag `NA`, where it otherwise leaves the cell untagged.
#[inline]
pub fn list_to_pairlist<'s>(
    context: &mut Cx<'s>,
    list: Local<'_, List>,
    kind: SexpType,
    tag_na: bool,
) -> R<Owned<'s>> {
    vector_to_pairlist(context, list.value(), kind, tag_na)
}

/// [`list_to_pairlist`] for a list or an expression vector.
pub fn vector_to_pairlist<'s>(
    context: &mut Cx<'s>,
    vector: Local<'_>,
    kind: SexpType,
    tag_na: bool,
) -> R<Owned<'s>> {
    let vector = inner(context, vector);
    if let Some(list) = dense::<List>(context, vector)? {
        return elements_to_pairlist(context, list, kind, tag_na);
    }
    match dense::<Expression>(context, vector)? {
        Some(expressions) => elements_to_pairlist(context, expressions, kind, tag_na),
        None => Err(error(
            "internal error: a pairlist from a vector that is not a list",
        )),
    }
}

fn elements_to_pairlist<'s, T: Elements<Element = Value>>(
    context: &mut Cx<'s>,
    elements: Local<'s, T>,
    kind: SexpType,
    tag_na: bool,
) -> R<Owned<'s>> {
    let names = names_of(context, elements.value())?;
    let names = dense::<Str>(context, names)?;
    let mut cells = Cells::new(kind);
    let null = null();
    for index in 0..elements.len() {
        let tag = match names {
            Some(names) if index < names.len() => {
                let name = names.get(context, index);
                if is_na(name) {
                    if tag_na {
                        let na = install_bytes(context, b"NA")?;
                        context.root(na).value()
                    } else {
                        null
                    }
                } else if name.bytes().is_empty() {
                    null
                } else {
                    install_element(context, names, index)?.value()
                }
            }
            _ => null,
        };
        let value = context.root(elements.get(context, index));
        cells.push(context, tag, value)?;
    }
    match cells.finish() {
        Some(cells) => Ok(cells),
        // SAFETY: `NULL` is permanent and holds nothing a caller could change.
        None => Ok(unsafe { Owned::assume(null) }),
    }
}

/// Element `index` of an atomic vector as a string, as `as.character` converts it.
#[inline]
pub fn element_text<'s>(
    context: &mut Cx<'s>,
    vector: Local<'s>,
    index: usize,
) -> R<Local<'s, Chars>> {
    // SAFETY: the vector is rooted and the index in bounds, and the conversion allocates,
    // which `&mut Cx` permits. The string is rooted before anything else runs.
    unsafe {
        assert!(
            index < values::length(vector.raw()),
            "element index out of bounds"
        );
        let chars = crate::coerce::element_as_charsxp(vector.raw(), index)?;
        Ok(context.root(Gc::<Chars>::adopt(chars)))
    }
}

/// The empty argument, as an empty symbol in a call evaluates, which the heap keeps for as
/// long as it lives.
#[inline]
pub fn missing_argument<'s>() -> Local<'s> {
    // SAFETY: the missing-argument marker is a permanent root of the heap.
    unsafe { Local::adopt(values::missing_arg()) }
}

/// `x[i]` for an attribute-free atomic vector and a plain numeric scalar within bounds, read
/// through an ALTREP class's `Elt` method without expanding the vector. `None` otherwise.
#[inline(always)]
pub fn scalar_subset<'s>(
    context: &mut Cx<'s>,
    object: Local<'s>,
    index: Local<'s>,
) -> R<Option<Local<'s>>> {
    // SAFETY: both are rooted, and the element allocates, which `&mut Cx` permits; it is rooted
    // before anything else runs.
    unsafe {
        let element = crate::element_access::scalar_subset(object.raw(), index.raw())?;
        Ok(element.map(|element| rooted(context, element)))
    }
}

/// `x[...]` for a ry Array, which makes an Array.
pub fn array_subset<'s>(
    context: &mut Cx<'s>,
    array: Local<'s>,
    indices: &[Local<'s>],
    call: Option<Local<'s>>,
) -> R<Local<'s>> {
    let indices: SmallVec<[Sexp; 4]> = indices.iter().map(|index| index.raw()).collect();
    let call = call.map_or_else(values::unbound, |call| call.raw());
    // SAFETY: the array, the subscripts and the call are rooted, and the result allocates,
    // which `&mut Cx` permits.
    unsafe {
        let result = crate::arrays::subset(array.raw(), &indices, call)?;
        Ok(rooted(context, result))
    }
}

/// Copies every attribute of `from` onto `to`, with the object and S4 bits.
pub fn copy_attributes_to<'s, T: Kind>(
    context: &mut Cx<'s>,
    from: Local<'_>,
    to: &mut Owned<'s, T>,
) -> R<()> {
    copy_attribute_cells(context, from, to.get().value(), true)
}

/// Copies the attributes of `from` onto `to`, which the caller may change, with its object and
/// S4 bits, leaving out the names, dim and dimnames unless `keep_names_dims` asks for them.
#[inline]
fn copy_attribute_cells(
    context: &mut Cx<'_>,
    from: Local<'_>,
    to: Local<'_>,
    keep_names_dims: bool,
) -> R<()> {
    if from.attributes(context).downcast::<Pairlist>().is_some() {
        copy_attribute_list(context, from, to, keep_names_dims)?;
    }
    // SAFETY: the caller may change `to`, and setting header bits allocates nothing.
    unsafe {
        let (from, to) = (from.raw(), to.raw());
        if from.is_object() {
            to.set_object(true);
        }
        if from.has_gp(gp::S4_OBJECT) {
            to.set_gp_bits(gp::S4_OBJECT, true);
        }
    }
    Ok(())
}

/// The attribute list half of [`copy_attribute_cells`], outlined so a value without
/// attributes, the common case, pays only for the check.
#[inline(never)]
fn copy_attribute_list(
    context: &mut Cx<'_>,
    from: Local<'_>,
    to: Local<'_>,
    keep_names_dims: bool,
) -> R<()> {
    let mut cell = context.root(from.attributes(context));
    while let Some(pair) = cell.downcast::<Pairlist>() {
        let pair = pair.read(context);
        let (tag, value, rest) = (
            pair.tag(),
            context.root(pair.head()),
            context.root(pair.rest()),
        );
        let structural = tag.is(symbol(|symbols| symbols.names))
            || tag.is(symbol(|symbols| symbols.dim))
            || tag.is(symbol(|symbols| symbols.dimnames));
        if keep_names_dims || !structural {
            match tag.downcast::<Symbol>() {
                Some(tag) => store_attribute(context, to, permanent(tag), value)?,
                // C code can give an attribute any tag with `SET_ATTRIB`, and GNU R's
                // `copyMostAttrib` copies it as it is.
                None => {
                    let tag = context.root(tag);
                    store_attribute(context, to, tag, value)?
                }
            }
        }
        cell = rest;
    }
    Ok(())
}

/// `x[[...]]` on a ry Array.
pub fn array_subset2<'s>(
    context: &mut Cx<'s>,
    array: Local<'s>,
    indices: &[Local<'s>],
    call: Option<Local<'s>>,
) -> R<Local<'s>> {
    let indices: SmallVec<[Sexp; 4]> = indices.iter().map(|index| index.raw()).collect();
    let call = call.map_or_else(values::unbound, |call| call.raw());
    // SAFETY: the array, the subscripts and the call are rooted, and the result allocates,
    // which `&mut Cx` permits.
    unsafe {
        let result = crate::arrays::subset2(array.raw(), &indices, call)?;
        Ok(rooted(context, result))
    }
}

/// `x[[...]]` on a ry record.
pub fn record_subset2<'s>(
    context: &mut Cx<'s>,
    record: Local<'s>,
    indices: &[Local<'s>],
    call: Option<Local<'s>>,
) -> R<Local<'s>> {
    let indices: SmallVec<[Sexp; 4]> = indices.iter().map(|index| index.raw()).collect();
    let call = call.map_or_else(values::unbound, |call| call.raw());
    // SAFETY: the record, the subscripts and the call are rooted, and the result allocates,
    // which `&mut Cx` permits.
    unsafe {
        let result = crate::records::subset2(record.raw(), &indices, call)?;
        Ok(rooted(context, result))
    }
}

/// The value `name` has in the frame of `environment` itself, its promise forced, or `None`
/// when the frame does not bind it: `e[["name"]]` and `e$name`.
#[inline]
pub fn frame_value<'s>(
    context: &mut Cx<'s>,
    environment: Local<'s>,
    name: Local<'_, Chars>,
) -> R<Option<Local<'s>>> {
    let symbol = install(context, name)?;
    frame_symbol_value(context, environment, symbol)
}

/// [`frame_value`] for the variable `symbol`.
pub fn frame_symbol_value<'s>(
    context: &mut Cx<'s>,
    environment: Local<'s>,
    symbol: impl Pointer<Symbol>,
) -> R<Option<Local<'s>>> {
    match environment.downcast::<Environment>() {
        Some(environment) => crate::eval::frame_value(context, environment, symbol),
        None => Ok(None),
    }
}

/// `record$name` on a ry record.
pub fn record_dollar<'s>(
    context: &mut Cx<'s>,
    record: Local<'s>,
    name: Local<'_, Chars>,
    call: Option<Local<'s>>,
) -> R<Local<'s>> {
    let call = call.map_or_else(values::unbound, |call| call.raw());
    // SAFETY: the record, the name and the call are rooted, and the result allocates, which
    // `&mut Cx` permits.
    unsafe {
        let result = crate::records::dollar(record.raw(), name.bytes(context), call)?;
        Ok(rooted(context, result))
    }
}

/// Marks `value` as shared for good, so no later assignment modifies it in place.
pub fn mark_shared(value: Local<'_>) {
    // SAFETY: the value is rooted, and saturating its reference count only makes later writes
    // copy.
    unsafe { value.raw().mark_not_mutable() }
}

/// The call `call` evaluated in `environment` with its first `count` arguments forced before
/// the function runs, as `forceAndCall` evaluates it.
pub fn force_and_call<'s>(
    context: &mut Cx<'s>,
    call: Local<'_, Language>,
    count: usize,
    environment: Local<'_, Environment>,
) -> R<Local<'s>> {
    // SAFETY: both are rooted, and the call runs R code, which `&mut Cx` permits.
    unsafe {
        let value = crate::eval::force_and_call(call.raw(), count, environment.raw())?;
        Ok(rooted(context, value))
    }
}

/// `expression` evaluated in `environment`.
pub fn evaluate<'s>(
    context: &mut Cx<'s>,
    expression: Local<'s>,
    environment: Local<'s, Environment>,
) -> R<Local<'s>> {
    // SAFETY: both are rooted, and evaluation runs R code, which `&mut Cx` permits.
    unsafe {
        let value = crate::eval::eval(expression.raw(), environment.raw())?;
        Ok(rooted(context, value))
    }
}

/// `value`, or the value of the promise it is, forced.
pub fn force<'s>(context: &mut Cx<'s>, value: Local<'s>) -> R<Local<'s>> {
    crate::eval::forced_value(context, value)
}

/// The S3 method of the internal generic `generic` for `arguments` applied, or `None` when
/// the first argument's class has none.
#[inline]
pub fn dispatch_builtin<'s, const COUNT: usize>(
    context: &mut Cx<'s>,
    generic: Gc<'_, Symbol>,
    call: Local<'s>,
    arguments: [Local<'s>; COUNT],
    environment: Local<'s, Environment>,
) -> R<Option<Local<'s>>> {
    let arguments = arguments.map(|argument| crate::builtins::Arg {
        tag: values::nil(),
        value: argument.raw(),
    });
    // SAFETY: the generic, the call, the arguments and the environment are rooted, and the
    // method runs R code, which `&mut Cx` permits.
    unsafe {
        let value = crate::dispatch::dispatch_builtin(
            generic.raw(),
            call.raw(),
            &arguments,
            environment.raw(),
        )?;
        Ok(value.map(|value| rooted(context, value)))
    }
}

/// The environment a special's call runs in, made on demand for a slot frame.
pub fn call_environment<'s>(context: &mut Cx<'s>, call: &Call<'_>) -> R<Local<'s, Environment>> {
    // SAFETY: making the frame's environment allocates, which `&mut Cx` permits, and the
    // result is rooted before anything else allocates.
    let environment = unsafe { rooted(context, call.env()?) };
    environment
        .downcast::<Environment>()
        .ok_or_else(|| error("internal error: a call has no environment"))
}

/// A symbol's handle for any scope: the heap roots every symbol for its whole life.
#[inline]
pub fn permanent(symbol: impl Pointer<Symbol>) -> Gc<'static, Symbol> {
    // SAFETY: the symbol is live, and the symbol table keeps it so.
    unsafe { Gc::adopt(symbol.raw()) }
}

/// [`with`] for a raw function whose callers treat its result as rooted in their own scope, as
/// they do the result of a raw allocation: the result is rooted again once the body's roots are
/// released.
///
/// # Safety
///
/// As for [`with`].
#[inline]
pub unsafe fn with_result<T: crate::unwind::Rooted>(
    body: impl for<'s> FnOnce(&mut Cx<'s>) -> R<T>,
) -> R<T> {
    // SAFETY: the caller's contract.
    let result = unsafe { with(body) };
    if let Ok(value) = &result {
        value.root();
    }
    result
}

/// A copy of `value` with its own storage, for a caller that changes it where it is: GNU R's
/// `shallow_duplicate`, which also makes one of ry's Arrays a plain R vector.
pub fn shallow_copy<'s>(context: &mut Cx<'s>, value: Local<'_>) -> R<Owned<'s>> {
    let copy = match copy_of(context, value, false, false)? {
        Some(copy) => copy,
        None => inner(context, value),
    };
    // SAFETY: a copy is new, so only this handle reaches it, and an object that is never
    // copied is changed where it is, as above.
    Ok(unsafe { Owned::assume(copy) })
}

/// Copies the attributes of `from` onto `to` with its object and S4 bits, leaving out the
/// names, dim and dimnames unless `keep_names_dims` asks for them.
pub fn copy_most_attributes<T: Kind>(
    context: &mut Cx<'_>,
    from: Local<'_>,
    to: &mut Owned<'_, T>,
    keep_names_dims: bool,
) -> R<()> {
    copy_attribute_cells(context, from, to.get().value(), keep_names_dims)
}

/// Resizes `vector` and its names where they are to `length` elements, as GNU R grows a
/// vector that has room: true when both are resizable vectors with that much room that nothing
/// else refers to and `vector` has no dim or dimnames, and otherwise false, having changed
/// nothing. Elements past the old length are zeros, `NULL`s or empty strings.
pub fn resize_in_place<T: Vector>(
    _context: &mut Cx<'_>,
    vector: &mut Owned<'_, T>,
    length: usize,
) -> R<bool> {
    let heap = crate::heap();
    let symbols = values::symbols();
    let raw = vector.get().raw();
    // SAFETY: the vector is rooted, and the tests read the headers of it, its names and its
    // attribute list. The caller owns the vector, and its names have a reference count of at
    // most one, the vector's attribute, so no other value sees either resize. Both have the room.
    unsafe {
        let room = |object: Sexp| {
            heap.is_resizable(object)
                && !object.is_altrep()
                && length as isize <= object.capacity()
                && !values::maybe_shared(object)
        };
        let names = values::get_attr(raw, symbols.names);
        let fits = values::get_attr(raw, symbols.dim) == values::nil()
            && values::get_attr(raw, symbols.dimnames) == values::nil()
            && room(raw)
            && (names == values::nil() || (names.kind() == SexpType::String && room(names)));
        if !fits {
            return Ok(false);
        }
        heap.resize_vector(raw, length as isize)?;
        if names != values::nil() {
            heap.resize_vector(names, length as isize)?;
        }
    }
    Ok(true)
}

/// The names of the owned `vector`, to change where they are, when they are a standard
/// character vector that only the vector's attribute refers to.
pub fn owned_names<'s, T: Kind>(
    context: &mut Cx<'s>,
    vector: &mut Owned<'s, T>,
) -> Option<Owned<'s, Str>> {
    // SAFETY: the vector is rooted, and its attributes are a pairlist this only reads. A
    // reference count of at most one is the attribute's, which belongs to the vector the caller
    // owns, so nothing else observes the names; the root keeps them alive should the attribute
    // be replaced.
    unsafe {
        let names = values::get_attr(vector.get().raw(), values::symbols().names);
        if names.kind() != SexpType::String || names.is_altrep() || values::maybe_shared(names) {
            return None;
        }
        let names = rooted(context, names).standard::<Str>()?;
        Some(Owned::assume(names))
    }
}

/// A new vector of `length` elements with room to grow in place by GNU R's factor of 1.05.
pub fn alloc_with_room<'s, T: Vector>(context: &mut Cx<'s>, length: usize) -> R<Fresh<'s, T>> {
    let capacity = length + length / 20;
    let heap = crate::heap();
    // SAFETY: `T::TYPE` is a vector type, the new vector is rooted before anything else
    // allocates, and shrinking it to `length` is within its capacity.
    unsafe {
        let vector = heap.alloc_resizable_vector(T::TYPE, capacity as isize)?;
        rooted(context, vector);
        let vector = Fresh::<T>::adopt(vector);
        heap.resize_vector(vector.raw(), length as isize)?;
        Ok(vector)
    }
}

/// Moves every element of the list `from` to the start of the new list `to`, leaving `from`
/// empty: a list that grows by copying passes its references on instead of counting each one
/// into the copy and back out of the original.
pub fn move_elements<T: Elements>(
    _context: &mut Cx<'_>,
    to: &mut Fresh<'_, T>,
    from: &mut Owned<'_, T>,
) {
    assert!(
        matches!(T::TYPE, SexpType::List | SexpType::Expression),
        "moving the elements of a vector that is not a list"
    );
    assert!(from.get().len() <= to.len(), "element index out of bounds");
    // SAFETY: both are standard lists, distinct because `to` is new, whose slots still hold the
    // `NULL` a new list starts with. The caller owns `from`, so what it leaves empty is seen by
    // no other value.
    unsafe { crate::heap().move_elements(to.raw(), from.get().raw()) }
}

/// Stores `count` elements of `from` from `from_start` into `to` from `to_start`, with one
/// barrier decision for the whole run. When `from` is `to`, the two ranges must not overlap.
pub fn copy_elements<T: Elements>(
    _context: &mut Cx<'_>,
    to: &mut Owned<'_, T>,
    to_start: usize,
    from: Local<'_, T>,
    from_start: usize,
    count: usize,
) {
    let target = to.get();
    assert!(
        to_start + count <= target.len() && from_start + count <= from.len(),
        "element index out of bounds"
    );
    assert!(
        target.raw() != from.raw()
            || to_start + count <= from_start
            || from_start + count <= to_start,
        "overlapping element ranges"
    );
    // SAFETY: both are standard vectors of one handle kind, the ranges are in bounds and apart,
    // and the caller owns `to`.
    unsafe { crate::heap().copy_elements(target.raw(), to_start, from.raw(), from_start, count) }
}

/// `call` in the form an error raised for the replacement call of an assignment names.
pub fn generated_call<'s>(context: &mut Cx<'s>, call: Local<'s>) -> R<Local<'s>> {
    // SAFETY: the call is rooted, and rebuilding it allocates, which `&mut Cx` permits.
    unsafe { Ok(rooted(context, crate::unwind::generated_call(call.raw())?)) }
}

/// The srcref of the statement running (GNU R's `R_Srcref`), which `sys.call` and
/// `traceback` read from the calls it makes.
#[inline]
pub fn current_srcref<'s>(context: &Cx<'s>) -> Local<'s> {
    // SAFETY: the interpreter roots its current srcref, and the result is rooted again before
    // anything can replace it.
    unsafe { rooted(context, crate::interp().srcref) }
}

/// Makes `srcref` the srcref of the statement running. The interpreter roots it from then on,
/// so it may be a pointer nothing else holds.
#[inline]
pub fn set_srcref(_context: &Cx<'_>, srcref: impl Pointer<Value>) {
    crate::interp().srcref = srcref.raw();
}

/// The condition of `if` and `while` as a flag, with GNU R's errors for one that is not a
/// single `TRUE` or `FALSE`. `call` is the call the errors name.
#[inline]
pub fn condition(_context: &mut Cx<'_>, value: Local<'_>, call: Local<'_>) -> R<bool> {
    // SAFETY: both are rooted, and reading a logical from an ALTREP object may allocate, which
    // `&mut Cx` permits.
    unsafe { crate::eval::as_condition(value.raw(), call.raw()) }
}

/// Stops at the statement about to run when an attached debugger asks to.
pub fn debugger_statement(_context: &mut Cx<'_>) -> R<()> {
    // SAFETY: the debugger runs its adapter and R code, which `&mut Cx` permits.
    unsafe { crate::debugger::statement() }
}

/// Runs the loop `call` as compiled code when the compiler takes it: a top-level loop, which
/// GNU R compiles when it starts. `sequence` is the evaluated sequence of a `for`. `false` when
/// the compiler declines and the tree walker runs the loop.
pub fn compiled_loop<'s>(
    _context: &mut Cx<'s>,
    call: Local<'s>,
    sequence: Option<Local<'s>>,
    environment: Local<'s, Environment>,
) -> R<bool> {
    // SAFETY: the call, the sequence and the environment are rooted, and the loop runs R code,
    // which `&mut Cx` permits. Its value is always `NULL`.
    unsafe {
        let ran =
            crate::bytecode::run_loop(call.raw(), sequence.map(Local::raw), environment.raw())?;
        Ok(ran.is_some())
    }
}

/// Counts `value`, when there is one, as referenced while `body` runs, so that a write to a
/// variable bound to it copies it: the sequence of a `for` loop, whose elements still to come
/// must not change.
#[inline]
pub fn referenced_while<'s, T>(
    context: &mut Cx<'s>,
    value: Option<Local<'_>>,
    body: impl FnOnce(&mut Cx<'s>) -> R<T>,
) -> R<T> {
    if let Some(value) = value {
        // SAFETY: the value is rooted, and the count is given back whatever the body does.
        unsafe { value.raw().increment_refcount() };
    }
    let result = body(context);
    if let Some(value) = value {
        // SAFETY: as above.
        unsafe { value.raw().decrement_refcount() };
    }
    result
}

/// The error for a native ry value, one of ry's records or 64-bit vectors, that reaches R code
/// which cannot take one. `expression` is the code that gave it, which the message quotes.
pub fn boundary_error(value: Local<'_>, expression: Local<'_>, call: Local<'_>) -> Unwind {
    // SAFETY: the three are rooted, and the message only reads them.
    unsafe { crate::records::boundary_error(value.raw(), expression.raw(), call.raw()) }
}

/// The closure of `formals` and `body` in `environment`, as `function` makes it. `srcref` is
/// the `function` call's fourth element, or `NULL`.
pub fn closure<'s>(
    context: &mut Cx<'s>,
    formals: Local<'s>,
    body: Local<'s>,
    srcref: Local<'s>,
    environment: Local<'s, Environment>,
) -> R<Local<'s>> {
    // SAFETY: the four are rooted, the closure allocates, which `&mut Cx` permits, and it is
    // rooted before anything else allocates.
    unsafe {
        let closure =
            crate::eval::make_closure(formals.raw(), body.raw(), srcref.raw(), environment.raw())?;
        Ok(rooted(context, closure))
    }
}

/// A closure of `formals` and `body`, with `srcref`, over an environment the frame at `owner`
/// holds: the one that stands for it when `pending`, else its own. The answer borrows the
/// context, for a caller that hands it on or roots it.
pub fn frame_closure<'c>(
    _context: &'c mut Cx<'_>,
    owner: usize,
    pending: bool,
    formals: Local<'_>,
    body: Local<'_>,
    srcref: Local<'_>,
) -> R<Gc<'c>> {
    let frame = &crate::interp().frames[owner];
    let environment = match pending {
        true => frame.pending.raw(),
        false => frame.env.raw(),
    };
    // SAFETY: the frame holds the environment and the other three are rooted while the
    // closure allocates, which `&mut Cx` permits, and the answer borrows the context, so
    // nothing allocates before the caller roots it.
    unsafe {
        let closure =
            crate::eval::make_closure(formals.raw(), body.raw(), srcref.raw(), environment)?;
        Ok(Gc::adopt(closure))
    }
}

/// The `break` (`next` false) or `next` of the loop in `environment`, raised as an error first
/// when no loop can catch it.
pub fn loop_jump(_context: &mut Cx<'_>, environment: Local<'_, Environment>, next: bool) -> Unwind {
    // SAFETY: the environment is rooted, and the test reads the stacks of loops and frames.
    if let Err(unwind) = unsafe { crate::eval::reachable_loop(environment.raw()) } {
        return unwind;
    }
    let target = environment.raw();
    crate::unwind::jump(match next {
        true => crate::unwind::Jump::Next { env: target },
        false => crate::unwind::Jump::Break { env: target },
    })
}

/// Whether a loop in `environment` goes on after its body ended with `result`: `false` after
/// the loop's own `break`, `true` after its `next` or a body that finished. Any other unwind
/// passes on.
#[inline]
pub fn loop_continues(result: R<()>, environment: Local<'_, Environment>) -> R<bool> {
    use crate::unwind::Jump;
    let own = environment.raw();
    match result {
        Ok(()) => Ok(true),
        Err(Unwind::Jump(Jump::Break { env: target })) if target == own => Ok(false),
        Err(Unwind::Jump(Jump::Next { env: target })) if target == own => Ok(true),
        Err(other) => Err(other),
    }
}

/// The value a `return()` that `unwind` carries to the frame of `environment`, rooted, or
/// `None` when `unwind` is no such return.
#[inline]
pub fn returned_value<'s>(
    context: &Cx<'s>,
    unwind: &Unwind,
    environment: impl Pointer<Value>,
) -> Option<Local<'s>> {
    match landing(context, unwind, environment) {
        Some((Landing::Return, value)) => Some(value),
        _ => None,
    }
}

/// The call cell of a self tail call that `unwind` carries to the frame of `environment`,
/// rooted ([`tail_call_jump`]), or `None` when `unwind` is no such call.
#[inline]
pub fn tail_call<'s>(
    context: &Cx<'s>,
    unwind: &Unwind,
    environment: impl Pointer<Value>,
) -> Option<Local<'s>> {
    match landing(context, unwind, environment) {
        Some((Landing::TailCall, call)) => Some(call),
        _ => None,
    }
}

/// The continuation a `Tailcall()` carries once it has landed in the frame it replaces, rooted,
/// or `None` when `unwind` is no such jump ([`crate::unwind::Jump::Continue`]).
#[inline]
pub fn continuation<'s>(context: &Cx<'s>, unwind: &Unwind) -> Option<Local<'s>> {
    match landing(context, unwind, null()) {
        Some((Landing::Continue, continuation)) => Some(continuation),
        _ => None,
    }
}

/// What a jump that lands at a frame carries there.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Landing {
    Return,
    TailCall,
    Continue,
}

/// What `unwind` carries to the frame of `environment`, rooted, or `None` when it carries
/// nothing there.
#[inline]
fn landing<'s>(
    context: &Cx<'s>,
    unwind: &Unwind,
    environment: impl Pointer<Value>,
) -> Option<(Landing, Local<'s>)> {
    use crate::unwind::Jump;
    let (landing, carried) = match *unwind {
        Unwind::Jump(Jump::Return { env, value }) if env == environment.raw() => {
            (Landing::Return, value)
        }
        Unwind::Jump(Jump::TailCall { env, call }) if env == environment.raw() => {
            (Landing::TailCall, call)
        }
        Unwind::Jump(Jump::Continue { continuation }) => (Landing::Continue, continuation),
        _ => return None,
    };
    // SAFETY: an unwind holds what it carries alive, and nothing allocates before the root.
    Some((landing, unsafe { rooted(context, carried) }))
}

/// The jump that replaces the frame of `environment` with its self call `call` of `args`: a
/// pairlist cell whose value is the call and whose rest is the arguments ([`tail_call`]).
pub fn tail_call_jump(
    context: &mut Cx<'_>,
    environment: Local<'_, Environment>,
    call: Local<'_>,
    args: &[Tagged<'_>],
) -> R<Unwind> {
    let rest = chain(context, args, null())?;
    let cell = cons(context, null(), call, rest)?;
    Ok(crate::unwind::jump(crate::unwind::Jump::TailCall {
        env: environment.raw(),
        call: cell.raw(),
    }))
}

/// The call and the arguments of the call cell [`tail_call_jump`] built, each rooted.
pub fn tail_call_parts<'s>(
    context: &Cx<'s>,
    cell: Local<'_>,
) -> R<(Local<'s>, SmallVec<[Tagged<'s>; 8]>)> {
    let Some(cell) = cell.downcast::<Pairlist>() else {
        return Err(error("internal error: a tail call is not a call cell"));
    };
    let cell = cell.read(context);
    let call = context.root(cell.head());
    let mut args = SmallVec::new();
    let mut rest = cell.rest();
    while let Some(arg) = rest.downcast::<Pairlist>() {
        args.push(Tagged {
            tag: context.root(arg.tag()),
            value: context.root(arg.head()),
        });
        rest = arg.rest();
    }
    Ok((call, args))
}

/// The expression a closure's body was defined with, also once it has compiled.
pub fn closure_source(closure: Gc<'_, Closure>) -> Option<Gc<'_>> {
    let body = closure.body();
    match body.downcast::<Bytecode>() {
        Some(code) => constants(code)?.get(crate::bytecode::SOURCE).copied(),
        None => Some(body),
    }
}

/// `value`, the result of the call `call` of a typed closure, checked against the return type
/// of `signature` (`annotations::check_return`).
pub fn check_return<'s>(
    context: &mut Cx<'s>,
    call: Local<'_>,
    signature: Local<'_>,
    value: Local<'_>,
) -> R<Local<'s>> {
    // SAFETY: the three are rooted, and a check may raise an error or convert the value, which
    // `&mut Cx` permits. The result is rooted before anything else allocates.
    unsafe {
        let value = crate::annotations::check_return(call.raw(), signature.raw(), value.raw())?;
        Ok(rooted(context, value))
    }
}

/// What keeps the environment of the returning slot frame at `index` alive past the frame as
/// it returns `value` (`eval::outliving_cause`).
pub fn outliving_cause(
    context: &Cx<'_>,
    index: usize,
    value: Local<'_>,
) -> Option<crate::eval::Site> {
    let frame = &crate::interp().frames[index];
    // The test reads the frame's slots, which only a slot frame with a pending environment has.
    assert!(
        frame.slots != crate::NO_SLOTS
            && frame
                .pending
                .get(context)
                .downcast::<Environment>()
                .is_some_and(|pending| pending.has_flag(gp::SLOT_FRAME)),
        "frame {index} is not a slot frame with a pending environment"
    );
    // SAFETY: the frame is live and holds its slots and environment, the value is rooted, and
    // the test reads reference counts and cells without allocating.
    unsafe { crate::eval::outliving_cause(index, value.raw()) }
}

/// Gives up what the environment of the returning frame at `index` holds when nothing else
/// counts a reference to it (`Heap::release_frame`). It frees nothing at once, so `value`,
/// which the frame returns, stays valid.
pub fn release_frame(_context: &Cx<'_>, index: usize, value: Gc<'_>) {
    let state = crate::interp();
    let frame = &state.frames[index];
    let environment = frame.env.raw();
    if environment == values::nil() {
        return;
    }
    let created = state
        .frame_closures
        .get(frame.closures as usize..)
        .unwrap_or(&[]);
    // SAFETY: the frame holds its environment, the interpreter traces the closures the frame
    // made, and releasing references frees nothing by itself.
    unsafe { crate::heap().release_frame(environment, value.raw(), created) }
}

/// What the pop of the frame at `index` owes a profile summary: the samples that waited, and
/// the count of a call to a package's closure (`eval::count_package_call`).
#[cold]
pub fn count_frame_exit(_context: &Cx<'_>, index: usize) {
    let state = crate::interp();
    let frame = &state.frames[index];
    let end = state
        .frames
        .get(index + 1)
        .map_or(state.frame_args.len(), |next| next.args as usize);
    let args = state
        .frame_args
        .get(frame.args as usize..end)
        .unwrap_or(&[]);
    // SAFETY: the frame holds its function and the interpreter traces its arguments, and
    // filing samples and counting a call allocate nothing on the heap.
    unsafe {
        if heap::activity::sample_ticked() {
            crate::profile_summary::resolve_samples(state.frames.len());
        }
        crate::eval::count_package_call(frame.function.raw(), Some(frame), args);
    }
}

/// The `return` of `value` from the closure whose frame is `environment`.
pub fn return_jump(environment: impl Pointer<Environment>, value: Local<'_>) -> Unwind {
    crate::unwind::jump(crate::unwind::Jump::Return {
        env: environment.raw(),
        value: value.raw(),
    })
}

/// Appends to `arguments` the argument cells `cells` of `call` evaluated in `environment` as a
/// builtin's are, with `...` expanded, keeping an empty argument when `keep_missing` asks. The
/// values already in `arguments` count as referenced while the rest evaluate, so an argument
/// that assigns to one of them copies it first.
pub fn evaluate_arguments<'s>(
    _context: &mut Cx<'s>,
    arguments: &mut SmallVec<[Tagged<'s>; 8]>,
    (cells, call): (Local<'s>, Local<'s>),
    environment: Local<'s, Environment>,
    keep_missing: bool,
) -> R<()> {
    // SAFETY: the cells, the call, the environment and the values already there are rooted,
    // evaluation runs R code, which `&mut Cx` permits, and the evaluator roots each value it
    // adds, in the context's scope, before the next one evaluates; the missing-argument marker
    // is permanent. A tag is a symbol or `NULL`, which the heap keeps.
    unsafe {
        let mut raw: crate::eval::Args = arguments
            .iter()
            .map(|argument| Arg {
                tag: argument.tag.raw(),
                value: argument.value.raw(),
            })
            .collect();
        let before = raw.len();
        crate::eval::evaluate_args_into(
            cells.raw(),
            environment.raw(),
            keep_missing,
            call.raw(),
            &mut raw,
        )?;
        for argument in &raw[before..] {
            arguments.push(Tagged {
                tag: Local::adopt(argument.tag),
                value: Local::adopt(argument.value),
            });
        }
    }
    Ok(())
}

/// Whether a call of the closure `function` may bind every argument to its value instead of a
/// promise without matching arguments to formals first: the closure is effect-free
/// ([`crate::effects::effect_free`]) and no formal's first read follows code that could run R
/// code ([`crate::effects::settles_alone`]).
pub fn binds_values_alone(_context: &mut Cx<'_>, function: Local<'_>) -> R<bool> {
    // SAFETY: the function is rooted, and the analysis may compile its body, which allocates,
    // as `&mut Cx` permits.
    unsafe {
        Ok(crate::effects::effect_free(function.raw())?
            && crate::effects::settles_alone(crate::effects::order_words(function.raw())))
    }
}

/// The function `.Internal(name(...))` calls, if there is one.
#[inline]
pub fn internal_function<'s>(context: &Cx<'s>, name: Local<'_, Symbol>) -> Option<Local<'s>> {
    let function = name.read(context).internal();
    matches!(function.r_type(), SexpType::Builtin | SexpType::Special)
        .then(|| context.root(function))
}

/// The call `head(rest...)`, sharing the cells of `rest`.
pub fn language<'s>(
    context: &mut Cx<'s>,
    head: Local<'_>,
    rest: Local<'_>,
) -> R<Local<'s, Language>> {
    let head = Tagged {
        tag: null(),
        value: head.value(),
    };
    let call = cells::<CALL_CELLS>(context, &[head], rest)?;
    call.downcast::<Language>()
        .ok_or_else(|| error("internal error: a call cell is not a call"))
}

/// The pairlist that starts with `value`, tagged `tag`, and continues with the cells of `rest`.
pub fn cons<'s, 'a>(
    context: &mut Cx<'s>,
    tag: Local<'a>,
    value: Local<'a>,
    rest: Local<'_>,
) -> R<Local<'s>> {
    let item = Tagged {
        tag: tag.value(),
        value: value.value(),
    };
    cells::<PAIRLIST_CELLS>(context, &[item], rest)
}

/// The pairlist of `items` in order, continued by the cells of `rest`.
pub fn chain<'s>(context: &mut Cx<'s>, items: &[Tagged<'_>], rest: Local<'_>) -> R<Local<'s>> {
    cells::<PAIRLIST_CELLS>(context, items, rest)
}

/// The `...` list of `items` in order, `NULL` when there are none.
pub fn dots<'s>(context: &mut Cx<'s>, items: &[Tagged<'_>]) -> R<Local<'s>> {
    cells::<DOTS_CELLS>(context, items, null())
}

/// The cells [`cells`] builds: a pairlist, a call (a pairlist whose first cell is a call
/// cell), or `...`.
const PAIRLIST_CELLS: u8 = 0;
const CALL_CELLS: u8 = 1;
const DOTS_CELLS: u8 = 2;

/// The cells of `items` before `rest`, of the kind `KIND` names. They are built back to front,
/// so each is complete when it allocates and none is written through a barrier afterwards. The
/// cell types are constants, so each allocation's size is too.
fn cells<'s, const KIND: u8>(
    context: &mut Cx<'s>,
    items: &[Tagged<'_>],
    rest: Local<'_>,
) -> R<Local<'s>> {
    let heap = crate::heap();
    // SAFETY: the items and `rest` are rooted, as `&mut Cx` permits, and an allocation keeps
    // its arguments, so the cells built so far survive the next one's allocation.
    unsafe {
        let mut list = rest.raw();
        let Some((first, others)) = items.split_first() else {
            return Ok(rooted(context, list));
        };
        let rest_kind = if KIND == DOTS_CELLS {
            SexpType::Dots
        } else {
            SexpType::Pairlist
        };
        for item in others.iter().rev() {
            list = heap.alloc_triple(rest_kind, item.value.raw(), list, item.tag.raw())?;
        }
        let kind = match KIND {
            CALL_CELLS => SexpType::Language,
            DOTS_CELLS => SexpType::Dots,
            _ => SexpType::Pairlist,
        };
        let list = heap.alloc_triple(kind, first.value.raw(), list, first.tag.raw())?;
        Ok(rooted(context, list))
    }
}

/// The call whose frame evaluates code in `environment`, which an error about a missing
/// variable names (`eval::lexical_call`).
pub fn lexical_call<'s>(context: &Cx<'s>, environment: Local<'_, Environment>) -> Local<'s> {
    // SAFETY: the environment is rooted, the search reads the frame stack, and the frame stack
    // holds the call it finds until the frame ends, which is after the context's scope.
    unsafe { rooted(context, crate::eval::lexical_call(environment.raw())) }
}

/// The call of the innermost frame whose environment is `environment`, or `NULL` when no
/// frame's is.
pub fn owning_call<'s>(context: &Cx<'s>, environment: Local<'_, Environment>) -> Local<'s> {
    let frames = &crate::interp().frames;
    // SAFETY: the environment is rooted, the test reads the frame, and the frame stack holds the
    // call it finds.
    unsafe {
        let call = frames
            .iter()
            .rev()
            .find(|frame| frame.owns(environment.raw()))
            .map_or_else(values::nil, |frame| frame.call.raw());
        rooted(context, call)
    }
}

/// Evaluates `value`, the right-hand side of `target <- value` in `environment`, letting a call
/// that takes `target` as its first argument update the value in place
/// (`eval::rebind_call`).
pub fn rebind<'s>(
    context: &mut Cx<'s>,
    target: Local<'s>,
    value: Local<'s>,
    environment: Local<'s, Environment>,
) -> R<Local<'s>> {
    // SAFETY: all three are rooted, and evaluation runs R code, which `&mut Cx` permits.
    unsafe {
        let value = crate::eval::rebind(target.raw(), value.raw(), environment.raw())?;
        Ok(rooted(context, value))
    }
}

/// Whether the frame of `environment` runs a compiled body, which keeps values in registers
/// that count no reference.
#[inline]
pub fn is_compiled_frame(context: &Cx<'_>, environment: Local<'_, Environment>) -> bool {
    environment.read(context).has_flag(gp::COMPILED_FRAME)
}

/// A promise of `code` already forced to `value`, which counts no reference to either, as
/// GNU R's `*tmp*` and value promises count none: a replacement then sees its target unshared.
pub fn uncounted_forced_promise<'s>(
    context: &mut Cx<'s>,
    code: Local<'_>,
    value: Local<'_>,
) -> R<Local<'s, Promise>> {
    settled_promise(context, code, value, false)
}

/// Records a profile sample whose innermost entry is the builtin `name`.
pub fn record_profile_sample(_context: &mut Cx<'_>, name: &str) -> R<()> {
    // SAFETY: recording reads the frame stack and allocates, which `&mut Cx` permits.
    unsafe { crate::utils::record_profile_sample(Some(name)) }
}

/// `expression` evaluated in `environment` in a context of its own, as `eval` runs it: the
/// context counts as a frame of `function` called from the frame of `caller`, for
/// `sys.call` and friends, and a `return` in the expression returns from it. An expression
/// vector evaluates element by element, and a promise is forced.
pub fn evaluate_in_context<'s>(
    context: &mut Cx<'s>,
    expression: Local<'s>,
    environment: Local<'s, Environment>,
    (function, caller): (Local<'s>, Local<'s, Environment>),
) -> R<Local<'s>> {
    // SAFETY: all four are rooted, and evaluation runs R code, which `&mut Cx` permits.
    unsafe {
        let value = crate::eval::eval_in_context(
            expression.raw(),
            environment.raw(),
            function.raw(),
            caller.raw(),
        )?;
        Ok(rooted(context, value))
    }
}

/// The symbol of the replacement function for `name`, `name<-`.
#[inline]
pub fn replacement_symbol<'s>(
    context: &mut Cx<'s>,
    name: Local<'_, Symbol>,
) -> R<Local<'s, Symbol>> {
    if let Some(&symbol) = crate::interp().replacement_symbols.get(&name.raw()) {
        // SAFETY: the table holds symbols, which the heap keeps for as long as it lives.
        return Ok(unsafe { Local::adopt(symbol) });
    }
    let mut bytes: SmallVec<[u8; 32]> = SmallVec::from_slice(name.read(context).name().bytes());
    bytes.extend_from_slice(b"<-");
    let symbol = install_bytes(context, &bytes)?;
    crate::interp()
        .replacement_symbols
        .insert(name.raw(), symbol.raw());
    Ok(context.root(symbol))
}

/// Ends the moves an assignment into an environment would make observable.
pub fn reaching_environment(_context: &mut Cx<'_>) -> R<()> {
    // SAFETY: ending a move may run R code, which `&mut Cx` permits.
    unsafe { crate::moves::reaching_environment() }
}

/// `x[...] <- value` (`x[[...]] <- value` for `double`) on one of ry's Arrays, or `None` when
/// the value makes the result a plain R vector.
pub fn array_subassign<'s>(
    context: &mut Cx<'s>,
    array: Local<'s>,
    indices: &[Local<'s>],
    value: Local<'s>,
    call: Local<'s>,
    double: bool,
) -> R<Option<Local<'s>>> {
    let indices: SmallVec<[Sexp; 4]> = indices.iter().map(|index| index.raw()).collect();
    // SAFETY: every handle is rooted, and the assignment allocates and copies a shared array,
    // which `&mut Cx` permits.
    unsafe {
        let result = if double {
            crate::arrays::subassign2(array.raw(), &indices, value.raw(), call.raw())?
        } else {
            crate::arrays::subassign(array.raw(), &indices, value.raw(), call.raw())?
        };
        Ok(result.map(|result| rooted(context, result)))
    }
}

/// `x[[...]] <- value` on one of ry's records.
pub fn record_subassign2<'s>(
    context: &mut Cx<'s>,
    record: Local<'s>,
    indices: &[Local<'s>],
    value: Local<'s>,
    call: Local<'s>,
) -> R<Local<'s>> {
    let indices: SmallVec<[Sexp; 4]> = indices.iter().map(|index| index.raw()).collect();
    // SAFETY: every handle is rooted, and the assignment allocates, which `&mut Cx` permits.
    unsafe {
        let result = crate::records::subassign2(record.raw(), &indices, value.raw(), call.raw())?;
        Ok(rooted(context, result))
    }
}

/// `x$name <- value` on one of ry's records.
pub fn record_dollar_assign<'s>(
    context: &mut Cx<'s>,
    record: Local<'s>,
    name: &[u8],
    value: Local<'s>,
    call: Local<'s>,
) -> R<Local<'s>> {
    // SAFETY: every handle is rooted, `name` is the caller's own buffer, and the assignment
    // allocates, which `&mut Cx` permits.
    unsafe {
        let result = crate::records::dollar_assign(record.raw(), name, value.raw(), call.raw())?;
        Ok(rooted(context, result))
    }
}

/// The type name GNU R's errors give `value`, as `typeof` reports it.
pub fn type_name(value: impl Pointer<Value>) -> &'static str {
    // SAFETY: the handle is a live object, and the name is read from its header.
    unsafe { crate::coerce::type_name(value.raw()) }
}

/// The value of the option `name`, or `NULL` when it is unset.
pub fn option<'s>(context: &Cx<'s>, name: &str) -> Local<'s> {
    // SAFETY: the options list holds the value, and the lookup allocates nothing.
    unsafe { rooted(context, crate::envir::get_option(name)) }
}

/// The symbol spelled by `name`.
pub fn install_bytes(_context: &mut Cx<'_>, name: &[u8]) -> R<Gc<'static, Symbol>> {
    // SAFETY: interning allocates, which `&mut Cx` permits, and the heap keeps a symbol for as
    // long as it lives.
    unsafe { Ok(Gc::adopt(values::install_bytes(name)?)) }
}

/// Evaluates the call `function(arguments...)` in the base environment, with the function and
/// the arguments in the call as they are.
pub fn call_value<'s>(
    context: &mut Cx<'s>,
    function: Local<'s>,
    arguments: &[Local<'s>],
) -> R<Local<'s>> {
    let arguments: SmallVec<[Sexp; 4]> = arguments.iter().map(|argument| argument.raw()).collect();
    // SAFETY: the function and the arguments are rooted, and the call is rooted before the
    // evaluation, which may run any R code, as `&mut Cx` permits.
    unsafe {
        let call = rooted(context, values::call(function.raw(), &arguments)?);
        Ok(rooted(
            context,
            crate::eval::eval(call.raw(), values::base_env())?,
        ))
    }
}

/// The binding of `symbol` in the frame of `environment` itself.
#[inline]
pub fn frame_binding<'a>(
    _context: &'a Cx<'_>,
    environment: impl Pointer<Environment>,
    symbol: impl Pointer<Symbol>,
) -> Option<Gc<'a, Binding>> {
    // SAFETY: both are live. A lookup in a slot frame's environment may move the variable from
    // its slot into a new binding cell, and collection is inhibited while it does
    // (`eval::resolve_pending_access`), so no handle the context lends out goes stale.
    unsafe {
        let cell = crate::heap().frame_cell(environment.raw(), symbol.raw())?;
        Some(Gc::adopt(cell))
    }
}

/// The binding the search path gives `symbol`, read from the global environment.
#[inline]
pub fn global_binding<'a>(
    _context: &'a Cx<'_>,
    symbol: impl Pointer<Symbol>,
) -> Option<Gc<'a, Binding>> {
    // SAFETY: the symbol is live, and the search reads the global cache, which holds live
    // cells and allocates nothing.
    unsafe {
        let (cell, _) = crate::heap().global_cell(symbol.raw())?;
        Some(Gc::adopt(cell))
    }
}

/// A live interpreter frame seen through the handle types: its fields and, for a slot frame,
/// its slots. It names the frame by its position, because pushing a frame can move the frame
/// list, and what it reads borrows the context: the frame's `Held` fields and the register
/// file, which the collector traces, keep each object alive until the next safepoint.
#[derive(Clone, Copy)]
pub struct LiveFrame<'c, 's> {
    index: usize,
    context: &'c Cx<'s>,
}

/// The live frame at position `index` of the frame stack.
#[inline]
pub fn live_frame<'c, 's>(context: &'c Cx<'s>, index: usize) -> LiveFrame<'c, 's> {
    assert!(
        index < crate::interp().frames.len(),
        "frame {index} is not live"
    );
    LiveFrame { index, context }
}

/// The live slot frame that `environment` stands for ([`gp::SLOT_FRAME`]), which the
/// environment records.
#[inline]
pub fn pending_frame<'c, 's>(
    context: &'c Cx<'s>,
    environment: Gc<'_, Environment>,
) -> LiveFrame<'c, 's> {
    match context.slot_owner(environment) {
        Some(owner)
            if crate::interp()
                .frames
                .get(owner)
                .is_some_and(|frame| frame.pending.raw() == environment.raw()) =>
        {
            LiveFrame {
                index: owner,
                context,
            }
        }
        _ => panic!("the environment of a slot frame was used after the frame returned without it"),
    }
}

impl<'c, 's> LiveFrame<'c, 's> {
    /// The frame's position on the frame stack.
    #[inline(always)]
    pub fn index(self) -> usize {
        self.index
    }

    #[inline(always)]
    fn fields(self) -> &'c crate::Frame {
        &crate::interp().frames[self.index]
    }

    /// The closure the frame runs.
    #[inline(always)]
    pub fn function(self) -> Gc<'c, Closure> {
        match self
            .fields()
            .function
            .get(self.context)
            .downcast::<Closure>()
        {
            Some(function) => function,
            None => panic!("frame {} runs no closure", self.index),
        }
    }

    /// The call as written, which `sys.call` returns.
    #[inline(always)]
    pub fn call(self) -> Gc<'c> {
        self.fields().call.get(self.context)
    }

    /// The environment the frame runs in, `None` for a slot frame that runs in its slots.
    #[inline(always)]
    pub fn environment(self) -> Option<Gc<'c, Environment>> {
        self.fields()
            .env
            .get(self.context)
            .downcast::<Environment>()
    }

    /// The environment the frame's function was defined in, where a name its slots leave
    /// unbound is read.
    #[inline(always)]
    pub fn enclosure(self) -> Gc<'c, Environment> {
        self.function().environment()
    }

    /// How the frame was entered.
    #[inline(always)]
    pub fn role(self) -> crate::FrameRole {
        self.fields().role
    }

    /// What slot `slot` of a slot frame holds: a value, a promise, the empty argument, `...`,
    /// or nothing (`unbound`).
    #[inline(always)]
    pub fn slot(self, slot: usize) -> Gc<'c> {
        let value = crate::interp().bytecode.registers[self.fields().slots as usize + 1 + slot];
        register_value(self.context, value)
    }

    /// What the slot of a slot frame named `symbol` holds ([`LiveFrame::slot`]), or `None` when
    /// the frame keeps no slot of that name.
    #[inline(always)]
    pub fn slot_named(self, symbol: Gc<'_, Symbol>) -> Option<Gc<'c>> {
        let function = self
            .fields()
            .function
            .get(self.context)
            .downcast::<Closure>()?;
        let (names, _) = slot_layout(function)?;
        let slot = names.iter().position(|name| name.is(symbol))?;
        Some(self.slot(slot))
    }

    /// The frame's environment as the frame records it: `NULL` for a slot frame that runs in
    /// its slots and for a frame that has no environment of its own.
    #[inline]
    pub fn recorded_environment(self) -> Gc<'c> {
        self.fields().env.get(self.context)
    }

    /// The environment the call was made from as the frame records it, `NULL` when the frame
    /// names its caller by position instead ([`LiveFrame::caller`]).
    #[inline]
    pub fn recorded_sys_parent(self) -> Gc<'c> {
        self.fields().sys_parent.get(self.context)
    }

    /// The formals of the frame's function, which a slot frame's first slots hold in order.
    #[inline]
    pub fn formals(self) -> impl Iterator<Item = Gc<'c>> {
        let mut cell = self.function().formals().downcast::<Pairlist>();
        std::iter::from_fn(move || {
            let current = cell?;
            cell = current.rest().downcast::<Pairlist>();
            Some(current.tag())
        })
    }

    /// The register that holds slot `slot`.
    #[inline]
    pub fn slot_register(self, slot: usize) -> usize {
        self.header() + 1 + slot
    }

    /// Argument `position` of those the frame was called with, as `sys.call` matched them: the
    /// frame's entries of the interpreter's argument stack. `None` past the last.
    #[inline]
    pub fn argument(self, position: usize) -> Option<Gc<'c>> {
        let state = crate::interp();
        let start = self.fields().args as usize;
        let end = state
            .frames
            .get(self.index + 1)
            .map_or(state.frame_args.len(), |next| next.args as usize);
        let argument = state.frame_args.get(start..end)?.get(position)?;
        // SAFETY: the interpreter traces the argument stack, and the borrow of the context lets
        // nothing pop it before the value is used.
        Some(unsafe { Gc::adopt(argument.value) })
    }

    /// The tag and the value of each argument the frame was called with, as `sys.call`
    /// matched them.
    #[inline]
    pub fn arguments(self) -> impl Iterator<Item = (Gc<'c>, Gc<'c>)> {
        // SAFETY: the interpreter traces the argument stack, each tag is a symbol or `NULL`, and
        // the borrow of the context lets nothing pop the stack before the last one is used.
        crate::frame_args(crate::interp(), self.index)
            .iter()
            .map(|argument| unsafe { (Gc::adopt(argument.tag), Gc::adopt(argument.value)) })
    }

    /// The register below a slot frame's slots, which holds its environment once it has one.
    #[inline]
    pub fn header(self) -> usize {
        self.fields().slots as usize
    }

    /// Whether the frame runs on slots, with or without an environment.
    #[inline]
    pub fn has_slots(self) -> bool {
        self.fields().slots != crate::NO_SLOTS
    }

    /// Whether the frame keeps every variable in its slot: a slot frame without an environment.
    #[inline]
    pub fn in_slots(self) -> bool {
        self.has_slots() && self.fields().env.raw() == values::nil()
    }

    /// The environment that stands for a slot frame, once something has asked for it.
    #[inline]
    pub fn pending(self) -> Option<Gc<'c, Environment>> {
        self.fields()
            .pending
            .get(self.context)
            .downcast::<Environment>()
    }

    /// The environment the call was made from, `None` when the caller is the slot frame at
    /// [`LiveFrame::caller`] and had no environment when it made the call.
    #[inline]
    pub fn sys_parent(self) -> Option<Gc<'c, Environment>> {
        self.fields()
            .sys_parent
            .get(self.context)
            .downcast::<Environment>()
    }

    /// The position of the slot frame the call was made from, when the frame records its caller
    /// by position instead of by environment.
    #[inline]
    pub fn caller(self) -> Option<usize> {
        let caller = self.fields().caller;
        (caller != crate::NO_SLOTS).then_some(caller as usize)
    }

    /// Whether formal `position` of a slot frame is missing (`missing()`).
    #[inline]
    pub fn is_missing_formal(self, position: usize) -> bool {
        position < 64 && self.fields().missing & (1 << position) != 0
    }

    /// The names of a slot frame's slots, its formals first.
    #[inline]
    pub fn slot_names(self) -> &'c [Gc<'c>] {
        slot_layout(self.function()).map_or(&[], |(names, _)| names)
    }

    /// The dispatch variables a method's frame binds (`.Generic` and the like), each with the
    /// value recorded for it.
    #[inline]
    pub fn method_vars(self) -> impl Iterator<Item = (Gc<'c, Symbol>, Gc<'c>)> + Clone {
        // SAFETY: the interpreter traces the dispatch variables of every live frame, each first
        // field is a symbol, which `UseMethod` records, and the borrow of the context lets
        // nothing collect before the last one is used.
        crate::method_vars(crate::interp(), self.index)
            .iter()
            .map(|&(symbol, value)| unsafe { (Gc::adopt(symbol), Gc::adopt(value)) })
    }

    /// Stores `value` in slot `slot`, which counts a reference to it and gives up the one to
    /// what the slot held. The store frees nothing, so what the context reads stays valid.
    #[inline(always)]
    pub fn store_slot(self, slot: usize, value: impl Pointer<Value>) {
        let register = self.header() + 1 + slot;
        let registers = &mut crate::interp().bytecode.registers;
        assert!(
            register < registers.len(),
            "slot {slot} is past the register file"
        );
        // SAFETY: the register is one of the live frame's slots, which only running code writes,
        // the value is live, and the store counts references without freeing anything.
        unsafe { crate::heap().store_slot(&mut registers[register], value.raw()) };
    }

    /// Moves the variables bound in `slots` into cells of the frame's environment, which binds
    /// none of them yet, each formal with its missing flag, and leaves the slots unbound. The
    /// cells take over the slots' counts. Returns how many variables moved. The caller has
    /// suspended collection.
    #[inline(always)]
    pub fn move_slots_to_cells(self, slots: Range<usize>) -> R<usize> {
        let index = self.index;
        let Some(environment) = self.pending() else {
            panic!("frame {index} moved a variable before it had an environment");
        };
        let names = self.slot_names();
        let fields = self.fields();
        let missing = fields.missing;
        let registers =
            fields.slots as usize + 1 + slots.start..fields.slots as usize + 1 + slots.end;
        let mut formals = None;
        let mut bindings: SmallVec<[LocalBinding<'_>; 12]> = SmallVec::new();
        for (slot, &value) in slots.zip(&crate::interp().bytecode.registers[registers.clone()]) {
            let value = register_value(self.context, value);
            if is_unbound(value) {
                continue;
            }
            let Some(symbol) = names.get(slot).and_then(|name| name.downcast::<Symbol>()) else {
                panic!("frame {index}: slot {slot} has no name");
            };
            bindings.push(LocalBinding {
                symbol,
                value,
                missing: slot < 64
                    && missing & (1 << slot) != 0
                    && slot < *formals.get_or_insert_with(|| self.formals().count()),
            });
        }
        if bindings.is_empty() {
            return Ok(0);
        }
        if syntax::testing::invariants_enabled() {
            for binding in &bindings {
                assert!(
                    self.context
                        .own_binding(environment, binding.symbol)
                        .is_none(),
                    "frame {index}: {:?} is bound in a slot and in a cell at once",
                    text(binding.symbol.name())
                );
            }
        }
        self.context
            .define_locals_uncollected(environment, &bindings)?;
        let unbound = values::unbound();
        for register in &mut crate::interp().bytecode.registers[registers] {
            // SAFETY: each bound slot's variable has just been bound in a cell, which counts it
            // too, so giving up the slot's count frees nothing and needs no note of a zero count.
            unsafe { register.decrement_refcount() };
            *register = unbound;
        }
        Ok(bindings.len())
    }

    /// Makes the environment that stands for the slot frame, which the frame then holds, without
    /// a collection check: it follows a [`Cx::reserve`] that covers it. The environment records
    /// the frame's slot names, so a lookup of any other name passes it without asking the frame,
    /// and the frame's dispatch variables.
    #[inline]
    pub fn make_pending(self) -> R<Gc<'c, Environment>> {
        let index = self.index;
        let function = self.function();
        let Some((names, _, _)) = compiled_slots(function) else {
            panic!("slot frame {index} runs code without a slot table");
        };
        let environment = self
            .context
            .new_pending_frame_uncollected(function.environment())?;
        // SAFETY: the frame's function holds its slot table, and so the names, for as long as
        // the environment stands for the frame.
        unsafe {
            self.context
                .set_slot_owner(environment, index, names.value())
        };
        self.context
            .expect_dispatch_variables(environment, self.method_vars().map(|(symbol, _)| symbol));
        // SAFETY: the frame holds the environment from here on, and the interpreter traces its
        // fields.
        crate::interp().frames[index].pending = unsafe { Held::adopt(environment.raw()) };
        Ok(environment)
    }

    /// Makes the environment that stands for the slot frame its environment, in its header
    /// register too, so the frame's code reads and writes by name from here on. `false`, with
    /// nothing changed, when the frame has an environment already.
    #[inline]
    pub fn enter_environment(self) -> bool {
        if self.fields().env.raw() != values::nil() {
            return false;
        }
        let Some(pending) = self.pending() else {
            panic!("frame {} has no environment to switch to", self.index);
        };
        let header = self.header();
        let frame = &mut crate::interp().frames[self.index];
        // SAFETY: the pending environment is the frame's own, which it holds, and the header
        // register is the frame's, which the collector traces.
        unsafe {
            frame.env = Held::adopt(pending.raw());
            crate::interp().bytecode.registers[header] = pending.raw();
            pending.raw().set_gp_bits(gp::PENDING_FRAME, false);
            pending.raw().set_gp_bits(gp::PARTIAL_FRAME, true);
        }
        true
    }

    /// Records `reason` as what last asked for the slot frame's environment, for the profile
    /// summary.
    #[inline]
    pub fn set_reified_by(self, reason: u32) {
        crate::interp().frames[self.index].reified_by = reason;
    }

    /// What last asked for the slot frame's environment, for the profile summary.
    #[inline]
    pub fn reified_by(self) -> u32 {
        self.fields().reified_by
    }

    /// Makes `expressions` the frame's `on.exit` code, which the frame roots from here on.
    pub fn set_exit_code(self, expressions: &[Local<'_>]) {
        // SAFETY: each expression is rooted, and the frame's `on.exit` list is marked with the
        // frame from here on.
        let expressions = expressions
            .iter()
            .map(|expression| unsafe { Held::adopt(expression.raw()) })
            .collect();
        crate::interp().frames[self.index].on_exit = expressions;
    }

    /// Forgets the environment of a returning slot frame that dies with it, so the frame's pop
    /// releases nothing through it.
    pub fn drop_environment(self) {
        crate::interp().frames[self.index].env = Held::null(self.context);
    }
}

/// A dispatch variable that a method's frame binds, such as `.Generic`.
#[derive(Clone, Copy)]
pub struct MethodVariable<'s> {
    pub symbol: Local<'s, Symbol>,
    pub value: Local<'s>,
}

/// The dispatch variables of a method's call, symbols paired with their values, as the caller
/// holds them: a view that reads each pair as a [`MethodVariable`] of the scope `'s` and hands
/// the pairs back to the raw frame entry without a copy.
#[derive(Clone, Copy)]
pub struct MethodVariables<'a, 's> {
    pairs: &'a [(Sexp, Sexp)],
    scope: PhantomData<Local<'s>>,
}

impl<'a, 's> MethodVariables<'a, 's> {
    /// The variables of a call that dispatch did not make, which has none.
    pub fn none() -> Self {
        MethodVariables {
            pairs: &[],
            scope: PhantomData,
        }
    }

    pub fn iter(self) -> impl Iterator<Item = MethodVariable<'s>> + 'a {
        self.pairs.iter().map(|&(symbol, value)| {
            // SAFETY: `method_variables` made the view from symbols paired with values that
            // the caller holds for all of `'s`.
            unsafe {
                MethodVariable {
                    symbol: Local::adopt(symbol),
                    value: Local::adopt(value),
                }
            }
        })
    }

    /// The variables as handles of the nested scope `'inner`, which `'s` encloses.
    pub fn pass<'inner>(self, _enclosing: Enclosing<'s, 'inner>) -> MethodVariables<'a, 'inner> {
        MethodVariables {
            pairs: self.pairs,
            scope: PhantomData,
        }
    }
}

/// The dispatch variables `variables`, symbols paired with their values, as handles of the
/// caller's scope.
///
/// # Safety
///
/// Each first field is a symbol, and the caller holds every value until the scope ends.
pub unsafe fn method_variables<'a, 's>(
    _context: &Cx<'s>,
    variables: &'a [(Sexp, Sexp)],
) -> MethodVariables<'a, 's> {
    MethodVariables {
        pairs: variables,
        scope: PhantomData,
    }
}

/// The live frame at position `index` of the frame stack, `None` past its top.
#[inline]
pub fn frame_if_live<'c, 's>(context: &'c Cx<'s>, index: usize) -> Option<LiveFrame<'c, 's>> {
    (index < crate::interp().frames.len()).then_some(LiveFrame { index, context })
}

/// The slot and the missing flag of each formal `symbols` names in the frame at `index`, read in
/// one walk of the formals, so `symbols` must be listed in the order the closure declares them.
/// `None` when the frame is no slot frame that keeps every variable in its slot, or a symbol is
/// not a formal at its place in that order. Prologues read their arguments through it on every
/// call, so it reads the frame once.
#[inline(always)]
pub fn formal_slots<'c, const N: usize>(
    context: &'c Cx<'_>,
    index: usize,
    symbols: [Gc<'_, Symbol>; N],
) -> Option<[(Gc<'c>, bool); N]> {
    let state = crate::interp();
    let frame = state.frames.get(index)?;
    if frame.slots == crate::NO_SLOTS || frame.env.raw() != values::nil() {
        return None;
    }
    let mut cell = frame.function.get(context).downcast::<Closure>()?.formals();
    let mut position = 0;
    let mut found = [(null().read(context), false); N];
    for (entry, symbol) in found.iter_mut().zip(symbols) {
        loop {
            let pair = cell.downcast::<Pairlist>()?;
            cell = pair.rest();
            if pair.tag().is(symbol) {
                break;
            }
            position += 1;
        }
        let missing = position < 64 && frame.missing & (1 << position) != 0;
        let register = state
            .bytecode
            .registers
            .get(frame.slots as usize + 1 + position)?;
        *entry = (register_value(context, *register), missing);
        position += 1;
    }
    Some(found)
}

/// `value`, read from a register, as a handle.
#[inline(always)]
fn register_value<'c>(_context: &'c Cx<'_>, value: Sexp) -> Gc<'c> {
    // SAFETY: the collector traces the register file, and the borrow of the context lets
    // nothing collect before the value's last use; a store under `&Cx` frees nothing.
    unsafe { Gc::adopt(value) }
}

/// The argument reference at position `index` of the interpreter's pool and its target, a
/// three-element integer vector (`eval::argument_reference`), once the pool has made one there.
#[inline]
pub fn pooled_reference<'c>(
    _context: &'c Cx<'_>,
    index: usize,
) -> Option<(Gc<'c, Promise>, Gc<'c, Integer>)> {
    let pooled = crate::interp().references.get(index)?;
    // SAFETY: the pool roots each reference and target it made, and makes each as a promise
    // and an integer vector. One replaced under `&Cx` is only noted at count zero, and the
    // borrow of the context lets nothing collect before its last use.
    Some(unsafe { (Gc::adopt(pooled.promise), Gc::adopt(pooled.target)) })
}

/// Puts a new argument reference naming `symbol` over `target` at position `index` of the pool,
/// which ends the pool or holds a reference something else counts, and gives up the pool's
/// counts on what the position held.
#[inline]
pub fn replace_pooled_reference(
    _context: &mut Cx<'_>,
    index: usize,
    symbol: impl Pointer<Value>,
    target: Local<'_, Integer>,
) -> R<()> {
    let target = target.raw();
    // SAFETY: the symbol and the target are rooted while the promise allocates, which
    // `&mut Cx` permits, and the pool holds the new promise before anything else allocates.
    // The counts pair with the ones given up here or when the pool next places a reference at
    // the position.
    unsafe {
        let reference = crate::heap().alloc_compiled_promise(
            values::unbound(),
            symbol.raw(),
            values::nil(),
            target,
        )?;
        reference.set_gp_bits(gp::ARGUMENT_REFERENCE, true);
        reference.increment_refcount();
        target.increment_refcount();
        let references = &mut crate::interp().references;
        let replacement = PooledReference {
            promise: reference,
            target,
        };
        // The pool grows only at its end, so `index` is at most one past its last position.
        debug_assert!(index <= references.len());
        let Some(pooled) = references.get_mut(index) else {
            references.push(replacement);
            return Ok(());
        };
        pooled.promise.decrement_refcount();
        pooled.target.decrement_refcount();
        *pooled = replacement;
    }
    Ok(())
}

/// Gives position `index` of the pool, whose reference is being detached, a new reference over
/// the position's target, which the detached promise no longer needs once it names its
/// frame's environment. The detached promise gives up the pool's count, so its frame alone
/// holds it.
#[inline]
pub fn refill_detached_place(_context: &mut Cx<'_>, index: usize) -> R<()> {
    let Some(&PooledReference { target, .. }) = crate::interp().references.get(index) else {
        panic!("argument reference {index} left the pool");
    };
    // SAFETY: the pool roots the target while the promise allocates, which `&mut Cx` permits,
    // and holds the new promise before anything else allocates. The count given up pairs with
    // the one the pool counted when it placed the detached reference.
    unsafe {
        let reference = crate::heap().alloc_compiled_promise(
            values::unbound(),
            values::nil(),
            values::nil(),
            target,
        )?;
        reference.set_gp_bits(gp::ARGUMENT_REFERENCE, true);
        reference.increment_refcount();
        let pooled = &mut crate::interp().references[index];
        pooled.promise.decrement_refcount();
        pooled.promise = reference;
    }
    Ok(())
}

/// Points a pooled reference's `target` ([`pooled_reference`]) at slot `slot` of the frame at
/// `owner`: the frame's position, the slot and the frame's header register.
#[inline]
pub fn aim_target(_context: &Cx<'_>, target: Gc<'_, Integer>, owner: usize, slot: u32) {
    let header = crate::interp().frames[owner].slots;
    // SAFETY: the pool makes each target as a three-element integer vector that only the pool
    // writes, and no reader keeps a slice of it across a call that takes a reference.
    unsafe {
        values::ints_mut(target.raw()).copy_from_slice(&[owner as i32, slot as i32, header as i32]);
    }
}

/// The live frame whose header register is `header`, the innermost one when promise code runs
/// on an outer frame's slots.
#[inline]
pub fn frame_at_header<'c, 's>(context: &'c Cx<'s>, header: usize) -> LiveFrame<'c, 's> {
    let Some(index) = crate::interp()
        .frames
        .iter()
        .rposition(|frame| frame.slots as usize == header)
    else {
        panic!("a slot frame's activation outlived its frame");
    };
    LiveFrame { index, context }
}

/// What the code of the unforced `promise` gives when run where the promise was made: its
/// compiled code if it has any, else its expression evaluated in its environment. An
/// environment reference keeps its code and environment where a promise does.
pub fn run_promise_code<'s>(context: &mut Cx<'s>, promise: Local<'_, Promise>) -> R<Local<'s>> {
    let fields = promise.read(context);
    // SAFETY: the promise is rooted and holds its code and environment while its code runs,
    // and running it runs R code, which `&mut Cx` permits. The result is rooted before
    // anything else allocates.
    unsafe {
        let (code, environment) = (fields.compiled().raw(), fields.environment().raw());
        let value = if code.kind() == SexpType::Bytecode {
            bytecode::run_promise(code, environment)?
        } else {
            crate::eval::eval(fields.code().raw(), environment)?
        };
        Ok(rooted(context, value))
    }
}

/// What the promise code `code`, compiled against the slot table of `frame`'s function, gives
/// when run on the frame's slots (`bytecode::run_promise_on_slots`).
#[inline(always)]
pub fn run_on_slots<'s>(
    context: &mut Cx<'s>,
    code: Local<'_, Bytecode>,
    frame: usize,
) -> R<Local<'s>> {
    let fields = &crate::interp().frames[frame];
    let (function, header) = (fields.function.raw(), fields.slots as usize);
    // SAFETY: the code is rooted, the frame holds its function and its registers while the
    // code runs, and running it runs R code, which `&mut Cx` permits. The result is rooted
    // before anything else allocates.
    unsafe {
        let value = bytecode::run_promise_on_slots(code.raw(), function, frame, header)?;
        Ok(rooted(context, value))
    }
}

/// `value` checked against the annotation the checked `promise` carries
/// (`annotations::check_forced`).
pub fn check_forced<'s>(
    context: &mut Cx<'s>,
    promise: Local<'_, Promise>,
    value: Local<'_>,
) -> R<Local<'s>> {
    // SAFETY: both are rooted, and a check may raise an error or convert the value, which
    // `&mut Cx` permits. The result is rooted before anything else allocates.
    unsafe {
        let value = crate::annotations::check_forced(promise.raw(), value.raw())?;
        Ok(rooted(context, value))
    }
}

/// Ends the tracked moves that forcing `promise` could observe (`moves::forcing`).
#[inline]
pub fn forcing(_context: &mut Cx<'_>, promise: Local<'_, Promise>) -> R<()> {
    // SAFETY: the promise is rooted, and ending a move may run code, which `&mut Cx` permits.
    unsafe { crate::moves::forcing(promise.raw()) }
}

/// Records for the boundary-call recorder that R code runs in the environment `environment`
/// gives ([`crate::capture::evaluating`]) until the returned scope drops.
#[inline(always)]
pub fn evaluating<'c>(
    _context: &'c Cx<'_>,
    environment: impl FnOnce() -> Gc<'c>,
) -> crate::capture::Scope {
    // SAFETY: the environment is live when the recorder reads it, which it does at once.
    unsafe { crate::capture::evaluating(|| environment().raw()) }
}

/// What a read by name of `symbol` finds in the slot of the live slot frame that `environment`
/// stands for (`eval::slot_binding`).
#[inline]
pub fn slot_variable<'a>(
    _context: &'a Cx<'_>,
    environment: impl Pointer<Environment>,
    symbol: impl Pointer<Symbol>,
    forcing: bool,
) -> Option<Gc<'a>> {
    // SAFETY: both are live, the frame's registers are traced, and the read allocates nothing.
    unsafe {
        let value = crate::eval::slot_binding(environment.raw(), symbol.raw(), forcing)?;
        Some(Gc::adopt(value))
    }
}

/// The `*tmp*` a complex assignment running in `environment` or an environment it encloses
/// stands for, or `None` (`eval::tmp_value`).
#[inline]
pub fn tmp_variable<'a>(
    _context: &'a Cx<'_>,
    environment: impl Pointer<Environment>,
) -> Option<Gc<'a>> {
    // SAFETY: the environment is live, and the interpreter's list of `*tmp*` values is marked.
    unsafe {
        let value = crate::eval::tmp_value(environment.raw());
        (value != values::unbound()).then(|| Gc::adopt(value))
    }
}

/// Binds `symbol` to `value` in the frame of `environment` itself, making the binding when
/// the frame has none.
pub fn define_binding(
    context: &mut Cx<'_>,
    environment: Local<'_, Environment>,
    symbol: Local<'_, Symbol>,
    value: Local<'_>,
) -> R<()> {
    Ok(context.define(environment, symbol, value)?)
}

/// Stores `value` in `binding`.
pub fn assign_binding(
    context: &mut Cx<'_>,
    binding: Local<'_, Binding>,
    value: Local<'_>,
) -> R<()> {
    Ok(context.set_binding_value(binding, value)?)
}

/// Whether `value` is the marker of an unbound variable or an unforced promise's value.
#[inline]
pub fn is_unbound(value: impl Pointer<Value>) -> bool {
    value.raw() == values::unbound()
}

/// Clears the marks that call a binding's variable a missing argument, which an assignment to
/// it ends.
#[inline]
pub fn mark_assigned(_context: &Cx<'_>, binding: impl Pointer<Binding>) {
    set_header_bits(binding, gp::BINDING_MISSING | gp::BINDING_ABSENT, false);
}

/// Marks `binding` as holding a missing argument, which `missing()` reports, and as absent
/// when the call supplied nothing for it.
pub fn mark_missing(_context: &Cx<'_>, binding: impl Pointer<Binding>, absent: bool) {
    set_header_bits(binding, gp::BINDING_MISSING, true);
    set_header_bits(binding, gp::BINDING_ABSENT, absent);
}

/// `symbol <- value` in `environment`, whose own frame binds `symbol` to `binding`, or not at
/// all.
pub fn assign_local(
    _context: &mut Cx<'_>,
    symbol: Local<'_, Symbol>,
    value: Local<'_>,
    environment: Local<'_, Environment>,
    binding: Option<Local<'_, Binding>>,
) -> R<()> {
    // SAFETY: every handle is rooted, and a new binding allocates and an active binding runs
    // its function, which `&mut Cx` permits.
    unsafe {
        crate::eval::assign_local(
            symbol.raw(),
            value.raw(),
            environment.raw(),
            binding.map(Local::raw),
        )
    }
}

/// `symbol <- value` in `environment`'s own frame, through the binding it has there, if any.
/// The binding needs no root of its own: the frame holds it, and nothing before the store can
/// remove it.
#[inline]
pub fn assign_in_frame(
    _context: &mut Cx<'_>,
    symbol: Local<'_, Symbol>,
    value: Local<'_>,
    environment: Local<'_, Environment>,
) -> R<()> {
    // SAFETY: every handle is rooted, and the binding is read from the rooted environment's
    // frame right before the store. An active binding's function runs after the cell is read,
    // and the cell is not read again.
    unsafe {
        let cell = crate::heap().frame_cell(environment.raw(), symbol.raw());
        crate::eval::assign_local(symbol.raw(), value.raw(), environment.raw(), cell)
    }
}

/// The environment frame `index` was called from, as `environment()` and `parent.frame()`
/// return it, without a root: the interpreter frames hold it.
#[inline]
pub fn frame_sys_parent<'s>(
    _context: &mut Cx<'s>,
    index: usize,
    cause: crate::eval::Reify,
) -> R<Local<'s>> {
    // SAFETY: the answer is frame `index`'s recorded `sys.parent`, or its caller's environment
    // or pending environment, which a reified environment is stored as. Frames up to `index`
    // return only after every scope opened by code they call has ended.
    unsafe { Ok(Local::adopt(crate::eval::frame_sys_parent(index, cause)?)) }
}

/// A symbol as a handle of any scope, without a root: the symbol table keeps every symbol.
#[inline]
pub fn interned_symbol<'s>(symbol: Gc<'_, Symbol>) -> Local<'s, Symbol> {
    // SAFETY: as in `root_unless_permanent`.
    unsafe { Local::adopt(symbol.raw()) }
}

/// Makes `parent` the enclosure of `environment`, moving the binding epoch that inline caches
/// trust.
pub fn set_enclosure(
    _context: &mut Cx<'_>,
    environment: Local<'_, Environment>,
    parent: Local<'_, Environment>,
) {
    // SAFETY: both are rooted, and re-parenting changes the heap, which `&mut Cx` permits.
    unsafe { crate::heap().set_enclosure(environment.raw(), parent.raw()) }
}

/// Gives the frame of `environment` a hash table of about `size` buckets, as `new.env(hash =
/// TRUE)` asks.
pub fn set_frame_hashed(_context: &mut Cx<'_>, environment: Local<'_, Environment>, size: i32) {
    // SAFETY: the environment is rooted, and the table allocates, which `&mut Cx` permits.
    unsafe { crate::heap().set_frame_hashed(environment.raw(), size) }
}

/// Removes the binding of `symbol` from the frame of `environment` itself: true when there was
/// one.
pub fn remove_binding(
    _context: &mut Cx<'_>,
    environment: Local<'_, Environment>,
    symbol: impl Pointer<Symbol>,
) -> R<bool> {
    // SAFETY: both are live, and the removal changes the heap, which `&mut Cx` permits.
    Ok(unsafe { crate::heap().remove_binding(environment.raw(), symbol.raw())? })
}

/// The symbols the frame of `environment` binds: in its listing order when `listed`, and
/// otherwise in no particular order.
pub fn bound_symbols(
    _context: &Cx<'_>,
    environment: impl Pointer<Environment>,
    listed: bool,
) -> Vec<Gc<'static, Symbol>> {
    // SAFETY: the environment is live, the listing allocates no heap object, and the heap keeps
    // a symbol for as long as it lives.
    unsafe {
        let heap = crate::heap();
        let symbols = if listed {
            heap.frame_symbols(environment.raw())
        } else {
            heap.bound_symbols(environment.raw())
        };
        symbols
            .into_iter()
            .map(|symbol| Gc::adopt(symbol))
            .collect()
    }
}

/// Locks or unlocks `binding` against assignment.
pub fn set_binding_locked(binding: impl Pointer<Binding>, locked: bool) {
    set_header_bits(binding, gp::BINDING_LOCKED, locked);
}

/// Makes reading `binding` call the function it holds.
pub fn make_binding_active(binding: impl Pointer<Binding>) {
    set_header_bits(binding, gp::ACTIVE_BINDING, true);
}

/// Locks the frame of `environment` against new bindings.
pub fn lock_frame(environment: impl Pointer<Environment>) {
    set_header_bits(environment, gp::FRAME_LOCKED, true);
}

/// Sets or clears flags in the header of a binding or an environment.
#[inline]
fn set_header_bits<T: Kind>(object: impl Pointer<T>, bits: u16, on: bool) {
    // SAFETY: the object is live, and the flags are bits of its header that no reader keeps
    // across a change.
    unsafe { object.raw().set_gp_bits(bits, on) }
}

/// Binds `symbol` to `value` in the base environment, writing through a locked binding.
pub fn define_base_variable(
    _context: &mut Cx<'_>,
    symbol: impl Pointer<Symbol>,
    value: Local<'_>,
) -> R<()> {
    // SAFETY: both are live, and the binding may allocate, which `&mut Cx` permits.
    unsafe { Ok(crate::heap().define_base_variable(symbol.raw(), value.raw())?) }
}

/// Replaces the value `cell` holds.
pub fn set_head(_context: &mut Cx<'_>, cell: Local<'_, Pairlist>, value: Local<'_>) {
    // SAFETY: both are rooted, and the store changes the heap, which `&mut Cx` permits.
    unsafe { crate::heap().set_car(cell.raw(), value.raw()) }
}

/// Replaces the cells that follow `cell`.
pub fn set_rest(_context: &mut Cx<'_>, cell: Local<'_, Pairlist>, rest: Local<'_>) {
    // SAFETY: as for `set_head`.
    unsafe { crate::heap().set_cdr(cell.raw(), rest.raw()) }
}

/// Sets the attribute called `name` of `environment`, which every reference to it shares.
pub fn set_environment_attribute<'s>(
    context: &mut Cx<'s>,
    environment: Local<'_, Environment>,
    name: Gc<'_, Symbol>,
    value: Local<'_>,
) -> R<()> {
    store_attribute(context, environment.value(), name, value)
}

/// A closure of `function`'s formals over `environment`, with no attributes, whose body shares
/// the compiled code of `function`'s ([`bytecode::body_to_copy`]).
pub fn rebound_closure<'s>(
    context: &mut Cx<'s>,
    function: Local<'_, Closure>,
    environment: Local<'_, Environment>,
) -> R<Owned<'s>> {
    // SAFETY: both are rooted and hold the formals and the body or the shared code table holds
    // it, the closure allocates, which `&mut Cx` permits, and only this handle reaches it.
    unsafe {
        let body = crate::bytecode::body_to_copy(function.raw())?;
        let copy = values::triple(
            SexpType::Closure,
            function.raw().car(),
            body,
            environment.raw(),
        )?;
        Ok(Owned::assume(rooted(context, copy)))
    }
}

/// A closure of `formals` with a `NULL` body over `environment`, with no attributes, as `args`
/// answers.
pub fn formals_closure<'s>(
    context: &mut Cx<'s>,
    formals: Local<'_>,
    environment: Local<'_, Environment>,
) -> R<Local<'s>> {
    // SAFETY: both are rooted, and the closure allocates, which `&mut Cx` permits, and is rooted
    // at once.
    unsafe {
        let closure = values::triple(
            SexpType::Closure,
            formals.raw(),
            values::nil(),
            environment.raw(),
        )?;
        Ok(rooted(context, closure))
    }
}

/// The binding count of each bucket of `environment`'s hash table and the table's chain
/// counter, as `env.profile` reports them, or `None` when its frame is not hashed.
pub fn frame_hash_profile(
    _context: &Cx<'_>,
    environment: Local<'_, Environment>,
) -> Option<(Vec<usize>, usize)> {
    // SAFETY: the environment is rooted, and the profile only reads its frame.
    unsafe { crate::heap().frame_hash_profile(environment.raw()) }
}

/// Whether `x` and `y` are `identical()` with the default flags.
pub fn identical(_context: &mut Cx<'_>, x: Local<'_>, y: Local<'_>) -> bool {
    // SAFETY: both are rooted, and comparing may expand an ALTREP object, which `&mut Cx`
    // permits.
    unsafe { crate::sort::identical(x.raw(), y.raw(), &crate::sort::IdenticalFlags::default()) }
}

/// The kind and header flags of the record the unforced lazy-load promise `value` would fetch
/// ([`crate::serialize::lazy_record_header`]), `None` for any other value.
pub fn lazy_record_header(_context: &mut Cx<'_>, value: Local<'_>) -> R<Option<(u32, bool, u16)>> {
    // SAFETY: the value is rooted, and reading the header installs symbols and may call an
    // active binding, which `&mut Cx` permits.
    unsafe { crate::serialize::lazy_record_header(value.raw()) }
}

/// The methods package's namespace, once `R_initMethodDispatch` has named it.
pub fn methods_namespace<'s>(context: &Cx<'s>) -> Option<Local<'s, Environment>> {
    // SAFETY: the interpreter's globals are traced, so the namespace they name is live, and the
    // root keeps it alive if they change.
    let namespace = unsafe { Gc::<Value>::adopt(crate::interp().globals.methods_namespace) };
    namespace
        .downcast::<Environment>()
        .map(|namespace| context.root(namespace))
}

/// A new S4 object without slots: `Rf_allocS4Object`.
pub fn new_s4_object<'s>(context: &mut Cx<'s>) -> R<Owned<'s>> {
    // SAFETY: a new S4 object holds nothing, it is rooted before anything else allocates, and
    // only this handle reaches it.
    unsafe {
        let nil = values::nil();
        let object = rooted(
            context,
            crate::heap().alloc_triple(SexpType::Object, nil, nil, nil)?,
        );
        object.raw().set_gp_bits(gp::S4_OBJECT, true);
        Ok(Owned::assume(object))
    }
}

/// An external pointer to nothing, with no tag and no protected value.
pub fn null_external_pointer<'s>(context: &mut Cx<'s>) -> R<Local<'s>> {
    // SAFETY: the pointer holds `NULL` twice, and it is rooted before anything else allocates.
    unsafe {
        let nil = values::nil();
        let pointer = crate::heap().alloc_external_ptr(std::ptr::null_mut(), nil, nil)?;
        Ok(rooted(context, pointer))
    }
}

/// The table of loaded namespaces, by name.
pub fn namespace_registry<'s>() -> Local<'s, Environment> {
    // SAFETY: the registry is a permanent root of the heap, and an environment.
    unsafe { Local::adopt(crate::heap().known().namespace_registry) }
}

/// The namespace registered as `name`, if it is loaded.
pub fn registered_namespace<'s>(context: &mut Cx<'s>, name: &str) -> R<Option<Local<'s>>> {
    let symbol = install_bytes(context, name.as_bytes())?;
    let namespace = frame_symbol_value(context, namespace_registry().value(), symbol)?;
    Ok(namespace.filter(|namespace| namespace.r_type() == SexpType::Environment))
}

/// The value of `promise`, forced while a reference to `held` is counted, so that code the
/// promise runs copies `held` before it changes it, as GNU R's `*tmp*` keeps it.
pub fn force_holding<'s>(
    context: &mut Cx<'s>,
    promise: Local<'s, Promise>,
    held: Local<'_>,
) -> R<Local<'s>> {
    referenced_while(context, Some(held), |context| {
        crate::eval::promise_value(context, promise)
    })
}

/// The definition of the builtin or special `function`.
#[inline]
pub fn builtin_definition(
    function: impl Pointer<Value>,
) -> R<&'static crate::builtins::BuiltinDef> {
    // SAFETY: the function is live, and the definition table is static.
    unsafe { crate::eval::builtin_def(function.raw()) }
}

/// The index of primitive `function` in the builtin table, `None` for any other value.
pub fn primitive_index(function: impl Pointer<Value>) -> Option<u32> {
    let function = function.raw();
    // SAFETY: the function is live, and a primitive's header holds its index.
    unsafe {
        matches!(function.kind(), SexpType::Builtin | SexpType::Special)
            .then(|| function.primitive_index())
    }
}

/// The base primitive called `name`, for any scope: the interpreter keeps its primitives for
/// its whole life.
#[inline]
pub fn primitive(name: &str) -> Option<Gc<'static>> {
    // SAFETY: the builtin table holds each primitive object for as long as the interpreter
    // lives.
    unsafe { crate::builtins::primitive(name).map(|object| Gc::adopt(object)) }
}

/// Whether a call of the internal generic `definition`, the primitive `function`, on `object`
/// could run a method in place of the primitive's own code ([`crate::dispatch::has_internal_method`]).
/// `caller` is the environment of the calling frame, or `None` for a slot frame that has none.
pub fn has_internal_method(
    _context: &mut Cx<'_>,
    definition: &crate::builtins::BuiltinDef,
    function: impl Pointer<Value>,
    object: Local<'_>,
    caller: Option<Local<'_, Environment>>,
) -> R<bool> {
    let caller = match caller {
        Some(environment) => crate::dispatch::Caller::Env(environment.raw()),
        None => crate::dispatch::Caller::SlotFrame,
    };
    // SAFETY: the function is a permanent primitive and the object is rooted, and looking a
    // method up may force promises, which `&mut Cx` permits.
    unsafe {
        crate::dispatch::has_internal_method(definition, function.raw(), object.raw(), caller)
    }
}

/// `value` as the value `binding` in the frame of `environment` alone holds, for an assignment
/// that changes it where it is: the binding holds it directly, nothing else counts a reference
/// to it, and no suspended compiled body holds it uncounted ([`reuse_permitted`]).
#[inline]
pub fn claim_binding<'s>(
    context: &Cx<'s>,
    environment: Local<'_, Environment>,
    binding: Local<'_, Binding>,
    value: Local<'s>,
) -> Option<Owned<'s>> {
    if !binding.read(context).content().is(value)
        || value.is_shared()
        || !reuse_permitted(context, environment, value)
    {
        return None;
    }
    // SAFETY: the binding holds the value and counts its one reference, and `reuse_permitted`
    // rules out a holder that counts none.
    Some(unsafe { Owned::assume(value) })
}

/// Whether the value bound in `environment` may change in place without a suspended compiled
/// body noticing ([`crate::eval::reuse_permitted`]).
#[inline]
pub fn reuse_permitted(
    _context: &Cx<'_>,
    environment: impl Pointer<Environment>,
    value: impl Pointer<Value>,
) -> bool {
    // SAFETY: both are live, and the test reads the frame stack and the registers.
    unsafe { crate::eval::reuse_permitted(environment.raw(), value.raw()) }
}

/// The copy a replacement makes of a value its variable does not own. Each keeps ry's Array
/// flag, which an element replacement keeps.
#[derive(Clone, Copy)]
pub enum AssignmentCopy {
    /// A copy with its own storage, which a direct element write may change.
    Storage,
    /// GNU R's `shallow_duplicate_attr`: a long vector becomes an ALTREP wrapper of the
    /// original's storage, which only a replacement builtin writes through.
    Wrapper,
    /// As [`AssignmentCopy::Wrapper`], and an ALTREP vector keeps its class
    /// ([`replacement_copy`]).
    Replacement,
}

/// A copy of `value` for a replacement to change, as `how` makes it. It is not an [`Owned`],
/// because a wrapper shares the original's storage and only a replacement builtin, which copies
/// that storage on its first write, may change it.
#[inline]
pub fn assignment_copy<'s>(
    context: &mut Cx<'s>,
    value: Local<'_>,
    how: AssignmentCopy,
) -> R<Local<'s>> {
    let copy = match how {
        AssignmentCopy::Storage => shallow_copy(context, value)?.finish(),
        AssignmentCopy::Wrapper => attribute_copy(context, value)?.finish(),
        AssignmentCopy::Replacement => replacement_copy(context, value)?.finish(),
    };
    // SAFETY: the copy is new, or an object that is never copied, whose Array bit is its own,
    // and setting a header bit allocates nothing.
    unsafe { copy.raw().set_array(value.raw().is_array()) };
    Ok(copy)
}

/// The value an assignment binds for a replacement's `result`: an ALTREP wrapper the
/// replacement's copy introduced is dropped for its data once nothing else holds it
/// ([`values::unwrap_assigned`]). `bound` says whether the variable already holds `result`.
#[inline(always)]
pub fn unwrap_assigned<'s>(context: &mut Cx<'s>, result: Local<'s>, bound: bool) -> Local<'s> {
    // SAFETY: the result is rooted.
    if unsafe { values::unwraps(result.raw(), bound) } {
        unwrap_wrapper(context, result)
    } else {
        result
    }
}

/// The ALTREP branch of [`unwrap_assigned`].
#[cold]
#[inline(never)]
fn unwrap_wrapper<'s>(context: &mut Cx<'s>, result: Local<'s>) -> Local<'s> {
    match result.downcast::<Alt>() {
        Some(wrapper) => (crate::interp().hooks.altrep_unwrap)(context, wrapper),
        None => result,
    }
}

/// While it lives, the replacement call running is `setter_call` of the assignment `whole`,
/// the call the replacement primitives report and may modify their target for.
pub struct AssignmentCall<'s> {
    outer: Option<(Sexp, Sexp, usize)>,
    scope: PhantomData<fn(&'s ()) -> &'s ()>,
}

impl<'s> AssignmentCall<'s> {
    #[inline(always)]
    pub fn enter(
        _context: &Cx<'s>,
        setter_call: Local<'s>,
        whole: Local<'s>,
    ) -> AssignmentCall<'s> {
        let interpreter = crate::interp();
        let outer = interpreter.assignment_call.replace((
            setter_call.raw(),
            whole.raw(),
            interpreter.frames.len(),
        ));
        AssignmentCall {
            outer,
            scope: PhantomData,
        }
    }
}

impl Drop for AssignmentCall<'_> {
    #[inline(always)]
    fn drop(&mut self) {
        crate::interp().assignment_call = self.outer;
    }
}

/// The unwind a failing replacement primitive raises: an error it returned is signalled,
/// naming the assignment's call.
pub fn builtin_failure(_context: &mut Cx<'_>, unwind: Unwind) -> Unwind {
    // SAFETY: signalling runs calling handlers, which are R code, as `&mut Cx` permits.
    unsafe { crate::eval::builtin_failure(values::unbound(), unwind) }
}

/// Makes `target` the value of `*tmp*` in `environment`, where a replacement call finds it,
/// until [`unbind_tmp_value`] takes the entry back. A slot frame without an environment
/// (`None`) binds no `*tmp*`. A pair of calls rather than a guard or a closure: either costs the
/// replacement path drop glue or an outlined body on every run.
#[inline(always)]
pub fn bind_tmp_value<'s>(
    _context: &Cx<'s>,
    environment: Option<Local<'s, Environment>>,
    target: Local<'s>,
) -> TmpValue<'s> {
    let entry = environment.map(|environment| (environment.raw(), target.raw()));
    if let Some(entry) = entry {
        crate::interp().tmp_values.push(entry);
    }
    TmpValue {
        entry,
        scope: PhantomData,
    }
}

/// Ends the `*tmp*` binding [`bind_tmp_value`] made.
#[inline(always)]
pub fn unbind_tmp_value(tmp_value: TmpValue<'_>) {
    if let Some(entry) = tmp_value.entry {
        let popped = crate::interp().tmp_values.pop();
        debug_assert_eq!(popped, Some(entry));
    }
}

/// A `*tmp*` binding [`bind_tmp_value`] made, which [`unbind_tmp_value`] must end on every
/// path, an error's included.
#[must_use]
pub struct TmpValue<'s> {
    entry: Option<(Sexp, Sexp)>,
    scope: PhantomData<fn(&'s ()) -> &'s ()>,
}

/// Counts a `*tmp*` binding that the frame of `environment` holds while a replacement call
/// runs, so lookups cached for that frame see it.
#[inline]
pub fn count_tmp_binding(_context: &Cx<'_>, environment: Local<'_, Environment>) {
    // SAFETY: the environment is rooted, and counting writes the frame's own bookkeeping.
    unsafe {
        crate::heap().count_transient_binding(environment.raw(), values::symbols().tmp);
    }
}

/// The direct entry of the builtin `definition` on `arguments`, in formal order, or `None` when
/// it has none or declines.
#[inline(always)]
pub fn call_direct<'s>(
    context: &mut Cx<'s>,
    definition: &crate::builtins::BuiltinDef,
    call: Local<'s>,
    arguments: &[Local<'s>],
) -> R<Option<Local<'s>>> {
    // SAFETY: the call and the arguments are rooted, and the entry runs any builtin code,
    // which `&mut Cx` permits. `Local` is `repr(transparent)` over `Sexp`.
    unsafe {
        let arguments =
            std::slice::from_raw_parts(arguments.as_ptr().cast::<Sexp>(), arguments.len());
        let result = crate::eval::call_direct(definition, call.raw(), arguments)?;
        Ok(result.map(|result| rooted(context, result)))
    }
}

/// The builtin `function` called on `arguments`, tagged as the arguments of `call` are, from
/// the frame of `environment`, or from a slot frame that has none.
#[inline(always)]
pub fn call_builtin<'s>(
    context: &mut Cx<'s>,
    definition: &crate::builtins::BuiltinDef,
    (call, function): (Local<'s>, Local<'s>),
    arguments: &[Local<'s>],
    environment: Option<Local<'s, Environment>>,
) -> R<Local<'s>> {
    let environment = environment.map_or_else(values::nil, Local::raw);
    // SAFETY: the call, the function, the arguments and the environment are rooted, and the
    // builtin runs any code, which `&mut Cx` permits.
    unsafe {
        let result = tagged_as_in(call.raw(), arguments.iter().copied(), |tagged| {
            crate::eval::call_builtin(definition, call.raw(), function.raw(), tagged, environment)
        })?;
        Ok(rooted(context, result))
    }
}

/// A promise of `code` already forced to `value`.
#[inline(always)]
pub fn forced_promise<'s>(
    context: &mut Cx<'s>,
    code: Local<'_>,
    value: Local<'_>,
) -> R<Local<'s, Promise>> {
    settled_promise(context, code, value, true)
}

fn settled_promise<'s>(
    context: &mut Cx<'s>,
    code: Local<'_>,
    value: Local<'_>,
    counted: bool,
) -> R<Local<'s, Promise>> {
    // SAFETY: both are rooted, the promise allocates, which `&mut Cx` permits, and a promise
    // is what the allocation makes. An uncounted promise is new, so nothing else relies on the
    // counts it gives back.
    unsafe {
        let promise = rooted(
            context,
            crate::eval::forced_promise(code.raw(), value.raw())?,
        );
        if !counted {
            crate::heap().untrack_references(promise.raw());
        }
        Ok(Local::adopt(promise.raw()))
    }
}

/// A promise to evaluate `code` in `environment`.
pub fn promise<'s>(
    _context: &mut Cx<'s>,
    code: impl Pointer<Value>,
    environment: Local<'_, Environment>,
) -> R<Local<'s, Promise>> {
    // SAFETY: a pointer that lives alongside `&mut Cx` is rooted or permanent, and so is the
    // environment. The promise allocates, which `&mut Cx` permits, and the allocation roots it
    // in the context's scope.
    unsafe {
        let promise = crate::eval::make_promise(code.raw(), environment.raw())?;
        Ok(Local::adopt(promise))
    }
}

/// A promise of the expression that the rooted argument cell `cell` holds, to evaluate in
/// `environment`, or for compiled code to run in it ([`crate::eval::compiled_promise`]). The cell
/// keeps the expression alive, so the caller roots none of its own.
pub fn head_promise<'s>(
    _context: &mut Cx<'s>,
    cell: Local<'_>,
    environment: Local<'_, Environment>,
) -> R<Local<'s, Promise>> {
    // SAFETY: the rooted cell holds the expression while the promise allocates, which `&mut Cx`
    // permits and which rewrites no cell, and the allocation roots the promise in the context's
    // scope.
    unsafe {
        let code = cell.raw().car();
        let promise = if code.kind() == SexpType::Bytecode {
            crate::eval::compiled_promise(code, environment.raw())?
        } else {
            crate::eval::make_promise(code, environment.raw())?
        };
        Ok(Local::adopt(promise))
    }
}

/// A promise of `code` over the environment that [`crate::eval::pending_environment`] gave the
/// slot frame at `owner`, as [`crate::eval::slot_promise`] makes it. The interpreter frame keeps
/// the environment alive, so the caller roots none.
pub fn pending_promise<'s>(
    context: &mut Cx<'s>,
    owner: usize,
    code: Local<'_>,
) -> R<Local<'s, Promise>> {
    let Some(environment) = live_frame(context, owner).pending() else {
        panic!("a slot frame lost the environment it was given");
    };
    let env = environment.raw();
    // SAFETY: the interpreter frame, which every collection marks, holds the environment and the
    // caller roots the code while the promise allocates, which `&mut Cx` permits. The allocation
    // roots the promise in the context's scope.
    unsafe {
        let promise = if code.r_type() == SexpType::Bytecode {
            crate::eval::compiled_promise(code.raw(), env)?
        } else {
            crate::eval::make_promise(code.raw(), env)?
        };
        Ok(Local::adopt(promise))
    }
}

/// `value` as a handle of the context's scope, rooted unless it is a symbol or `NULL`, which the
/// heap keeps for its whole life.
#[inline(always)]
pub fn root_unless_permanent<'s>(context: &Cx<'s>, value: Gc<'_>) -> Local<'s> {
    if matches!(value.r_type(), SexpType::Symbol | SexpType::Nil) {
        // SAFETY: every symbol is interned (`Rf_allocSExp` refuses to make one) and the symbol
        // table keeps it, and `NULL` is a permanent root.
        return unsafe { Local::adopt(value.raw()) };
    }
    context.root(value)
}

/// The arguments `args` as raw arguments, for a raw entry that takes them while the handles
/// keep them alive.
#[inline(always)]
pub fn raw_arguments<'a>(args: &'a [Tagged<'_>]) -> &'a [Arg] {
    // SAFETY: `Tagged` has `Arg`'s layout, and a raw argument is only read, by code whose
    // contract asks its caller to keep each one alive, as the handles do.
    unsafe { std::slice::from_raw_parts(args.as_ptr().cast::<Arg>(), args.len()) }
}

/// Appends the tag and the expression of each argument cell of `call` to `cells`, `false` when
/// it is no call. C code may link the cells with `LCONS`, which GNU R evaluates the same. The
/// caller owns the buffer, so a list of many cells is never moved on return.
#[inline]
pub fn call_cells<'s>(
    context: &Cx<'s>,
    call: Local<'s>,
    cells: &mut SmallVec<[Tagged<'s>; 8]>,
) -> bool {
    let Some(head) = call.read(context).downcast::<Language>() else {
        return false;
    };
    let mut cell = head.rest();
    while let Some((expression, tag, rest)) = cell_fields(cell) {
        // R code may rewrite a call it holds alone in place, so each part is rooted itself.
        cells.push(Tagged {
            tag: context.root(tag),
            value: context.root(expression),
        });
        cell = rest;
    }
    true
}

/// The tag and the unforced value of each cell of `...` in `environment`, none when it holds
/// no arguments.
pub fn dots_cells<'s>(
    context: &mut Cx<'s>,
    environment: Local<'_, Environment>,
) -> R<SmallVec<[(Local<'s>, Local<'s>); 4]>> {
    // SAFETY: the lookup may run an active binding, which `&mut Cx` permits. Each tag and
    // value is rooted while the rooted `...` still reaches it.
    unsafe {
        let dots = crate::eval::find_var(values::symbols().dots, environment.raw())?;
        let mut cells = SmallVec::new();
        if dots.kind() == SexpType::Dots {
            let dots = rooted(context, dots).read(context);
            let mut cell = dots;
            while let Some((value, tag, rest)) = cell_fields(cell) {
                cells.push((context.root(tag), context.root(value)));
                cell = rest;
            }
        }
        Ok(cells)
    }
}

/// The alternative `switch(selector, ...)` evaluates, of `alternatives` (each tag and
/// expression), or `None` when it returns an invisible `NULL`. `call` is the `switch` call.
pub fn switch_alternative<'s>(
    _context: &mut Cx<'s>,
    selector: Local<'_>,
    call: Local<'_>,
    alternatives: &[(Local<'s>, Local<'s>)],
) -> R<Option<Local<'s>>> {
    let alternatives: SmallVec<[Arg; 8]> = alternatives
        .iter()
        .map(|(tag, value)| Arg {
            tag: tag.raw(),
            value: value.raw(),
        })
        .collect();
    // SAFETY: the selector, the call and every alternative are rooted while a warning runs its
    // handlers, which `&mut Cx` permits, and the chosen expression is one of the rooted ones.
    unsafe {
        let chosen = crate::eval::switch_alternative(selector.raw(), call.raw(), &alternatives)?;
        Ok(chosen.map(|chosen| Local::adopt(chosen)))
    }
}

/// An operand of `&&` or `||` (`operator`) as `TRUE`, `FALSE` or `NA`, with GNU R's errors,
/// naming `call`, for the `side` (`"x"` or `"y"`) that is not a logical scalar.
#[inline]
pub fn logical_operand(
    _context: &mut Cx<'_>,
    value: Local<'_>,
    call: Local<'_>,
    operator: &str,
    side: &str,
) -> R<i32> {
    // SAFETY: both are rooted, and the test reads them.
    unsafe { crate::eval::logical_operand_of(value.raw(), call.raw(), operator, side) }
}

/// Replaces the first argument of the call `call`, which only the caller reaches, by `value`.
/// It is false, changing nothing, when `call` is not a call with an argument.
pub fn set_first_argument(_context: &mut Cx<'_>, call: &mut Owned<'_>, value: Local<'_>) -> bool {
    let call = call.get().raw();
    // SAFETY: the call is the caller's own, so its argument cells are too, and the store
    // allocates nothing.
    unsafe {
        if call.kind() != SexpType::Language || call.cdr().kind() != SexpType::Pairlist {
            return false;
        }
        crate::heap().set_car(call.cdr(), value.raw());
    }
    true
}

/// Whether the frame of `environment` itself binds `symbol` to the empty argument: a formal
/// its call left out and its function has not assigned since.
pub fn binds_empty_argument(
    _context: &mut Cx<'_>,
    environment: Local<'_, Environment>,
    symbol: impl Pointer<Symbol>,
) -> R<bool> {
    // SAFETY: the environment is rooted and symbols are permanent, and an active binding the
    // lookup reaches runs R code, which `&mut Cx` permits.
    unsafe {
        let (environment, symbol) = (environment.raw(), symbol.raw());
        let value = if environment.has_gp(gp::SLOT_FRAME)
            && let Some(value) = crate::eval::slot_binding(environment, symbol, false)
        {
            value
        } else {
            crate::eval::find_var_in_frame(symbol, environment)?
        };
        Ok(value == values::missing_arg())
    }
}

/// An argument with its tag ([`Arg`] on handles): `NULL` when it has none.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct Tagged<'s> {
    pub tag: Local<'s>,
    pub value: Local<'s>,
}

// Argument lists are reinterpreted between `Arg` and `Tagged` without copying.
const _: () = {
    use std::mem::{offset_of, size_of};
    assert!(size_of::<Tagged<'static>>() == size_of::<Arg>());
    assert!(offset_of!(Tagged<'static>, tag) == offset_of!(Arg, tag));
    assert!(offset_of!(Tagged<'static>, value) == offset_of!(Arg, value));
};

/// The arguments `args` as handles of the context's scope, without a root of the scope's own.
///
/// # Safety
///
/// Each argument's tag and value are live objects that a root of the caller's keeps alive until
/// the context's scope ends, as [`held`] asks of one object.
#[inline]
pub unsafe fn tagged<'a, 's>(_context: &Cx<'s>, args: &'a [Arg]) -> &'a [Tagged<'s>] {
    // SAFETY: `Tagged` has `Arg`'s layout, and the caller's contract keeps both fields alive.
    unsafe { std::slice::from_raw_parts(args.as_ptr().cast::<Tagged<'s>>(), args.len()) }
}

/// A slot frame's registers while a call binds its formals: the header register, one slot per
/// name of the body's slot table, then the body's own registers. The call stores the formals'
/// values in order and then closes the window, which leaves the other slots unbound. A window
/// dropped unclosed gives back the references the stores counted and the registers.
///
/// The window borrows the context, so nothing allocates or runs R code while it is open: no
/// code can release its registers under it or collect a value read for a slot.
#[must_use]
pub struct Window<'c> {
    header: usize,
    /// The first slot. The register file's buffer never reallocates, so the address stays valid
    /// while the window's registers are reserved.
    slots: *mut Sexp,
    slot_count: usize,
    written: usize,
    context: PhantomData<&'c ()>,
}

impl<'c> Window<'c> {
    /// A window of `slots` slots and `registers` registers at the top of the register file.
    /// Growing the file allocates no object, so nothing read through the context is lost.
    #[inline(always)]
    pub fn open(_context: &'c Cx<'_>, slots: usize, registers: usize) -> R<Window<'c>> {
        let header = bytecode::register_top();
        bytecode::reserve_registers(header + 1 + slots + registers)?;
        Ok(Window {
            header,
            slots: bytecode::register_address(header + 1),
            slot_count: slots,
            written: 0,
            context: PhantomData,
        })
    }

    /// The header register, which the frame is entered with.
    #[inline]
    pub fn header(&self) -> usize {
        self.header
    }

    /// The value in `register`, below the window, which a frame under the new one holds: a
    /// value, a promise, `R_MissingArg` or the unbound marker. `None` at the window or above.
    #[inline]
    pub fn under(&self, register: usize) -> Option<Gc<'c>> {
        if register >= self.header {
            return None;
        }
        // SAFETY: the register is in the file below the window, which is traced and which only
        // running code writes, and no code runs while the window borrows the context.
        Some(unsafe { Gc::adopt(*bytecode::register_address(register)) })
    }

    /// Stores `value` in the next slot, which counts a reference to it. A value past the last
    /// slot is a caller's bug, which a debug build reports and a release build drops. Not
    /// panicking keeps the count of stores in a register on the binding loops.
    #[inline]
    pub fn push(&mut self, value: impl Pointer<Value>) {
        debug_assert!(
            self.written < self.slot_count,
            "a slot window holds more values than slots"
        );
        let mut value = Some(value);
        self.fill(self.written + 1, |_| value.take());
    }

    /// Stores the value `next` gives for each slot up to `end`, in order, and stops at the first
    /// `None`. The bound is checked once, before the stores, which keeps the binding loops'
    /// stores as tight as stores into a plain array.
    #[inline(always)]
    pub fn fill<V: Pointer<Value>>(
        &mut self,
        end: usize,
        mut next: impl FnMut(usize) -> Option<V>,
    ) {
        let end = end.min(self.slot_count);
        let mut written = self.written;
        while written < end {
            let Some(value) = next(written) else {
                break;
            };
            let raw = value.raw();
            // SAFETY: the slot is one of the window's reserved registers, as `written` is below
            // the slot count, the value is live, as any pointer is while it can be used, and the
            // register file is traced, so the slot keeps it alive from here on.
            unsafe {
                self.slots.add(written).write(raw);
                raw.increment_refcount();
            }
            written += 1;
        }
        self.written = written;
    }

    /// Leaves the slots no value was stored in unbound and returns the header register.
    #[inline]
    pub fn close(self) -> usize {
        let window = std::mem::ManuallyDrop::new(self);
        // SAFETY: the slots past those written are reserved registers of the window.
        let rest = unsafe {
            std::slice::from_raw_parts_mut(
                window.slots.add(window.written),
                window.slot_count - window.written,
            )
        };
        rest.fill(values::unbound());
        window.header
    }
}

impl Drop for Window<'_> {
    /// The values are the caller's arguments and defaults, which the call goes on to bind
    /// elsewhere, so none is released as a slot frame releases its slots, which would empty a
    /// promise.
    #[cold]
    fn drop(&mut self) {
        for index in 0..self.written {
            // SAFETY: each store counted a reference to the value in its slot, which this
            // gives back.
            unsafe { (*self.slots.add(index)).decrement_refcount() };
        }
        bytecode::release_registers(self.header);
    }
}

/// Stores `value` as entry `index` of the constant pool of `function`'s compiled body, one of the
/// tables the interpreter keeps there (`bytecode::MATCHES`). `false` when the body is not
/// compiled or its pool has no such entry.
pub fn set_body_constant(
    context: &mut Cx<'_>,
    function: Local<'_, Closure>,
    index: usize,
    value: Local<'_>,
) -> bool {
    let Some(code) = function.read(context).body().downcast::<Bytecode>() else {
        return false;
    };
    let Some(constants) = code.constants().standard::<List>() else {
        return false;
    };
    if index >= constants.len() {
        return false;
    }
    // SAFETY: the pool is a live list with the entry, and the store runs the write barrier.
    unsafe { crate::heap().set_element(constants.raw(), index, value.raw()) };
    true
}

/// The argument list of an "unused argument" error, each argument deparsed and named as it
/// was passed, a promise as its code (`deparse::unused_arguments`).
pub fn unused_arguments(context: &mut Cx<'_>, arguments: &[(Option<&str>, Local<'_>)]) -> String {
    let arguments: SmallVec<[(Option<&str>, Sexp); 4]> = arguments
        .iter()
        .map(|&(name, value)| {
            let value = value.read(context);
            let code = value
                .downcast::<Promise>()
                .map_or(value, |promise| promise.code());
            (name, code.raw())
        })
        .collect();
    // SAFETY: the values are rooted, and deparsing reads them and runs no R code.
    unsafe { crate::deparse::unused_arguments(&arguments) }
}

/// Makes the entry record of `function`'s formals in its slot table when the table keeps none
/// for them, with the defaults that run on its slot frame when `with_defaults` asks for them
/// (`bytecode::entry_record`). A closure whose body is not compiled with a slot table has no
/// record to keep.
pub fn build_entry_record(
    context: &mut Cx<'_>,
    function: Local<'_, Closure>,
    with_defaults: bool,
) -> R<()> {
    if slot_table(context, function.read(context)).is_none() {
        return Ok(());
    }
    // SAFETY: the closure is rooted and its body is compiled with a slot table, and building
    // the record allocates, which `&mut Cx` permits.
    unsafe { bytecode::entry_record(function.raw(), with_defaults).map(drop) }
}

/// The slot names of `function`'s compiled body, the formals first, and how many registers its
/// code uses after them, when the body is compiled with a slot table. A call reads this on every
/// bind, so it trusts the constant pool's layout instead of checking each entry.
#[inline(always)]
pub fn slot_layout<'a>(function: Gc<'a, Closure>) -> Option<(&'a [Gc<'a>], usize)> {
    let (names, registers, _) = compiled_slots(function)?;
    Some((names.elements(), registers))
}

/// [`slot_layout`] with the entry record the slot table keeps, `NULL` until a call makes one
/// (`bytecode::entry_record`).
#[inline(always)]
pub fn slot_entry<'a>(function: Gc<'a, Closure>) -> Option<(&'a [Gc<'a>], usize, Gc<'a>)> {
    let (names, registers, record) = compiled_slots(function)?;
    Some((names.elements(), registers, record))
}

/// The list of slot names of `function`'s compiled body, the number of registers its code uses
/// beyond them, and the table's entry record ([`slot_entry`]).
#[inline]
fn compiled_slots<'a>(function: Gc<'a, Closure>) -> Option<(Gc<'a, List>, usize, Gc<'a>)> {
    let code = function.body().downcast::<Bytecode>()?;
    // SAFETY: only the compiler and the code image's reader, which restores what the compiler
    // wrote, make a `BCODESXP` (GNU R's byte code loads as its source). Both lay the constant
    // pool out as `bytecode` says: a list whose `SLOTS` entry is `NULL` or a list of four with
    // the slot names at entry 1 and the entry record at entry 2, and whose `REGISTERS` entry is
    // a one-element integer vector. The closure holds its body for `'a`.
    // Reading the storage directly skips the ALTREP test of each element read, which none of
    // these vectors can be.
    unsafe {
        let pool = code.raw().cdr().data() as *const Sexp;
        let table = *pool.add(bytecode::SLOTS);
        if table == values::nil() {
            return None;
        }
        let entries = table.data() as *const Sexp;
        let names = Gc::<'a, List>::adopt(*entries.add(1));
        let record = Gc::<'a>::adopt(*entries.add(2));
        let registers = *((*pool.add(bytecode::REGISTERS)).data() as *const i32);
        Some((names, registers as usize, record))
    }
}

/// The slot table of `function`'s compiled body (`bytecode::SLOTS`), or `None` when the body
/// is not compiled or is compiled without one. Entry 1 is the slot names, the formals first.
#[inline]
pub fn slot_table<'a>(_context: &Cx<'_>, function: Gc<'a, Closure>) -> Option<Gc<'a, List>> {
    let code = function.body().downcast::<Bytecode>()?;
    constants(code)?.get(bytecode::SLOTS)?.standard::<List>()
}

/// The constant pool of `code`, or `None` when it is not a list with its own storage (ALTREP).
#[inline]
pub fn constants(code: Gc<'_, Bytecode>) -> Option<&[Gc<'_>]> {
    Some(code.constants().standard::<List>()?.elements())
}

/// `setter_call` as the call a replacement closure is applied by: `*tmp*` in place of its
/// target and `value_code` in place of its value, with its other arguments and every tag as
/// they are.
#[inline(always)]
pub fn replacement_call<'s>(
    context: &mut Cx<'s>,
    setter_call: Local<'_, Language>,
    value_code: Local<'_>,
) -> R<Local<'s, Language>> {
    // SAFETY: the setter call is rooted and holds its cells, their tags and their code, and
    // `value_code` is rooted. Each new cell holds the cells made before it and is rooted, so
    // nothing built is lost when the next one allocates. A call is what the first cell is.
    unsafe {
        let call = setter_call.raw();
        let tmp = values::symbols().tmp;
        let mut items = [const { std::mem::MaybeUninit::<(Sexp, Sexp)>::uninit() }; SHORT_CALL];
        let mut count = 0;
        let mut cell = call.cdr();
        while cell.kind() == SexpType::Pairlist {
            if count == items.len() {
                return long_replacement_call(context, call, value_code.raw());
            }
            let code = match count {
                0 => tmp,
                _ if cell.cdr().kind() != SexpType::Pairlist => value_code.raw(),
                _ => cell.car(),
            };
            items[count].write((cell.tag(), code));
            count += 1;
            cell = cell.cdr();
        }
        let mut built = values::nil();
        for item in items[..count].iter().rev() {
            let (tag, code) = item.assume_init();
            built = values::triple(SexpType::Pairlist, code, built, tag)?;
        }
        let built = values::triple(SexpType::Language, call.car(), built, values::nil())?;
        Ok(Local::adopt(built))
    }
}

/// [`replacement_call`] for a call of more than [`SHORT_CALL`] arguments.
///
/// # Safety
///
/// As in [`replacement_call`], whose operands these are.
#[cold]
#[inline(never)]
unsafe fn long_replacement_call<'s>(
    _context: &mut Cx<'s>,
    call: Sexp,
    value_code: Sexp,
) -> R<Local<'s, Language>> {
    // SAFETY: as in `replacement_call`.
    unsafe {
        let mut items: Vec<(Sexp, Sexp)> = vec![(values::nil(), call.car())];
        let mut cell = call.cdr();
        while cell.kind() == SexpType::Pairlist {
            let code = match items.len() {
                1 => values::symbols().tmp,
                _ if cell.cdr().kind() != SexpType::Pairlist => value_code,
                _ => cell.car(),
            };
            items.push((cell.tag(), code));
            cell = cell.cdr();
        }
        Ok(Local::adopt(values::pairlist(&items, SexpType::Language)?))
    }
}

/// A frame [`push_frame`] pushed, which the calls that run in it take, so that a depth or a
/// slot frame they read is one a push made.
pub struct PushedFrame<'s> {
    depth: usize,
    slots: u32,
    function: Local<'s, Closure>,
    environment: Option<Local<'s, Environment>>,
}

impl PushedFrame<'_> {
    /// The frame's depth: one more than its index in the frame stack.
    #[inline(always)]
    pub fn depth(&self) -> usize {
        self.depth
    }
}

/// Pushes the frame of the call `frame` describes, with what the push owes a profile, which
/// may fail; the frame is pushed all the same (`eval::push_frame`).
#[inline(always)]
pub fn push_frame<'s>(
    _context: &mut Cx<'s>,
    frame: &crate::eval::GeneralFrame<'_, 's>,
) -> (PushedFrame<'s>, R<()>) {
    let (environment, slots, missing) = match frame.body {
        crate::eval::BodyFrame::Environment(environment) => (Some(environment), crate::NO_SLOTS, 0),
        crate::eval::BodyFrame::Slots(slot_frame) => {
            let (header, missing, _) = slot_frame.parts();
            (None, header, missing)
        }
    };
    // A `NULL` `sys_parent` comes from byte code running on a slot frame's slots, the caller.
    let caller = if frame.sys_parent.is(null()) {
        crate::interp().slot_owner
    } else {
        crate::NO_SLOTS
    };
    // SAFETY: the frame holds what it records from here on, and until then the caller's scope
    // does. A profile sample may run R code, which `&mut Cx` permits. `Tagged` has `Arg`'s
    // layout, and a slot frame's header names the registers its binder filled.
    let (depth, sampled) = unsafe {
        let args = std::slice::from_raw_parts(frame.args.as_ptr().cast::<Arg>(), frame.args.len());
        crate::eval::push_frame(
            frame.call.raw(),
            frame.function.raw(),
            environment.map_or_else(values::nil, Local::raw),
            frame.sys_parent.raw(),
            args,
            frame.method_vars.pairs,
            slots,
            missing,
            caller,
            true,
        )
    };
    let pushed = PushedFrame {
        depth,
        slots,
        function: frame.function,
        environment,
    };
    (pushed, sampled)
}

/// Records the call `call` of the closure `function` for the boundary-call recorder while it
/// records (`profile_summary::enter_closure`).
#[inline(always)]
pub fn record_closure_entry(
    _context: &mut Cx<'_>,
    call: Local<'_>,
    function: Local<'_, Closure>,
    sys_parent: Local<'_>,
    method_vars: MethodVariables<'_, '_>,
    environment: Option<Local<'_, Environment>>,
) -> crate::profile_summary::ClosureScope {
    if heap::activity::hooks() & heap::activity::CAPTURE == 0 {
        return crate::profile_summary::ClosureScope::default();
    }
    let environment = environment.map_or_else(values::nil, Local::raw);
    // SAFETY: everything is rooted, and the recorder may run R code, which `&mut Cx` permits.
    unsafe {
        crate::profile_summary::enter_closure(
            call.raw(),
            function.raw(),
            sys_parent.raw(),
            method_vars.pairs,
            environment,
        )
    }
}

/// Hands the boundary-call recorder the outcome of the call [`record_closure_entry`] recorded.
#[inline(always)]
pub fn closure_returned(scope: &mut crate::profile_summary::ClosureScope, result: &R<Local<'_>>) {
    // SAFETY: the value is rooted.
    unsafe { scope.returned(result.as_ref().ok().map(|value| value.raw())) }
}

/// Refuses the call `call` of `function` from the frame of `sys_parent` when it would define
/// a class of an object system the session turned off (`eval::refuse_object_system`).
pub fn refuse_object_system(
    _context: &mut Cx<'_>,
    call: Local<'_>,
    function: Local<'_, Closure>,
    sys_parent: Local<'_>,
) -> R<()> {
    // SAFETY: everything is rooted, and the error allocates, which `&mut Cx` permits.
    unsafe { crate::eval::refuse_object_system(call.raw(), function.raw(), sys_parent.raw()) }
}

/// The signature of the closure of `frame`, made by `call`, once the arguments its environment
/// binds meet it, or `None` for an untyped closure or a slot frame (`annotations::enter`).
#[inline]
pub fn check_arguments<'s>(
    context: &mut Cx<'s>,
    call: Local<'_>,
    frame: &PushedFrame<'_>,
) -> R<Option<Local<'s>>> {
    let Some(environment) = frame.environment else {
        return Ok(None);
    };
    // SAFETY: everything is rooted, the checks may force promises, which `&mut Cx` permits,
    // and the signature is rooted before anything else runs.
    unsafe {
        let signature = crate::annotations::enter(
            call.raw(),
            frame.function.raw(),
            environment.raw(),
            frame.depth,
        )?;
        Ok(signature.map(|signature| rooted(context, signature)))
    }
}

/// Runs the body of the closure of `frame` in it, on its slot frame or else in its
/// environment (`eval::run_closure_body`).
#[inline(always)]
pub fn run_closure_body<'s>(_context: &mut Cx<'s>, frame: &PushedFrame<'_>) -> R<Local<'s>> {
    let environment = frame.environment.map_or_else(values::nil, Local::raw);
    // SAFETY: the frame holds the function and its environment, the body runs any R code,
    // which `&mut Cx` permits, and its value is rooted in the context's scope.
    unsafe {
        let value = crate::eval::run_closure_body(
            frame.function.raw(),
            environment,
            frame.slots,
            frame.depth,
        )?;
        Ok(Local::adopt(value))
    }
}

/// Tells the ahead-of-time compiler that a namespace load returned `namespace`
/// (`ahead::namespace_loaded`).
pub fn namespace_loaded(_context: &mut Cx<'_>, namespace: Local<'_>) {
    // SAFETY: the namespace is rooted, and compiling its typed code allocates, which `&mut Cx`
    // permits.
    unsafe { crate::ahead::namespace_loaded(namespace.raw()) }
}

/// The closure `function` applied by `call` to `arguments`, each tagged as the argument of
/// `call` in its position is, from the frame of `caller`, or from a slot frame that has none
/// (`eval::apply_closure_in`).
#[inline(always)]
pub fn apply_closure<'s>(
    context: &mut Cx<'s>,
    call: Local<'s, Language>,
    function: Local<'s>,
    arguments: impl ExactSizeIterator<Item = Local<'s>>,
    caller: Option<Local<'s, Environment>>,
) -> R<Local<'s>> {
    let Some(function) = function.downcast::<Closure>() else {
        return Err(error(
            "internal error: a closure call's function is not a closure",
        ));
    };
    let sys_parent = caller.map_or_else(null, Local::value);
    // SAFETY: the call is live and has an argument for each value, and the tagged arguments
    // are rooted through the values they hold. `Tagged` has `Arg`'s layout.
    unsafe {
        tagged_as_in(call.raw(), arguments, |raw| {
            let closure_call = crate::eval::ClosureCall {
                call: call.value(),
                function,
                args: tagged(context, raw),
                sys_parent,
                supplied: None,
            };
            crate::eval::apply_closure_in(context, &closure_call)
        })
    }
}

/// [`apply_closure`] on arguments that carry their own tags, as `...` expanded gives them.
pub fn apply_closure_tagged<'s>(
    context: &mut Cx<'s>,
    call: Local<'s, Language>,
    function: Local<'s>,
    arguments: &[Tagged<'s>],
    caller: Option<Local<'s, Environment>>,
) -> R<Local<'s>> {
    let Some(function) = function.downcast::<Closure>() else {
        return Err(error(
            "internal error: a closure call's function is not a closure",
        ));
    };
    let closure_call = crate::eval::ClosureCall {
        call: call.value(),
        function,
        args: arguments,
        sys_parent: caller.map_or_else(null, Local::value),
        supplied: None,
    };
    crate::eval::apply_closure_in(context, &closure_call)
}

/// The environment of the closure frame `frame`, or the position of its slot frame while it has
/// none ([`ClosureFrame::resolve`]).
#[inline]
pub fn closure_frame_environment<'s>(
    _context: &Cx<'s>,
    frame: ClosureFrame,
) -> Result<usize, Local<'s>> {
    // SAFETY: a closure frame names a running frame, which holds its environment for longer than
    // the prologue's scope, or a permanent environment.
    frame
        .resolve()
        .map_err(|environment| unsafe { Local::adopt(environment) })
}

/// The value of the builtin `function` called with `args` from `frame`, for a kernel that reads
/// only its arguments.
#[inline]
pub fn call_kernel<'s>(
    context: &mut Cx<'s>,
    function: BuiltinFn,
    args: &[Tagged<'s>],
    frame: ClosureFrame,
) -> R<Local<'s>> {
    let (rho, frame) = frame.call_site();
    let call = Call {
        call: values::nil(),
        op: values::nil(),
        args: raw_arguments(args),
        rho,
        frame,
        reusable: None,
    };
    // SAFETY: the handles keep the arguments alive and `call_site` names a running frame or a
    // permanent environment. The kernel may allocate, which `&mut Cx` permits, and its result is
    // rooted before anything else allocates.
    unsafe {
        let value = function(&call)?;
        Ok(rooted(context, value))
    }
}

/// The value of the direct routine `code` on `args`, or `None` when it declines.
#[inline]
pub fn call_routine<'s>(
    context: &mut Cx<'s>,
    code: RoutineEntry,
    args: &[Tagged<'s>],
) -> R<Option<Local<'s>>> {
    // SAFETY: the handles keep the arguments alive, the routine may allocate, which `&mut Cx`
    // permits, and its result is rooted before anything else allocates.
    unsafe { Ok(code(raw_arguments(args))?.map(|value| rooted(context, value))) }
}

/// The value `argument` stands for when reading it runs no R code: a value, a forced promise's
/// value, or what [`crate::eval::settle_without_code`] settles an unforced promise to; `None`
/// for an empty argument or a promise whose reading would run code.
#[inline]
pub fn settled_value<'s>(context: &Cx<'s>, argument: Local<'s>) -> Option<Local<'s>> {
    let Some(promise) = argument.downcast::<Promise>() else {
        return (!is_missing_argument(argument)).then_some(argument);
    };
    let promise = promise.read(context);
    let result = promise.result();
    let value = if is_unbound(result) {
        crate::eval::settle_without_code(context, promise)?
    } else {
        result
    };
    // SAFETY: the promise holds the value it was forced or settled to, and `argument` holds the
    // promise for the scope.
    Some(unsafe { Local::adopt(value.raw()) })
}

/// `typeof(value)`, built from the interned type name.
#[inline]
pub fn type_of<'s>(context: &mut Cx<'s>, value: Local<'_>) -> R<Local<'s>> {
    // SAFETY: the value is rooted, the name's vector allocates, which `&mut Cx` permits, and it
    // is rooted before anything else allocates.
    unsafe {
        let name = crate::coerce::type_of(value.raw())?;
        Ok(rooted(context, name))
    }
}

/// The value serialized in `stream`, as `unserialize()` reads it from memory.
pub fn unserialize<'s>(context: &mut Cx<'s>, stream: &[u8]) -> R<Local<'s>> {
    // SAFETY: the stream is plain bytes, reading it allocates, which `&mut Cx` permits, and the
    // value is rooted before anything else allocates.
    unsafe {
        let value = crate::serialize::unserialize(stream, values::nil())?;
        Ok(rooted(context, value))
    }
}

/// Records the call of `function` with `args` that a native entry finished, for a profile.
#[cold]
pub fn count_native_call(_context: &mut Cx<'_>, function: Local<'_, Closure>, args: &[Tagged<'_>]) {
    // SAFETY: the closure and the arguments are rooted, and the profile only records them.
    unsafe { crate::eval::count_package_call(function.raw(), None, raw_arguments(args)) }
}

/// Sets or clears the [`gp::NATIVE_ENTRY`] mark of `function`, and keeps a marked closure alive
/// for the rest of the session.
pub fn mark_native_entry(_context: &mut Cx<'_>, function: Local<'_, Closure>, marked: bool) {
    // SAFETY: the closure is rooted, the mark is a header bit, and preserving it changes the
    // heap's roots, which `&mut Cx` permits.
    unsafe {
        function.raw().set_gp_bits(gp::NATIVE_ENTRY, marked);
        if marked {
            crate::heap().preserve(function.raw());
        }
    }
}

/// Replaces the function `call` calls.
pub fn set_call_head(_context: &mut Cx<'_>, call: Local<'_, Language>, value: Local<'_>) {
    // SAFETY: as for `set_head`.
    unsafe { crate::heap().set_car(call.raw(), value.raw()) }
}

/// Whether `value` has any attribute.
#[inline]
pub fn has_attributes(value: impl Pointer<Value>) -> bool {
    // SAFETY: the handle is a live object, and the test reads its attribute field.
    unsafe { value.raw().attrib() != values::nil() }
}

/// Reports, while typed code is logged, that the call `call` of a typed closure runs in the
/// interpreter for `reason` (`annotations::log_interpreted_because`).
pub fn log_interpreted_because(_context: &mut Cx<'_>, call: Local<'_>, reason: &str) {
    // SAFETY: the call is rooted, and the report allocates, which `&mut Cx` permits.
    unsafe { crate::annotations::log_interpreted_because(call.raw(), reason) }
}

/// The value of the call `call` of the typed closure `function` on `args` from the frame of
/// `sys_parent` when the native tier takes it, and otherwise `None`, reported as a call that
/// runs in the interpreter. The arguments are promises, never argument references.
pub fn call_native_tier<'s>(
    context: &mut Cx<'s>,
    call: Local<'_>,
    function: Local<'_, Closure>,
    args: &[Tagged<'_>],
    sys_parent: Local<'_>,
) -> Option<R<Local<'s>>> {
    let Some(tier) = crate::bytecode::tier() else {
        log_interpreted_because(context, call, "no native tier is loaded");
        return None;
    };
    // SAFETY: everything is rooted, the native code runs any R code, which `&mut Cx` permits,
    // and its value is rooted before anything else runs. `Tagged` has `Arg`'s layout.
    unsafe {
        let args = std::slice::from_raw_parts(args.as_ptr().cast::<Arg>(), args.len());
        let value = (tier.call)(&crate::bytecode::TypedCall {
            call: call.raw(),
            function: function.raw(),
            args,
            sys_parent: sys_parent.raw(),
        });
        match value {
            Some(value) => Some(value.map(|value| rooted(context, value))),
            None => {
                crate::annotations::log_interpreted(call.raw());
                None
            }
        }
    }
}

/// `function`'s body compiled to byte code, compiling it now if it has not run often enough
/// to compile yet, or the body itself when it stays an expression (`bytecode::compiled_body`).
pub fn compiled_body<'s>(context: &mut Cx<'s>, function: Local<'_, Closure>) -> R<Local<'s>> {
    // SAFETY: the closure is rooted, compiling allocates, which `&mut Cx` permits, and the code
    // is rooted before anything else allocates.
    unsafe {
        let body = match crate::bytecode::compiled_body(function.raw())? {
            Ok(code) => code,
            Err(_) => function.raw().cdr(),
        };
        Ok(rooted(context, body))
    }
}

/// Compiles the body of `function` when its first call would compile it, and whether the body
/// is then compiled (`bytecode::compile_before_call`).
#[inline]
pub fn compile_before_call(_context: &mut Cx<'_>, function: Local<'_, Closure>) -> R<bool> {
    // SAFETY: the closure is rooted, and compiling allocates, which `&mut Cx` permits; the
    // compiled body is held by the closure's shared code and only its type is read.
    unsafe {
        let body = crate::bytecode::compile_before_call(function.raw())?;
        Ok(body.kind() == SexpType::Bytecode)
    }
}

/// Runs `closure_call` in the slot frame its arguments were bound in, `frame`, from the push
/// of its frame to its exit (`eval::run_frame`).
#[inline(always)]
pub fn run_slot_frame<'s>(
    context: &mut Cx<'s>,
    closure_call: &crate::eval::ClosureCall<'_, 's>,
    frame: crate::eval::SlotFrame,
) -> R<Local<'s>> {
    let method_vars = closure_call
        .supplied
        .map_or(&[][..], |supplied| supplied.pairs);
    // SAFETY: the caller's scope holds the call, the closure, the arguments, the method
    // variables and the caller's environment, the frame holds them once pushed, and the body
    // runs any R code, which `&mut Cx` permits. Its value is rooted before anything else runs.
    // `Tagged` has `Arg`'s layout.
    unsafe {
        let args = std::slice::from_raw_parts(
            closure_call.args.as_ptr().cast::<Arg>(),
            closure_call.args.len(),
        );
        let value = crate::eval::run_frame(
            closure_call.call.raw(),
            closure_call.function.raw(),
            crate::eval::CallFrame::Slots(frame),
            closure_call.sys_parent.raw(),
            args,
            crate::annotations::Entry::Unchecked,
            method_vars,
        )?;
        Ok(rooted(context, value))
    }
}

/// Calls the closure of `closure_call` in a slot frame for a call whose plan `sources`
/// ([`crate::eval::direct_sources`], which `bytecode::CallPlans` keeps per site with the
/// closure's `shape`) matched its arguments to the formals already: the arguments go straight
/// into the slots, with no matching and none of [`crate::eval::apply_closure_in`]'s checks,
/// which the plan settled for the closure's formals and body. What can change between calls (a
/// debugger, a move) sends the call down the generic path.
pub fn call_with_plan<'s>(
    context: &mut Cx<'s>,
    closure_call: &crate::eval::ClosureCall<'_, 's>,
    shape: crate::eval::CallShape,
    sources: &[i32],
) -> R<Local<'s>> {
    let function = closure_call.function.raw();
    // SAFETY: the caller's scope holds the call, the closure, the arguments and the caller's
    // environment, the frame holds them once pushed, and the body runs any R code, which
    // `&mut Cx` permits. The frame `bind_plan` pushes is left before this returns, and the
    // value is rooted before anything else runs.
    unsafe {
        let entered = crate::eval::bind_plan(
            closure_call.call.raw(),
            function,
            shape,
            sources,
            raw_arguments(closure_call.args),
            closure_call.sys_parent.raw(),
        )?;
        if entered.header == crate::NO_SLOTS {
            return Ok(rooted(context, entered.value));
        }
        let result = crate::eval::on_large_stack(|| {
            crate::bytecode::run_slots(function, entered.header as usize, shape.slots as usize)
        });
        Ok(rooted(
            context,
            crate::eval::leave(entered.depth as usize, result)?,
        ))
    }
}

/// The function `function` applied by `call` to the unevaluated argument cells `cells` from
/// `environment`: a closure receives promises, a builtin their values, and a special the cells.
pub fn apply_call<'s>(
    context: &mut Cx<'s>,
    call: Local<'s>,
    function: Local<'s>,
    cells: Local<'s>,
    environment: Local<'s, Environment>,
) -> R<Local<'s>> {
    // SAFETY: everything is rooted, and the function runs any R code, which `&mut Cx` permits.
    unsafe {
        let result =
            crate::eval::apply_call(call.raw(), function.raw(), cells.raw(), environment.raw())?;
        Ok(rooted(context, result))
    }
}

/// The builtin `function`, of `definition`, called by `call` on `arguments` from the frame of
/// `environment`, or from a slot frame that has none, without looking for a method.
pub fn call_builtin_tagged<'s>(
    context: &mut Cx<'s>,
    definition: &crate::builtins::BuiltinDef,
    (call, function): (Local<'s>, Local<'s>),
    arguments: &[Tagged<'s>],
    environment: Option<Local<'s, Environment>>,
) -> R<Local<'s>> {
    let environment = environment.map_or_else(values::nil, Local::raw);
    // SAFETY: everything is rooted, and the builtin runs any code, which `&mut Cx` permits.
    // `Tagged` has `Arg`'s layout.
    unsafe {
        let arguments =
            std::slice::from_raw_parts(arguments.as_ptr().cast::<Arg>(), arguments.len());
        let result = crate::eval::call_builtin(
            definition,
            call.raw(),
            function.raw(),
            arguments,
            environment,
        )?;
        Ok(rooted(context, result))
    }
}

/// [`call_builtin_tagged`] from the frame of `environment`, through the method an internal or
/// group generic dispatches to when its arguments have one.
pub fn dispatch_builtin_call<'s>(
    context: &mut Cx<'s>,
    definition: &crate::builtins::BuiltinDef,
    (call, function): (Local<'s>, Local<'s>),
    arguments: &[Tagged<'s>],
    environment: Local<'s, Environment>,
) -> R<Local<'s>> {
    if definition.generic != crate::builtins::Generic::None {
        // SAFETY: everything is rooted, and a method runs any R code, which `&mut Cx` permits.
        // `Tagged` has `Arg`'s layout.
        let method = unsafe {
            let raw = std::slice::from_raw_parts(arguments.as_ptr().cast::<Arg>(), arguments.len());
            crate::dispatch::try_builtin_dispatch(
                definition,
                call.raw(),
                function.raw(),
                raw,
                environment.raw(),
            )?
            .map(|value| rooted(context, value))
        };
        if let Some(value) = method {
            return Ok(value);
        }
    }
    call_builtin_tagged(
        context,
        definition,
        (call, function),
        arguments,
        Some(environment),
    )
}

/// How many arguments a call's tagged argument list holds on the stack.
const SHORT_CALL: usize = 8;

/// `body` on `values`, each tagged as the argument of `call` in its position is. A short list
/// is built on the stack.
///
/// # Safety
///
/// `call` is a live call with at least as many arguments as `values` yields.
#[inline(always)]
unsafe fn tagged_as_in<'s, T>(
    call: Sexp,
    values: impl ExactSizeIterator<Item = Local<'s>>,
    body: impl FnOnce(&[Arg]) -> T,
) -> T {
    // SAFETY: the caller's contract, and the first `count` items of the buffer are written.
    unsafe {
        let mut cell = call.cdr();
        if values.len() <= SHORT_CALL {
            let mut buffer = [const { std::mem::MaybeUninit::<Arg>::uninit() }; SHORT_CALL];
            let mut count = 0;
            for (slot, value) in buffer.iter_mut().zip(values) {
                slot.write(Arg {
                    tag: cell.tag(),
                    value: value.raw(),
                });
                cell = cell.cdr();
                count += 1;
            }
            body(std::slice::from_raw_parts(
                buffer.as_ptr().cast::<Arg>(),
                count,
            ))
        } else {
            let mut tagged = crate::eval::Args::new();
            for value in values {
                tagged.push(Arg {
                    tag: cell.tag(),
                    value: value.raw(),
                });
                cell = cell.cdr();
            }
            body(&tagged)
        }
    }
}

/// An argument that `...` holds: its tag, its value, forced, and the expression that produced
/// it, which is the promise's code.
#[derive(Clone, Copy)]
pub struct DotsArgument<'s> {
    pub tag: Local<'s>,
    pub value: Local<'s>,
    pub expression: Local<'s>,
}

/// The arguments `...` holds in `environment`, each forced in order; none when it is unbound.
pub fn dots_arguments<'s>(
    context: &mut Cx<'s>,
    environment: Local<'s, Environment>,
) -> R<Vec<DotsArgument<'s>>> {
    // SAFETY: the lookup and each force run R code, which `&mut Cx` permits. The rooted list
    // keeps every cell alive, and each part is rooted before the next force.
    unsafe {
        let dots = rooted(
            context,
            crate::eval::find_var(values::symbols().dots, environment.raw())?,
        );
        let mut arguments = Vec::new();
        let mut cell = dots.raw();
        while matches!(cell.kind(), SexpType::Dots | SexpType::Pairlist) {
            let item = cell.car();
            let mut expression = item;
            while expression.kind() == SexpType::Promise {
                expression = expression.cdr();
            }
            let tag = rooted(context, cell.tag());
            let expression = rooted(context, expression);
            let value = rooted(context, crate::eval::value_of(item)?);
            arguments.push(DotsArgument {
                tag,
                value,
                expression,
            });
            cell = cell.cdr();
        }
        Ok(arguments)
    }
}

/// The S3 method `name` that a call from `environment` finds, looking in `definitions` after
/// the calling scope.
pub fn lookup_method<'s>(
    context: &mut Cx<'s>,
    name: Gc<'_, Symbol>,
    environment: Local<'s, Environment>,
    definitions: Local<'s, Environment>,
) -> R<Option<Local<'s>>> {
    // SAFETY: the environments are rooted and the symbol is permanent. The lookup may force a
    // promise or run an active binding, which `&mut Cx` permits.
    unsafe {
        let method =
            crate::dispatch::lookup_method(name.raw(), environment.raw(), definitions.raw())?;
        Ok(method.map(|method| rooted(context, method)))
    }
}

/// `expression` deparsed onto one line.
pub fn deparse_one_line(_context: &mut Cx<'_>, expression: Local<'_>) -> String {
    // SAFETY: the expression is rooted, and deparsing allocates, which `&mut Cx` permits.
    unsafe { crate::deparse::deparse_one_line(expression.raw()) }
}

/// The function `function`, a closure or a primitive, applied to `arguments` from
/// `environment`. A `NULL` call is built from the function and the arguments.
pub fn apply<'s>(
    context: &mut Cx<'s>,
    call: Local<'s>,
    function: Local<'s>,
    arguments: &[Tagged<'s>],
    environment: Local<'s, Environment>,
) -> R<Local<'s>> {
    // SAFETY: everything is rooted, and the function runs any R code, which `&mut Cx` permits.
    // `Tagged` has `Arg`'s layout.
    unsafe {
        let arguments =
            std::slice::from_raw_parts(arguments.as_ptr().cast::<Arg>(), arguments.len());
        let result = crate::eval::apply(call.raw(), function.raw(), arguments, environment.raw())?;
        Ok(rooted(context, result))
    }
}

/// Runs `body` between reading the random number generator's state from `.Random.seed` and
/// writing it back.
pub fn with_rng_state<'s, T>(context: &mut Cx<'s>, body: impl FnOnce(&mut Cx<'s>) -> R<T>) -> R<T> {
    // SAFETY: reading `.Random.seed` may force a promise and writing it allocates, which
    // `&mut Cx` permits.
    unsafe { crate::random::get_rng_state()? };
    let answer = body(context)?;
    // SAFETY: as above.
    unsafe { crate::random::put_rng_state()? };
    Ok(answer)
}

/// `expression` deparsed, the first line only.
pub fn deparse_first_line(_context: &mut Cx<'_>, expression: Local<'_>) -> String {
    // SAFETY: the expression is rooted, and deparsing allocates, which `&mut Cx` permits.
    unsafe { crate::deparse::deparse_first_line(expression.raw()) }
}

/// `expression` deparsed into lines of about `cutoff` bytes, with the `deparse::options`
/// bits `options`.
pub fn deparse_lines(
    _context: &mut Cx<'_>,
    expression: Local<'_>,
    cutoff: usize,
    options: u32,
) -> Vec<String> {
    // SAFETY: as in `deparse_first_line`.
    unsafe { crate::deparse::deparse_lines(expression.raw(), cutoff, options) }
}

/// A new character vector of `items`.
pub fn text_vector<'s, Text: AsRef<str>>(
    context: &mut Cx<'s>,
    items: &[Text],
) -> R<Local<'s, Str>> {
    let mut fill = StringFill::new(context, items.len())?;
    for item in items {
        fill.push_text(context, item.as_ref())?;
    }
    Ok(fill.finish().finish())
}

/// A new list of the values of `items`, named by their names.
pub fn named_list<'s>(context: &mut Cx<'s>, items: &[(&str, Local<'_>)]) -> R<Owned<'s, List>> {
    let mut names = StringFill::new(context, items.len())?;
    for &(name, _) in items {
        names.push_text(context, name)?;
    }
    let names = names.finish().finish();
    let mut list = context.alloc::<List>(items.len())?;
    for (index, &(_, value)) in items.iter().enumerate() {
        list.set(context, index, value);
    }
    let mut list = list.owned();
    set_attribute(
        context,
        &mut list,
        symbol(|symbols| symbols.names),
        names.value(),
    )?;
    Ok(list)
}

/// The call `function(arguments...)`, with no argument named.
pub fn call_of<'s>(
    context: &mut Cx<'s>,
    function: Local<'_>,
    arguments: &[Local<'_>],
) -> R<Local<'s, Language>> {
    let arguments: SmallVec<[Tagged<'_>; 4]> = arguments
        .iter()
        .map(|&value| Tagged {
            tag: null(),
            value: value.value(),
        })
        .collect();
    let rest = chain(context, &arguments, null())?;
    language(context, function, rest)
}

/// Each expression of the expression vector `expressions` evaluated in `environment`, in
/// order.
pub fn evaluate_all(
    _context: &mut Cx<'_>,
    expressions: Local<'_>,
    environment: Local<'_, Environment>,
) -> R<()> {
    // SAFETY: both are rooted, and evaluation runs R code, which `&mut Cx` permits.
    unsafe { crate::eval::eval_all(expressions.raw(), environment.raw()).map(drop) }
}

/// The call a condition raised against `call` names: the innermost closure call for the
/// unbound marker, and the whole assignment for a replacement call (`unwind::resolve_call`).
pub fn resolved_call<'s>(context: &mut Cx<'s>, call: Local<'_>) -> Local<'s> {
    // SAFETY: the call is rooted, resolving one may allocate a call, which `&mut Cx` permits,
    // and the result is rooted before anything else allocates.
    unsafe { rooted(context, crate::unwind::resolve_call(call.raw())) }
}

/// The call of `failure` as a value of the scope.
pub fn failure_call<'s>(context: &Cx<'s>, failure: &crate::unwind::RError) -> Local<'s> {
    // SAFETY: an error holds the call it names live until it is signalled, as its raiser's
    // frame or root keeps it, and an unwind roots it whenever a scope it leaves releases
    // (`Unwind::root`). The root here takes over before anything allocates.
    unsafe { rooted(context, failure.call) }
}

/// An entry of the handler stack, with the objects it holds as values of the context's scope.
pub struct HandlerView<'a> {
    pub entry: &'a Rc<conditions::Handler>,
    /// The condition class the entry handles: a `CHARSXP`, or `NULL` for none.
    pub class: Gc<'a>,
    pub function: Gc<'a>,
    pub target: Gc<'a>,
}

/// The entries of the handler stack in effect, top first.
pub fn handler_entries<'a>(_context: &'a Cx<'_>) -> impl Iterator<Item = HandlerView<'a>> {
    let mut entry = crate::interp().handlers.as_ref();
    std::iter::from_fn(move || {
        let handler = entry?;
        entry = handler.next.as_ref();
        // SAFETY: the stack in effect is traced, so the objects of its entries are live, and
        // nothing collects while the shared context lends them out.
        unsafe {
            Some(HandlerView {
                entry: handler,
                class: Gc::adopt(handler.class),
                function: Gc::adopt(handler.handler),
                target: Gc::adopt(handler.target),
            })
        }
    })
}

/// The entries of the restart stack in effect, innermost first, each with its restart.
pub fn restart_entries<'a>(
    _context: &'a Cx<'_>,
) -> impl Iterator<Item = (&'a Rc<conditions::RestartEntry>, Gc<'a>)> {
    let mut entry = crate::interp().restarts.as_ref();
    std::iter::from_fn(move || {
        let restart = entry?;
        entry = restart.next.as_ref();
        // SAFETY: the stack in effect is traced, and nothing collects while the shared context
        // lends the restart out.
        Some((restart, unsafe { Gc::adopt(restart.restart) }))
    })
}

/// The calls a traceback lists, outermost first, with their srcrefs (`NULL` for none): above the
/// innermost top-level context, every closure frame's, and every foreign call between the frames it was made from and those it
/// called back into, where GNU R's AST evaluator would have made it.
pub fn context_calls<'a>(context: &'a Cx<'_>) -> Vec<(Gc<'a>, Gc<'a>)> {
    let interp = crate::interp();
    let jit_disabled = bytecode::jit_disabled();
    let mut calls = Vec::with_capacity(interp.frames.len() + interp.foreign_calls.len());
    // SAFETY: the frames and the foreign calls in progress are traced, and nothing collects
    // while the shared context lends their calls out.
    unsafe {
        // GNU R gives a foreign call a context only when its AST evaluator makes the call: at top
        // level, under `eval`, or in a closure its JIT has not compiled, which the bits
        // `bytecode::schedule` marks as GNU R's JIT does tell (`decisions/r-compat.md`).
        let mut foreign = interp
            .foreign_calls
            .iter()
            .skip(interp.toplevel.foreign_calls)
            .filter(|(_, below)| {
                below.checked_sub(1).is_none_or(|caller| {
                    let frame = &interp.frames[caller];
                    let function = frame.function.raw();
                    jit_disabled
                        || frame.role == crate::FrameRole::Context
                        || function.has_gp(gp::CLOSURE_NO_JIT)
                        || (function.has_gp(gp::CLOSURE_MAYBE_JIT)
                            && function.cdr().kind() != SexpType::Bytecode)
                })
            })
            .peekable();
        for (depth, frame) in interp
            .frames
            .iter()
            .enumerate()
            .skip(interp.toplevel.frames)
        {
            while let Some(&(call, _)) = foreign.next_if(|(_, below)| *below <= depth) {
                calls.push((Gc::adopt(call), null().read(context)));
            }
            calls.push((Gc::adopt(frame.call.raw()), Gc::adopt(frame.srcref.raw())));
        }
        calls.extend(foreign.map(|&(call, _)| (Gc::adopt(call), null().read(context))));
    }
    calls
}

/// The deferred warnings, taken from the interpreter, with their calls as values of the scope.
pub fn take_warnings<'s>(context: &Cx<'s>) -> Vec<(Local<'s>, String)> {
    let warnings = std::mem::take(&mut crate::interp().warnings);
    warnings
        .into_iter()
        // SAFETY: the deferred warnings were traced until the take, and each call is rooted
        // before anything allocates.
        .map(|(call, message)| (unsafe { rooted(context, call) }, message))
        .collect()
}

/// Ends the tracked moves in progress before the default error handler runs, which may
/// evaluate `options(error =)` (`moves::handling_error`).
pub fn handling_error(_context: &mut Cx<'_>) -> R<()> {
    // SAFETY: ending a move runs R code, which `&mut Cx` permits.
    unsafe { crate::moves::handling_error() }
}

/// Tells an attached debugger about an error no handler took, before the program unwinds
/// (`debugger::uncaught_error`). `text` is the error as R prints it.
pub fn uncaught_error(_context: &mut Cx<'_>, text: &str) -> R<()> {
    // SAFETY: the debugger may evaluate R code while it holds the program, which `&mut Cx`
    // permits.
    unsafe { crate::debugger::uncaught_error(text) }
}

/// The value of the last expression of `text`, parsed and evaluated in `environment`
/// (`session::eval_text`).
pub fn eval_text<'s>(
    context: &mut Cx<'s>,
    text: &str,
    environment: Local<'_, Environment>,
) -> R<Local<'s>> {
    // SAFETY: the environment is rooted, evaluation runs R code, which `&mut Cx` permits, and
    // the result is rooted before anything allocates.
    unsafe {
        let value = crate::session::eval_text(text, environment.raw())?;
        Ok(rooted(context, value))
    }
}

/// Adds the `session::stable_hash` of `value` to `hash`.
pub fn stable_hash(_context: &mut Cx<'_>, value: Local<'_>, hash: &mut u64) {
    // SAFETY: the value is rooted, and hashing reads it, expanding an ALTREP vector at most,
    // which `&mut Cx` permits.
    unsafe { crate::session::stable_hash(value.raw(), hash) }
}

/// Replaces the body of `function`, which every reference to the closure shares.
pub fn set_closure_body(_context: &mut Cx<'_>, function: Local<'_, Closure>, body: Local<'_>) {
    // SAFETY: both are rooted, and the store runs the write barrier, a change to the heap that
    // `&mut Cx` permits.
    unsafe { crate::heap().set_cdr(function.raw(), body.raw()) }
}

/// The closure the frame at `index` runs, `None` when it runs no closure.
#[inline]
pub fn running_closure<'c>(context: &'c Cx<'_>, index: usize) -> Option<Gc<'c, Closure>> {
    live_frame(context, index)
        .fields()
        .function
        .get(context)
        .downcast::<Closure>()
}

/// `function` called for `call`, whose arguments are untagged expressions that evaluated to
/// `values` in `environment` (`eval::call_with_values`): a closure receives forced promises of
/// the expressions, and a builtin the values.
pub fn call_with_values<'s>(
    context: &mut Cx<'s>,
    call: Local<'_, Language>,
    function: Local<'_>,
    values: &[Local<'_>],
    environment: Local<'_, Environment>,
) -> R<Local<'s>> {
    let values: SmallVec<[Sexp; 4]> = values.iter().map(|value| value.raw()).collect();
    // SAFETY: the call, the function, the values and the environment are rooted, the call runs
    // R code, which `&mut Cx` permits, and the result is rooted before anything allocates.
    unsafe {
        let value =
            crate::eval::call_with_values(call.raw(), function.raw(), &values, environment.raw())?;
        Ok(rooted(context, value))
    }
}

/// The expressions of `text` as an expression vector (`lower::parse_text`).
pub fn parse_text<'s>(context: &mut Cx<'s>, text: &str, source_name: &str) -> R<Local<'s>> {
    // SAFETY: parsing allocates, which `&mut Cx` permits, and the result is rooted before
    // anything else allocates.
    unsafe {
        let expressions = crate::lower::parse_text(text, source_name)?;
        Ok(rooted(context, expressions))
    }
}

/// How many references to `value` the heap counts.
#[inline]
pub fn reference_count<T: Kind>(value: impl Pointer<T>) -> u16 {
    // SAFETY: the handle is a live object, and the count is a field of its header.
    unsafe { value.raw().refcount() }
}

/// Stores `value` in the one-element integer vector `counter` where it is, when its reference
/// count is `references`, the count it had once bound as a loop's index variable; whether it
/// stored. A loop that rebinds the variable to each index this way allocates once, as `lapply`
/// and `for` do.
#[inline]
pub fn advance_counter(
    _context: &mut Cx<'_>,
    counter: Local<'_, Integer>,
    references: u16,
    value: i32,
) -> bool {
    if counter.len() != 1 || reference_count(counter) != references {
        return false;
    }
    // SAFETY: the vector is rooted and standard, with one element. Its reference count is the
    // one it had when the loop bound it, so only that binding refers to it, and this store is
    // the loop's update of that variable.
    unsafe { counter.raw().slice_mut::<i32>()[0] = value };
    true
}

/// `formatC()`'s strings for the integer or double `vector` as `mode`
/// (`format::format_c_vector`).
pub fn format_c_vector<'s>(
    context: &mut Cx<'s>,
    vector: Local<'_>,
    mode: &str,
    width: i32,
    digits: i32,
    format: &str,
    flag: &str,
) -> R<Fresh<'s, Str>> {
    // SAFETY: the vector is rooted, formatting allocates, which `&mut Cx` permits, and the
    // result is a new standard character vector that only this handle reaches, rooted before
    // anything else allocates.
    unsafe {
        let result =
            crate::format::format_c_vector(vector.raw(), mode, width, digits, format, flag)?;
        Ok(Fresh::adopt(rooted(context, result).raw()))
    }
}

/// GNU R's `mayCallBrowser`: whether `expression` calls `browser`, outside the functions it
/// defines, with `enclosure` deciding whether `function` is base's.
pub fn may_call_browser(
    _context: &Cx<'_>,
    expression: impl Pointer<Value>,
    enclosure: impl Pointer<Environment>,
) -> bool {
    // SAFETY: both are live, and the walk only reads the expression and the bindings of the
    // enclosure's top-level environment, allocating nothing.
    unsafe { bytecode::may_call_browser(expression.raw(), enclosure.raw()) }
}

/// A new closure over `formals`, `body` and `environment` whose body is compiled at once, as
/// `cmpfun` makes it.
pub fn close_compiled<'s>(
    context: &mut Cx<'s>,
    formals: Local<'_>,
    body: Local<'_>,
    environment: Local<'_, Environment>,
) -> R<Owned<'s>> {
    // SAFETY: the parts are rooted while the closure allocates and its body compiles, which
    // `&mut Cx` permits. The closure is new, so only this handle reaches it, and it is rooted
    // before anything else allocates.
    unsafe {
        let closure = bytecode::close_compiled(formals.raw(), body.raw(), environment.raw())?;
        Ok(Owned::assume(rooted(context, closure)))
    }
}

/// Whether `options()` sets the option `name` to `value` with no condition and no other effect
/// than storing the value.
pub fn option_sets_quietly(
    _context: &mut Cx<'_>,
    name: Local<'_, Chars>,
    value: Local<'_>,
) -> bool {
    // SAFETY: both are rooted, so the text borrowed from the name lives through the call, and
    // validating the value may allocate, which `&mut Cx` permits.
    unsafe { crate::envir::option_sets_quietly(&values::char_str(name.raw()), value.raw()) }
}

/// Pushes the slot frame of `call`, a call of `function` made from the frame at `caller` with
/// `arguments`, without running the function's body, then runs `body` with the frame's position
/// on the frame stack and leaves the frame with `body`'s result, as the call would return it.
/// The `tryCatch` fast path builds GNU R's chain of frames this way.
#[inline]
pub fn in_slot_frame<'s>(
    context: &mut Cx<'s>,
    call: Local<'s>,
    function: Local<'s, Closure>,
    caller: usize,
    arguments: [Local<'s>; 4],
    body: impl for<'inner> FnOnce(&mut Cx<'inner>, Enclosing<'s, 'inner>, usize) -> R<Local<'inner>>,
) -> R<Local<'s>> {
    // The frame releases what the body roots as it is left, so a brand is enough.
    context.branded(|context, enclosing| {
        let args = arguments.map(|value| Arg {
            tag: values::nil(),
            value: value.raw(),
        });
        // SAFETY: the call, the closure and the arguments are rooted in the enclosing scope,
        // which outlives the frame, and the frame at `caller` is live. Binding the slots and
        // pushing the frame allocate, which `&mut Cx` permits.
        let depth = unsafe {
            let Some(frame) = crate::eval::bind_slots(call.raw(), function.raw(), &args)? else {
                return Err(error("internal error: a frame of tryCatch got no slots"));
            };
            let (header, missing, promised) = frame.parts();
            let state = crate::interp();
            let sys_parent = state.frames[caller].env.raw();
            if sys_parent == values::nil() {
                state.slot_owner = caller as u32;
            }
            let entered = crate::eval::enter(
                call.raw(),
                function.raw(),
                sys_parent,
                &args,
                &[],
                header,
                missing,
                promised,
                crate::eval::Entering::Start,
            )?;
            if entered.header == crate::NO_SLOTS {
                return Err(error("internal error: a frame of tryCatch ran its body"));
            }
            entered.depth as usize
        };
        let result = body(context, enclosing, depth - 1);
        // SAFETY: the frame at `depth` is the one pushed above, which `body` left in place.
        // Leaving it releases the handles rooted since it was pushed, which no handle of the
        // brand outlives, and roots the value it returns or the unwind in this scope.
        unsafe {
            let value = crate::eval::leave(depth, result.map(Local::raw))?;
            Ok(Local::adopt(value))
        }
    })
}

/// The variable and the closure of the `name <- function(formals, body, srcref)` statement at
/// `position` of `statements`, as the body of the closure running in the frame at `index`
/// makes the closure there: it shares the compiled code the outer closure holds for the
/// `function` expression (`bytecode::inner_closure`), or `code` when the caller found that code
/// with [`shared_slot_code`].
#[inline]
pub fn inner_closure<'s>(
    context: &mut Cx<'s>,
    index: usize,
    statements: Local<'_>,
    position: usize,
    code: Option<Local<'_>>,
) -> R<(Local<'s, Symbol>, Local<'s, Closure>)> {
    let mut statement = statements.read(context);
    for _ in 0..position {
        statement = cell_fields(statement).map_or(null().read(context), |(_, _, rest)| rest);
    }
    let parts = cell_fields(statement)
        .and_then(|(statement, _, _)| cell_fields(statement))
        .and_then(|(_, _, rest)| cell_fields(rest))
        .and_then(|(name, _, rest)| Some((name.downcast::<Symbol>()?, cell_fields(rest)?.0)));
    let Some((name, definition)) = parts else {
        return Err(error(
            "internal error: a fast path's closure assigns no name",
        ));
    };
    let name = interned_symbol(name);
    let definition = definition.raw();
    // SAFETY: `definition` is part of the rooted `statements`, the code is rooted, the frame at
    // `index` is live, and making the closure allocates, which `&mut Cx` permits. The closure
    // is rooted at once.
    let closure = unsafe {
        let rest = definition.cdr();
        let srcref = match rest.cdr().cdr() {
            tail if tail.kind() == SexpType::Pairlist => tail.car(),
            _ => values::nil(),
        };
        let closure = match code {
            Some(code) => {
                let frame = &crate::interp().frames[index];
                if frame.env.raw() == values::nil() && frame.slots != crate::NO_SLOTS {
                    crate::eval::slot_closure(frame.slots as usize, rest.car(), code.raw(), srcref)?
                } else {
                    crate::eval::make_closure(rest.car(), code.raw(), srcref, frame.env.raw())?
                }
            }
            None => bytecode::inner_closure(index, rest.car(), rest.cdr().car(), srcref)?,
        };
        rooted(context, closure)
    };
    let closure = closure
        .downcast::<Closure>()
        .ok_or_else(|| error("internal error: a function expression made no closure"))?;
    Ok((name, closure))
}

/// The compiled code that the compiled code `outer` holds for the `function` expression with
/// `body`, when it keeps its variables in slots.
pub fn shared_slot_code<'a>(_context: &'a Cx<'_>, outer: Gc<'a>, body: Gc<'_>) -> Option<Gc<'a>> {
    // SAFETY: both are live while the context is borrowed, the search only reads them, and
    // the code it finds is one of `outer`'s constants.
    unsafe { bytecode::shared_slot_code(outer.raw(), body.raw()).map(|code| Gc::adopt(code)) }
}

/// Writes `text` to `stderr()`, as `cat(text, file = stderr())` does.
pub fn write_stderr(context: &mut Cx<'_>, text: &[u8]) -> R<()> {
    // SAFETY: the connection object allocates, which `&mut Cx` permits, and it is rooted
    // before the write, which may allocate too.
    unsafe {
        let file = rooted(context, connections::stderr_connection()?);
        connections::cat_pieces(file.raw(), text, &[])
    }
}
