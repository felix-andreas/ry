//! S3 dispatch: `UseMethod`, `NextMethod`, the internal generics (`length`, `[`, ...), and the
//! group generics `Ops`, `Math`, `Summary` and `Complex`. Also the class queries the dispatch
//! reads (`class`, `oldClass`, `inherits`), and the hook `standardGeneric` calls once the methods
//! package installs S4 dispatch.

use {
    crate::{
        Frame,
        annotations::Entry,
        attribute_access::names_factor,
        builtins::{
            Arg, BuiltinDef, Call, Generic, Kind, Visibility, builtin, internal,
            match_builtin_args, present, special,
        },
        eval::{self, Args, apply_closure, call_builtin, forced_promise, value_of},
        handles::{
            self, Cx, Environment, Gc, Held, Integer, Language, Local, Pairlist, Pointer, Promise,
            Str, Symbol, Tagged, Value, attribute_copy, attributes_unshared, dense, get_attribute,
            is_s4, null, safe, set_class, symbol, text_vector, unreferenced,
        },
        interp,
        unwind::{R, Unwind, error, error_in},
        values::{
            self, char_str, get_attr, length, missing_arg, nil, symbol_name, symbols, unbound,
        },
    },
    heap::{
        activity::{self, Activity, Counter},
        object::{Sexp, SexpType, gp},
    },
    rustc_hash::FxHashMap,
    smallvec::SmallVec,
    thin_vec::ThinVec,
};

pub const BUILTINS: &[BuiltinDef] = &[
    special("UseMethod", -1, do_usemethod).keep_visibility(),
    internal("NextMethod", -1, do_nextmethod).keep_visibility(),
    builtin("oldClass<-", 2, safe!(do_set_old_class)),
    builtin("class<-", 2, safe!(do_set_class)),
    builtin("unclass", 1, safe!(do_unclass)),
    builtin(".class2", 1, safe!(do_class2)),
    builtin(".cache_class", 2, safe!(do_cache_class)),
    builtin(".isMethodsDispatchOn", -1, safe!(do_is_methods_dispatch_on)),
    builtin("isS4", 1, safe!(do_is_s4)),
    internal("setS4Object", 3, safe!(do_set_s4_object)),
    internal("standardGeneric", -1, do_standard_generic),
];

/// The class vector `class()` reports.
pub fn class_of<'s>(context: &mut Cx<'s>, object: Local<'s>) -> R<Local<'s>> {
    context.root_answer(|context| class_read(context, object))
}

/// [`class_of`] as a value that borrows the context, for a caller that hands it on before the
/// next safepoint: the class attribute, which the object holds, or a new vector rooted in the
/// context's scope.
pub fn class_read<'a, 's>(context: &'a mut Cx<'s>, object: Local<'s>) -> R<Gc<'a>> {
    let answer = context.read_or(
        |context| class_attribute(context, object),
        |context| {
            let classes: &[&str] = match shape(context, object) {
                2 => &["matrix", "array"],
                1 => &["array"],
                _ => &[basic_class(object.read(context), false)],
            };
            let classes = text_vector(context, classes)?;
            Ok::<_, Unwind>(Some(classes.value().read(context)))
        },
    )?;
    answer.ok_or_else(|| error("internal error: an object has no class"))
}

/// The class `UseMethod` dispatches on: for an S4 object, its class and every class it
/// extends; otherwise the class attribute, or the implicit class, which adds `matrix`/`array`,
/// and for numbers both the type and `numeric`. The answer is the object's attribute or a
/// vector the interpreter's caches hold, except for the implicit class of a call, a record or
/// an `I64` vector, which is new and rooted in the context's scope.
pub fn implicit_class<'a, 's>(context: &'a mut Cx<'s>, object: Local<'s>) -> R<Gc<'a>> {
    let answer = context.read_or(
        |context| class_attribute(context, object).filter(|_| !is_s4(object)),
        |context| {
            // The read above answers for any class attribute but an S4 object's.
            if is_s4(object)
                && let Some(class) = class_attribute(context, object)
            {
                let class = context.root(class);
                return s4_extends(context, class).map(Some);
            }
            let shape = shape(context, object);
            let kind = object.r_type();
            // A call's class depends on its head (`if`, `for`, `=`, ...), a record's on its
            // kind and an `I64` vector's on whether it is a list, so only their type does not
            // determine it. Nor does an `OBJSXP`'s, which may be an S4 object or not.
            let cacheable = !matches!(
                kind,
                SexpType::Language | SexpType::Record | SexpType::I64 | SexpType::Object
            );
            if cacheable
                && let Some(&classes) = interp().globals.implicit_classes.get(&(shape, kind))
            {
                // SAFETY: the interpreter's globals keep the vector, and only a safepoint can
                // remove it, which the borrow of the context rules out.
                return Ok(Some(unsafe { Gc::adopt(classes) }));
            }
            let mut classes: SmallVec<[&str; 4]> = SmallVec::new();
            if shape == 2 {
                classes.push("matrix");
            }
            if shape > 0 {
                classes.push("array");
            }
            match kind {
                SexpType::Integer => classes.extend(["integer", "numeric"]),
                SexpType::Real => classes.extend(["double", "numeric"]),
                _ => classes.push(basic_class(object.read(context), true)),
            }
            let classes = text_vector(context, &classes)?;
            if cacheable {
                // Shared by every dispatch from now on, so a caller that modifies it must copy
                // it.
                handles::mark_shared(classes.value());
                interp()
                    .globals
                    .implicit_classes
                    .insert((shape, kind), classes.raw());
            }
            Ok(Some(classes.value().read(context)))
        },
    )?;
    answer.ok_or_else(|| error("internal error: an object has no class"))
}

/// [`implicit_class`] for a raw caller.
///
/// # Safety
///
/// The caller is on the interpreter's thread, holds no reference into the heap and keeps
/// `object` alive until this returns. The result is the object's class attribute, a vector
/// the implicit-class cache holds (whose entries nothing replaces), or a new vector rooted in
/// the caller's scope.
pub unsafe fn implicit_class_raw(object: Sexp) -> R<Sexp> {
    // SAFETY: the caller's contract. A scope of its own would mark, release and root the answer
    // again on every dispatch; an S4 class vector comes rooted from `s4_extends`, because
    // `.cache_class` can replace the cache's entry.
    unsafe {
        handles::held_in_caller_scope(object, |context, object| {
            Ok(implicit_class(context, object)?.raw())
        })
    }
}

/// `.class2(x)`.
fn do_class2<'s>(context: &mut Cx<'s>, arguments: &handles::Args<'_, 's>) -> R<Local<'s>> {
    let object = arguments.value(0);
    context.root_answer(|context| implicit_class(context, object))
}

/// The class attribute of `object`, unless it is absent or empty.
fn class_attribute<'r, 's: 'r>(context: &'r Cx<'_>, object: Local<'s>) -> Option<Gc<'r>> {
    // A class attribute counts only with the object bit, as `inherits` reads it, so the two
    // agree on a value native code gave a class without setting the bit.
    if !handles::is_object(object) {
        return None;
    }
    let class = get_attribute(context, object, symbol(|symbols| symbols.class));
    let empty = match class.standard::<Str>() {
        Some(class) => class.is_empty(),
        None => class.r_type() == SexpType::Nil,
    };
    (!empty).then_some(class)
}

/// The first name of the implicit class [`class_of`] gives `object`, or `None` when the object
/// has a class attribute.
#[inline]
pub fn implicit_class_name(context: &mut Cx<'_>, object: Local<'_>) -> Option<&'static str> {
    if class_attribute(context, object).is_some() {
        return None;
    }
    Some(match shape(context, object) {
        2 => "matrix",
        1 => "array",
        _ => basic_class(object.read(context), false),
    })
}

/// 2 for a matrix, 1 for another array and 0 for an object without dims.
fn shape(context: &mut Cx<'_>, object: Local<'_>) -> u8 {
    let dim = get_attribute(context, object, symbol(|symbols| symbols.dim));
    let matrix = match dim.standard::<Integer>() {
        _ if dim.r_type() == SexpType::Nil => return 0,
        Some(dim) => dim.len() == 2,
        // An ALTREP `dim`, such as the compact sequence `dim(x) <- 2:3` stores, answers its
        // length through its class.
        None => {
            let dim = context.root(dim);
            handles::length(context, dim) == 2
        }
    };
    if matrix { 2 } else { 1 }
}

/// An S4 class's S3 class vector, from the methods package's `.extendsForS3`, cached by class
/// name as GNU R does. Without the methods package the class attribute stands alone.
fn s4_extends<'a, 's>(context: &'a mut Cx<'s>, class: Local<'s>) -> R<Gc<'a>> {
    let Some(names) = class.standard::<Str>().filter(|names| !names.is_empty()) else {
        return Ok(class.read(context));
    };
    if let Some(&extends) = interp()
        .globals
        .s4_extends
        .get(names.get(context, 0).bytes())
    {
        // SAFETY: the interpreter's globals keep the vector, and nothing replaces it before
        // the root. A `.cache_class` call can replace it once R code runs, so a caller that
        // holds the answer across a lookup needs the root.
        let extends = context.root(unsafe { Gc::<Value>::adopt(extends) });
        return Ok(extends.read(context));
    }
    let name: Box<[u8]> = names.get(context, 0).bytes().into();
    let Some(function) = extends_for_s3(context)? else {
        return Ok(class.read(context));
    };
    let extends = handles::call_value(context, function, &[class])?;
    interp().globals.s4_extends.insert(name, extends.raw());
    Ok(extends.read(context))
}

/// For an S4 object, its class and every class it extends, as `is()` lists them.
pub fn s4_classes<'s>(context: &mut Cx<'s>, object: Local<'s>) -> R<Local<'s>> {
    let class = get_attribute(context, object, symbol(|symbols| symbols.class));
    if class.r_type() != SexpType::Nil {
        let class = context.root(class);
        if let Some(function) = extends_for_s3(context)? {
            return handles::call_value(context, function, &[class]);
        }
    }
    context.root_answer(|context| implicit_class(context, object))
}

/// The methods package's `.extendsForS3`, when the package is loaded and defines it.
fn extends_for_s3<'s>(context: &mut Cx<'s>) -> R<Option<Local<'s>>> {
    let namespace = interp().globals.methods_namespace;
    if namespace == nil() {
        return Ok(None);
    }
    // SAFETY: the interpreter's globals keep the methods namespace.
    let namespace = unsafe { Local::adopt(namespace) };
    let name = handles::install_bytes(context, b".extendsForS3")?;
    let function = handles::frame_symbol_value(context, namespace, name)?;
    Ok(function.filter(|function| {
        matches!(
            function.r_type(),
            SexpType::Closure | SexpType::Builtin | SexpType::Special
        )
    }))
}

/// `.cache_class(class, extends)`: records the S3 class vector of an S4 class, or with
/// `extends = NULL` forgets it.
fn do_cache_class<'s>(context: &mut Cx<'s>, arguments: &handles::Args<'_, 's>) -> R<Local<'s>> {
    let extends = arguments.value(1);
    let name: Box<[u8]> = match arguments.value(0).standard::<Str>() {
        Some(class) if !class.is_empty() => class.get(context, 0).bytes().into(),
        _ => return Err(arguments.error("invalid class argument to internal .class_cache")),
    };
    if extends.r_type() == SexpType::Nil {
        interp().globals.s4_extends.remove(&name);
    } else {
        interp().globals.s4_extends.insert(name, extends.raw());
    }
    Ok(extends)
}

/// The class of an object with no class attribute and no dims: its type's, with `"double"`
/// for a double vector when `for_dispatch` and `"numeric"` otherwise.
pub(crate) fn basic_class(object: Gc<'_>, for_dispatch: bool) -> &'static str {
    match object.r_type() {
        SexpType::Closure | SexpType::Special | SexpType::Builtin => "function",
        SexpType::Integer => "integer",
        SexpType::Real if for_dispatch => "double",
        SexpType::Real => "numeric",
        SexpType::Symbol => "name",
        SexpType::Language => {
            let head = object
                .downcast::<Language>()
                .and_then(|call| call.head().downcast::<Symbol>());
            match head.map(|head| head.name().bytes()) {
                Some(b"if") => "if",
                Some(b"while") => "while",
                Some(b"for") => "for",
                Some(b"=") => "=",
                Some(b"<-") => "<-",
                Some(b"(") => "(",
                Some(b"{") => "{",
                _ => "call",
            }
        }
        // SAFETY: the object is a live record.
        SexpType::Record => unsafe { crate::records::native_kind(object.raw()) }.class_name(),
        // A `List<I64>` keeps the class an R list of boxed numbers had.
        SexpType::I64 if handles::is_array(object) => "list",
        SexpType::I64 => "ry_number",
        SexpType::Object => crate::handles::type_name(object),
        kind => kind.name(),
    }
}

// Method lookup.

/// `topenv`: the nearest enclosing global environment, base environment, namespace or package
/// environment, or the global environment when the walk ends without one, at the empty
/// environment or at the namespace registry's `NULL` enclosure.
pub unsafe fn top_env(mut env: Sexp) -> Sexp {
    while env != values::empty_env() && env != values::nil() {
        if is_top_env(env) {
            return env;
        }
        env = env.enclosure();
    }
    values::global_env()
}

unsafe fn is_top_env(env: Sexp) -> bool {
    if env == values::global_env() || env == values::base_env() || env == values::base_namespace() {
        return true;
    }
    // Most environments asked about are function frames, which have no attributes, so the
    // package test goes last among the cheap ones.
    crate::heap()
        .frame_cell(env, symbols().dot_package_name)
        .is_some()
        || crate::envir::is_namespace(env)
        || (env.attrib() != nil() && crate::envir::is_package_env(env))
}

/// What S3 dispatch keeps between calls: the method name each generic and class make, and the
/// table of method rows that lookups by name read and write.
///
/// A row belongs to one symbol, which names it ([`heap::Heap::method_row`]), so a lookup reaches
/// its row without hashing. The row holds the symbol's name as a shared one-string vector, which
/// is `.Generic` or `.Group` when the symbol names a generic and `.Method` when it names a
/// method, and the binding the last lookup of the name found from a top environment onward. That
/// binding is the answer again while
///
/// - the lookup starts from the same top environment and reads the same methods table, which the
///   lookup compares, because the frames below the top environment and the table binding are
///   read afresh on every dispatch;
/// - the name's lookup stamp is unchanged, which says no binding of the name appeared or
///   disappeared outside a function frame and no enclosure changed: this covers a method defined,
///   removed, masked in the global environment or registered with `registerS3method`, and a
///   package attached or detached; and
/// - the binding still holds a function, which a hit reads afresh, because assigning a new value
///   to an existing binding moves no stamp.
///
/// A lookup that passed a function frame, an active binding, or a binding of the name to
/// something other than a function stores nothing, because a change there moves no stamp.
///
/// The table keeps no method, environment or binding alive: what a removed method or an unloaded
/// namespace held is garbage at the next collection. A collection that finds such an object dead
/// drops the answer that names it before the address can be reused ([`clear_dead_methods`]). The
/// names a row holds are its own. A minor collection looks only at the rows written since the
/// last collection ([`MethodCache::written`]).
#[derive(Default)]
pub struct MethodCache {
    /// The method name symbol `prefix.class` by the symbol `prefix` and the interned string
    /// `class`. Building and interning the name was a third of a dispatch. Symbols are never
    /// freed and the table keeps its strings alive, so it needs no invalidation.
    names: FxHashMap<(Sexp, Sexp), Sexp>,
    rows: Vec<MethodRow>,
    /// The dispatches [`slot_dispatch`] answers from, by [`DispatchKey::slot`].
    dispatches: Vec<Option<Box<DispatchRow>>>,
    pub s4: crate::methods::S4Cache,
    /// The `.Group` of a method frame without a group: `""`, shared and not mutable.
    blank_group: Option<Sexp>,
    /// What was stored since the last collection. An older row's objects were marked by that
    /// collection and stay marked through a minor one, so a minor collection marks and checks
    /// what this log names instead of walking every row. The log names keys rather than objects so
    /// that an entry replaced before the collection keeps nothing alive: in a run of only minor
    /// collections, whatever one marks is promoted and never freed.
    written: Vec<Written>,
    /// Whether the collection walks every row: a deeper one, or one after
    /// [`MethodCache::written`] passed [`WRITTEN_LIMIT`] and was dropped.
    walk_all: bool,
}

/// Stores logged between two collections before the log gives up and the next collection walks
/// every row instead.
const WRITTEN_LIMIT: usize = 1 << 16;

/// What was stored into a method cache.
#[derive(Clone, Copy)]
pub(crate) enum Written {
    Row(u32),
    Name((Sexp, Sexp)),
    Dispatch(u32),
    S4Site(Sexp),
}

impl MethodCache {
    pub(crate) fn note_written(&mut self, key: Written) {
        if self.walk_all {
            return;
        }
        self.written.push(key);
        if self.written.len() > WRITTEN_LIMIT {
            self.written = Vec::new();
            self.walk_all = true;
        }
    }
}

/// One method row. A lookup reads every field but `string` and `default`, so the row is one
/// record rather than a column per field: a lookup touches one cache line and checks one bound.
#[derive(Clone, Copy)]
struct MethodRow {
    /// The symbol that owns the row, which a lookup checks so that a row number left on a
    /// symbol by another session's table can only miss.
    symbol: Sexp,
    /// The symbol's name as a one-string character vector, not mutable.
    string: Sexp,
    /// The symbol `name.default` when the symbol names a generic whose default method was looked
    /// up, otherwise `NULL`. Symbols are never freed, so it needs no marking.
    default: Sexp,
    /// The top environment the last stored lookup started from, the empty environment when it
    /// skipped the global frame, or `NULL` before any lookup was stored.
    top: Sexp,
    /// The methods table that lookup searched, or `NULL` for none.
    table: Sexp,
    /// The name's lookup stamp when that lookup ran.
    stamp: u64,
    /// The binding that lookup found, or `NULL` for none.
    cell: Sexp,
}

pub unsafe fn trace_method_cache(cache: &mut MethodCache, marker: &mut heap::Marker<'_>) {
    if marker.is_minor() && !cache.walk_all {
        if let Some(blank) = cache.blank_group {
            marker.mark(blank);
        }
        for &key in &cache.written {
            match key {
                Written::Row(row) => {
                    if let Some(row) = cache.rows.get(row as usize) {
                        marker.mark(row.string);
                    }
                }
                Written::Name(key) => {
                    if cache.names.contains_key(&key) {
                        marker.mark(key.1);
                    }
                }
                Written::Dispatch(slot) => {
                    if let Some(Some(row)) = cache.dispatches.get(slot as usize) {
                        for object in row.owned() {
                            marker.mark(object);
                        }
                    }
                }
                Written::S4Site(generic) => {
                    crate::methods::trace_s4_site(&cache.s4, generic, marker)
                }
            }
        }
    } else {
        trace_every_entry(cache, marker);
        cache.walk_all |= marker.is_collecting();
    }
}

/// Drops every answer that names an object the collection found dead, and starts a new log.
pub fn clear_dead_methods(cache: &mut MethodCache, is_live: impl Fn(Sexp) -> bool) {
    let clear_row = |row: &mut MethodRow| {
        if [row.top, row.table, row.cell]
            .iter()
            .any(|&object| !is_live(object))
        {
            (row.top, row.table, row.cell) = (nil(), nil(), nil());
        }
    };
    let clear_dispatch = |dispatch: &mut Option<Box<DispatchRow>>| {
        dispatch.take_if(|row| !row.found_objects().into_iter().all(&is_live));
    };
    if cache.walk_all {
        cache.rows.iter_mut().for_each(clear_row);
        cache.dispatches.iter_mut().for_each(clear_dispatch);
    } else {
        for key in &cache.written {
            match key {
                Written::Row(row) => cache
                    .rows
                    .get_mut(*row as usize)
                    .into_iter()
                    .for_each(clear_row),
                Written::Dispatch(slot) => cache
                    .dispatches
                    .get_mut(*slot as usize)
                    .into_iter()
                    .for_each(clear_dispatch),
                Written::Name(_) | Written::S4Site(_) => {}
            }
        }
    }
    cache.written.clear();
    cache.walk_all = false;
}

unsafe fn trace_every_entry(cache: &MethodCache, marker: &mut heap::Marker<'_>) {
    crate::methods::trace_s4_cache(&cache.s4, marker);
    if let Some(blank) = cache.blank_group {
        marker.mark(blank);
    }
    for &(_, class) in cache.names.keys() {
        marker.mark(class);
    }
    for row in &cache.rows {
        marker.mark(row.string);
    }
    for object in cache
        .dispatches
        .iter()
        .flatten()
        .flat_map(|row| row.owned())
    {
        marker.mark(object);
    }
}

/// The row of `symbol`, made when it has none.
unsafe fn method_row(symbol: Sexp) -> R<usize> {
    let heap = crate::heap();
    if let Some(row) = heap.method_row(symbol)
        && interp()
            .method_cache
            .rows
            .get(row as usize)
            .is_some_and(|row| row.symbol == symbol)
    {
        return Ok(row as usize);
    }
    let string = values::scalar_string_charsxp(symbol.car())?;
    string.mark_not_mutable();
    let cache = &mut interp().method_cache;
    let row = cache.rows.len();
    cache.rows.push(MethodRow {
        symbol,
        string,
        default: nil(),
        top: nil(),
        table: nil(),
        stamp: 0,
        cell: nil(),
    });
    heap.set_method_row(symbol, row as u32);
    cache.note_written(Written::Row(row as u32));
    Ok(row)
}

/// `symbol`'s name as a shared one-string character vector.
unsafe fn name_string(symbol: Sexp) -> R<Sexp> {
    let row = method_row(symbol)?;
    Ok(interp().method_cache.rows[row].string)
}

/// The symbol `generic.default`, kept in the generic's row so that the fallback every dispatch
/// without a class method tries costs no name lookup.
unsafe fn default_name(generic: Sexp) -> R<Sexp> {
    let row = method_row(generic)?;
    let default = interp().method_cache.rows[row].default;
    if default != nil() {
        return Ok(default);
    }
    let default = method_name(generic, symbols().default.car())?;
    interp().method_cache.rows[row].default = default;
    Ok(default)
}

/// The S3 method for `classes` of the generic `generic` (or of its group `group`, when that is
/// not `NULL`), as dispatch from `call_env` finds it: for each class in turn the generic's
/// method, then the group's, and with `with_default` finally `generic.default`.
unsafe fn resolve_s3(
    generic: Sexp,
    group: Sexp,
    with_default: bool,
    classes: Sexp,
    call_env: Sexp,
    def_env: Sexp,
) -> R<Option<S3Method>> {
    let mut scope = method_scope(call_env, def_env)?;
    let count = length(classes);
    let mut found = None;
    'classes: for index in 0..count {
        let class = classes.element(index);
        for prefix in [generic, group] {
            if prefix == nil() {
                continue;
            }
            let name = method_name(prefix, class)?;
            if let Some(function) = lookup_in_scope(name, &mut scope)? {
                // base's `sort.list` is a function, not the `sort` method for class "list",
                // and GNU R's dispatch passes over it.
                if function.kind() == SexpType::Closure
                    && function.tag() == values::base_namespace()
                    && name.car().bytes() == b"sort.list"
                {
                    continue;
                }
                found = Some((function, name, index));
                break 'classes;
            }
        }
    }
    if found.is_none() && with_default {
        let name = default_name(generic)?;
        if let Some(function) = lookup_in_scope(name, &mut scope)? {
            found = Some((function, name, count));
        }
    }
    let Some((function, name, index)) = found else {
        return Ok(None);
    };
    // The strings live in their symbols' rows, so the one allocation that is not kept anywhere
    // comes last. As in GNU R, `.Class` is the class vector itself when the first class has the
    // method (a method that modifies it copies it first), `NULL` for the default method, and
    // otherwise the remaining classes, which carry the whole vector as their `previous`
    // attribute unless a group generic dispatched.
    let generic = name_string(generic)?;
    let group_name = if group == nil() {
        blank_group()?
    } else {
        name_string(group)?
    };
    let method = name_string(name)?;
    let classes = if index == 0 {
        classes.mark_not_mutable();
        classes
    } else if index >= length(classes) {
        nil()
    } else {
        let suffix = class_suffix(classes, index)?;
        if group == nil() {
            values::set_attr(suffix, symbols().previous, classes)?;
        }
        suffix
    };
    let strings = MethodStrings {
        name,
        generic,
        group: group_name,
        classes,
        method,
    };
    Ok(Some(S3Method { function, strings }))
}

/// The `.Group` of a method that no group generic dispatched to: `""`.
unsafe fn blank_group() -> R<Sexp> {
    if let Some(blank) = interp().method_cache.blank_group {
        return Ok(blank);
    }
    let blank = values::scalar_string_charsxp(values::blank_string())?;
    blank.mark_not_mutable();
    interp().method_cache.blank_group = Some(blank);
    Ok(blank)
}

/// The method an S3 lookup found, with the values of the dispatch variables that depend on the
/// lookup.
#[derive(Clone, Copy)]
struct S3Method {
    function: Sexp,
    strings: MethodStrings,
}

#[derive(Clone, Copy)]
struct MethodStrings {
    /// The method's name, a symbol.
    name: Sexp,
    /// `.Generic`, `.Group` (`""` without a group), `.Class` and `.Method`.
    generic: Sexp,
    group: Sexp,
    classes: Sexp,
    method: Sexp,
}

/// Where an S3 method lookup from `call_env` searches: the frames up to the top environment,
/// then the top environment itself when the walk found one, the generic's methods table, and the
/// search path.
///
/// Most names a dispatch tries name no method anywhere, and most of the rest are bound only
/// outside function frames. A name that no attached frame other than the base frames has ever
/// bound (it lacks [`gp::BOUND_ELSEWHERE`]) resolves from an attached `call_env` to its base
/// binding, whatever the frames between, so its lookup reads that binding and, when the table
/// is detached and so marks nothing, the table: it walks no frame. The walk to the top
/// environment is made once, by the first lookup of a name that some frame binds.
struct MethodScope {
    call_env: Sexp,
    /// Whether `call_env` reaches a base frame, which every attached environment does (it
    /// lacks [`gp::DETACHED`]).
    attached: bool,
    table: Option<Sexp>,
    walk: Option<ScopeWalk>,
}

/// The chain from the calling environment to its top environment `top`.
struct ScopeWalk {
    /// The frames below `top`, innermost first.
    frames: SmallVec<[Sexp; 4]>,
    top: Sexp,
    /// Whether `top`'s own frame is searched: not when the chain ended at the empty environment
    /// without a top environment, where GNU R continues at the base environment.
    search_top: bool,
}

unsafe fn method_scope(call_env: Sexp, def_env: Sexp) -> R<MethodScope> {
    // Generics dispatched from builtins are defined in base, the commonest case by far.
    let def_top = if def_env == values::base_namespace() {
        def_env
    } else {
        top_env(def_env)
    };
    let table = match crate::heap().frame_cell(def_top, symbols().dot_s3_methods_table) {
        Some(cell) => {
            let value = eval::cell_value(cell)?;
            // Base is lazy-loaded, so the binding usually holds the forced promise of the table.
            if value.kind() == SexpType::Promise && value.car() != unbound() {
                value.car()
            } else {
                value_of(value)?
            }
        }
        None => nil(),
    };
    Ok(MethodScope {
        call_env,
        attached: !call_env.has_gp(gp::DETACHED),
        table: (table.kind() == SexpType::Environment).then_some(table),
        walk: None,
    })
}

unsafe fn scope_walk(call_env: Sexp) -> Result<ScopeWalk, eval::NullEnvironment> {
    let mut env = call_env;
    let mut frames = SmallVec::new();
    loop {
        if env == values::nil() {
            return Err(eval::NullEnvironment);
        }
        if env == values::empty_env() {
            return Ok(ScopeWalk {
                frames,
                top: values::global_env(),
                search_top: false,
            });
        }
        if is_top_env(env) {
            return Ok(ScopeWalk {
                frames,
                top: env,
                search_top: true,
            });
        }
        frames.push(env);
        env = env.enclosure();
    }
}

/// Looks up the S3 method `name`: from the calling environment to its top environment, then in
/// the generic's namespace's registered-methods table, then along the search path.
pub unsafe fn lookup_method(name: Sexp, call_env: Sexp, def_env: Sexp) -> R<Option<Sexp>> {
    let mut scope = method_scope(call_env, def_env)?;
    lookup_in_scope(name, &mut scope)
}

/// The method `name` in `scope`: its base binding for a name only the base frames bind,
/// otherwise through the name's row for the part from the top environment on.
unsafe fn lookup_in_scope(name: Sexp, scope: &mut MethodScope) -> R<Option<Sexp>> {
    if scope.attached
        && !name.has_gp(gp::BOUND_ELSEWHERE)
        && let Some(found) = base_method(name, scope.table)?
    {
        // An active binding makes a new value on every read, so a second read cannot agree.
        let active = |env: Sexp| {
            crate::heap()
                .frame_cell(env, name)
                .is_some_and(|cell| cell.has_gp(gp::ACTIVE_BINDING))
        };
        if syntax::testing::invariants_enabled()
            && !active(values::base_env())
            && !scope.table.is_some_and(active)
        {
            let walk = scope_walk(scope.call_env)?;
            let walked = walked_method(name, &walk, scope.table)?;
            assert!(
                found == walked,
                "the S3 method `{}` resolves to its base binding, but a walk of the scope finds \
                 another one",
                symbol_name(name)
            );
        }
        return Ok(found);
    }
    let walk = match &mut scope.walk {
        Some(walk) => walk,
        walk => walk.insert(scope_walk(scope.call_env)?),
    };
    for &env in &walk.frames {
        if let Some(function) = function_in_frame(name, env)? {
            return Ok(Some(function));
        }
    }
    let heap = crate::heap();
    let stamp = heap.lookup_stamp(name);
    let top = if walk.search_top {
        walk.top
    } else {
        values::empty_env()
    };
    let table = scope.table.unwrap_or(nil());
    if let Some(row) = heap.method_row(name)
        && let Some(row) = interp().method_cache.rows.get(row as usize)
        && row.symbol == name
        && row.stamp == stamp
        && row.top == top
        && row.table == table
    {
        if row.cell == nil() {
            return Ok(None);
        }
        let value = value_of(eval::cell_value(row.cell)?)?;
        if values::is_function(value) {
            return Ok(Some(value));
        }
    }
    let mut cacheable = true;
    let found = method_cell_from(name, walk.top, walk.search_top, scope.table, &mut cacheable)?;
    // Forcing a lazily loaded binding can run code that defines bindings, and a row stamped
    // before that would claim a validity it never had.
    if cacheable && heap.lookup_stamp(name) == stamp {
        let row = method_row(name)?;
        let cache = &mut interp().method_cache;
        let entry = &mut cache.rows[row];
        entry.top = top;
        entry.table = table;
        entry.stamp = stamp;
        entry.cell = found.map_or(nil(), |(cell, _)| cell);
        cache.note_written(Written::Row(row as u32));
    }
    Ok(found.map(|(_, function)| function))
}

/// The method `name` for a name no attached frame outside the base frames binds: a detached
/// methods table's binding, which marks nothing, else the base binding. `None` when both bind a
/// function, because then the top environment decides: GNU R searches it before the table, so a
/// dispatch from base finds base's binding first.
unsafe fn base_method(name: Sexp, table: Option<Sexp>) -> R<Option<Option<Sexp>>> {
    let mut cacheable = true;
    let in_table = match table {
        Some(table) if table.has_gp(gp::DETACHED) => {
            method_cell_in_frame(name, table, &mut cacheable)?.map(|(_, function)| function)
        }
        _ => None,
    };
    let in_base = match crate::heap().frame_cell(values::base_env(), name) {
        Some(cell) => {
            let value = value_of(eval::cell_value(cell)?)?;
            values::is_function(value).then_some(value)
        }
        None => None,
    };
    Ok(match (in_table, in_base) {
        (Some(_), Some(_)) => None,
        (found, None) | (None, found) => Some(found),
    })
}

/// The method `name` found by walking the whole scope, without the rows: what
/// [`lookup_in_scope`] must agree with.
unsafe fn walked_method(name: Sexp, walk: &ScopeWalk, table: Option<Sexp>) -> R<Option<Sexp>> {
    for &env in &walk.frames {
        if let Some(function) = function_in_frame(name, env)? {
            return Ok(Some(function));
        }
    }
    let mut cacheable = true;
    let found = method_cell_from(name, walk.top, walk.search_top, table, &mut cacheable)?;
    Ok(found.map(|(_, function)| function))
}

/// The part of [`lookup_method`] from the top environment `top` on: the cell binding the method
/// and its function. `top`'s own frame is searched only when `search_top` is set. `cacheable`
/// turns false when the walk saw something whose change would not move the binding epoch: a
/// function frame, an active binding, or a binding of `name` that holds something other than a
/// function, which a later assignment could turn into one.
unsafe fn method_cell_from(
    name: Sexp,
    top: Sexp,
    search_top: bool,
    table: Option<Sexp>,
    cacheable: &mut bool,
) -> R<Option<(Sexp, Sexp)>> {
    if search_top && let Some(found) = method_cell_in_frame(name, top, cacheable)? {
        return Ok(Some(found));
    }
    if let Some(table) = table
        && let Some(found) = method_cell_in_frame(name, table, cacheable)?
    {
        return Ok(Some(found));
    }
    let mut env = if top == values::global_env() {
        values::base_env()
    } else {
        top.enclosure()
    };
    while env != values::empty_env() {
        if let Some(found) = method_cell_in_frame(name, env, cacheable)? {
            return Ok(Some(found));
        }
        if env == values::global_env() {
            env = values::base_env();
            continue;
        }
        env = env.enclosure();
    }
    match crate::standard_library::builtins_env() {
        Some(env) => method_cell_in_frame(name, env, cacheable),
        None => Ok(None),
    }
}

unsafe fn method_cell_in_frame(
    name: Sexp,
    env: Sexp,
    cacheable: &mut bool,
) -> R<Option<(Sexp, Sexp)>> {
    if env.has_gp(gp::FUNCTION_FRAME) {
        *cacheable = false;
    }
    let Some(cell) = crate::heap().frame_cell(env, name) else {
        return Ok(None);
    };
    if cell.has_gp(gp::ACTIVE_BINDING) {
        *cacheable = false;
    }
    let value = value_of(eval::cell_value(cell)?)?;
    if values::is_function(value) {
        return Ok(Some((cell, value)));
    }
    *cacheable = false;
    Ok(None)
}

unsafe fn function_in_frame(name: Sexp, env: Sexp) -> R<Option<Sexp>> {
    let value = eval::find_var_in_frame(name, env)?;
    if value == unbound() {
        return Ok(None);
    }
    let value = value_of(value)?;
    Ok(values::is_function(value).then_some(value))
}

/// The symbol `prefix.class`, for the symbol `prefix` and the class name `class` (a `CHARSXP`).
unsafe fn method_name(prefix: Sexp, class: Sexp) -> R<Sexp> {
    // An interned string is the only one with its text, so it keys the name by identity.
    if class == values::na_string() || class.length() == 0 || !class.has_gp(gp::CACHED) {
        return method_symbol(&symbol_name(prefix), &char_str(class));
    }
    let key = (prefix, class);
    if let Some(&name) = interp().method_cache.names.get(&key) {
        return Ok(name);
    }
    let mut name: SmallVec<[u8; 64]> = SmallVec::new();
    name.extend_from_slice(prefix.car().bytes());
    name.push(b'.');
    name.extend_from_slice(class.bytes());
    let name = values::install_bytes(&name)?;
    let cache = &mut interp().method_cache;
    cache.note_written(Written::Name(key));
    cache.names.insert(key, name);
    Ok(name)
}

unsafe fn method_symbol(generic: &str, class: &str) -> R<Sexp> {
    // Dispatch builds two or three of these names per call, and formatting them was most of the
    // cost of `UseMethod`.
    let mut name: SmallVec<[u8; 64]> = SmallVec::new();
    name.extend_from_slice(generic.as_bytes());
    name.push(b'.');
    name.extend_from_slice(class.as_bytes());
    values::install_bytes(&name)
}

/// The dispatch variables a method frame gets.
type Vars = SmallVec<[(Sexp, Sexp); 6]>;

fn dispatch_vars(strings: &MethodStrings, call_env: Sexp, def_env: Sexp) -> Vars {
    let symbols = symbols();
    Vars::from_buf([
        (symbols.dot_generic, strings.generic),
        (symbols.dot_class, strings.classes),
        (symbols.dot_method, strings.method),
        (symbols.dot_generic_call_env, call_env),
        (symbols.dot_generic_def_env, def_env),
        (symbols.dot_group, strings.group),
    ])
}

/// The classes from `index` on, as `.Class` holds them.
unsafe fn class_suffix(classes: Sexp, index: usize) -> R<Sexp> {
    let count = length(classes);
    let suffix = values::alloc(SexpType::String, count.saturating_sub(index))?;
    for (target, source) in (index..count).enumerate() {
        values::set_elt(suffix, target, classes.element(source));
    }
    Ok(suffix)
}

/// What `usemethod` found: the method and the dispatch variables for its frame.
struct Found {
    method: Sexp,
    method_name: Sexp,
    vars: Vars,
}

impl Found {
    fn of(method: S3Method, call_env: Sexp, def_env: Sexp) -> Found {
        Found {
            method: method.function,
            method_name: method.strings.name,
            vars: dispatch_vars(&method.strings, call_env, def_env),
        }
    }
}

/// The S3 method of the generic named by the symbol `generic` for `object`'s classes, through
/// `call_env`.
unsafe fn find_s3_method(
    generic: Sexp,
    object: Sexp,
    call_env: Sexp,
    def_env: Sexp,
) -> R<Option<Found>> {
    let _activity = activity::enter(Activity::S3Dispatch, 0);
    let classes = implicit_class_raw(object)?;
    let method = resolve_s3(generic, nil(), true, classes, call_env, def_env)?;
    Ok(method.map(|method| Found::of(method, call_env, def_env)))
}

/// A copy of `call` that calls `name` instead.
unsafe fn renamed_call(call: Sexp, name: Sexp) -> R<Sexp> {
    if call.kind() != SexpType::Language {
        return values::call(name, &[]);
    }
    let copy = values::lcons(name, call.cdr())?;
    Ok(copy)
}

// UseMethod.

unsafe fn do_usemethod(call: &Call<'_>) -> R<Sexp> {
    activity::count(Counter::S3Dispatches);
    let dispatching = activity::enter(Activity::S3Dispatch, 0);
    let env = call.env()?;
    if call.is_empty() {
        return Err(call.error("there must be a 'generic' argument"));
    }
    let (generic, object) = if call.args.iter().any(|arg| arg.tag != nil()) || call.len() > 2 {
        let (matched, _) = call.match_args(&["generic", "object"])?;
        let Some(generic) = matched[0] else {
            return Err(call.error("there must be a 'generic' argument"));
        };
        (generic, matched[1])
    } else {
        (call.arg(0), call.args.get(1).map(|arg| arg.value))
    };
    let generic = eval::eval(generic, env)?;
    if generic.kind() != SexpType::String || length(generic) != 1 {
        return Err(call.error("'generic' argument must be a character string"));
    }
    // As in GNU R, the innermost call must be the generic's own: `UseMethod` in an argument
    // that another function forces, as in `try(UseMethod("f"))`, dispatches nothing.
    let frames = &interp().frames;
    let innermost = frames.len().checked_sub(1);
    let Some(position) = innermost.filter(|&position| frames[position].owns(env)) else {
        return Err(call.error("'UseMethod' used in an inappropriate fashion"));
    };
    let (frame_call, function) = {
        let frame: &Frame = &interp().frames[position];
        (frame.call.raw(), frame.function.raw())
    };
    // Methods are looked up from the generic's caller and see it as their `parent.frame()`,
    // so a generic called from a slot frame gives that frame its environment.
    let sys_parent =
        eval::frame_sys_parent(position, eval::Reify::Site(eval::Site::MethodDispatch))?;
    eval::materialize_references(position)?;
    let promargs: eval::Args = crate::frame_args(interp(), position).into();
    let object = match object {
        Some(object) => eval::eval(object, env)?,
        None => value_of(dispatch_operand(function, &promargs)?)?,
    };
    let found = generic_method(
        call.call,
        generic,
        object,
        env.enclosure(),
        sys_parent,
        sys_parent,
    )?;
    let mut vars = found.vars;
    let dispatch_vars = vars.len();
    // Through R 4.3, local variables the generic defined before dispatching are visible to the
    // method; R 4.4 stopped forwarding them.
    if function.kind() == SexpType::Closure && !crate::system::r_at_least(4, 4) {
        let is_formal = |symbol: Sexp| {
            let mut formal = function.car();
            while formal.kind() == SexpType::Pairlist {
                if formal.tag() == symbol {
                    return true;
                }
                formal = formal.cdr();
            }
            false
        };
        for symbol in crate::heap().frame_symbols(env) {
            if !is_formal(symbol)
                && !vars.iter().any(|(var, _)| *var == symbol)
                && let Some(cell) = crate::heap().frame_cell(env, symbol)
            {
                vars.push((symbol, cell.cdr()));
            }
        }
    }
    let args = promargs;
    let new_call = renamed_call(frame_call, found.method_name)?;
    drop(dispatching);
    // A slot frame shows its method variables only once it has an environment, and its lookups
    // of other names go straight to the enclosure, so a method that sees forwarded locals gets
    // its environment from the start.
    let result = if vars.len() > dispatch_vars && found.method.kind() == SexpType::Closure {
        eval::run_on_heap_frame(
            new_call,
            found.method,
            &args,
            sys_parent,
            Some(&vars),
            Entry::Unchecked,
        )?
    } else {
        apply_method(new_call, found.method, &args, sys_parent, &vars, false)?
    };
    Err(crate::unwind::jump(crate::Jump::Return {
        env,
        value: result,
    }))
}

/// The call `UseMethod` makes from a slot frame ([`slot_dispatch`]).
pub(crate) struct SlotDispatch {
    /// The generic's call under the method's name.
    pub call: Sexp,
    pub method: Sexp,
    /// The arguments the generic was called with.
    pub args: eval::Args,
    pub vars: Vars,
    /// How `args` bind to the method's formals, when the dispatch was kept.
    pub plan: Option<eval::CallPlan>,
    /// The environment the generic was called from, or `NULL` when `caller` stands for it.
    pub sys_parent: Sexp,
    /// The position of the generic's caller when that is a slot frame without an environment.
    pub caller: Option<u32>,
}

/// The call that the `UseMethod` call `site`, whose first argument is the generic's name, makes
/// from the slot frame at `position` for `object`, without giving the frame an environment: GNU
/// R's dispatch reads only the frame's arguments and its call. Through R 4.3 the method sees the
/// generic's locals, so the caller checks there are none.
pub(crate) unsafe fn slot_dispatch(site: Sexp, position: usize, object: Sexp) -> R<SlotDispatch> {
    let generic = site.cdr().car();
    activity::count(Counter::S3Dispatches);
    let _dispatching = activity::enter(Activity::S3Dispatch, 0);
    let (frame_call, function) = {
        let frame: &Frame = &interp().frames[position];
        (frame.call.raw(), frame.function.raw())
    };
    // A caller that is a slot frame without an environment stays one. Methods are looked up from
    // its enclosure (`lazy_caller` checked that its own slots bind none of the names probed), the
    // method finds it as its caller by position, and `.GenericCallEnv` is recorded as unbound:
    // whoever reads the variable asks the caller for its environment (`eval::method_variable`).
    let caller = lazy_caller(position, generic)?;
    let (mut sys_parent, lookup, call_env) = match caller {
        Some((_, enclosure)) => (nil(), enclosure, unbound()),
        None => {
            let env =
                eval::frame_sys_parent(position, eval::Reify::Site(eval::Site::MethodDispatch))?;
            (env, env, env)
        }
    };
    let args: Args = crate::frame_args(interp(), position).into();
    let name = generic.element(0);
    let key = DispatchKey::of(name, function.tag(), lookup, object, &args);
    let kept = key.as_ref().and_then(|key| {
        let row = interp()
            .method_cache
            .dispatches
            .get_mut(key.slot())?
            .as_mut()?;
        if row.key != *key {
            return None;
        }
        let epoch = crate::heap().binding_epoch();
        if row.epoch != epoch {
            if lookup_stamps(&row.names) != row.stamps {
                return None;
            }
            row.epoch = epoch;
        } else if syntax::testing::invariants_enabled() {
            assert_eq!(
                lookup_stamps(&row.names),
                row.stamps,
                "a kept dispatch depends on a name nothing watches"
            );
        }
        let mut vars = row.vars.clone();
        for (symbol, value) in vars.iter_mut() {
            if *symbol == symbols().dot_generic_call_env {
                *value = call_env;
            } else if *symbol == symbols().dot_generic_def_env {
                *value = row.def_env;
            }
        }
        let found = Found {
            method: row.method,
            method_name: row.method_name,
            vars,
        };
        let planned = row.body == row.method.cdr() && row.formals == row.method.car();
        Some((found, row.plan.clone().filter(|_| planned)))
    });
    let (found, plan) = match kept {
        Some((found, plan)) => {
            if syntax::testing::invariants_enabled() {
                let fresh =
                    generic_method(site, generic, object, function.tag(), lookup, call_env)?;
                let same = |left: Sexp, right: Sexp| {
                    left == right
                        || (left.kind() == SexpType::String
                            && right.kind() == SexpType::String
                            && length(left) == length(right)
                            && (0..length(left))
                                .all(|index| left.element(index) == right.element(index)))
                };
                assert!(
                    fresh.method == found.method
                        && fresh.method_name == found.method_name
                        && fresh.vars.len() == found.vars.len()
                        && fresh
                            .vars
                            .iter()
                            .zip(&found.vars)
                            .all(|(left, right)| left.0 == right.0 && same(left.1, right.1)),
                    "a kept S3 dispatch of `{}` disagrees with a fresh lookup",
                    char_str(name)
                );
                if let Some((_, sources)) = &plan {
                    assert!(
                        matches!(
                            eval::matched_sources(found.method, &args, frame_call),
                            Ok(Some((_, fresh))) if fresh == *sources
                        ),
                        "a kept S3 dispatch of `{}` disagrees with matching the call's arguments",
                        char_str(name)
                    );
                }
            }
            (found, plan)
        }
        None => {
            let found = generic_method(site, generic, object, function.tag(), lookup, call_env)?;
            if let Some(key) = key {
                keep_dispatch(key, object, &found, frame_call, &args)?;
            }
            (found, None)
        }
    };
    let call = renamed_call(frame_call, found.method_name)?;
    let mut caller = caller.map(|(owner, _)| owner as u32);
    if found.method.kind() != SexpType::Closure
        && let Some(owner) = caller.take()
    {
        sys_parent = eval::frame_env(
            owner as usize,
            eval::Reify::Site(eval::Site::MethodDispatch),
        )?;
    }
    Ok(SlotDispatch {
        call,
        method: found.method,
        // The argument references the generic was called with go to the method as they are: the
        // calling instruction releases them only after the generic's call returns, and a method
        // that gets a heap frame turns them into promises itself (`eval::run_on_heap_frame`).
        args,
        vars: found.vars,
        plan,
        sys_parent,
        caller,
    })
}

/// The dispatches [`MethodCache::dispatches`] holds. A dispatch has one place in the table, and
/// the last one stored there wins.
const DISPATCHES: usize = 256;

/// What decides a `UseMethod` dispatch, apart from the bindings its lookup reads.
#[derive(Clone, PartialEq, Eq)]
struct DispatchKey {
    /// The generic's name, interned, and its enclosure, where its definition is looked up.
    generic: Sexp,
    enclosure: Sexp,
    /// The environment methods are looked up from.
    lookup: Sexp,
    /// How many classes the object's class attribute names, or for an object without one its
    /// type and whether it is a matrix or an array, from [`IMPLICIT_CLASS`] up.
    class: u32,
    /// The names in the class attribute, interned, and then `NULL`.
    classes: [Sexp; KEPT_CLASSES],
    /// The tags of the generic's arguments, and which of them are empty: with the method's
    /// formals they decide how the arguments match.
    tags: SmallVec<[Sexp; 8]>,
    empty: u64,
}

const KEPT_CLASSES: usize = 6;
const IMPLICIT_CLASS: u32 = 1 << 16;

/// A `UseMethod` dispatch and its answer, which holds while the bindings its lookup read stay as
/// they were. A changed binding epoch says some binding changed; the lookup stamps of `names`,
/// which only grow, say whether one of those did.
struct DispatchRow {
    key: DispatchKey,
    epoch: u64,
    /// The sum of the lookup stamps of `names`.
    stamps: u64,
    names: SmallVec<[Sexp; 8]>,
    method: Sexp,
    method_name: Sexp,
    /// The dispatch variables, with `NULL` in place of each environment.
    vars: Vars,
    /// What `.GenericDefEnv` holds.
    def_env: Sexp,
    /// The method's body and formals `plan` was made for.
    body: Sexp,
    formals: Sexp,
    /// How the generic's arguments bind to the method's formals. `None` when they go through the
    /// general path, which reports a mismatch.
    plan: Option<eval::CallPlan>,
}

impl DispatchKey {
    /// The key of `UseMethod(generic)` for `object`, or `None` for a dispatch the table does not
    /// keep: for an S4 object, a call (whose class depends on its head) or an unusual class vector.
    unsafe fn of(
        generic: Sexp,
        enclosure: Sexp,
        lookup: Sexp,
        object: Sexp,
        args: &[Arg],
    ) -> Option<DispatchKey> {
        let nil = nil();
        if args.len() > 64 {
            return None;
        }
        let mut classes = [nil; KEPT_CLASSES];
        let class = if object.is_object() {
            let names = get_attr(object, symbols().class);
            if object.has_gp(gp::S4_OBJECT)
                || names.kind() != SexpType::String
                || names.is_altrep()
                || names.attrib() != nil
                || !(1..=KEPT_CLASSES).contains(&length(names))
            {
                return None;
            }
            for (index, slot) in classes[..length(names)].iter_mut().enumerate() {
                let name = names.element(index);
                if !name.has_gp(gp::CACHED) || name == values::na_string() || name.length() == 0 {
                    return None;
                }
                *slot = name;
            }
            length(names) as u32
        } else {
            let kind = object.kind();
            if matches!(
                kind,
                SexpType::Language | SexpType::Record | SexpType::I64 | SexpType::Promise
            ) {
                return None;
            }
            let dim = if object.attrib() == nil {
                nil
            } else {
                get_attr(object, symbols().dim)
            };
            let shape = match dim.kind() {
                SexpType::Nil => 0,
                SexpType::Integer if !dim.is_altrep() => 1 + u32::from(length(dim) == 2),
                _ => return None,
            };
            IMPLICIT_CLASS + ((kind as u32) << 2) + shape
        };
        let mut empty = 0;
        let missing = missing_arg();
        for (index, arg) in args.iter().enumerate() {
            empty |= u64::from(arg.value == missing) << index;
        }
        Some(DispatchKey {
            generic,
            enclosure,
            lookup,
            class,
            classes,
            tags: args.iter().map(|arg| arg.tag).collect(),
            empty,
        })
    }

    /// The key's place in the table.
    fn slot(&self) -> usize {
        let mut hash = 0u64;
        let words = [self.generic, self.lookup, self.classes[0], self.classes[1]];
        for word in words.into_iter().chain(self.tags.iter().copied()) {
            hash = (hash.rotate_left(5) ^ word.as_ptr() as u64).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
        hash ^= u64::from(self.class)
            .wrapping_add(self.empty << 20)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15);
        (hash >> (64 - DISPATCHES.trailing_zeros())) as usize
    }
}

impl DispatchRow {
    /// The names and strings the row keeps alive.
    fn owned(&self) -> impl Iterator<Item = Sexp> {
        let strings = self.vars.iter().map(|&(_, value)| value);
        let key = &self.key;
        std::iter::once(key.generic)
            .chain(key.classes)
            .chain(strings)
    }

    /// The method and the environments, whose death ends the row.
    fn found_objects(&self) -> [Sexp; 6] {
        let key = &self.key;
        [
            key.enclosure,
            key.lookup,
            self.def_env,
            self.method,
            self.body,
            self.formals,
        ]
    }
}

/// The sum of the lookup stamps of `names`: each only grows, so an unchanged sum says none
/// moved.
unsafe fn lookup_stamps(names: &[Sexp]) -> u64 {
    let heap = crate::heap();
    names.iter().map(|&name| heap.lookup_stamp(name)).sum()
}

/// Keeps the dispatch `key` describes, which found `found` for `object`, unless its lookup read
/// something whose change moves no lookup stamp (`method_cell_from`). `call` is the generic's
/// call with the arguments `args`.
unsafe fn keep_dispatch(
    key: DispatchKey,
    object: Sexp,
    found: &Found,
    call: Sexp,
    args: &[Arg],
) -> R<()> {
    // An environment that is and stays its own top environment, so that no frame of a running
    // function takes part in the lookup.
    let kept_scope = |env: Sexp| {
        env == values::global_env()
            || env == values::base_env()
            || env == values::base_namespace()
            || crate::envir::is_namespace(env)
    };
    if found.method.kind() != SexpType::Closure
        || !kept_scope(key.lookup)
        || !kept_scope(key.enclosure)
    {
        return Ok(());
    }
    let generic = values::install_charsxp(key.generic)?;
    let classes = implicit_class_raw(object)?;
    let mut names: SmallVec<[Sexp; 8]> =
        SmallVec::from_slice(&[generic, symbols().dot_s3_methods_table]);
    let first = names.len();
    for index in 0..length(classes) {
        names.push(method_name(generic, classes.element(index))?);
    }
    names.push(default_name(generic)?);
    let stamps = lookup_stamps(&names);

    let mut cacheable = true;
    let mut watched: SmallVec<[Sexp; 3]> = SmallVec::new();
    let mut def_env = values::base_namespace();
    'definition: for start in [key.enclosure, key.lookup] {
        let mut env = start;
        while env != values::empty_env() {
            if let Some((cell, function)) = method_cell_in_frame(generic, env, &mut cacheable)? {
                watched.push(cell);
                if function.kind() == SexpType::Closure {
                    def_env = function.tag();
                }
                break 'definition;
            }
            env = env.enclosure();
        }
    }
    if !kept_scope(def_env) {
        return Ok(());
    }
    if let Some(cell) = crate::heap().frame_cell(def_env, symbols().dot_s3_methods_table) {
        if cell.has_gp(gp::ACTIVE_BINDING) {
            return Ok(());
        }
        watched.push(cell);
    }
    let scope = method_scope(key.lookup, def_env)?;
    let mut answer = None;
    for index in first..names.len() {
        let found = method_cell_from(names[index], key.lookup, true, scope.table, &mut cacheable)?;
        if let Some((cell, function)) = found {
            watched.push(cell);
            answer = Some((index, function));
            break;
        }
    }
    let Some((last, function)) = answer else {
        return Ok(());
    };
    // Forcing a lazily loaded binding can run code that defines bindings.
    if !cacheable
        || function != found.method
        || names[last] != found.method_name
        || lookup_stamps(&names) != stamps
    {
        return Ok(());
    }
    names.truncate(last + 1);
    let plan = if crate::bytecode::compile_before_call(function)?.kind() == SexpType::Bytecode {
        eval::matched_sources(function, args, call)?
    } else {
        None
    };
    let heap = crate::heap();
    for cell in watched {
        cell.set_gp_bits(gp::WATCHED, true);
    }
    for name in &names {
        name.set_gp_bits(gp::WATCHED, true);
    }
    heap.observe_environment(key.lookup);
    heap.observe_environment(key.enclosure);
    for &(_, value) in &found.vars {
        if value.kind() == SexpType::String {
            value.mark_not_mutable();
        }
    }
    let row = DispatchRow {
        epoch: heap.binding_epoch(),
        stamps: lookup_stamps(&names),
        names,
        method: function,
        method_name: found.method_name,
        vars: found
            .vars
            .iter()
            .map(|&(symbol, value)| {
                let environment = value.kind() == SexpType::Environment;
                (symbol, if environment { nil() } else { value })
            })
            .collect(),
        def_env,
        body: function.cdr(),
        formals: function.car(),
        plan,
        key,
    };
    let slot = row.key.slot();
    let cache = &mut interp().method_cache;
    if cache.dispatches.is_empty() {
        cache.dispatches.resize_with(DISPATCHES, || None);
    }
    cache.dispatches[slot] = Some(Box::new(row));
    cache.note_written(Written::Dispatch(slot as u32));
    Ok(())
}

/// The enclosure of the slot frame whose pending environment is `env`, when methods may be
/// looked up from it in place of the frame: it still has no environment and no slot is named
/// like a method of any of `prefixes` (a generic or group name). `None` for any other `env`.
unsafe fn pending_enclosure(env: Sexp, prefixes: &[&[u8]]) -> Option<Sexp> {
    if env.kind() != SexpType::Environment || !env.has_gp(gp::PENDING_FRAME) {
        return None;
    }
    let frames = &interp().frames;
    let frame = &frames[frames
        .iter()
        .rposition(|frame| frame.pending.raw() == env)?];
    if frame.env.raw() != nil() || frame.slots == crate::NO_SLOTS {
        return None;
    }
    let function = frame.function.raw();
    let probed = prefixes
        .iter()
        .any(|prefix| slot_named_like_method(function, prefix));
    (!probed).then(|| function.tag())
}

/// Whether a slot of the compiled closure `function` is named `prefix` or `prefix.<anything>`,
/// a name an S3 lookup of a method of `prefix` might find.
unsafe fn slot_named_like_method(function: Sexp, prefix: &[u8]) -> bool {
    let names = function
        .cdr()
        .cdr()
        .element(crate::bytecode::SLOTS)
        .element(1);
    (0..length(names)).any(|index| {
        let name = names.element(index).car().bytes();
        name.starts_with(prefix) && (name.len() == prefix.len() || name[prefix.len()] == b'.')
    })
}

/// For the slot frame at `position` whose caller is a slot frame still without an environment,
/// the caller's position and enclosure, when `UseMethod(generic)` may look methods up from that
/// enclosure: the caller binds no slot named `generic` or `generic.<class>`.
unsafe fn lazy_caller(position: usize, generic: Sexp) -> R<Option<(usize, Sexp)>> {
    let frames = &interp().frames;
    let frame = &frames[position];
    if frame.sys_parent.raw() != nil() || frame.caller == crate::NO_SLOTS {
        return Ok(None);
    }
    let owner = frame.caller as usize;
    let Some(caller) = frames.get(owner) else {
        return Ok(None);
    };
    if caller.env.raw() != nil() || caller.slots == crate::NO_SLOTS {
        return Ok(None);
    }
    let function = caller.function.raw();
    let probed = slot_named_like_method(function, generic.element(0).bytes());
    Ok((!probed).then(|| (owner, function.tag())))
}

/// The method `UseMethod` calls for `object`, or the error GNU R gives when there is none,
/// whose call is the `UseMethod` call `site`.
/// `enclosure` is the generic's enclosure, where the generic's own definition is looked up first;
/// methods are looked up from `lookup`, the caller's environment or, for a caller without one,
/// its enclosure; `call_env` is what the method's `.GenericCallEnv` holds.
unsafe fn generic_method(
    site: Sexp,
    generic: Sexp,
    object: Sexp,
    enclosure: Sexp,
    lookup: Sexp,
    call_env: Sexp,
) -> R<Found> {
    let generic_symbol = values::install_charsxp(generic.element(0))?;
    let def_env = match lookup_generic_definition(generic_symbol, enclosure, lookup)? {
        Some(definition) if definition.kind() == SexpType::Closure => definition.tag(),
        _ => values::base_namespace(),
    };
    if let Some(mut found) = find_s3_method(generic_symbol, object, lookup, def_env)? {
        if call_env != lookup {
            for (symbol, value) in found.vars.iter_mut() {
                if *symbol == symbols().dot_generic_call_env {
                    *value = call_env;
                }
            }
        }
        return Ok(found);
    }
    let generic_name = char_str(generic.element(0));
    let class = implicit_class_raw(object)?;
    let classes: Vec<String> = (0..length(class))
        .map(|index| char_str(class.element(index)).into_owned())
        .collect();
    let shown = if classes.len() == 1 {
        format!("\"{}\"", classes[0])
    } else {
        format!("\"c('{}')\"", classes.join("', '"))
    };
    Err(error_in(
        site,
        format!("no applicable method for '{generic_name}' applied to an object of class {shown}"),
    ))
}

/// The generic function named `name` as seen from the generic's frame, whose enclosure is
/// `enclosure`.
unsafe fn lookup_generic_definition(
    symbol: Sexp,
    enclosure: Sexp,
    caller: Sexp,
) -> R<Option<Sexp>> {
    for start in [enclosure, caller] {
        let mut frame = start;
        while frame != values::empty_env() {
            if frame == values::nil() {
                return Err(eval::NullEnvironment.into());
            }
            if let Some(function) = function_in_frame(symbol, frame)? {
                return Ok(Some(function));
            }
            frame = frame.enclosure();
        }
    }
    Ok(None)
}

/// The argument whose value `UseMethod` and `NextMethod` dispatch on, unforced, found as GNU
/// R's `GetObject` finds it: among the arguments as the call passed them, the one tagged with
/// the first formal's name (exactly, then partially), else the first untagged one, else the
/// first; for a generic whose first formal is `...`, the first. The generic's own variable is
/// never read, so a generic that assigns its first formal still dispatches on its argument.
pub(crate) unsafe fn dispatch_operand(function: Sexp, args: &[Arg]) -> R<Sexp> {
    if function.kind() != SexpType::Closure {
        return Err(error("generic 'function' is not a function"));
    }
    let formals = function.car();
    let first = if formals.kind() == SexpType::Pairlist {
        formals.tag()
    } else {
        nil()
    };
    let mut chosen = None;
    if first != nil() && first != symbols().dots {
        let name = first.car().bytes();
        for exact in [true, false] {
            for arg in args {
                if arg.tag == nil() {
                    continue;
                }
                let tag = arg.tag.car().bytes();
                let matches = if exact {
                    tag == name
                } else {
                    name.starts_with(tag)
                };
                if !matches {
                    continue;
                }
                if chosen.is_some() {
                    return Err(error(format!(
                        "formal argument \"{}\" matched by multiple actual arguments",
                        String::from_utf8_lossy(name)
                    )));
                }
                chosen = Some(arg.value);
            }
            if chosen.is_some() {
                break;
            }
        }
        if chosen.is_none() {
            chosen = args
                .iter()
                .find(|arg| arg.tag == nil())
                .map(|arg| arg.value);
        }
    }
    // GNU R takes the first argument even when it was left empty, and dispatches on the empty
    // argument marker itself, a symbol, so on class "name".
    Ok(match chosen.or_else(|| args.first().map(|arg| arg.value)) {
        None => nil(),
        Some(value) if value.kind() == SexpType::Dots => value.car(),
        Some(value) => value,
    })
}

/// `owned` says the promises in `args` were made for this call alone and are not read again,
/// so a builtin method releases them once it returns.
pub(crate) unsafe fn apply_method(
    call: Sexp,
    method: Sexp,
    args: &[Arg],
    sys_parent: Sexp,
    vars: &[(Sexp, Sexp)],
    owned: bool,
) -> R<Sexp> {
    match method.kind() {
        SexpType::Closure => apply_closure(call, method, args, sys_parent, Some(vars)),
        SexpType::Builtin | SexpType::Special if method.takes_values() => {
            let definition = eval::builtin_def(method)?;
            let mut forced = Vec::with_capacity(args.len());
            for arg in args {
                let value = if arg.value == missing_arg() {
                    arg.value
                } else {
                    value_of(arg.value)?
                };
                forced.push(Arg {
                    tag: arg.tag,
                    value,
                });
            }
            let result = call_builtin(definition, call, method, &forced, sys_parent)?;
            if owned {
                let heap = crate::heap();
                for arg in args {
                    if !eval::is_reference(arg.value) {
                        heap.release_argument(arg.value);
                    }
                }
            }
            Ok(result)
        }
        _ => crate::scope(|| {
            eval::detach_references(args)?;
            eval::apply(call, method, args, sys_parent)
        }),
    }
}

// NextMethod.

unsafe fn do_nextmethod(call: &Call<'_>) -> R<Sexp> {
    activity::count(Counter::S3Dispatches);
    let dispatching = activity::enter(Activity::S3Dispatch, 0);
    // The NextMethod closure's frame is the call's; the method frame is the one it was called
    // from. Both are found by position, so neither needs an environment. Errors name the
    // `NextMethod(...)` closure call, as GNU R's do.
    let Some(own) = call.frame_index() else {
        return Err(error("'NextMethod' called from outside a function"));
    };
    let Some(position) = crate::envir::caller_index(own) else {
        return Err(error("'NextMethod' called from outside a function"));
    };
    let (frame_call, function, frame_env) = {
        let frame = &interp().frames[position];
        (frame.call.raw(), frame.function.raw(), frame.env.raw())
    };
    // A method running in slots keeps them: its variables are read from the slots, and the
    // promises the next method gets are over its pending environment, as a promise of an
    // argument it passes on would be. Only code that reads the environment makes it real.
    let method_env = if frame_env == nil() && interp().frames[position].slots != crate::NO_SLOTS {
        eval::pending_env(position)?
    } else {
        frame_env
    };
    eval::materialize_references(position)?;
    let promargs: eval::Args = crate::frame_args(interp(), position).into();
    if frame_call.car().kind() != SexpType::Symbol {
        return Err(error("'NextMethod' called from an anonymous function"));
    }
    let symbols = symbols();
    let read = |symbol: Sexp| -> R<Sexp> {
        // Forcing a value can make the frame real, which keeps the pending object as its
        // environment.
        let value = if !method_env.has_gp(gp::PENDING_FRAME) {
            eval::find_var_in_frame(symbol, method_env)?
        } else {
            match eval::pending_name(method_env, symbol) {
                eval::PendingName::Slot(value) => value,
                eval::PendingName::Enclosure(_) => crate::method_vars(interp(), position)
                    .iter()
                    .find(|(name, _)| *name == symbol)
                    .map_or(unbound(), |&(_, value)| value),
            }
        };
        Ok(if value == unbound() {
            value
        } else {
            value_of(value)?
        })
    };
    // The generic: `.Generic`, else the argument, else the called function's name. GNU R reads
    // `.Generic` first, so `NextMethod(object, ...)` in MASS's `predict.rlm` passes the object
    // where the generic would go and still works.
    let mut generic = read(symbols.dot_generic)?;
    if generic == unbound() {
        generic = call.arg(0);
    }
    // Outside a dispatch, the classes come from the object's own class attribute, so a method
    // called directly on an unclassed object has nothing to resume from.
    let mut classes = read(symbols.dot_class)?;
    if classes == unbound() {
        if function.kind() != SexpType::Closure {
            return Err(error(format!(
                "'function' is not a function, but of type {}",
                function.kind().code()
            )));
        }
        let args: eval::Args = crate::frame_args(interp(), position).into();
        let object = value_of(dispatch_operand(function, &args)?)?;
        classes = get_attr(object, symbols.class);
        if classes == nil() {
            return Err(error("object not specified"));
        }
    }
    if generic == missing_arg() || generic == nil() {
        return Err(error("generic function not specified"));
    }
    if generic.kind() != SexpType::String || length(generic) != 1 {
        return Err(error("invalid generic argument to 'NextMethod'"));
    }
    let generic_string = generic.element(0);
    let generic_symbol = values::install_charsxp(generic_string)?;
    let group = match read(symbols.dot_group)? {
        group if group == unbound() => blank_group()?,
        group => group,
    };
    if group.kind() != SexpType::String || length(group) != 1 {
        return Err(error("invalid 'group' argument found in 'NextMethod'"));
    }
    let group_symbol = match group.element(0) {
        name if name == values::na_string() || name.length() == 0 => None,
        name => Some(values::install_charsxp(name)?),
    };
    // `.GenericCallEnv` is the pending environment of a generic's caller that runs in slots.
    // Methods are then looked up from that frame's enclosure, which finds what its environment
    // would when no slot is named like a method of the generic or group, and the next method
    // gets the pending environment, so the caller keeps its slots.
    let (call_env, lookup_env) = {
        let value = match read(symbols.dot_generic_call_env)? {
            value if value == unbound() => {
                eval::frame_sys_parent(position, eval::Reify::Site(eval::Site::MethodDispatch))?
            }
            value => value,
        };
        let mut prefixes: SmallVec<[&[u8]; 2]> = SmallVec::new();
        prefixes.push(generic_string.bytes());
        if let Some(group) = group_symbol {
            prefixes.push(group.car().bytes());
        }
        match pending_enclosure(value, &prefixes) {
            Some(enclosure) => (value, enclosure),
            None => (value, value),
        }
    };
    let def_env = {
        let value = read(symbols.dot_generic_def_env)?;
        if value == unbound() {
            values::base_namespace()
        } else {
            value
        }
    };
    // The current method's name decides where in `.Class` dispatch resumes.
    let current = read(symbols.dot_method)?;
    let mut current_names: SmallVec<[Sexp; 2]> = SmallVec::new();
    if current != unbound() && current.kind() == SexpType::String {
        for index in 0..length(current) {
            let name = current.element(index);
            if name != values::na_string() && name.length() > 0 {
                current_names.push(values::install_charsxp(name)?);
            }
        }
    } else if frame_call.car().kind() == SexpType::Symbol {
        current_names.push(frame_call.car());
    }
    let class_count = length(classes);
    let mut start = 0;
    for index in 0..class_count {
        let class = classes.element(index);
        let generic_name = method_name(generic_symbol, class)?;
        let group_name = match group_symbol {
            Some(group) => Some(method_name(group, class)?),
            None => None,
        };
        if current_names
            .iter()
            .any(|&name| name == generic_name || Some(name) == group_name)
        {
            start = index + 1;
            break;
        }
    }
    // Find the next method along the remaining classes.
    let mut scope = method_scope(lookup_env, def_env)?;
    let mut found: Option<(Sexp, Sexp, usize)> = None;
    'classes: for index in start..class_count {
        let class = classes.element(index);
        for prefix in [Some(generic_symbol), group_symbol].into_iter().flatten() {
            let name = method_name(prefix, class)?;
            if let Some(method) = lookup_in_scope(name, &mut scope)? {
                found = Some((method, name, index));
                break 'classes;
            }
        }
    }
    let (method, next_name, next_index) = match found {
        Some(found) => found,
        None => {
            let default = default_name(generic_symbol)?;
            if let Some(method) = lookup_in_scope(default, &mut scope)? {
                (method, default, class_count)
            } else {
                // A closure generic such as `rep_len` wraps an internal generic, and GNU R's
                // `NextMethod` falls back to that `.Internal` function.
                let function = eval::find_fun(generic_symbol, values::base_env())
                    .ok()
                    .filter(|function| function.kind() != SexpType::Closure)
                    .or_else(|| crate::builtins::primitive(&char_str(generic_string)))
                    .or_else(|| crate::builtins::internal_function(generic_symbol));
                match function {
                    Some(function) => (function, generic_symbol, class_count),
                    None => {
                        return Err(error("no method to invoke"));
                    }
                }
            }
        }
    };
    // The arguments: the method's own, with each formal replaced by a promise of its current
    // value in the method's frame, so changes the method made are seen.
    let mut args = promargs;
    let mut made = MadePromises(SmallVec::new());
    if function.kind() == SexpType::Closure {
        // SAFETY: the method's frame holds its function, its arguments and its environment,
        // and the promises the patch makes stay rooted in this builtin's scope, past the call
        // they are passed to. `Tagged` has `Arg`'s layout.
        handles::in_caller_scope(|context| {
            let formals = handles::held(context, function.car());
            let environment = handles::held(context, method_env)
                .downcast::<Environment>()
                .ok_or_else(|| error("internal error: a method's frame has no environment"))?;
            let args =
                std::slice::from_raw_parts_mut(args.as_mut_ptr().cast::<Tagged<'_>>(), args.len());
            patch_args_by_actuals(context, formals, args, environment, &mut made)
        })?;
    }
    // Named arguments passed to NextMethod replace or extend the method's arguments.
    for extra in call.args.iter().skip(2) {
        if extra.tag != nil()
            && let Some(existing) = args.iter_mut().find(|arg| arg.tag == extra.tag)
        {
            existing.value = extra.value;
            continue;
        }
        args.push(*extra);
    }
    let next_classes = class_suffix(classes, next_index.min(class_count))?;
    values::set_attr(next_classes, symbols.previous, classes)?;
    let method_charsxp = next_name.car();
    // For a group generic `.Method` has one entry per operand, empty for an operand that did
    // not dispatch; the next method keeps that shape, as `Ops.factor` relies on.
    let method_string = if group_symbol.is_some()
        && current != unbound()
        && current.kind() == SexpType::String
        && length(current) > 1
    {
        let entries = values::alloc(SexpType::String, length(current))?;
        for index in 0..length(current) {
            let entry = if current.element(index).length() == 0 {
                values::blank_string()
            } else {
                method_charsxp
            };
            values::set_elt(entries, index, entry);
        }
        entries
    } else {
        values::scalar_string_charsxp(method_charsxp)?
    };
    // `generic` and `group` are one-string vectors already, which the next method's frame
    // shares; a method that modifies one copies it.
    let strings = MethodStrings {
        name: next_name,
        generic,
        group,
        classes: next_classes,
        method: method_string,
    };
    let vars = dispatch_vars(&strings, call_env, def_env);
    let new_call = renamed_call(frame_call, next_name)?;
    drop(dispatching);
    // As in GNU R, a next method that is a closure has the method's caller as its parent frame,
    // and a builtin runs in the method's frame. A caller still in slots is named by its
    // position, through the slot owner, as when byte code running on it makes a call.
    let (sys_parent, owner) = if method.kind() == SexpType::Closure {
        let frame = &interp().frames[position];
        (frame.sys_parent.raw(), frame.caller)
    } else if interp().frames[position].env.raw() == nil() {
        (nil(), position as u32)
    } else {
        (method_env, crate::NO_SLOTS)
    };
    let state = interp();
    let previous_owner = state.slot_owner;
    let sys_parent = if sys_parent != nil() {
        sys_parent
    } else if owner != crate::NO_SLOTS {
        state.slot_owner = owner;
        nil()
    } else {
        values::global_env()
    };
    let result = match method.kind() {
        SexpType::Closure => apply_closure(new_call, method, &args, sys_parent, Some(&vars)),
        _ => apply_next_primitive(method, &args, frame_call, generic_symbol, sys_parent),
    };
    interp().slot_owner = previous_owner;
    result
}

/// GNU R's `patchArgsByActuals`: matches the method's arguments `args` to its `formals` again,
/// as the call did, and replaces each matched argument by a promise of its formal in
/// `method_env`, so the next method sees what the method changed. An empty argument matched by
/// name stays empty while its formal is missing, and otherwise reads the formal, which leaves
/// the positional argument that filled the formal empty.
fn patch_args_by_actuals<'s>(
    context: &mut Cx<'s>,
    formals: Local<'s>,
    args: &mut [Tagged<'s>],
    method_env: Local<'s, Environment>,
    made: &mut MadePromises,
) -> R<()> {
    let dots = symbol(|symbols| symbols.dots);
    let mut names: SmallVec<[Gc<'static, Symbol>; 8]> = SmallVec::new();
    let mut formal = formals.read(context);
    while let Some(cell) = formal.downcast::<Pairlist>() {
        if let Some(name) = cell.tag().downcast::<Symbol>() {
            names.push(handles::permanent(name));
        }
        formal = cell.rest();
    }
    let mut found: SmallVec<[FormalMatch; 8]> =
        SmallVec::from_elem(FormalMatch::Unmatched, names.len());
    // 0 unused, 1 matched by a partial name or position, 2 matched by its exact name.
    let mut used: SmallVec<[u8; 8]> = SmallVec::from_elem(0, args.len());
    for (index, &name) in names.iter().enumerate() {
        if name.is(dots) {
            continue;
        }
        if let Some(position) = args
            .iter()
            .position(|arg| argument_name(arg).is_some_and(|tag| tag.is(name)))
        {
            found[index] = patch_argument(context, &mut args[position], name, method_env, made)?;
            used[position] = 2;
        }
    }
    let mut seen_dots = false;
    for (index, &name) in names.iter().enumerate() {
        if found[index] != FormalMatch::Unmatched {
            continue;
        }
        if name.is(dots) && !seen_dots {
            seen_dots = true;
            continue;
        }
        let formal = name.name().bytes();
        let position = args.iter().enumerate().position(|(position, arg)| {
            used[position] == 0
                && argument_name(arg).is_some_and(|tag| {
                    tag.is(name) || !seen_dots && formal.starts_with(tag.name().bytes())
                })
        });
        if let Some(position) = position {
            found[index] = patch_argument(context, &mut args[position], name, method_env, made)?;
            used[position] = 1;
        }
    }
    let (mut formal, mut position) = (0, 0);
    while formal < names.len() && position < args.len() {
        if names[formal].is(dots) {
            break;
        }
        if found[formal] == FormalMatch::Present {
            formal += 1;
        } else if used[position] != 0 || argument_name(&args[position]).is_some() {
            position += 1;
        } else {
            if found[formal] == FormalMatch::Local {
                args[position].value = handles::missing_argument();
            } else {
                patch_argument(
                    context,
                    &mut args[position],
                    names[formal],
                    method_env,
                    made,
                )?;
            }
            used[position] = 1;
            position += 1;
            formal += 1;
        }
    }
    Ok(())
}

/// How [`patch_args_by_actuals`] found a formal matched.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FormalMatch {
    Unmatched,
    /// By an argument that is not empty.
    Present,
    /// By an empty argument, and the formal is still missing in the method's frame.
    Missing,
    /// By an empty argument, but the method's frame binds the formal: the positional argument
    /// that filled it is passed on empty, so the value is not supplied twice.
    Local,
}

/// The name an argument is passed by, when it has one.
#[inline]
fn argument_name(arg: &Tagged<'_>) -> Option<Gc<'static, Symbol>> {
    arg.tag
        .downcast::<Symbol>()
        .map(handles::permanent)
        .filter(|tag| !tag.name().bytes().is_empty())
}

/// Replaces `arg`, matched to the formal `name`, by a promise of the formal in `method_env`,
/// unless it is empty and the formal is still missing there.
fn patch_argument<'s>(
    context: &mut Cx<'s>,
    arg: &mut Tagged<'s>,
    name: Gc<'static, Symbol>,
    method_env: Local<'s, Environment>,
    made: &mut MadePromises,
) -> R<FormalMatch> {
    let found = if handles::is_missing_argument(arg.value) {
        if handles::binds_empty_argument(context, method_env, name)? {
            return Ok(FormalMatch::Missing);
        }
        FormalMatch::Local
    } else {
        FormalMatch::Present
    };
    let promise = handles::promise(context, name.value(), method_env)?;
    made.hold(promise, method_env);
    arg.value = promise.value();
    Ok(found)
}

/// The promises NextMethod made over the environment of a method that runs in slots, each held
/// by one counted reference of its own for the length of the next method's call. Every such
/// promise counts a reference on the environment until it is forced or released, and the
/// method's frame keeps its environment past its return while a count it cannot explain
/// remains. A next method that binds the promise nowhere (a primitive) would leave it
/// unreleased, so this list releases the ones nothing else holds when the call is over.
struct MadePromises(SmallVec<[Sexp; 4]>);

impl MadePromises {
    /// Counts a reference of the list's own on `promise`, made over `environment`, when the
    /// environment stands for a frame that runs in slots.
    fn hold(&mut self, promise: Local<'_, Promise>, environment: Local<'_, Environment>) {
        // SAFETY: both are rooted, and the count keeps the promise alive until the list
        // releases it.
        unsafe {
            if environment.raw().has_gp(gp::SLOT_FRAME) {
                promise.raw().increment_refcount();
                self.0.push(promise.raw());
            }
        }
    }
}

impl Drop for MadePromises {
    fn drop(&mut self) {
        // SAFETY: each promise is live, held by the reference this list counts.
        unsafe { crate::heap().release_slots(&mut self.0) }
    }
}

/// `NextMethod` reaching the internal default, the builtin `method`, called from `caller_env`.
unsafe fn apply_next_primitive(
    method: Sexp,
    args: &[Arg],
    frame_call: Sexp,
    generic_symbol: Sexp,
    caller_env: Sexp,
) -> R<Sexp> {
    let definition = eval::builtin_def(method)?;
    // A special evaluates its arguments itself, so it gets the promises, which evaluate to
    // their values without running a value that is a call. A dispatch-or-eval special's
    // function takes values, so it gets them forced.
    let special = matches!(definition.kind, Kind::Special | Kind::InternalSpecial)
        && !definition.is_dispatch_or_eval();
    let mut forced = eval::Args::with_capacity(args.len());
    for arg in args {
        let value = if arg.value == missing_arg() || special {
            arg.value
        } else {
            value_of(arg.value)?
        };
        forced.push(Arg {
            tag: arg.tag,
            value,
        });
    }
    // The call names the default method, as in GNU R's "Error in `[.default`(x, 5)", which
    // also tells a special that dispatches internally not to dispatch again.
    let primitive_call = renamed_call(frame_call, default_name(generic_symbol)?)?;
    call_builtin(definition, primitive_call, method, &forced, caller_env)
}

// Dispatch from builtins.

/// Dispatches a builtin call on its arguments' classes, if any is an object with a method.
/// Returns `None` when the builtin itself should run.
pub unsafe fn try_builtin_dispatch(
    definition: &BuiltinDef,
    call: Sexp,
    op: Sexp,
    args: &[Arg],
    env: Sexp,
) -> R<Option<Sexp>> {
    let method_value =
        (|| {
            // From R 4.4 on, the matrix products count their arguments before they dispatch, so
            // `` `%*%`(x) `` is an error even when `x` has a method.
            if definition.generic == Generic::MatrixOps && crate::system::r_at_least(4, 4) {
                let required = if definition.name == "%*%" { 2 } else { 1 };
                let passed = args.len().min(2);
                if passed < required {
                    let noun = if passed == 1 { "argument" } else { "arguments" };
                    return Err(error_in(
                        call,
                        format!(
                            "{passed} {noun} passed to '{}' which requires at least {required}",
                            definition.name
                        ),
                    ));
                }
            }
            let Some(first) = args.first() else {
                return Ok(None);
            };
            match definition.generic {
                Generic::None => Ok(None),
                Generic::Internal if definition.name == "c" => {
                    // GNU R's `do_c` drops every `NULL` argument after the first, named or not, before
                    // it dispatches, so neither an S3 nor an S4 method sees them, and `nargs()` in the
                    // method does not count them. It then dispatches through `DispatchAnyOrEval`,
                    // which tries the S4 methods when any argument is an S4 object, not only the first.
                    let kept = |position: usize, arg: &Arg| position == 0 || arg.value != nil();
                    if args.iter().enumerate().any(|(position, arg)| {
                        kept(position, arg) && arg.value.has_gp(gp::S4_OBJECT)
                    }) {
                        // The promises pair each value with its expression in the call, which still
                        // holds the dropped arguments, so they are made before the `NULL`s go.
                        let promised: Args = promised_args(call, args)?
                            .into_iter()
                            .zip(args)
                            .enumerate()
                            .filter(|(position, (_, arg))| kept(*position, arg))
                            .map(|(_, (promise, _))| promise)
                            .collect();
                        if let Some(value) = s4_dispatch(op, call, &promised, env)? {
                            return Ok(Some(value));
                        }
                    }
                    if !first.value.is_object() {
                        return Ok(None);
                    }
                    let kept: Args = args
                        .iter()
                        .enumerate()
                        .filter(|(position, arg)| kept(*position, arg))
                        .map(|(_, arg)| *arg)
                        .collect();
                    internal_dispatch(symbols().c, call, &kept, env)
                }
                Generic::Internal => {
                    if !first.value.is_object() {
                        return Ok(None);
                    }
                    if first.value.has_gp(gp::S4_OBJECT)
                        && let Some(value) = s4_dispatch(op, call, args, env)?
                    {
                        return Ok(Some(value));
                    }
                    // `seq.int` is the primitive behind the `seq` generic, so it finds `seq` methods.
                    let generic = match definition.symbol {
                        _ if definition.name == "seq.int" => symbols().seq,
                        Some(symbol) => symbol,
                        None => values::install(definition.name)?,
                    };
                    internal_dispatch(generic, call, args, env)
                }
                Generic::Ops | Generic::MatrixOps => {
                    let any_object = args.iter().take(2).any(|arg| arg.value.is_object());
                    if !any_object {
                        return Ok(None);
                    }
                    if args
                        .iter()
                        .take(2)
                        .any(|arg| arg.value.has_gp(gp::S4_OBJECT))
                        && let Some(value) = s4_dispatch(op, call, args, env)?
                    {
                        return Ok(Some(value));
                    }
                    let group = if definition.generic == Generic::Ops {
                        "Ops"
                    } else {
                        "matrixOps"
                    };
                    group_dispatch(group, definition.name, call, args, env)
                }
                Generic::Summary => {
                    // GNU R's `fixup_NaRm` moves `na.rm` last, adding `na.rm = FALSE` when the call has
                    // none, before it looks for an object to dispatch on, so a method may declare
                    // `na.rm` without a default. The method's call holds the evaluated arguments, as
                    // `do_summary` builds it.
                    let na_rm = symbols().na_rm;
                    let Some(first) = args.iter().find(|arg| arg.tag != na_rm).copied() else {
                        return Ok(None);
                    };
                    if !first.value.is_object() {
                        return Ok(None);
                    }
                    if first.value.has_gp(gp::S4_OBJECT)
                        && let Some(value) = s4_dispatch(op, call, args, env)?
                    {
                        return Ok(Some(value));
                    }
                    let value = match args.iter().rev().find(|arg| arg.tag == na_rm) {
                        Some(arg) => arg.value,
                        None => values::scalar_logical(0)?,
                    };
                    let mut fixed: Args = args
                        .iter()
                        .filter(|arg| arg.tag != na_rm)
                        .copied()
                        .collect();
                    fixed.push(Arg { tag: na_rm, value });
                    let head = if call.kind() == SexpType::Language {
                        call.car()
                    } else {
                        op
                    };
                    let mut builder = values::PairlistBuilder::new(SexpType::Language);
                    builder.push(nil(), head)?;
                    for arg in &fixed {
                        builder.push(arg.tag, arg.value)?;
                    }
                    let fixed_call = builder.finish();
                    group_dispatch("Summary", definition.name, fixed_call, &fixed, env)
                }
                Generic::Math if matches!(definition.name, "round" | "signif") => {
                    // GNU R's `do_Math2` matches `round`'s arguments to `x` and `...` and
                    // `signif`'s to `x` and `digits`, filling in `digits = 6`, before it
                    // dispatches, and the method's call holds the matched values. So a method
                    // sees `signif(x)` as `signif(x, 6)`, and `round(digits = 1, x = x)`
                    // dispatches on `x`.
                    if !args.iter().any(|arg| arg.value.is_object()) {
                        return Ok(None);
                    }
                    let significant = definition.name == "signif";
                    let formals: &[&str] = if significant {
                        &["x", "digits"]
                    } else {
                        &["x", "..."]
                    };
                    let (matched, rest) = match_builtin_args(call, args, formals)?;
                    let Some(operand) = present(matched[0]) else {
                        return Ok(None);
                    };
                    if !operand.is_object() {
                        return Ok(None);
                    }
                    let mut fixed: Args = Args::new();
                    fixed.push(Arg {
                        tag: nil(),
                        value: operand,
                    });
                    if significant {
                        let digits = match present(matched[1]) {
                            Some(digits) => digits,
                            None => values::scalar_real(6.0)?,
                        };
                        crate::heap().root(digits);
                        fixed.push(Arg {
                            tag: nil(),
                            value: digits,
                        });
                    } else {
                        fixed.extend(rest);
                    }
                    let head = if call.kind() == SexpType::Language {
                        call.car()
                    } else {
                        op
                    };
                    let mut builder = values::PairlistBuilder::new(SexpType::Language);
                    builder.push(nil(), head)?;
                    for arg in &fixed {
                        builder.push(arg.tag, arg.value)?;
                    }
                    let fixed_call = builder.finish();
                    crate::heap().root(fixed_call);
                    if operand.has_gp(gp::S4_OBJECT)
                        && let Some(value) = s4_dispatch(op, fixed_call, &fixed, env)?
                    {
                        return Ok(Some(value));
                    }
                    group_dispatch("Math", definition.name, fixed_call, &fixed, env)
                }
                Generic::Math | Generic::Complex => {
                    if !first.value.is_object() {
                        return Ok(None);
                    }
                    if first.value.has_gp(gp::S4_OBJECT)
                        && let Some(value) = s4_dispatch(op, call, args, env)?
                    {
                        return Ok(Some(value));
                    }
                    let group = if definition.generic == Generic::Math {
                        "Math"
                    } else {
                        "Complex"
                    };
                    group_dispatch(group, definition.name, call, args, env)
                }
            }
        })()?;
    // A primitive sets visibility after it returns, whether its own code or a method ran, so
    // a method's `invisible()` does not reach the caller.
    if method_value.is_some() {
        match definition.visibility {
            Visibility::On => interp().visible = true,
            Visibility::Off => interp().visible = false,
            Visibility::Keep => {}
        }
    }
    Ok(method_value)
}

/// Where a builtin's caller looks S3 methods up.
#[derive(Clone, Copy)]
pub enum Caller {
    Env(Sexp),
    /// The slot frame whose slots the running byte code reads ([`crate::Interp::slot_owner`]),
    /// which has no environment to search.
    SlotFrame,
}

/// Whether a call of the internal generic `definition`, the primitive `op`, on `object` could
/// run a method in place of the primitive's own code. A slot frame asks before it makes its
/// environment, which only a method needs: the frame's variables are its slot names, and every
/// other name resolves from the closure's enclosure. A `true` may be wrong, since any local
/// named like a method counts whatever it holds, and the caller then dispatches as usual.
pub unsafe fn has_internal_method(
    definition: &BuiltinDef,
    op: Sexp,
    object: Sexp,
    caller: Caller,
) -> R<bool> {
    if !object.is_object() {
        return Ok(false);
    }
    let state = interp();
    if object.has_gp(gp::S4_OBJECT)
        && state.globals.allow_primitive_methods
        && (crate::methods::first_units_pending()
            || state
                .globals
                .primitive_methods
                .get(&op.primitive_index())
                .is_some_and(|entry| {
                    matches!(entry.state, MethodsState::Has | MethodsState::NeedsReset)
                }))
    {
        return Ok(true);
    }
    let generic = match definition.symbol {
        _ if definition.name == "seq.int" => symbols().seq,
        Some(symbol) => symbol,
        None => values::install(definition.name)?,
    };
    let call_env = match caller {
        Caller::Env(env) => env,
        Caller::SlotFrame => {
            let function = state.frames[state.slot_owner as usize].function.raw();
            let prefix = generic.car().bytes();
            let method_like = |name: &Sexp| {
                let name = name.car().bytes();
                name.len() > prefix.len() && name[prefix.len()] == b'.' && name.starts_with(prefix)
            };
            if crate::bytecode::frame_slot_names(function)
                .iter()
                .any(method_like)
            {
                return Ok(true);
            }
            function.tag()
        }
    };
    let classes = implicit_class_raw(object)?;
    let mut scope = method_scope(call_env, values::base_namespace())?;
    for index in 0..length(classes) {
        let name = method_name(generic, classes.element(index))?;
        if lookup_in_scope(name, &mut scope)?.is_some() {
            return Ok(true);
        }
    }
    Ok(lookup_in_scope(default_name(generic)?, &mut scope)?.is_some())
}

/// The arguments as promises that hold their values, with the call's expressions as code, as
/// GNU R passes them to a method.
unsafe fn promised_args(call: Sexp, args: &[Arg]) -> R<Args> {
    let mut expressions = if call.kind() == SexpType::Language {
        call.cdr()
    } else {
        nil()
    };
    let mut result = Args::with_capacity(args.len());
    for arg in args {
        let code = if expressions != nil() {
            let expression = expressions.car();
            expressions = expressions.cdr();
            expression
        } else {
            arg.value
        };
        let code = if code == symbols().dots {
            arg.value
        } else {
            code
        };
        let value = if arg.value == missing_arg() || arg.value.kind() == SexpType::Promise {
            arg.value
        } else {
            forced_promise(code, arg.value)?
        };
        result.push(Arg {
            tag: arg.tag,
            value,
        });
    }
    Ok(result)
}

/// S3 dispatch for a builtin that evaluated its own arguments (`$`, `$<-`, `@`, `@<-`). A call
/// named `<generic>.default` comes from `NextMethod` and runs the builtin's own code.
pub unsafe fn dispatch_builtin(
    generic: Sexp,
    call: Sexp,
    args: &[Arg],
    env: Sexp,
) -> R<Option<Sexp>> {
    if call.kind() == SexpType::Language
        && call.car().kind() == SexpType::Symbol
        && symbol_name(call.car()).ends_with(".default")
    {
        return Ok(None);
    }
    if args
        .first()
        .is_some_and(|arg| arg.value.has_gp(gp::S4_OBJECT))
        && let Some(op) = crate::builtins::primitive(&symbol_name(generic))
        && let Some(value) = s4_dispatch(op, call, args, env)?
    {
        return Ok(Some(value));
    }
    let Some(object) = args.first() else {
        return Ok(None);
    };
    let Some(found) = find_s3_method(generic, object.value, env, values::base_namespace())? else {
        return Ok(None);
    };
    activity::count(Counter::S3Dispatches);
    let mut promised = promised_args(call, args)?;
    // GNU R's `$` and `@` hand a method the name as a string that is also the code of its
    // promise, so `substitute(name)` is `"abc"` for `x$abc`, not the symbol. Only a found
    // method pays for that promise, because `self$field` on an object without one is common.
    if let (Some(name), Some(&Arg { value, .. })) = (promised.get_mut(1), args.get(1))
        && value.kind() == SexpType::String
    {
        name.value = forced_promise(value, value)?;
        crate::heap().root(name.value);
    }
    apply_internal_method(call, found, &promised, env).map(Some)
}

/// GNU R's `DispatchOrEval`, for a [`BuiltinDef::dispatch_or_eval`] special called with the
/// unevaluated `arguments`. Only the first argument is evaluated before dispatch, so a method
/// receives the others as unevaluated promises. Returns the method's value, or the evaluated
/// arguments when the primitive's own code should run.
pub unsafe fn dispatch_or_eval(
    definition: &BuiltinDef,
    call: Sexp,
    op: Sexp,
    arguments: Sexp,
    env: Sexp,
    args: &mut Args,
) -> R<Option<Sexp>> {
    let first = arguments.car();
    if arguments.kind() != SexpType::Pairlist || first == missing_arg() {
        eval::evaluate_args_into(arguments, env, true, call, args)?;
        return Ok(None);
    }
    // `x[...]` takes its object from the dots, so every argument becomes a promise up front, and
    // the first keeps its promise so a method's `substitute(x)` sees the caller's expression.
    if first == symbols().dots {
        let mut promised = Args::new();
        eval::promise_args_into(arguments, env, &mut promised)?;
        let Some(head) = promised.first() else {
            return Ok(None);
        };
        if head.value == missing_arg() {
            *args = promised;
            return Ok(None);
        }
        let object = value_of(head.value)?;
        crate::heap().root(object);
        return dispatch_promised(definition, call, op, &promised, env, args);
    }
    let object = eval::eval(first, env)?;
    crate::heap().root(object);
    dispatch_evaluated_subject(definition, call, op, arguments, object, env, args)
}

/// [`dispatch_or_eval`] after the first argument of `arguments` evaluated to `object`. A frame
/// subject runs its query here, because the query reads the other arguments as expressions.
pub unsafe fn dispatch_evaluated_subject(
    definition: &BuiltinDef,
    call: Sexp,
    op: Sexp,
    arguments: Sexp,
    object: Sexp,
    env: Sexp,
    args: &mut Args,
) -> R<Option<Sexp>> {
    if !object.is_object() {
        args.push(Arg {
            tag: arguments.tag(),
            value: object,
        });
        eval::evaluate_args_into(arguments.cdr(), env, true, call, args)?;
        return Ok(None);
    }
    if definition.name == "[" {
        let tables = interp().extensions.tables;
        if (tables.is_frame)(object) {
            return (tables.subset)(call, object, env).map(Some);
        }
    }
    let mut promised: Args = smallvec::smallvec![Arg {
        tag: arguments.tag(),
        value: forced_promise(arguments.car(), object)?,
    }];
    eval::promise_args_into(arguments.cdr(), env, &mut promised)?;
    dispatch_promised(definition, call, op, &promised, env, args)
}

/// The S3 method an object subject of the dispatch-or-eval special `definition` dispatches to,
/// looked up from `call_env`. A slot frame passes its enclosure, which answers as the frame
/// would when none of its locals is named like a method of the generic.
pub(crate) unsafe fn subject_method(
    definition: &BuiltinDef,
    object: Sexp,
    call_env: Sexp,
) -> R<Option<SubjectMethod>> {
    let _activity = activity::enter(Activity::S3Dispatch, 0);
    let classes = implicit_class_raw(object)?;
    let generic = match definition.symbol {
        Some(symbol) => symbol,
        None => values::install(definition.name)?,
    };
    let method = resolve_s3(
        generic,
        nil(),
        true,
        classes,
        call_env,
        values::base_namespace(),
    )?;
    Ok(method.map(SubjectMethod))
}

/// A method [`subject_method`] found.
pub(crate) struct SubjectMethod(S3Method);

/// Calls the method [`subject_method`] found for `object`, the evaluated subject of `call`, as
/// [`dispatch_evaluated_subject`] would from `env`: the subject as a forced promise of its
/// expression, the other arguments as promises in `env`.
pub(crate) unsafe fn apply_subject_method(
    call: Sexp,
    method: SubjectMethod,
    object: Sexp,
    env: Sexp,
) -> R<Sexp> {
    let arguments = call.cdr();
    let mut promised: Args = smallvec::smallvec![Arg {
        tag: arguments.tag(),
        value: forced_promise(arguments.car(), object)?,
    }];
    eval::promise_args_into(arguments.cdr(), env, &mut promised)?;
    let found = Found::of(method.0, env, values::base_namespace());
    let value = apply_internal_method(call, found, &promised, env)?;
    interp().visible = true;
    Ok(value)
}

unsafe fn dispatch_promised(
    definition: &BuiltinDef,
    call: Sexp,
    op: Sexp,
    promised: &Args,
    env: Sexp,
    args: &mut Args,
) -> R<Option<Sexp>> {
    let object = value_of(promised[0].value)?;
    if object.is_object() {
        // S4 methods get the promises too, as GNU R's `R_possible_dispatch` does, and an S4
        // object without one falls back to S3 methods of its class.
        let value = if object.has_gp(gp::S4_OBJECT)
            && let Some(value) = s4_dispatch_holding(op, call, promised, env)?
        {
            Some(value)
        } else if let Some(found) = find_s3_method(
            match definition.symbol {
                Some(symbol) => symbol,
                None => values::install(definition.name)?,
            },
            object,
            env,
            values::base_namespace(),
        )? {
            Some(apply_internal_method(call, found, promised, env)?)
        } else {
            None
        };
        if let Some(value) = value {
            interp().visible = true;
            return Ok(Some(value));
        }
    }
    for arg in promised {
        let value = if arg.value == missing_arg() || promise_of_missing(arg.value)? {
            missing_arg()
        } else {
            value_of(arg.value)?
        };
        crate::heap().root(value);
        args.push(Arg {
            tag: arg.tag,
            value,
        });
    }
    Ok(None)
}

/// [`s4_dispatch`] with the promises counted as referenced while it runs. Only this frame of
/// Rust holds them, so a generic that finds no method would otherwise release them with its
/// frame (clearing their values and environments), and the primitive's own fallback would then
/// force a cleared promise.
unsafe fn s4_dispatch_holding(op: Sexp, call: Sexp, promised: &Args, env: Sexp) -> R<Option<Sexp>> {
    for arg in promised {
        arg.value.increment_refcount();
    }
    let result = s4_dispatch(op, call, promised, env);
    for arg in promised {
        arg.value.decrement_refcount();
    }
    result
}

/// Whether `value` is an unforced promise of a symbol that is a missing argument where the
/// promise was made, which the primitive takes as an empty subscript.
unsafe fn promise_of_missing(mut value: Sexp) -> R<bool> {
    // The root of a chain of promises, as `eval::value_is_missing` asks.
    while value.kind() == SexpType::Promise
        && value.car() == unbound()
        && value.cdr().kind() == SexpType::Promise
    {
        value = value.cdr();
    }
    if value.kind() != SexpType::Promise || value.car() != unbound() {
        return Ok(false);
    }
    if value.tag().kind() != SexpType::Environment {
        return Ok(false);
    }
    eval::argument_is_missing(value.cdr(), eval::promise_env(value)?)
}

unsafe fn internal_dispatch(generic: Sexp, call: Sexp, args: &[Arg], env: Sexp) -> R<Option<Sexp>> {
    let object = args[0].value;
    let Some(found) = find_s3_method(generic, object, env, values::base_namespace())? else {
        return Ok(None);
    };
    activity::count(Counter::S3Dispatches);
    let promised = promised_args(call, args)?;
    apply_internal_method(call, found, &promised, env).map(Some)
}

unsafe fn apply_internal_method(call: Sexp, found: Found, promised: &[Arg], env: Sexp) -> R<Sexp> {
    let new_call = renamed_call(call, found.method_name)?;
    // GNU R evaluates the method inside a context of the builtin's own call, which shows in
    // `sys.calls()`. That context's environment is a fresh child of the caller's, as in
    // `DispatchOrEval`, so a promise of the caller (a default such as `drop = nargs() >= 3`
    // forced inside the method) still finds the caller's own frame for `nargs()` and
    // `sys.call()`.
    let context_env = values::new_env(env)?;
    crate::heap().root(context_env);
    let state = interp();
    let handlers = state.handlers.clone();
    let restarts = state.restarts.clone();
    let start = state.frame_args.len() as u32;
    state.frame_args.extend_from_slice(promised);
    state.calls_ever = state.calls_ever.wrapping_add(1);
    state.frames.push(Frame {
        call: Held::adopt(call),
        function: Held::adopt(found.method),
        env: Held::adopt(context_env),
        sys_parent: Held::adopt(env),
        args: start,
        on_exit: ThinVec::new(),
        handlers: handlers.clone(),
        restarts: restarts.clone(),
        srcref: Held::adopt(state.srcref),
        method_vars: state.method_vars.len() as u32,
        closures: state.frame_closures.len() as u32,
        slots: crate::NO_SLOTS,
        missing: 0,
        caller: crate::NO_SLOTS,
        pending: Held::adopt(nil()),
        role: crate::FrameRole::Context,
        reified_by: crate::NOT_REIFIED,
        handle_mark: crate::heap().handle_mark() as u32,
        previous_owner: state.slot_owner,
        references: state.references_used,
    });
    let depth = state.frames.len();
    let result = apply_method(new_call, found.method, promised, env, &found.vars, true);
    let state = interp();
    // The frame's saved stack, which `.addGlobHands` may have rewritten.
    crate::conditions::restore_handlers(state.frames[depth - 1].handlers.clone());
    state
        .frame_closures
        .truncate(state.frames[depth - 1].closures as usize);
    crate::truncate_frames(state, depth - 1);
    state.restarts = restarts;
    if let Ok(value) = result {
        let heap = crate::heap();
        heap.release_enclosure(context_env, value);
    }
    result
}

unsafe fn group_dispatch(
    group: &str,
    generic: &str,
    call: Sexp,
    args: &[Arg],
    env: Sexp,
) -> R<Option<Sexp>> {
    let binary = group == "Ops" || group == "matrixOps";
    let operands = if binary { args.len().min(2) } else { 1 };
    let mut found: SmallVec<[Option<Found>; 2]> = SmallVec::new();
    for arg in args.iter().take(operands) {
        if arg.value.is_object() {
            found.push(find_group_method(group, generic, arg.value, env)?);
        } else {
            found.push(None);
        }
    }
    let (_, position) = match (found.first(), found.get(1)) {
        (Some(Some(left)), Some(Some(right))) => {
            let left_name = symbol_name(left.method_name);
            let right_name = symbol_name(right.method_name);
            // GNU R lets date-time arithmetic win over `Ops.difftime`, so `time + 2 * diff`
            // shifts the time instead of warning about incompatible methods.
            let date_arithmetic = |name: &str, minus: bool| {
                name == "+.POSIXt"
                    || name == "+.Date"
                    || (minus && (name == "-.POSIXt" || name == "-.Date"))
            };
            if left.method == right.method
                || (right_name == "Ops.difftime" && date_arithmetic(&left_name, true))
            {
                (0, 0)
            } else if left_name == "Ops.difftime" && date_arithmetic(&right_name, false) {
                (1, 1)
            } else if choose_ops_method(call, args, left, right, false)? {
                (0, 0)
            } else if choose_ops_method(call, args, right, left, true)? {
                (1, 1)
            } else {
                // GNU R attributes this warning to the enclosing closure call, not the operator
                // call, so at top level it has no call at all.
                crate::conditions::warning(format!(
                    "Incompatible methods (\"{left_name}\", \"{right_name}\") for \"{generic}\""
                ))?;
                return Ok(None);
            }
        }
        (Some(Some(_)), _) => (0, 0),
        (_, Some(Some(_))) => (1, 1),
        _ => return Ok(None),
    };
    let Some(found_method) = found.into_iter().nth(position).flatten() else {
        return Ok(None);
    };
    let mut vars = found_method.vars;
    if binary {
        // `.Method` names the method for each operand, with "" for the other.
        let method_charsxp = found_method.method_name.car();
        let method_name = char_str(method_charsxp);
        // Whether the method is `<prefix>.<class>` for one of the classes.
        let names_class = |prefix: &str, classes: Sexp| {
            method_name
                .strip_prefix(prefix)
                .and_then(|rest| rest.strip_prefix('.'))
                .is_some_and(|class| {
                    (0..length(classes)).any(|index| char_str(classes.element(index)) == class)
                })
        };
        let method_vector = values::alloc(SexpType::String, operands)?;
        for index in 0..operands {
            let named = index == position
                || (operands == 2
                    && args[index].value.is_object()
                    && implicit_class_raw(args[index].value).is_ok_and(|classes| {
                        names_class(generic, classes) || names_class(group, classes)
                    }));
            let element = if named {
                method_charsxp
            } else {
                values::blank_string()
            };
            values::set_elt(method_vector, index, element);
        }
        if let Some(entry) = vars
            .iter_mut()
            .find(|(symbol, _)| *symbol == symbols().dot_method)
        {
            entry.1 = method_vector;
        }
    }
    let mut promised = promised_args(call, args)?;
    // GNU R drops the operands' names for the operator groups, so `get("*")(x = a, y = 2)`
    // reaches `Ops.class(e1, e2)` positionally.
    if binary {
        for arg in &mut promised {
            arg.tag = nil();
        }
    }
    let new_call = renamed_call(call, found_method.method_name)?;
    apply_method(new_call, found_method.method, &promised, env, &vars, true).map(Some)
}

/// Asks `chooseOpsMethod(x, y, mx, my, cl, reverse)` whether `chosen`, the method found for
/// one operand, should win over `other`, the method found for the other operand. `reverse`
/// says that `chosen` belongs to the right operand.
unsafe fn choose_ops_method(
    call: Sexp,
    args: &[Arg],
    chosen: &Found,
    other: &Found,
    reverse: bool,
) -> R<bool> {
    let (Some(left), Some(right)) = (args.first(), args.get(1)) else {
        return Ok(false);
    };
    let (x, y) = if reverse {
        (right.value, left.value)
    } else {
        (left.value, right.value)
    };
    let function = eval::find_fun(
        values::install("chooseOpsMethod")?,
        values::base_namespace(),
    )?;
    let reverse = values::scalar_bool(reverse)?;
    crate::heap().root(reverse);
    let chooser_call = values::lcons(values::install("chooseOpsMethod")?, nil())?;
    crate::heap().root(chooser_call);
    let chooser_args =
        [x, y, chosen.method, other.method, call, reverse].map(|value| Arg { tag: nil(), value });
    let answer = eval::apply(chooser_call, function, &chooser_args, values::global_env())?;
    Ok(values::as_logical_scalar(answer) == 1)
}

unsafe fn find_group_method(
    group: &str,
    generic: &str,
    object: Sexp,
    env: Sexp,
) -> R<Option<Found>> {
    let _activity = activity::enter(Activity::S3Dispatch, 0);
    let classes = implicit_class_raw(object)?;
    let def_env = values::base_namespace();
    let generic = values::install(generic)?;
    let group = values::install(group)?;
    let method = resolve_s3(generic, group, false, classes, env, def_env)?;
    Ok(method.map(|method| Found::of(method, env, def_env)))
}

// S4.

/// What the methods package set up for one primitive with `setGeneric` or `setMethod`.
pub struct PrimitiveMethods {
    pub state: MethodsState,
    /// The generic function, a closure.
    pub generic: Sexp,
    /// The methods table `quick_method_check` searches.
    pub methods: Sexp,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MethodsState {
    None,
    NeedsReset,
    Has,
    Suppressed,
}

/// `R_set_prim_method`: `code` is one of `"clear"`, `"reset"`, `"set"` and `"suppress"`.
pub fn set_primitive_methods(
    op: Local<'_>,
    code: &str,
    generic: Local<'_>,
    methods: Local<'_>,
) -> R<()> {
    let state = match code {
        "clear" => MethodsState::None,
        "reset" => MethodsState::NeedsReset,
        "set" => MethodsState::Has,
        "suppress" => MethodsState::Suppressed,
        _ => {
            return Err(error(format!(
                "invalid primitive methods code (\"{code}\"): should be \"clear\", \"reset\", \"set\", or \"suppress\""
            )));
        }
    };
    let Some(index) = handles::primitive_index(op) else {
        return Err(error("invalid object: must be a primitive function"));
    };
    // The table is traced, so the generic and the methods table it holds stay alive.
    let table = &mut interp().globals.primitive_methods;
    match state {
        MethodsState::None => {
            table.remove(&index);
        }
        MethodsState::Suppressed => {
            if let Some(entry) = table.get_mut(&index) {
                entry.state = state;
            }
        }
        MethodsState::Has | MethodsState::NeedsReset => {
            let generic_type = generic.r_type();
            if generic_type != SexpType::Nil && generic_type != SexpType::Closure {
                return Err(error(format!(
                    "the formal definition of a primitive generic must be a function object (got type '{}')",
                    generic_type.name()
                )));
            }
            let entry = table.entry(index).or_insert(PrimitiveMethods {
                state,
                generic: nil(),
                methods: nil(),
            });
            entry.state = state;
            if generic_type != SexpType::Nil {
                entry.generic = generic.raw();
            }
            if methods.r_type() != SexpType::Nil {
                entry.methods = methods.raw();
            }
        }
    }
    Ok(())
}

/// The generic and methods table the methods package set for primitive `op`, if any.
pub fn primitive_methods<'a>(
    _context: &'a Cx<'_>,
    op: impl Pointer<Value>,
) -> Option<(Gc<'a>, Gc<'a>)> {
    let index = handles::primitive_index(op)?;
    let entry = interp()
        .globals
        .primitive_methods
        .get(&index)
        .filter(|entry| entry.state != MethodsState::None)?;
    // SAFETY: the interpreter's globals are traced, and the borrow of the context lets nothing
    // change the table or collect before the values are used.
    Some(unsafe { (Gc::adopt(entry.generic), Gc::adopt(entry.methods)) })
}

/// `R_possible_dispatch`: dispatches primitive `op` through the methods package when it made
/// the primitive generic. `None` means the primitive's own code runs.
pub unsafe fn s4_dispatch(op: Sexp, call: Sexp, args: &[Arg], env: Sexp) -> R<Option<Sexp>> {
    if !interp().globals.allow_primitive_methods {
        return Ok(None);
    }
    // A package loader may hold back methods for this primitive, which set up its dispatch
    // when they run. They apply only to objects of the classes held back with them, and an
    // argument not yet evaluated cannot be one of those. A special such as `[` passes its
    // arguments as promises, the first already forced, so that one's value is what counts.
    if crate::methods::first_units_pending() {
        let classes: Vec<&[u8]> = args
            .iter()
            .map(|arg| {
                if arg.value.kind() == SexpType::Promise {
                    arg.value.car()
                } else {
                    arg.value
                }
            })
            .filter(|value| {
                *value != unbound()
                    && value.kind() != SexpType::Promise
                    && value.has_gp(gp::S4_OBJECT)
            })
            .filter_map(|value| {
                let class = get_attr(value, symbols().class);
                (class.kind() == SexpType::String && length(class) > 0)
                    .then(|| class.element(0).bytes())
            })
            .collect();
        if !classes.is_empty() {
            let name = values::primitive_name(op);
            handles::with(|context| {
                crate::methods::force_deferred(
                    context,
                    name.as_bytes(),
                    crate::methods::Lookup::Primitive(&classes),
                )
            })?;
        }
    }
    let Some(entry) = interp()
        .globals
        .primitive_methods
        .get(&op.primitive_index())
    else {
        return Ok(None);
    };
    if !matches!(entry.state, MethodsState::Has | MethodsState::NeedsReset) {
        return Ok(None);
    }
    let (generic, methods) = (entry.generic, entry.methods);
    if generic.kind() != SexpType::Closure {
        return Ok(None);
    }
    let promised = promised_args(call, args)?;
    if methods != nil()
        && let Some(method) = handles::with_result(|context| {
            let generic = handles::held(context, generic);
            let methods = handles::held(context, methods);
            let arguments = handles::tagged(context, &promised);
            match crate::methods::signature_arguments(context, arguments, generic)? {
                Some(arguments) => {
                    crate::methods::quick_method_check(context, arguments, methods, generic)
                        .map(|method| Some(method.raw()))
                }
                None => Ok(None),
            }
        })?
    {
        match method.kind() {
            // The default method of an internal generic such as `as.vector` stands for the
            // internal code itself; calling it would dispatch again.
            SexpType::Closure if values::inherits(method, "internalDispatchMethod") => {
                return Ok(None);
            }
            // As in GNU R, a method called straight from the table sees `.Generic` as the
            // primitive's name, which a group method such as `Summary`'s needs.
            SexpType::Closure => {
                let vars = cached_method_vars(method, generic)?;
                let value = apply_closure(call, method, &promised, env, Some(&vars))?;
                return Ok(Some(value));
            }
            // The table holds the primitive itself where its own code is the method.
            SexpType::Builtin | SexpType::Special => return Ok(None),
            _ => {}
        }
    }
    let value = apply_closure(call, generic, &promised, env, None)?;
    if value == symbols().deferred_default_marker {
        return Ok(None);
    }
    Ok(Some(value))
}

/// The dispatch variables a method found in the generic's cache sees, the ones `R_execMethod`
/// copies from the generic's frame when dispatch goes through `standardGeneric`: a method
/// inherited from a group generic such as `Summary` reads `.Generic` to learn which member ran.
unsafe fn cached_method_vars(method: Sexp, generic: Sexp) -> R<Vec<(Sexp, Sexp)>> {
    let mut vars = Vec::with_capacity(4);
    let symbols = symbols();
    let generic_symbol = symbols.dot_generic;
    let name = eval::find_var(generic_symbol, generic.tag())?;
    if name != unbound() {
        vars.push((generic_symbol, value_of(name)?));
    }
    vars.push((symbols.dot_method, method));
    for (name, slot) in [
        (symbols.dot_defined, symbols.defined),
        (symbols.dot_target, symbols.target),
    ] {
        let value = get_attr(method, slot);
        if value != nil() {
            vars.push((name, value));
        }
    }
    Ok(vars)
}

fn do_is_methods_dispatch_on<'s>(
    context: &mut Cx<'s>,
    _arguments: &handles::Args<'_, 's>,
) -> R<Local<'s>> {
    handles::logical_constant(context, i32::from(interp().globals.methods_dispatch))
}

/// `standardGeneric("f")`: hands the call to the dispatcher the methods package installed.
pub unsafe fn do_standard_generic(call: &Call<'_>) -> R<Sexp> {
    if !interp().globals.methods_dispatch {
        return Err(call
            .error("standardGeneric called without 'methods' dispatch enabled (will be ignored)"));
    }
    let tag = call.args.first().map_or(nil(), |argument| argument.tag);
    if tag != nil() && !matches!(&*values::symbol_name(tag), "" | "f") {
        return Err(call.error(format!(
            "supplied argument name '{}' does not match 'f'",
            values::symbol_name(tag)
        )));
    }
    let name = call.arg(0);
    if name.kind() != SexpType::String
        || length(name) == 0
        || values::string_elt(name, 0).bytes().is_empty()
    {
        return Err(
            call.error("argument to 'standardGeneric' must be a non-empty character string")
        );
    }
    // From a generic on its slots, a method its site holds runs on the generic's slots, and
    // tier 0 enters it in place of this call wherever its loop can
    // (`bytecode::standard_generic_in_place`).
    if let Some(position) = call.slot_frame()
        && let Some(selected) = handles::with(|context| {
            let name = handles::held(context, name);
            crate::methods::select_in_slots(context, name, position)
        })?
        && let Some(entered) =
            eval::enter_method(position, selected.method, &selected.vars, selected.standard)?
    {
        let slots = crate::bytecode::slot_count(entered.value);
        let header = entered.header as usize;
        let result =
            eval::on_large_stack(|| crate::bytecode::run_slots(selected.method, header, slots));
        return eval::leave(entered.depth as usize, result);
    }
    let env = call.env()?;
    // A second argument is the generic itself.
    let generic = match call.args.get(1) {
        Some(generic) => generic.value,
        None => this_generic(name)?,
    };
    if generic == nil() {
        return Err(error(format!(
            "call to standardGeneric(\"{}\") apparently not from the body of that generic function",
            values::string_at(name, 0).unwrap_or_default()
        )));
    }
    handles::with_result(|context| {
        let name = handles::held(context, name);
        let env = handles::held(context, env);
        let generic = handles::held(context, generic);
        crate::methods::dispatch_generic(context, name, env, generic).map(Local::raw)
    })
}

/// The innermost function on the call stack whose `generic` attribute names `name`, which is
/// how `standardGeneric` finds the generic it was called from.
unsafe fn this_generic(name: Sexp) -> R<Sexp> {
    let wanted = values::string_elt(name, 0);
    if wanted == values::na_string() {
        return Ok(nil());
    }
    let wanted = wanted.bytes();
    for frame in interp().frames.iter().rev() {
        let function = frame.function.raw();
        if function.kind() != SexpType::Closure {
            continue;
        }
        let attribute = get_attr(function, symbols().generic);
        if attribute.kind() == SexpType::String
            && length(attribute) > 0
            && let string = values::string_elt(attribute, 0)
            && string != values::na_string()
            && string.bytes() == wanted
        {
            return Ok(function);
        }
    }
    Ok(nil())
}

fn do_set_s4_object<'s>(context: &mut Cx<'s>, arguments: &handles::Args<'_, 's>) -> R<Local<'s>> {
    let flag = handles::strict_flag(context, arguments, 1)?;
    let complete = handles::integer_scalar_warning(context, arguments.value(2))?;
    if complete == crate::NA_INTEGER {
        return Err(error("invalid 'complete' argument"));
    }
    as_s4(context, arguments.value(0), flag, complete)
}

/// `object` with its S4 bit set (`flag`) or cleared, GNU R's `asS4`. A `complete` other than 0
/// clears it by turning the object into the S3 object it holds. When it holds none, 1 is an error
/// and any other value leaves the object as it is.
pub fn as_s4<'s>(
    context: &mut Cx<'s>,
    object: Local<'s>,
    flag: bool,
    complete: i32,
) -> R<Local<'s>> {
    if is_s4(object) == flag {
        return Ok(object);
    }
    let mut changed = attributes_unshared(context, object)?;
    if flag {
        handles::mark_s4(context, &mut changed);
        return Ok(changed.finish());
    }
    if complete != 0 {
        if object.r_type() == SexpType::Object {
            let data = context.root(crate::subset::s4_data_part(context, object));
            if data.r_type() != SexpType::Nil && !is_s4(data) {
                return Ok(data);
            }
            if complete != 1 {
                return Ok(changed.finish());
            }
            let class = class_of(context, object)?;
            let class = handles::first_string(context, class).unwrap_or_default();
            return Err(error(format!(
                "object of class \"{class}\" does not correspond to a valid S3 object"
            )));
        }
        let s3_class = handles::install_bytes(context, b".S3Class")?;
        let class = context.root(get_attribute(context, object, s3_class));
        set_class(context, &mut changed, class)?;
        handles::remove_attribute(context, &mut changed, s3_class);
    }
    handles::unmark_s4(context, &mut changed);
    Ok(changed.finish())
}

// The class builtins.

fn do_is_s4<'s>(context: &mut Cx<'s>, arguments: &handles::Args<'_, 's>) -> R<Local<'s>> {
    handles::logical_constant(context, i32::from(is_s4(arguments.value(0))))
}

fn do_set_old_class<'s>(context: &mut Cx<'s>, arguments: &handles::Args<'_, 's>) -> R<Local<'s>> {
    let mut object = attributes_unshared(context, arguments.value(0))?;
    let value = arguments.value(1);
    // GNU R removes the attribute for any zero-length value before it checks the type.
    if !matches!(value.r_type(), SexpType::Nil | SexpType::String)
        && handles::length(context, value) != 0
    {
        return Err(arguments.error("attempt to set invalid 'class' attribute"));
    }
    refuse_factor_class(context, object.get(), value, arguments)?;
    set_class(context, &mut object, value)?;
    Ok(object.finish())
}

/// Fails when `classes` would make a factor of an object that is not an integer vector, whose
/// elements could not be read as codes.
fn refuse_factor_class<'s>(
    context: &mut Cx<'s>,
    object: Local<'s>,
    classes: Local<'s>,
    arguments: &handles::Args<'_, 's>,
) -> R<()> {
    if object.r_type() != SexpType::Integer && names_factor(context, classes)? {
        return Err(arguments.error("adding class \"factor\" to an invalid object"));
    }
    Ok(())
}

/// The error of giving class `"matrix"` to an object of `dimensions` dimensions.
fn matrix_class_refused(dimensions: usize) -> String {
    format!(
        "invalid to set the class to matrix unless the dimension attribute is of length 2 (was {dimensions})"
    )
}

/// Sets the class attribute, keeping the object bit in step.
pub unsafe fn set_class_attribute(object: Sexp, value: Sexp) -> R<()> {
    if value == nil() || length(value) == 0 {
        values::remove_attr(object, symbols().class);
        object.set_object(false);
    } else {
        values::set_attr(object, symbols().class, value)?;
        object.set_object(true);
    }
    Ok(())
}

fn do_set_class<'s>(context: &mut Cx<'s>, arguments: &handles::Args<'_, 's>) -> R<Local<'s>> {
    let object = arguments.value(0);
    let value = arguments.value(1);
    if object.r_type() == SexpType::Nil {
        // Removing the class of NULL is a no-op, which `arima` relies on.
        if value.r_type() == SexpType::Nil {
            return Ok(null());
        }
        return Err(arguments.error("attempt to set an attribute on NULL"));
    }
    let mut object = attributes_unshared(context, object)?;
    if value.r_type() == SexpType::Nil
        || (value.r_type() == SexpType::String && handles::length(context, value) == 0)
    {
        set_class(context, &mut object, null())?;
        return Ok(object.finish());
    }
    // Any other vector, such as `class(x) <- 1L`, names the class by its text, as in GNU R.
    let value = handles::coerce(context, value, SexpType::String)?;
    let classes = match dense::<Str>(context, value)? {
        Some(classes) if !classes.is_empty() => classes,
        _ => return Err(arguments.error("attempt to set invalid 'class' attribute")),
    };
    refuse_factor_class(context, object.get(), classes.value(), arguments)?;
    let count = classes.len();
    // The implicit class names are ASCII, so their bytes compare whatever the encoding mark.
    // A matrix's implicit class, as `class(m)` reports it, is no attribute either.
    if count == 2
        && classes.get(context, 0).bytes() == b"matrix"
        && classes.get(context, 1).bytes() == b"array"
    {
        let dimensions = handles::dims(context, object.get()).map_or(0, |dims| dims.len());
        if dimensions != 2 {
            return Err(arguments.error(matrix_class_refused(dimensions)));
        }
        set_class(context, &mut object, null())?;
        return Ok(object.finish());
    }
    if count == 1 {
        let kind = object.get().r_type();
        let implicit = match classes.get(context, 0).bytes() {
            b"numeric" => Implicit::Numeric,
            b"matrix" => Implicit::Matrix,
            b"array" => Implicit::Array,
            name if name == handles::type_name(object.get()).as_bytes()
                && kind != SexpType::Real =>
            {
                Implicit::Own
            }
            b"integer" => Implicit::Coerce(SexpType::Integer),
            b"double" => Implicit::Coerce(SexpType::Real),
            b"character" => Implicit::Coerce(SexpType::String),
            b"logical" => Implicit::Coerce(SexpType::Logical),
            b"complex" => Implicit::Coerce(SexpType::Complex),
            b"list" => Implicit::Coerce(SexpType::List),
            b"raw" => Implicit::Coerce(SexpType::Raw),
            _ => Implicit::None,
        };
        // Setting an implicit class removes the attribute, or coerces.
        match implicit {
            Implicit::Numeric => {
                set_class(context, &mut object, null())?;
                if !matches!(kind, SexpType::Integer | SexpType::Real) {
                    return handles::coerce(context, object.finish(), SexpType::Real);
                }
                return Ok(object.finish());
            }
            Implicit::Matrix | Implicit::Array => {
                let dimensions = handles::dims(context, object.get()).map(|dims| dims.len());
                if matches!(implicit, Implicit::Matrix) && dimensions != Some(2) {
                    return Err(arguments.error(matrix_class_refused(dimensions.unwrap_or(0))));
                }
                if dimensions.is_none() {
                    return Err(arguments.error(
                        "cannot set class to \"array\" unless the dimension attribute has length > 0",
                    ));
                }
                set_class(context, &mut object, null())?;
                return Ok(object.finish());
            }
            Implicit::Own => {
                set_class(context, &mut object, null())?;
                return Ok(object.finish());
            }
            Implicit::Coerce(kind) => {
                set_class(context, &mut object, null())?;
                return handles::coerce(context, object.finish(), kind);
            }
            Implicit::None => {}
        }
    }
    set_class(context, &mut object, value)?;
    Ok(object.finish())
}

/// What `class(x) <- name` does for a class `x` has implicitly.
enum Implicit {
    Numeric,
    Matrix,
    Array,
    Own,
    Coerce(SexpType),
    None,
}

fn do_unclass<'s>(context: &mut Cx<'s>, arguments: &handles::Args<'_, 's>) -> R<Local<'s>> {
    let object = arguments.value(0);
    let class = get_attribute(context, object, symbol(|symbols| symbols.class));
    if class.r_type() == SexpType::Nil {
        return Ok(object);
    }
    match object.r_type() {
        SexpType::Environment => return Err(arguments.error("cannot unclass an environment")),
        SexpType::ExternalPtr => {
            return Err(arguments.error("cannot unclass an external pointer"));
        }
        _ => {}
    }
    // Unlike a replacement function, unclass may not reuse a value any variable still holds:
    // `lapply(unclass(x), f, oldClass(x))` reads the class of `x` afterwards.
    let mut copy = match unreferenced(object) {
        Some(object) => object,
        None => attribute_copy(context, object)?,
    };
    set_class(context, &mut copy, null())?;
    Ok(copy.finish())
}
