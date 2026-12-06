//! The methods package's native core: class queries, object creation and validation.
//!
//! GNU R's methods package is R code over a few C routines, and its per-call cost is that R
//! code: `new()` runs about forty R calls before it returns. Each function this module speeds up
//! keeps its R body, and when the methods namespace loads, [`install_fast_paths`] puts a native fast path
//! (`methods_core.R`) in front of it. A fast path either does the function's whole work, with the
//! same value and the same effects, or returns without any observable effect and lets the R body
//! run. So it bails out wherever it would have to run R code someone could observe (a validity
//! method, a coerce method, a user's `initialize` method, a promise that is not a plain value),
//! raise a condition, or look a class up past the class cache. The R bodies follow one GNU R
//! release, so a fast path goes in front of a function only when that function is exactly the
//! code the fast path was made from, recognised by its hash.

use {
    crate::{
        builtins::{BuiltinDef, internal},
        eval,
        handles::{
            self, Args, Binding, Chars, Closure, Cx, Environment, Gc, Integer, Language, List,
            Local, Owned, Pairlist, Pointer, Promise, Real, Str, Symbol, safe,
        },
        interp,
        session::FNV_OFFSET,
        unwind::{R, error},
        values,
    },
    heap::object::{Sexp, SexpType, gp},
    rustc_hash::FxHashSet,
    smallvec::SmallVec,
};

/// Returns `false` from a fast path so the R body runs, noting why for the fallback report of a
/// definition (see `report_fallback`). `RY_TRACE_METHODS_BAILS` prints every bail, of the
/// definition fast paths and the others, with its source line.
macro_rules! bail {
    ($skip:expr) => {
        bail!($skip, "")
    };
    ($skip:expr, $reason:expr) => {{
        note_bail(line!(), $reason);
        return Ok($skip);
    }};
}

thread_local! {
    static LAST_BAIL: std::cell::Cell<(u32, &'static str)> = const { std::cell::Cell::new((0, "")) };
}

fn note_bail(line: u32, reason: &'static str) {
    if trace_bails() {
        eprintln!("methods fast path bails at methods_core.rs:{line} {reason}");
    }
    LAST_BAIL.with(|last| last.set((line, reason)));
}

fn trace_bails() -> bool {
    static TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *TRACE.get_or_init(|| std::env::var_os("RY_TRACE_METHODS_BAILS").is_some())
}

/// Reports a definition that runs the methods package's R code instead of its fast path, which
/// is many times slower, when load reports are on: `options(ry.load.verbose = TRUE)` or
/// `RY_LOAD_VERBOSE=true`. The report names the definition, the reason, and the bail's source
/// line for a contributor.
/// The line `LAST_BAIL` holds for a fallback the caller has already reported.
const UNREPORTED: u32 = u32::MAX;

pub const BUILTINS: &[BuiltinDef] = &[
    internal("ryS4New", 1, safe!(do_new)),
    internal("ryS4Initialize", 1, safe!(do_initialize)),
    internal("ryS4Valid", 2, safe!(do_valid)),
    internal("ryS4Is", 2, safe!(do_is)),
    internal("ryS4Extends", 1, safe!(do_extends)),
    internal("ryS4SetGeneric", 1, safe!(do_set_generic)),
    internal("ryS4SetMethod", 1, safe!(do_set_method)),
    internal("ryS4SetClass", 1, safe!(do_set_class)),
    internal(
        "ryS4CheckGroupSigLength",
        1,
        safe!(do_check_group_sig_length),
    ),
    internal("ryS4SetClassUnion", 1, safe!(do_set_class_union)),
    internal("ryS4CacheMetaData", 1, safe!(do_cache_meta_data)),
    internal("ryS4CacheGeneric", 2, safe!(do_cache_generic)),
];

/// The methods package's functions that get a fast path, with the [`stable_hash`] of the formals
/// and body each was made from, one per supported version of the package (ry's bundled base R
/// and the GNU R versions `R_HOME` may name). `initialize` is the default method of the
/// `initialize` generic. Setting `RY_PRINT_FAST_PATH_HASHES` prints the hashes of the loaded ones,
/// for updating this together with `methods_core.R` and the fast paths.
const FAST_PATHS: &[(&str, &[u64])] = &[
    ("new", &[0xed04_11d7_4c52_3b14]),
    ("initialize", &[0x0cbc_a8bc_242d_4840]),
    ("validObject", &[0x8f82_3d83_2f02_0ff0]),
    ("is", &[0xa975_8041_9461_37c4, 0x4826_09db_60cf_b7e5]),
    ("extends", &[0x244f_7420_923b_771e]),
    ("setGeneric", &[0xbaa0_ee27_203e_a2f4]),
    ("setMethod", &[0x7cc6_fd5c_68e7_5d79]),
    ("setClass", &[0x3a03_d885_5064_d505]),
    (".checkGroupSigLength", &[0x83f1_310d_2df4_2522]),
    ("setClassUnion", &[0x432d_d49c_dabe_37aa]),
    ("cacheMetaData", &[0xacce_736a_7865_842c]),
];

/// The [`stable_hash`] of `checkAtAssignment`, per supported version of the package. It gets no
/// prologue: `@<-` answers for it without calling it (`subset::slot_accepts`).
const CHECK_AT_ASSIGNMENT: &[u64] = &[0x15ad_4bda_a44c_c570];

/// The version of GNU R that ry's bundled base R is built from. Its methods package is the one
/// every fast path must match, so a fast path that does not install there is an error rather
/// than a silent loss of speed.
pub(crate) const BUNDLED_VERSION: &str = include_str!("../../../tools/base-r/VERSION");

/// Puts the fast paths of `methods_core.R` in front of the functions of the methods namespace
/// `namespace` they were made for, changing each closure in place so that every reference to it
/// gets the fast path. On the bundled version of the package every fast path must install.
pub fn install_fast_paths<'s>(context: &mut Cx<'s>, namespace: Local<'s, Environment>) -> R<()> {
    let prologues = handles::eval_text(context, include_str!("methods_core.R"), namespace)?;
    let templates = handles::eval_text(context, METHODS_TEMPLATES, namespace)?;
    interp().globals.methods_templates = templates.raw();
    let version = handles::eval_text(context, ".__NAMESPACE__.$spec[[\"version\"]]", namespace)?;
    let bundled = crate::methods::strings(context, version)?.is_some_and(|version| {
        !version.is_empty()
            && !handles::is_na(version.get(context, 0))
            && first(context, version) == BUNDLED_VERSION.trim().as_bytes()
    });
    let names = names_strings(context, prologues)?;
    let print = std::env::var_os("RY_PRINT_FAST_PATH_HASHES").is_some();
    let mut missed = Vec::new();
    for index in 0..handles::length(context, prologues) {
        let Some(names) = names.filter(|names| index < names.len()) else {
            continue;
        };
        let text = names.get(context, index);
        if handles::is_na(text) {
            continue;
        }
        let name = String::from_utf8_lossy(text.bytes()).into_owned();
        let closures = if name == "initialize" {
            default_initialize_methods(context, namespace)?
        } else {
            let symbol = handles::install_bytes(context, name.as_bytes())?;
            crate::methods::frame_forced(context, namespace, symbol)?
                .into_iter()
                .collect()
        };
        let expected = FAST_PATHS
            .iter()
            .find(|(known, _)| *known == name)
            .map_or(&[][..], |&(_, hashes)| hashes);
        let prologue = handles::item(context, prologues, index)?;
        let mut prologue_hash = FNV_OFFSET;
        handles::stable_hash(context, prologue, &mut prologue_hash);
        let (mut seen, mut installed) = (false, false);
        for closure in closures {
            let Some(closure) = closure.downcast::<Closure>() else {
                continue;
            };
            seen = true;
            let Some(source) = handles::closure_source(closure.read(context)) else {
                continue;
            };
            let mut body = context.root(source);
            // ry builds its bundled base R itself, so the methods namespace it saved holds the
            // closures with their fast paths already in front: hash the original body behind it.
            // A fast path saved by an older `methods_core.R` is replaced, so editing a fast path
            // needs no rebuild of base R.
            let mut already = false;
            if let Some([(_, statement), (_, original)]) = call_args::<2>(context, body, "{")? {
                let mut statement_hash = FNV_OFFSET;
                handles::stable_hash(context, statement, &mut statement_hash);
                if statement_hash == prologue_hash {
                    body = original;
                    already = true;
                } else if calls_fast_path(statement.read(context)) {
                    body = original;
                }
            }
            let formals = context.root(closure.read(context).formals());
            let mut hash = FNV_OFFSET;
            handles::stable_hash(context, formals, &mut hash);
            handles::stable_hash(context, body, &mut hash);
            if print {
                eprintln!("{name} {hash:#018x}");
            }
            if !expected.contains(&hash) {
                continue;
            }
            if !already {
                let brace = symbol_named(context, b"{")?;
                let tail = handles::cons(context, handles::null(), body, handles::null())?;
                let statements = handles::cons(context, handles::null(), prologue, tail)?;
                let block = handles::language(context, brace.value(), statements)?;
                handles::set_closure_body(context, closure, block.value());
            }
            installed = true;
        }
        // The source build of the package calls this before it defines its generics, so
        // `initialize` may have no methods yet; that is not a miss.
        if seen && !installed {
            missed.push(name);
        }
    }
    let check = crate::methods::frame_forced(
        context,
        namespace,
        known(|symbols| symbols.check_at_assignment),
    )?;
    if let Some(check) = check.and_then(|check| check.downcast::<Closure>()) {
        let formals = context.root(check.read(context).formals());
        let body = handles::closure_source(check.read(context)).map(|body| context.root(body));
        let mut hash = FNV_OFFSET;
        handles::stable_hash(context, formals, &mut hash);
        if let Some(body) = body {
            handles::stable_hash(context, body, &mut hash);
        }
        if print {
            eprintln!("checkAtAssignment {hash:#018x}");
        }
        if CHECK_AT_ASSIGNMENT.contains(&hash) {
            interp().globals.answered_slot_check = check.raw();
        } else {
            missed.push("checkAtAssignment".into());
        }
    }
    if bundled && !missed.is_empty() {
        return Err(error(format!(
            "the native fast paths for {} do not match ry's bundled methods package; update \
             FAST_PATHS or CHECK_AT_ASSIGNMENT in methods_core.rs (RY_PRINT_FAST_PATH_HASHES=1 prints the hashes)",
            missed.join(", ")
        )));
    }
    Ok(())
}

/// Whether `expression` calls one of the `.Internal(ryS4...)` fast paths, which marks the first
/// statement of a body as a fast path an older ry put there.
fn calls_fast_path(expression: Gc<'_>) -> bool {
    let Some(call) = expression.downcast::<Language>() else {
        return false;
    };
    if call
        .head()
        .is(handles::symbol(|symbols| symbols.dot_internal))
        && call
            .rest()
            .downcast::<Pairlist>()
            .and_then(|argument| argument.head().downcast::<Language>())
            .and_then(|inner| inner.head().downcast::<Symbol>())
            .is_some_and(|function| function.name().bytes().starts_with(b"ryS4"))
    {
        return true;
    }
    let mut cell = call.rest();
    while let Some(pair) = cell.downcast::<Pairlist>() {
        if calls_fast_path(pair.head()) {
            return true;
        }
        cell = pair.rest();
    }
    false
}

/// Every method of the `initialize` generic the namespace holds: the generic's `default` slot
/// and every entry of its methods tables. Inherited dispatch caches a copy of the default method
/// per class (with its own `target`), and the saved namespace already holds such copies, so the
/// caller picks the default method's copies out by their hash.
fn default_initialize_methods<'s>(
    context: &mut Cx<'s>,
    namespace: Local<'s, Environment>,
) -> R<Vec<Local<'s>>> {
    let initialize = symbol_named(context, b"initialize")?;
    let Some(generic) = crate::methods::frame_forced(context, namespace, initialize)?
        .and_then(|generic| generic.downcast::<Closure>())
    else {
        return Ok(Vec::new());
    };
    let default = context.root(handles::get_attribute(
        context,
        generic,
        handles::symbol(|symbols| symbols.default),
    ));
    let mut methods = vec![default];
    let table = symbol_named(context, b".__T__initialize:methods")?;
    let mut tables = vec![crate::methods::frame_forced(context, namespace, table)?];
    let environment = context.root(generic.read(context).environment());
    for name in [&b".MTable"[..], b".AllMTable"] {
        let symbol = symbol_named(context, name)?;
        tables.push(crate::methods::frame_forced(context, environment, symbol)?);
    }
    for table in tables.into_iter().flatten() {
        let Some(table) = table.downcast::<Environment>() else {
            continue;
        };
        for symbol in handles::bound_symbols(context, table, true) {
            let Some(method) = quiet_value(context, symbol, table)? else {
                continue;
            };
            if !methods.iter().any(|known| known.is(method)) {
                methods.push(method);
            }
        }
    }
    Ok(methods)
}

// The fast paths. A frame is the environment of the R function whose body the fast path
// stands in front of.

/// `new(Class, ...)`: binds `ClassDef` and `value` in the frame of `new`, as its body would,
/// when the class cache has the class, so that `new` goes on to call `initialize(value, ...)`.
fn do_new<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let frame = frame_argument(args, 0)?;
    let class_symbol = symbol_named(context, b"Class")?;
    let Some(class) = quiet_value(context, class_symbol, frame)? else {
        return handles::logical_constant(context, 0);
    };
    if class.r_type() != SexpType::String && !handles::is_s4(class) {
        return handles::logical_constant(context, 0);
    }
    let Some(definition) = cached_class(context, class)? else {
        return handles::logical_constant(context, 0);
    };
    let is_virtual = slot(context, definition, known(|symbols| symbols.virtual_))?;
    if handles::logical_scalar(context, is_virtual) != 0 {
        return handles::logical_constant(context, 0);
    }
    let value = crate::methods::new_object_copying(context, definition, false)?;
    let class_definition = symbol_named(context, b"ClassDef")?;
    eval::define_variable(context, class_definition, definition, frame)?;
    eval::define_variable(context, known(|symbols| symbols.value), value, frame)?;
    handles::logical_constant(context, 1)
}

/// The default `initialize` method. Unnamed arguments are taken last first: one of the object's
/// own class replaces it, and one of the class's data part goes through the data-part replacement
/// method `as<-` finds cached for it. Named arguments then set slots on a copy, and the method
/// binds the result as `.Object` and calls `validObject(.Object)` from its own frame, as the R code
/// does.
fn do_initialize<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let frame = frame_argument(args, 0)?;
    let done = handles::logical_constant(context, 1)?;
    let skip = handles::logical_constant(context, 0)?;
    let object_symbol = symbol_named(context, b".Object")?;
    let Some(mut object) = quiet_value(context, object_symbol, frame)? else {
        bail!(skip);
    };
    let list = symbol_named(context, b"list")?;
    let dots = handles::cons(
        context,
        handles::null(),
        known(|symbols| symbols.dots).value(),
        handles::null(),
    )?;
    let list_dots = handles::language(context, list.value(), dots)?;
    let arguments = handles::evaluate(context, list_dots.value(), frame)?;
    if handles::length(context, arguments) == 0 {
        return Ok(done);
    }
    let Some(elements) = arguments.standard::<List>() else {
        bail!(skip);
    };
    let classes = class_names(context, object)?;
    if classes.len() != 1 {
        bail!(skip);
    }
    let class_name = first_copy(context, classes);
    if is_basic_class(context, &class_name)? {
        bail!(skip);
    }
    let Some(definition) = cached_class(context, classes.value())? else {
        bail!(skip);
    };
    let names = names_strings(context, arguments)?;
    let slots = slot(context, definition, known(|symbols| symbols.slots))?;
    let Some(slot_list) = slots.standard::<List>() else {
        bail!(skip);
    };
    let slot_names = names_strings(context, slots)?;
    let package = slot(context, definition, known(|symbols| symbols.package))?;
    let data_class = element(context, slots, b".Data")?;

    let mut supers = Vec::new();
    for index in (0..elements.len()).rev() {
        if !argument_name(context, names, index).is_empty() {
            continue;
        }
        let value = context.root(elements.get(context, index));
        let value_class = class_names(context, value)?;
        if !value_class.is_empty() && first(context, value_class) == &class_name[..] {
            supers.push((value, false));
            continue;
        }
        if !data_part_super(context, classes, definition, value_class, data_class)? {
            bail!(skip);
        }
        supers.push((value, true));
    }

    let mut assignments = Vec::with_capacity(elements.len());
    for index in 0..elements.len() {
        let name = Name::from_slice(argument_name(context, names, index));
        if name.is_empty() {
            continue;
        }
        if (0..index).any(|earlier| argument_name(context, names, earlier) == &name[..]) {
            bail!(skip);
        }
        let position = match slot_names {
            Some(slot_names) => position_of(context, slot_names.value(), &name)?,
            None => None,
        };
        let Some(position) = position.filter(|&position| position < slot_list.len()) else {
            bail!(skip);
        };
        let slot_class = context.root(slot_list.get(context, position));
        let Some(slot_class) = single_string(context, slot_class)? else {
            bail!(skip);
        };
        let value = context.root(elements.get(context, index));
        let value_class = class_names(context, value)?;
        if value_class.is_empty() {
            bail!(skip);
        }
        let same =
            value_class.len() == 1 && first(context, value_class) == first(context, slot_class);
        // The R code replaces `.Object` with what the first slot assignment returns and drops
        // what later ones return, relying on `slot<-` modifying its argument. A data part is set
        // on a new object, so it is kept only as the first named argument.
        if &name[..] == b".Data" && (!same || !assignments.is_empty()) {
            bail!(skip);
        }
        if !same {
            let Some(slot_definition) = cached_class(context, slot_class.value())? else {
                bail!(skip);
            };
            let slot_name = first_copy(context, slot_class);
            if &slot_name[..] == b"ANY" {
                // `as(value, "ANY")` is the value itself; only the R code's lookup of the
                // value's class is left, which has no effect once the package is loaded.
                if cached_class(context, value_class.value())?.is_none()
                    && !package_loaded(context, package)?
                {
                    bail!(skip);
                }
            } else {
                let Some(value_definition) = cached_class(context, value_class.value())? else {
                    bail!(skip);
                };
                let relation = possible_extends(
                    context,
                    value_class,
                    &slot_name,
                    Some(value_definition),
                    Some(slot_definition),
                )?;
                // A value of a class that extends the slot's goes through `as()`, which caches a
                // coerce method the first time; once that method is the identity, the value is
                // assigned as it is.
                if !matches!(relation, Some(Relation::No)) {
                    let value_name = first_copy(context, value_class);
                    if !identity_coerce(context, &value_name, &slot_name)? {
                        bail!(skip);
                    }
                }
            }
        }
        let Some(names) = names else {
            bail!(skip);
        };
        assignments.push((handles::install_name_at(context, names, index)?, value));
    }

    for (value, data_part) in supers {
        object = if data_part {
            let data = handles::symbol(|symbols| symbols.dot_data);
            crate::subset::set_slot_in_place(context, object, data, value)?
        } else {
            value
        };
    }
    if !assignments.is_empty() {
        let mut copy = handles::shallow_copy(context, object)?.finish();
        for (index, (symbol, value)) in assignments.into_iter().enumerate() {
            let assigned = crate::subset::set_slot_in_place(context, copy, symbol, value)?;
            if index == 0 {
                copy = assigned;
            }
        }
        object = copy;
    }
    eval::define_variable(context, object_symbol, object, frame)?;
    let valid_object = symbol_named(context, b"validObject")?;
    let object_argument = handles::cons(
        context,
        handles::null(),
        object_symbol.value(),
        handles::null(),
    )?;
    let validate = handles::language(context, valid_object.value(), object_argument)?;
    handles::evaluate(context, validate.value(), frame)?;
    Ok(done)
}

/// The name of argument `index` of a list with the names `names`: empty for an unnamed one.
fn argument_name<'a, 's>(
    context: &'a Cx<'s>,
    names: Option<Local<'s, Str>>,
    index: usize,
) -> &'a [u8] {
    match names {
        Some(names) => names.get(context, index).bytes(),
        None => b"",
    }
}

/// Whether the R code takes an unnamed argument of class `value_class` as the data part of an
/// object of `class`, through `as(.Object, Classi) <- obj`, and does so without running anything
/// observable: the class must extend the argument's (and not the reverse), the argument's class
/// must be the data part's, and `as<-` must find the standard data-part replacement method
/// already cached in `coerce<-`'s table.
fn data_part_super<'s>(
    context: &mut Cx<'s>,
    class: Local<'s, Str>,
    definition: Local<'s>,
    value_class: Local<'s, Str>,
    data_class: Option<Local<'s>>,
) -> R<bool> {
    let Some(data_class) = data_class else {
        return Ok(false);
    };
    let Some(data_class) = single_string(context, data_class)? else {
        return Ok(false);
    };
    if value_class.len() != 1 || first(context, data_class) != first(context, value_class) {
        return Ok(false);
    }
    let super_class = first_copy(context, value_class);
    let class_name = first_copy(context, class);
    let Some(value_definition) = cached_class(context, value_class.value())? else {
        return Ok(false);
    };
    if name_extends(context, value_class, Some(value_definition), &class_name)? != Some(false)
        || name_extends(context, class, Some(definition), &super_class)? != Some(true)
    {
        return Ok(false);
    }
    // `getGeneric()` finds the generic in the generic table; the namespace's own binding may be
    // a lazy-load promise no one has forced.
    let Some(methods) = handles::methods_namespace(context) else {
        return Ok(false);
    };
    let generic_table = symbol_named(context, b".genericTable")?;
    let Some(generics) = quiet_value(context, generic_table, methods)?
        .and_then(|generics| generics.downcast::<Environment>())
    else {
        return Ok(false);
    };
    let coerce = symbol_named(context, b"coerce<-")?;
    let Some(generic) =
        quiet_value(context, coerce, generics)?.and_then(|generic| generic.downcast::<Closure>())
    else {
        return Ok(false);
    };
    let environment = context.root(generic.read(context).environment());
    let Some(table) = quiet_value(context, known(|symbols| symbols.mtable), environment)?
        .and_then(|table| table.downcast::<Environment>())
    else {
        return Ok(false);
    };
    let label = class_label(context, &class_name, &super_class)?;
    let Some(method) = quiet_value(context, label, table)? else {
        return Ok(false);
    };
    is_data_part_replacement(context, method, &super_class)
}

/// Whether `method` is the replacement method the methods package makes for a data part of class
/// `data_class`: `function(from, to, value) { from@.Data <- as(value, data_class, strict =
/// FALSE); from }`. For a value of exactly that class, calling it sets the data part with
/// `setDataPart()` and nothing else.
fn is_data_part_replacement<'s>(
    context: &mut Cx<'s>,
    method: Local<'s>,
    data_class: &[u8],
) -> R<bool> {
    let Some(method) = method.downcast::<Closure>() else {
        return Ok(false);
    };
    let from = handles::symbol(|symbols| symbols.from);
    let value = handles::symbol(|symbols| symbols.value);
    let to = handles::install_bytes(context, b"to")?;
    let strict_symbol = handles::install_bytes(context, b"strict")?;
    let mut formal = method.read(context).formals();
    for expected in [from, to, value] {
        let Some(pair) = formal.downcast::<Pairlist>() else {
            return Ok(false);
        };
        if !pair.tag().is(expected) {
            return Ok(false);
        }
        formal = pair.rest();
    }
    if formal.r_type() != SexpType::Nil {
        return Ok(false);
    }
    let Some(body) = handles::closure_source(method.read(context)) else {
        return Ok(false);
    };
    let body = context.root(body);
    let Some([assignment, result]) = call_args::<2>(context, body, "{")? else {
        return Ok(false);
    };
    if !result.1.is(from) {
        return Ok(false);
    }
    let Some([target, coercion]) = call_args::<2>(context, assignment.1, "<-")? else {
        return Ok(false);
    };
    let Some([object, part]) = call_args::<2>(context, target.1, "@")? else {
        return Ok(false);
    };
    let Some([coerced, class, strict]) = call_args::<3>(context, coercion.1, "as")? else {
        return Ok(false);
    };
    let class_matches = class.0.r_type() == SexpType::Nil
        && single_string(context, class.1)?
            .is_some_and(|class| first(context, class) == data_class);
    Ok(object.1.is(from)
        && part.1.is(handles::symbol(|symbols| symbols.dot_data))
        && coerced.1.is(value)
        && class_matches
        && strict.0.is(strict_symbol)
        && is_false(context, strict.1))
}

/// `validObject(object)` when its slot loop would find every slot holding a value of its
/// declared class: `1` (`TRUE`) when no validity method or conditional superclass is left to
/// run. Otherwise a validity method has to run, and R code has to call it, so that
/// `sys.call()`, `sys.function()`, `parent.frame()` and `sys.calls()` inside it see what they
/// see without the fast path. The fast path then binds the variables the body binds before and
/// in its slot loop, to the values they would hold after it, and returns `2`, on which the
/// prologue runs the body's statements after the loop. `0` runs the whole body.
fn do_valid<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let object = args.value(0);
    let frame = frame_argument(args, 1)?;
    let complete_symbol = symbol_named(context, b"complete")?;
    let complete = quiet_value(context, complete_symbol, frame)?;
    if !complete.is_some_and(|flag| is_false(context, flag)) {
        return handles::integer(context, BAIL);
    }
    let Some(check) = check_slots(context, object)? else {
        return handles::integer(context, BAIL);
    };
    if !check.runs_validity {
        return handles::integer(context, 1);
    }
    let last = match check.last {
        Last::Empty => None,
        Last::Slot(last) => Some(last),
        Last::Unmodelled => bail!(
            handles::integer(context, BAIL)?,
            "the last slot is the data part"
        ),
    };
    let class = context.root(handles::get_attribute(
        context,
        object,
        handles::symbol(|symbols| symbols.class),
    ));
    // `attributes()` lists the names first, which the fast path does not reorder.
    if class.r_type() == SexpType::Nil
        || has_attribute(context, object, handles::symbol(|symbols| symbols.names))
    {
        bail!(handles::integer(context, BAIL)?);
    }
    // `.classEnv(classDef)`, which is `.requirePackage(classDef@package)`.
    let package = slot(context, check.definition, known(|symbols| symbols.package))?;
    let Some(package) = crate::methods::strings(context, package)?.filter(|name| !name.is_empty())
    else {
        bail!(handles::integer(context, BAIL)?);
    };
    let where_ = match &first_copy(context, package)[..] {
        b"" => bail!(handles::integer(context, BAIL)?),
        name => {
            let symbol = handles::install_name_at(context, package, 0)?;
            match quiet_value(context, symbol, handles::namespace_registry())? {
                Some(namespace) => namespace,
                None if name == b".GlobalEnv" => handles::global_environment().value(),
                None => bail!(
                    handles::integer(context, BAIL)?,
                    "the class's package is not loaded"
                ),
            }
        }
    };
    // `attrNames` is `c(".Data", ".S3Class", names(attributes(object)))`, and `idx` the
    // position of each slot's name in it.
    const FIXED: [&[u8]; 2] = [b".Data", b".S3Class"];
    let slot_count = handles::length(context, check.slots);
    let mut positions = Vec::with_capacity(slot_count);
    for index in 0..slot_count {
        let Some(slot_names) = check.slot_names else {
            bail!(handles::integer(context, BAIL)?);
        };
        let name = slot_names.get(context, index).bytes();
        let position = FIXED.iter().position(|&fixed| fixed == name).or_else(|| {
            handles::attribute_cells(context, object)
                .position(|(tag, _)| {
                    tag.downcast::<Symbol>()
                        .is_some_and(|tag| tag.name().bytes() == name)
                })
                .map(|position| position + FIXED.len())
        });
        let Some(position) = position else {
            bail!(handles::integer(context, BAIL)?);
        };
        positions.push(i32::try_from(position + 1).unwrap_or(i32::MAX));
    }
    let attribute_count = handles::attribute_cells(context, object).count();
    let mut attribute_names = context.alloc::<Str>(FIXED.len() + attribute_count)?;
    for (index, name) in [
        handles::symbol(|symbols| symbols.dot_data),
        handles::symbol(|symbols| symbols.dot_s3_class),
    ]
    .into_iter()
    .enumerate()
    {
        attribute_names.set(context, index, name.name());
    }
    for (index, (tag, _)) in handles::attribute_cells(context, object).enumerate() {
        if let Some(tag) = tag.downcast::<Symbol>() {
            attribute_names.set(context, FIXED.len() + index, tag.name());
        }
    }
    let attribute_names = attribute_names.finish();
    let idx = context
        .alloc_unfilled::<Integer>(positions.len())?
        .fill(positions.into_iter())
        .finish();
    let errors = context.alloc::<Str>(0)?.finish();
    let slot_names = check
        .slot_names
        .map_or(handles::null(), |slot_names| slot_names.value());
    for (name, value) in [
        (&b"Class"[..], class),
        (b"classDef", check.definition),
        (b"where", where_),
        (b"errors", errors.value()),
        (b"slotTypes", check.slots),
        (b"slotNames", slot_names),
        (b"attrNames", attribute_names.value()),
        (b"idx", idx.value()),
    ] {
        let symbol = symbol_named(context, name)?;
        eval::define_variable(context, symbol, value, frame)?;
    }
    let variable = symbol_named(context, b"i")?;
    match last {
        // `for` over an empty sequence leaves its variable `NULL`.
        None => eval::define_variable(context, variable, handles::null(), frame)?,
        Some(last) => {
            let index =
                handles::integer(context, i32::try_from(last.index + 1).unwrap_or(i32::MAX))?;
            eval::define_variable(context, variable, index, frame)?;
            let mut name = context.alloc::<Str>(1)?;
            if let Some(slot_names) = check.slot_names {
                name.set(context, 0, slot_names.get(context, last.index));
            }
            let name = name.finish();
            let ok = match last.ok {
                Some(extension) => extension,
                None => handles::logical_constant(context, 1)?,
            };
            for (variable, value) in [
                (&b"classi"[..], last.class),
                (b"classDefi", last.definition),
                (b"namei", name.value()),
                (b"sloti", last.value),
                (b"ok", ok),
            ] {
                let symbol = symbol_named(context, variable)?;
                eval::define_variable(context, symbol, value, frame)?;
            }
        }
    }
    handles::integer(context, 2)
}

/// What `validObject`'s slot loop leaves when it finds nothing wrong.
struct SlotCheck<'s> {
    definition: Local<'s>,
    slots: Local<'s>,
    slot_names: Option<Local<'s, Str>>,
    last: Last<'s>,
    /// Whether the R code after the loop runs anything: a validity method of the class or of a
    /// superclass, or the checks of a conditional extension or of a superclass not cached.
    runs_validity: bool,
}

enum Last<'s> {
    /// The class has no slots, so the loop never ran.
    Empty,
    Slot(LastSlot<'s>),
    /// The last slot is the data part, whose value `slot()` makes.
    Unmodelled,
}

/// The loop's variables after its pass over the last slot, whose name is element `index` of
/// the slot names.
struct LastSlot<'s> {
    index: usize,
    class: Local<'s>,
    definition: Local<'s>,
    value: Local<'s>,
    /// `ok`: `None` for `TRUE`.
    ok: Option<Local<'s>>,
}

/// The slot loop of `validObject(object)` with `complete = FALSE`, when every slot holds a value
/// its declared class accepts and every class involved is cached; `None` when the loop would
/// record an error or look past the cache.
fn check_slots<'s>(context: &mut Cx<'s>, object: Local<'s>) -> R<Option<SlotCheck<'s>>> {
    let class = class_names(context, object)?;
    let Some(definition) = cached_class(context, class.value())? else {
        return Ok(None);
    };
    // The R code looks up the class's package first, which loads it when it is not loaded.
    let package = slot(context, definition, known(|symbols| symbols.package))?;
    if !package_loaded(context, package)? {
        return Ok(None);
    }
    let slots = slot(context, definition, known(|symbols| symbols.slots))?;
    let Some(slot_list) = slots.standard::<List>() else {
        return Ok(None);
    };
    let slot_names = names_strings(context, slots)?;
    let mut last = Last::Empty;
    for index in 0..slot_list.len() {
        let Some(names) = slot_names.filter(|names| index < names.len()) else {
            return Ok(None);
        };
        let name = Name::from_slice(names.get(context, index).bytes());
        if &name[..] == b".S3Class" {
            return Ok(None);
        }
        let slot_class = context.root(slot_list.get(context, index));
        let Some(slot_class) = single_string(context, slot_class)? else {
            return Ok(None);
        };
        let Some(slot_definition) = cached_class(context, slot_class.value())? else {
            return Ok(None);
        };
        let data_part = &name[..] == b".Data";
        let class2 = first_copy(context, slot_class);
        let (value, value_class) = if data_part {
            match data_part_class(context, object, &class2)? {
                Some(class) => (handles::null(), string(context, class.as_bytes())?),
                None => return Ok(None),
            }
        } else {
            let symbol = handles::install_name_at(context, names, index)?;
            if !has_attribute(context, object, symbol) {
                return Ok(None);
            }
            let value = slot(context, object, handles::interned_symbol(symbol))?;
            (value, class_names(context, value)?)
        };
        // What `possibleExtends()` returns, which the loop binds as `ok`: `TRUE`, or the
        // `SClassExtension` through which the value's class extends the slot's.
        let ok = if (!value_class.is_empty() && first(context, value_class) == &class2[..])
            || &class2[..] == b"ANY"
        {
            None
        } else {
            let Some(value_definition) = cached_class(context, value_class.value())? else {
                return Ok(None);
            };
            match possible_extends(
                context,
                value_class,
                &class2,
                Some(value_definition),
                Some(slot_definition),
            )? {
                None | Some(Relation::No) => return Ok(None),
                Some(Relation::Yes) => None,
                Some(Relation::Via) => {
                    let contains =
                        slot(context, value_definition, known(|symbols| symbols.contains))?;
                    match element(context, contains, &class2)? {
                        Some(extension) => Some(extension),
                        None => match through_subclass(context, slot_definition, value_class)? {
                            Some(extension) => Some(extension),
                            None => return Ok(None),
                        },
                    }
                }
            }
        };
        last = if data_part {
            Last::Unmodelled
        } else {
            Last::Slot(LastSlot {
                index,
                class: slot_class.value(),
                definition: slot_definition,
                value,
                ok,
            })
        };
    }
    let validity = slot(context, definition, known(|symbols| symbols.validity))?;
    let mut runs_validity = crate::methods::is_function(validity);
    let contains = slot(context, definition, known(|symbols| symbols.contains))?;
    for index in 0..handles::length(context, contains) {
        let extension = handles::item(context, contains, index)?;
        let super_class = slot(context, extension, known(|symbols| symbols.super_class))?;
        runs_validity |= match cached_class(context, super_class)? {
            Some(superclass) => {
                let simple_flag = slot(context, extension, known(|symbols| symbols.simple))?;
                if is_true(context, simple_flag) {
                    let validity = slot(context, superclass, known(|symbols| symbols.validity))?;
                    crate::methods::is_function(validity)
                } else {
                    true
                }
            }
            None => true,
        };
    }
    Ok(Some(SlotCheck {
        definition,
        slots,
        slot_names,
        last,
        runs_validity,
    }))
}

/// The `SClassExtension` in the `subclasses` slot of `definition` for the first of the classes
/// `classes` it lists.
fn through_subclass<'s>(
    context: &mut Cx<'s>,
    definition: Local<'s>,
    classes: Local<'s, Str>,
) -> R<Option<Local<'s>>> {
    let subclasses = slot(context, definition, known(|symbols| symbols.subclasses))?;
    for index in 0..classes.len() {
        let name = Name::from_slice(classes.get(context, index).bytes());
        if let Some(extension) = element(context, subclasses, &name)? {
            return Ok(Some(extension));
        }
    }
    Ok(None)
}

/// The class of `getDataPart(object)` when the data part is a basic class that `getDataPart`
/// strips every attribute from, so the class is the implicit class of the object's type.
fn data_part_class(
    context: &mut Cx<'_>,
    object: Local<'_>,
    data_class: &[u8],
) -> R<Option<&'static str>> {
    if matches!(data_class, b"matrix" | b"array" | b"ts") || !is_basic_class(context, data_class)? {
        return Ok(None);
    }
    Ok(match object.r_type() {
        SexpType::Logical => Some("logical"),
        SexpType::Integer => Some("integer"),
        SexpType::Real => Some("numeric"),
        SexpType::Complex => Some("complex"),
        SexpType::String => Some("character"),
        SexpType::List => Some("list"),
        SexpType::Raw => Some("raw"),
        SexpType::Closure | SexpType::Builtin | SexpType::Special => Some("function"),
        _ => None,
    })
}

/// `is(object, class2)` with `class2` supplied. The fast path takes the forced value rather than
/// the frame, so `is` runs in a slot frame; the original body forces `class2` as soon as it has
/// looked up the class of `object`, before anything observable.
fn do_is<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let result = is_instance(context, args.value(0), args.value(1))?;
    answer(context, result)
}

/// `extends(class1, class2)` with `maybe = TRUE` and `fullInfo = FALSE`.
fn do_extends<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let frame = frame_argument(args, 0)?;
    let class1_symbol = symbol_named(context, b"class1")?;
    let Some(class1) = quiet_value(context, class1_symbol, frame)? else {
        return answer(context, None);
    };
    let (name1, definition1) = match class1.r_type() {
        SexpType::String => {
            let Some(names) =
                crate::methods::strings(context, class1)?.filter(|names| !names.is_empty())
            else {
                return answer(context, None);
            };
            let name = if names.len() > 1 {
                first_only(context, names)?
            } else {
                names
            };
            match cached_class(context, name.value())? {
                Some(definition) => (name, definition),
                None => return answer(context, None),
            }
        }
        SexpType::Object if handles::is_s4(class1) => {
            let representation = string(context, b"classRepresentation")?;
            if is_instance(context, class1, representation.value())? != Some(true) {
                return answer(context, None);
            }
            let name = slot(context, class1, known(|symbols| symbols.class_name))?;
            let Some(name) = crate::methods::strings(context, name)? else {
                return answer(context, None);
            };
            (name, class1)
        }
        _ => return answer(context, None),
    };
    let maybe_symbol = symbol_named(context, b"maybe")?;
    let maybe = quiet_value(context, maybe_symbol, frame)?;
    let full_info_symbol = symbol_named(context, b"fullInfo")?;
    let full_info = quiet_value(context, full_info_symbol, frame)?;
    let class2_symbol = symbol_named(context, b"class2")?;
    let class2 = quiet_value(context, class2_symbol, frame)?;
    let (Some(maybe), Some(full_info), Some(class2)) = (maybe, full_info, class2) else {
        return answer(context, None);
    };
    if !is_true(context, maybe) || !is_false(context, full_info) {
        return answer(context, None);
    }
    let Some(class2) = single_string(context, class2)? else {
        return answer(context, None);
    };
    let class2 = first_copy(context, class2);
    let result = name_extends(context, name1, Some(definition1), &class2)?;
    answer(context, result)
}

/// `.checkGroupSigLength(gnames, generics)` when every generic it reaches is in the generic
/// table and their signature lengths already agree, which holds for every call once the group
/// generics are set up. Every namespace whose classes involve a group generic (`setOldClass()`
/// asks for `Ops`) runs `.updateMethodsInTable()` on each member of the group, which calls this
/// once per member, and in R each call walks the whole group again: about ten milliseconds a
/// namespace. Binds the body's `funs` to the value the body returns, or bails where the body
/// would warn, set up a methods table, reset a signature length or look a generic up past the
/// generic table.
fn do_check_group_sig_length<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let frame = frame_argument(args, 0)?;
    let skip = handles::logical_constant(context, 0)?;
    let names_symbol = symbol_named(context, b"gnames")?;
    let generics_symbol = symbol_named(context, b"generics")?;
    let names = quiet_value(context, names_symbol, frame)?;
    let generics = quiet_value(context, generics_symbol, frame)?;
    let (Some(names), Some(generics)) = (names, generics) else {
        bail!(skip)
    };
    let (Some(mut names), Some(mut generics)) =
        (plain_list(context, names), plain_list(context, generics))
    else {
        bail!(skip)
    };
    let group_class = string(context, b"groupGenericFunction")?;
    let generic_class = string(context, b"genericFunction")?;
    let group_symbol = handles::install_bytes(context, b"group")?;
    let mut rounds = 0;
    let funs = loop {
        if names.len() != generics.len()
            || !names.iter().all(|&name| {
                name.r_type() == SexpType::String && handles::length(context, name) == 1
            })
        {
            bail!(skip)
        }
        let mut funs = names.clone();
        let (mut next_names, mut next_generics) = (Vec::new(), Vec::new());
        let mut recall = false;
        for (&name, &generic) in names.iter().zip(&generics) {
            if is_instance(context, generic, group_class.value())? != Some(true) {
                bail!(skip)
            }
            let group = context.root(handles::get_attribute(context, generic, group_symbol));
            let Some(group) = plain_list(context, group) else {
                bail!(skip)
            };
            if !group.is_empty() {
                // `gnames[[i]] <- fdef@group` and `generics[[i]] <- lapply(fdef@group,
                // getGeneric)`, which the recursive call's `unlist(, FALSE)` splices in.
                for member in group {
                    let Some(cached) = cached_generic(context, member)? else {
                        bail!(skip)
                    };
                    next_names.push(member);
                    next_generics.push(cached);
                }
                recall = true;
                continue;
            }
            // `unlist(, FALSE)` keeps a plain string as a new string without attributes.
            let Some(name) = single_string(context, name)? else {
                bail!(skip)
            };
            next_names.push(first_only(context, name)?.value());
            next_generics.push(generic);
            let Some(members) = group_members(context, generic, group_class, generic_class)? else {
                bail!(skip)
            };
            funs.extend(members);
        }
        if !recall {
            break funs;
        }
        rounds += 1;
        if rounds > 8 {
            bail!(skip)
        }
        names = next_names;
        generics = next_generics;
    };
    let mut distinct: Vec<Local<'s>> = Vec::with_capacity(funs.len());
    for fun in funs {
        if !distinct
            .iter()
            .any(|&seen| handles::identical(context, seen, fun))
        {
            distinct.push(fun);
        }
    }
    let signature_length = symbol_named(context, b".SigLength")?;
    let mut lengths = Vec::with_capacity(distinct.len());
    for &fun in &distinct {
        let generic = if fun.r_type() == SexpType::String && handles::length(context, fun) == 1 {
            let Some(generic) = cached_generic(context, fun)? else {
                bail!(skip)
            };
            generic
        } else {
            fun
        };
        if generic.r_type() == SexpType::Nil {
            lengths.push(0.0);
            continue;
        }
        if is_instance(context, generic, generic_class.value())? != Some(true) {
            bail!(skip)
        }
        let Some(generic) = generic.downcast::<Closure>() else {
            bail!(skip)
        };
        let environment = context.root(generic.read(context).environment());
        let Some(value) = quiet_value(context, signature_length, environment)? else {
            bail!(skip)
        };
        if !matches!(value.r_type(), SexpType::Integer | SexpType::Real)
            || handles::length(context, value) != 1
        {
            bail!(skip)
        }
        lengths.push(if value.r_type() == SexpType::Real {
            handles::real_element(context, value, 0)?
        } else {
            match handles::int_element(context, value, 0)? {
                i32::MIN => f64::NAN,
                length => f64::from(length),
            }
        });
    }
    // `max()` of a missing length is NA, and GNU R's `if (any(reset))` then fails.
    if lengths.iter().any(|length| length.is_nan()) {
        bail!(skip)
    }
    let longest = lengths.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    if lengths
        .iter()
        .any(|&length| length < longest && length > 0.0)
    {
        bail!(skip)
    }
    let mut value = context.alloc::<List>(distinct.len())?;
    for (index, &fun) in distinct.iter().enumerate() {
        value.set(context, index, fun);
    }
    let value = value.finish();
    let funs_symbol = symbol_named(context, b"funs")?;
    context.define(frame, funs_symbol, value.value())?;
    handles::logical_constant(context, 1)
}

/// `getGroupMembers(generic, recursive = TRUE, character = FALSE)` for a group generic of base,
/// whose members the methods namespace defines. `None` where that needs R code.
fn group_members<'s>(
    context: &mut Cx<'s>,
    generic: Local<'s>,
    group_class: Local<'s, Str>,
    generic_class: Local<'s, Str>,
) -> R<Option<Vec<Local<'s>>>> {
    if is_instance(context, generic, generic_class.value())? != Some(true) {
        return Ok(None);
    }
    if is_instance(context, generic, group_class.value())? != Some(true) {
        return Ok(Some(Vec::new()));
    }
    let package = context.root(handles::get_attribute(
        context,
        generic,
        handles::symbol(|symbols| symbols.package),
    ));
    match single_string(context, package)? {
        Some(package) if first(context, package) == b"base" => {}
        _ => return Ok(None),
    }
    let members_symbol = handles::install_bytes(context, b"groupMembers")?;
    let members = context.root(handles::get_attribute(context, generic, members_symbol));
    let Some(members) = plain_list(context, members) else {
        return Ok(None);
    };
    recursive_members(context, &members, group_class, 0)
}

/// `.recMembers(members, .methodsNamespace)` inside `getGroupMembers()`: each member that has a
/// generic, or `NULL` in its place, followed by the members of each member that is a group.
fn recursive_members<'s>(
    context: &mut Cx<'s>,
    members: &[Local<'s>],
    group_class: Local<'s, Str>,
    depth: u32,
) -> R<Option<Vec<Local<'s>>>> {
    if depth > 8 {
        return Ok(None);
    }
    let members_symbol = handles::install_bytes(context, b"groupMembers")?;
    let mut all = vec![handles::null(); members.len()];
    for (index, &member) in members.iter().enumerate() {
        let Some(name) = single_string(context, member)? else {
            return Ok(None);
        };
        let Some(generic) = methods_generic(context, name)? else {
            return Ok(None);
        };
        if generic.r_type() == SexpType::Nil {
            continue;
        }
        all[index] = member;
        if is_instance(context, generic, group_class.value())? == Some(true) {
            let inner = context.root(handles::get_attribute(context, generic, members_symbol));
            let Some(inner) = plain_list(context, inner) else {
                return Ok(None);
            };
            let Some(inner) = recursive_members(context, &inner, group_class, depth + 1)? else {
                return Ok(None);
            };
            all.extend(inner);
        }
    }
    Ok(Some(all))
}

/// `getGeneric(name)`: the generic the generic table holds for `name`, when it holds a single
/// one. `None` where `getGeneric()` would look further.
fn cached_generic<'s>(context: &mut Cx<'s>, name: Local<'s>) -> R<Option<Local<'s>>> {
    let Some(name) = single_string(context, name)? else {
        return Ok(None);
    };
    if handles::is_na(name.get(context, 0)) {
        return Ok(None);
    }
    let Some(table) =
        methods_value(context, ".genericTable")?.and_then(|table| table.downcast::<Environment>())
    else {
        return Ok(None);
    };
    let symbol = handles::install_name_at(context, name, 0)?;
    match quiet_value(context, symbol, table)? {
        Some(generic) if generic.r_type() == SexpType::Closure => Ok(Some(generic)),
        _ => Ok(None),
    }
}

/// `getGeneric(name, FALSE, .methodsNamespace)` for the single string `name`: the generic
/// visible from the methods namespace, or the methods package's generic for a base primitive,
/// or `NULL` for neither. `None` where the lookup would run deferred definitions or change the
/// generic table.
fn methods_generic<'s>(context: &mut Cx<'s>, name: Local<'s, Str>) -> R<Option<Local<'s>>> {
    if handles::is_na(name.get(context, 0)) {
        return Ok(None);
    }
    let text = first_copy(context, name);
    if text.is_empty() || &text[..] == b"as.double" {
        return Ok(None);
    }
    if interp()
        .globals
        .deferred_definitions
        .iter()
        .any(|definitions| {
            (definitions.first_pending && definitions.generics.contains(&text[..]))
                || definitions.lazy.contains(&text[..])
        })
    {
        return Ok(None);
    }
    let symbol = handles::install_name_at(context, name, 0)?;
    let found = match handles::methods_namespace(context) {
        Some(namespace) => crate::methods::find_generic(context, symbol, namespace, "")?,
        None => handles::null(),
    };
    let base = quiet_value(context, symbol, handles::base_environment())?;
    // GNU R's C lookup skips a primitive's generic and lets `getGeneric()` reach
    // `.BasicFunsList`, whose `.cacheGeneric()` is checked below.
    let primitive = base.is_some_and(|base| {
        crate::dispatch::primitive_methods(context, base)
            .is_some_and(|(generic, _)| generic.is(found))
    });
    if found.r_type() != SexpType::Nil && !primitive {
        // `.getGeneric()` caches a generic the global environment also binds.
        return Ok(
            match handles::frame_binding(context, handles::global_environment(), symbol) {
                Some(_) => None,
                None => Some(found),
            },
        );
    }
    let Some(base) = base else {
        return Ok(Some(handles::null()));
    };
    if !crate::methods::is_function(base) {
        return Ok(Some(handles::null()));
    }
    let Some(basic) = methods_value(context, ".BasicFunsList")? else {
        return Ok(None);
    };
    let Some(generic) = element(context, basic, &text)? else {
        return Ok(Some(handles::null()));
    };
    if generic.r_type() != SexpType::Closure {
        return Ok(Some(handles::null()));
    }
    let generic_class = string(context, b"genericFunction")?;
    if is_instance(context, generic, generic_class.value())? != Some(true) {
        return Ok(None);
    }
    // `.cacheGeneric()` leaves the table alone only when it already holds this generic.
    let Some(cached) = cached_generic(context, name.value())? else {
        return Ok(None);
    };
    if !handles::identical(context, cached, generic) {
        return Ok(None);
    }
    Ok(Some(generic))
}

/// The elements of a list without names, which `unlist(, FALSE)` and `c()` splice as they are.
/// `None` also for a list that is an ALTREP object, where the R code runs.
fn plain_list<'s>(context: &Cx<'s>, value: Local<'s>) -> Option<Vec<Local<'s>>> {
    let list = value.standard::<List>()?;
    if has_attribute(context, value, handles::symbol(|symbols| symbols.names)) {
        return None;
    }
    Some(
        (0..list.len())
            .map(|index| context.root(list.get(context, index)))
            .collect(),
    )
}

const BAIL: i32 = 0;

// Class relations.

// Lookups.

/// Whether `value` is an unforced promise of `lazyLoadDBfetch()`, the binding a lazy-loaded
/// namespace or its imports hold until first use.
///
/// # Safety
///
/// For a caller outside the handle types: `value` is live.
pub unsafe fn is_lazy_load_promise(value: Sexp) -> R<bool> {
    // SAFETY: the caller's contract.
    unsafe {
        handles::with(|context| {
            let value = handles::held(context, value);
            lazy_load_promise(context, value)
        })
    }
}

// Helpers.

// Definitions. `setGeneric`, `setMethod` and `setClass` run once per definition when a package
// loads, and their R code makes hundreds of calls each. Their fast paths take the shapes package
// code uses (a new standard generic, a method with a plain signature for an existing standard
// generic) and build exactly the objects the R code builds. Each checks every condition the R
// code branches on before it changes anything, and bails out on any other shape.

/// `setGeneric(name, def)` for a new standard generic: `def` is a closure whose body is
/// `standardGeneric(name)`, no function called `name` is visible from `where`, and every other
/// argument is missing. Builds the generic `makeGeneric()` builds, with its methods tables, and
/// does what `.GenericAssign()` does: binds it in `where`, caches it in `.genericTable`, and
/// binds an empty copy of its methods table as the `.__T__` metadata.
fn do_set_generic<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    report_fallback(context, args, "setGeneric", "name", set_generic)
}

fn set_generic<'s>(context: &mut Cx<'s>, frame: Local<'s, Environment>) -> R<Local<'s>> {
    let skip = handles::logical_constant(context, 0)?;
    if !native_definitions() {
        bail!(
            skip,
            "`RY_METHODS_NATIVE=0` turns the native definitions off"
        );
    }
    let Some(name) = forced_arg(context, frame, "name")? else {
        bail!(skip, "`name` is missing");
    };
    let name = match name.standard::<Str>() {
        Some(strings) if is_plain_name(context, name) => strings,
        _ => bail!(skip, "`name` is not a single plain string"),
    };
    let name_text = first_copy(context, name);
    if in_basic_funs(context, &name_text)? {
        bail!(
            skip,
            "the methods package keeps an implicit generic for this base function"
        );
    }
    for argument in [
        "group",
        "valueClass",
        "package",
        "signature",
        "useAsDefault",
        "genericFunction",
        "simpleInheritanceOnly",
    ] {
        let symbol = handles::install_bytes(context, argument.as_bytes())?;
        if !eval::formal_is_missing(context, symbol, frame.read(context))? {
            bail!(
                skip,
                "a `group`, `valueClass`, `package`, `signature`, `useAsDefault`, `genericFunction` or `simpleInheritanceOnly` argument is given"
            );
        }
    }
    let def_symbol = handles::install_bytes(context, b"def")?;
    if eval::formal_is_missing(context, def_symbol, frame.read(context))? {
        bail!(skip, "`def` is missing");
    }
    let Some(place) = forced_arg(context, frame, "where")? else {
        bail!(skip, "`where` is missing");
    };
    let Some(place) = place.downcast::<Environment>() else {
        bail!(skip, "`where` is not an environment");
    };
    let name_symbol = symbol_at(context, name, 0)?;
    if visible_function(context, name_symbol, place)?.is_some() {
        bail!(
            skip,
            "a function of this name is already visible from `where`"
        );
    }
    if crate::envir::is_namespace_environment(context, place.read(context).value()) {
        if standard_packages_define(context, name_symbol)? != Some(false) {
            bail!(
                skip,
                "a standard package defines a function of this name, or their namespaces are not loaded yet"
            );
        }
    } else {
        let Some(methods) = handles::methods_namespace(context) else {
            bail!(skip, "the methods namespace is not loaded");
        };
        if visible_function(context, name_symbol, methods)?.is_some() {
            bail!(skip, "the methods package sees a function of this name");
        }
    }
    let Some(def) = forced_arg(context, frame, "def")? else {
        bail!(skip, "`def` is missing");
    };
    let Some(def) = def.downcast::<Closure>() else {
        bail!(skip, "`def` is not a function");
    };
    // A body that calls `standardGeneric("name")` inside braces is what `setGeneric()` calls
    // nonstandard: the generic keeps the body and is a `nonstandardGenericFunction`.
    let Some(body) = handles::closure_source(def.read(context)).map(|body| context.root(body))
    else {
        bail!(skip, "the compiled body of `def` keeps no source");
    };
    let generic_class = if is_standard_generic_call(context, body, &name_text)? {
        "standardGeneric"
    } else if let Some([(_, inner)]) = call_args::<1>(context, body, "{")?
        && is_standard_generic_call(context, inner, &name_text)?
    {
        "nonstandardGenericFunction"
    } else {
        bail!(
            skip,
            "the body of `def` is neither `standardGeneric(\"name\")` nor that call in braces"
        );
    };
    let Some(package) = package_name(context, place)? else {
        bail!(skip, "the package name of `where` needs a search");
    };
    let package_text = first_copy(context, package);
    let table_symbol = table_meta_symbol(context, &name_text, &package_text)?;
    if !assignable(context, place, name_symbol) || !assignable(context, place, table_symbol) {
        bail!(
            skip,
            "the generic or its methods table cannot be assigned in `where`"
        );
    }
    let Some(generics) = methods_value(context, ".genericTable")? else {
        bail!(skip, "the methods package's generic table is missing");
    };
    let Some(generics) = generics.downcast::<Environment>() else {
        bail!(
            skip,
            "the methods package's generic table is not an environment"
        );
    };
    match quiet_value(context, name_symbol, generics)? {
        None => {}
        Some(previous) if previous.r_type() == SexpType::Closure => {
            let previous_package = handles::get_attribute(
                context,
                previous,
                handles::symbol(|symbols| symbols.package),
            );
            if !previous_package.standard::<Str>().is_some_and(|previous| {
                previous.len() == 1 && previous.get(0).bytes() == package_text.as_slice()
            }) {
                bail!(
                    skip,
                    "a generic of this name from another package is cached"
                );
            }
        }
        Some(_) => bail!(
            skip,
            "a generic of this name is cached in an unexpected shape"
        ),
    }
    let formals = context.root(def.read(context).formals());
    let formal_names = formal_names(context, formals);
    if formal_names.is_empty() {
        bail!(skip, "`def` has no formal arguments");
    }
    let dots = handles::symbol(|symbols| symbols.dots);
    let mut signature = formal_names.clone();
    if signature.len() > 1 {
        signature.retain(|symbol| !symbol.is(dots));
    }
    if signature.len() == 1 && signature[0].is(dots) {
        bail!(skip, "the only formal argument of `def` is `...`");
    }

    let name_chars = context.root(name.get(context, 0));
    let (generic, env) = make_generic(
        context,
        name_chars,
        def,
        package,
        &formal_names,
        &signature,
        generic_class,
    )?;
    let generic = generic.finish();
    eval::define_variable(context, name_symbol, generic, place)?;
    eval::define_variable(context, name_symbol, generic, generics)?;
    let table = hashed_env(context, env)?;
    eval::define_variable(context, table_symbol, table.value(), place)?;
    handles::logical_constant(context, 1)
}

/// The generic function `makeGeneric(name, def, NULL, package = package)` makes from `def`, with
/// the tables `.setupMethodsTables()` puts in its environment, which comes back with it.
fn make_generic<'s>(
    context: &mut Cx<'s>,
    name: Local<'s, Chars>,
    def: Local<'s, Closure>,
    package: Local<'s, Str>,
    formal_names: &[Local<'s, Symbol>],
    signature: &[Local<'s, Symbol>],
    class: &str,
) -> R<(Owned<'s>, Local<'s, Environment>)> {
    let package_symbol = handles::symbol(|symbols| symbols.package);
    let mut generic_name = context.alloc::<Str>(1)?;
    generic_name.set(context, 0, name);
    let mut generic_name = generic_name.owned();
    handles::set_attribute(context, &mut generic_name, package_symbol, package.value())?;
    let generic_name = generic_name.finish();
    let def_env = context.root(def.read(context).environment());
    let env = hashed_env(context, def_env)?;
    let mut generic = handles::rebound_closure(context, def, env)?;
    eval::define_variable(
        context,
        known(|symbols| symbols.dot_generic),
        generic_name.value(),
        env,
    )?;
    let methods_symbol = symbol_named(context, b".Methods")?;
    eval::define_variable(context, methods_symbol, handles::null(), env)?;
    let length = context.scalar::<Real>(1.0)?.finish();
    eval::define_variable(
        context,
        known(|symbols| symbols.sig_length),
        length.value(),
        env,
    )?;
    let mut signature_symbols = context.alloc::<List>(signature.len())?;
    for (index, symbol) in signature.iter().enumerate() {
        signature_symbols.set(context, index, symbol.value());
    }
    let signature_symbols = signature_symbols.finish();
    eval::define_variable(
        context,
        known(|symbols| symbols.sig_args),
        signature_symbols.value(),
        env,
    )?;
    let methods_table = hashed_env(context, env)?;
    eval::define_variable(
        context,
        known(|symbols| symbols.mtable),
        methods_table.value(),
        env,
    )?;
    let all_table = hashed_env(context, env)?;
    eval::define_variable(
        context,
        known(|symbols| symbols.all_mtable),
        all_table.value(),
        env,
    )?;

    let mut signature_names = context.alloc::<Str>(signature.len())?;
    for (index, symbol) in signature.iter().enumerate() {
        signature_names.set(context, index, symbol.read(context).name());
    }
    let signature_names = signature_names.finish();
    let formals = context.root(def.read(context).formals());
    let skeleton = generic_skeleton(context, generic_name, formals, formal_names)?;
    let group = context.alloc::<List>(0)?.finish();
    let value_class = context.alloc::<Str>(0)?.finish();
    let default = s4_null(context)?;
    let class = methods_class(context, class)?;
    let attributes: [(&str, Local<'s>); 8] = [
        ("generic", generic_name.value()),
        ("package", package.value()),
        ("group", group.value()),
        ("valueClass", value_class.value()),
        ("signature", signature_names.value()),
        ("default", default.value()),
        ("skeleton", skeleton),
        ("class", class),
    ];
    for (attribute, value) in attributes {
        let symbol = handles::install_bytes(context, attribute.as_bytes())?;
        handles::set_attribute(context, &mut generic, symbol, value)?;
    }
    append_attributes(context, def.value(), &mut generic)?;
    handles::mark_s4(context, &mut generic);
    Ok((generic, env))
}

/// An implicit generic that `setMethod()` makes for a base function, before it is stored.
#[derive(Clone, Copy)]
struct ImplicitGeneric<'s> {
    generic: Local<'s>,
    /// `where`'s copy of the methods table, `.__T__name:base`.
    meta_table: Local<'s, Environment>,
    /// The methods package's `.genericTable` and `.implicitTable`, which cache the generic.
    generic_table: Local<'s, Environment>,
    implicit_table: Local<'s, Environment>,
}

/// The generic `setGeneric(name, where = place)` takes for `function`, the closure bound to
/// `name` in the base namespace, when that is an S3 generic: `.implicitGeneric()` makes it with
/// `makeGeneric()` from the function as a `derivedDefaultMethod`, and `setGeneric()` finds its
/// own version identical to it and keeps it. `setMethod()` reports making a generic only for a
/// function that is not an S3 generic, so those take the R code. `None` where the R code would
/// find a cached implicit generic, a saved implicit generic or group, or anything else to do.
fn implicit_generic<'s>(
    context: &mut Cx<'s>,
    name_symbol: Local<'s, Symbol>,
    function: Local<'s>,
    place: Local<'s, Environment>,
) -> R<Option<ImplicitGeneric<'s>>> {
    let base = handles::base_namespace();
    let Some(function) = function.downcast::<Closure>() else {
        return Ok(None);
    };
    if handles::is_s4(function.value()) || !function.read(context).environment().is(base) {
        return Ok(None);
    }
    if !quiet_value(context, name_symbol, base)?.is_some_and(|value| value.is(function)) {
        return Ok(None);
    }
    if !crate::envir::is_namespace_environment(context, place.read(context).value())
        || !handles::closure_source(function.read(context)).is_some_and(calls_use_method)
    {
        return Ok(None);
    }
    let Some(package) = package_name(context, place)? else {
        return Ok(None);
    };
    let name = Name::from_slice(name_symbol.read(context).name().bytes());
    if first(context, package) == b"base" || in_basic_funs_entry(context, &name)? {
        return Ok(None);
    }
    let saved_table = handles::install_bytes(context, b".__IG__table")?;
    if handles::frame_binding(context, base, saved_table).is_some() {
        return Ok(None);
    }
    if let Some(groups) = methods_value(context, ".__IGM__table")?
        && groups
            .downcast::<Environment>()
            .is_none_or(|groups| handles::frame_binding(context, groups, name_symbol).is_some())
    {
        return Ok(None);
    }
    let (Some(generic_table), Some(implicit_table)) = (
        methods_value(context, ".genericTable")?,
        methods_value(context, ".implicitTable")?,
    ) else {
        return Ok(None);
    };
    let (Some(generic_table), Some(implicit_table)) = (
        generic_table.downcast::<Environment>(),
        implicit_table.downcast::<Environment>(),
    ) else {
        return Ok(None);
    };
    if handles::frame_binding(context, generic_table, name_symbol).is_some()
        || handles::frame_binding(context, implicit_table, name_symbol).is_some()
        || !assignable(context, place, name_symbol)
    {
        return Ok(None);
    }
    let formals = context.root(function.read(context).formals());
    let formal_names = formal_names(context, formals);
    let dots = handles::symbol(|symbols| symbols.dots);
    let mut signature = formal_names.clone();
    signature.retain(|symbol| !symbol.is(dots));
    if signature.is_empty() {
        return Ok(None);
    }

    let package_symbol = handles::symbol(|symbols| symbols.package);
    let base_package = handles::text_vector(context, &["base"])?;
    let name_chars = context.root(name_symbol.read(context).name());
    let mut generic_name = context.alloc::<Str>(1)?;
    generic_name.set(context, 0, name_chars);
    let mut generic_name = generic_name.owned();
    handles::set_attribute(
        context,
        &mut generic_name,
        package_symbol,
        base_package.value(),
    )?;
    let generic_name = generic_name.finish();
    let standard_generic = symbol_named(context, b"standardGeneric")?;
    let mut argument = context.alloc::<Str>(1)?;
    argument.set(context, 0, name_chars);
    let argument = argument.finish();
    let arguments = handles::cons(context, handles::null(), argument.value(), handles::null())?;
    let body = handles::language(context, standard_generic.value(), arguments)?;
    let def = handles::plain_closure(context, formals, body.value(), base)?;
    let (mut generic, env) = make_generic(
        context,
        name_chars,
        def,
        base_package,
        &formal_names,
        &signature,
        "standardGeneric",
    )?;

    // `.derivedDefaultMethod(function)`, whose target is `ANY` for the first formal.
    let any = handles::text_vector(context, &["ANY"])?;
    let methods_package = handles::text_vector(context, &["methods"])?;
    let mut any = handles::unshared(context, any.value())?;
    handles::set_attribute(context, &mut any, package_symbol, methods_package.value())?;
    let any = any.finish();
    let Some(any) = any.standard::<Str>() else {
        return Err(error("internal error: a new character vector is not one"));
    };
    let mut arguments = context.alloc::<Str>(formal_names.len())?;
    for (index, symbol) in formal_names.iter().enumerate() {
        arguments.set(context, index, symbol.read(context).name());
    }
    let arguments = arguments.finish();
    let function_env = context.root(function.read(context).environment());
    let mut default = handles::rebound_closure(context, function, function_env)?;
    let target = signature_object(context, any, arguments)?;
    let class = methods_class(context, "derivedDefaultMethod")?;
    for (attribute, value) in [
        (handles::symbol(|symbols| symbols.target), target),
        (handles::symbol(|symbols| symbols.defined), target),
        (
            handles::symbol(|symbols| symbols.generic),
            generic_name.value(),
        ),
        (handles::symbol(|symbols| symbols.class), class),
    ] {
        handles::set_attribute(context, &mut default, attribute, value)?;
    }
    append_attributes(context, function.value(), &mut default)?;
    handles::mark_s4(context, &mut default);
    let default = default.finish();

    eval::define_variable(
        context,
        known(|symbols| symbols.dot_method_symbol),
        default,
        env,
    )?;
    handles::set_attribute(
        context,
        &mut generic,
        handles::symbol(|symbols| symbols.default),
        default,
    )?;
    let skeleton_symbol = handles::install_bytes(context, b"skeleton")?;
    let skeleton = generic_call(context, default, &formal_names)?;
    handles::set_attribute(context, &mut generic, skeleton_symbol, skeleton)?;
    // `.setupMethodsTables()` stores the default under `ANY` in both tables, and `where` gets a
    // copy of the direct one.
    let any_label = symbol_named(context, b"ANY")?;
    for table in [
        known(|symbols| symbols.mtable),
        known(|symbols| symbols.all_mtable),
    ] {
        if let Some(table) =
            quiet_value(context, table, env)?.and_then(|table| table.downcast::<Environment>())
        {
            eval::define_variable(context, any_label, default, table)?;
        }
    }
    let meta_table = hashed_env(context, env)?;
    eval::define_variable(context, any_label, default, meta_table)?;
    Ok(Some(ImplicitGeneric {
        generic: generic.finish(),
        meta_table,
        generic_table,
        implicit_table,
    }))
}

/// Whether `body` calls `UseMethod()` anywhere, which `isS3Generic()` asks of a closure.
fn calls_use_method(body: Gc<'_>) -> bool {
    let Some(call) = body.downcast::<Language>() else {
        return false;
    };
    if call
        .head()
        .downcast::<Symbol>()
        .is_some_and(|head| head.name().bytes() == b"UseMethod")
    {
        return true;
    }
    let mut cell = body;
    loop {
        let (head, rest) = if let Some(call) = cell.downcast::<Language>() {
            (call.head(), call.rest())
        } else if let Some(pair) = cell.downcast::<Pairlist>() {
            (pair.head(), pair.rest())
        } else {
            return false;
        };
        if calls_use_method(head) {
            return true;
        }
        cell = rest;
    }
}

/// `generic.skeleton(name, def, default)`: the call of `default` on the generic's formals, with
/// arguments after `...` passed by name.
fn generic_call<'s>(
    context: &mut Cx<'s>,
    default: Local<'s>,
    formal_names: &[Local<'s, Symbol>],
) -> R<Local<'s>> {
    let dots_symbol = handles::symbol(|symbols| symbols.dots);
    let dots = formal_names
        .iter()
        .position(|symbol| symbol.is(dots_symbol));
    let mut arguments = handles::null();
    for (index, &symbol) in formal_names.iter().enumerate().rev() {
        let tag = match dots {
            Some(dots) if dots + 1 < formal_names.len() && index > dots => symbol.value(),
            _ => handles::null(),
        };
        arguments = handles::cons(context, tag, symbol.value(), arguments)?;
    }
    Ok(handles::language(context, default, arguments)?.value())
}

/// `generic.skeleton(name, def, NULL)`: a call of a function with the generic's formals that
/// reports the missing default method, on the formals as symbols. Arguments after `...` are
/// passed by name.
fn generic_skeleton<'s>(
    context: &mut Cx<'s>,
    generic_name: Local<'s, Str>,
    formals: Local<'s>,
    formal_names: &[Local<'s, Symbol>],
) -> R<Local<'s>> {
    let null = handles::null();
    let message = handles::text_vector(
        context,
        &["invalid call in method dispatch to '%s' (no default method)"],
    )?;
    let gettextf = symbol_named(context, b"gettextf")?;
    let name_cell = handles::cons(context, null, generic_name.value(), null)?;
    let arguments = handles::cons(context, null, message.value(), name_cell)?;
    let format = handles::language(context, gettextf.value(), arguments)?;
    let not_available = handles::logical_constant(context, heap::object::NA_LOGICAL)?;
    let domain_symbol = symbol_named(context, b"domain")?;
    let domain = handles::cons(context, domain_symbol.value(), not_available, null)?;
    let stop = symbol_named(context, b"stop")?;
    let arguments = handles::cons(context, null, format.value(), domain)?;
    let body = handles::language(context, stop.value(), arguments)?;
    let fallback =
        handles::plain_closure(context, formals, body.value(), handles::base_environment())?;
    generic_call(context, fallback.value(), formal_names)
}

/// `setMethod(f, signature, definition)` for a standard generic found from `where`, or a
/// primitive whose methods are on, a closure with the generic's formals, and a signature of
/// class names the class cache defines. Does what the R code does: caches the method in the
/// generic's tables and in `where`'s `.__T__` metadata, then resets the inherited methods
/// (and marks a primitive's methods for reset), without the quadratic table rebuild.
fn do_set_method<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    report_fallback(context, args, "setMethod", "f", set_method)
}

fn set_method<'s>(context: &mut Cx<'s>, frame: Local<'s, Environment>) -> R<Local<'s>> {
    let skip = handles::logical_constant(context, 0)?;
    if !native_definitions() {
        bail!(
            skip,
            "`RY_METHODS_NATIVE=0` turns the native definitions off"
        );
    }
    let Some(name) = forced_arg(context, frame, "f")? else {
        bail!(skip, "`f` is missing");
    };
    let name = match name.standard::<Str>() {
        Some(strings)
            if is_plain_name(context, name) && first(context, strings) != b"as.double" =>
        {
            strings
        }
        _ => bail!(skip, "`f` is not a single plain string, or is `as.double`"),
    };
    let Some(place) = forced_arg(context, frame, "where")? else {
        bail!(skip, "`where` is missing");
    };
    let Some(place) = place
        .downcast::<Environment>()
        .filter(|place| !place.read(context).has_flag(gp::FRAME_LOCKED))
    else {
        bail!(skip, "`where` is not an environment, or is locked");
    };
    let name_text = first_copy(context, name);
    let name_symbol = symbol_at(context, name, 0)?;
    let mut generic =
        crate::methods::visible_generic(context, handles::permanent(name_symbol), place)?;
    let visible = visible_function(context, name_symbol, place)?;
    let primitive = visible
        .filter(|function| matches!(function.r_type(), SexpType::Builtin | SexpType::Special));
    // For a primitive, `getGeneric()` takes the methods package's generic from `.BasicFunsList`
    // and caches it in `.genericTable` on every call, not only the first: a detach uncaches it
    // while the primitive keeps dispatching to the generic it registered.
    let mut generic_table = None;
    if primitive.is_some()
        && let Some(basic) = methods_value(context, ".BasicFunsList")?
        && let Some(basic_generic) = element(context, basic, &name_text)?
    {
        if generic.r_type() != SexpType::Nil
            && !generic.is(basic_generic)
            && !handles::identical(context, generic, basic_generic)
        {
            bail!(
                skip,
                "the generic visible for this primitive differs from the methods package's own"
            );
        }
        let Some(table) = methods_value(context, ".genericTable")? else {
            bail!(skip, "the methods package's generic table is missing");
        };
        let Some(table) = table.downcast::<Environment>() else {
            bail!(
                skip,
                "the methods package's generic table is not an environment"
            );
        };
        match quiet_value(context, name_symbol, table)? {
            None => generic_table = Some(table),
            Some(cached) => {
                if !cached.is(basic_generic) && !handles::identical(context, cached, basic_generic)
                {
                    bail!(
                        skip,
                        "the generic cached for this primitive differs from the methods package's own"
                    );
                }
            }
        }
        generic = basic_generic;
    }
    // `setMethod()` on a base function that is not generic yet, such as `as.list`, first runs
    // `setGeneric(f, where = where)`, which takes the implicit generic of the base function. It
    // is built here without effects and stored once the rest of the call is known to succeed.
    let mut implicit = None;
    if generic.r_type() == SexpType::Nil
        && primitive.is_none()
        && let Some(function) = visible
        && let Some(made) = implicit_generic(context, name_symbol, function, place)?
    {
        generic = made.generic;
        implicit = Some(made);
    }
    // `setMethod()` stores a method for a generic whose body does more than dispatch, such as
    // `coerce` and `initialize`, exactly as for a standard one.
    if !is_standard_generic(context, generic, true)? {
        bail!(skip, "no standard generic of this name is found");
    }
    let Some(generic_function) = generic.downcast::<Closure>() else {
        bail!(skip, "no standard generic of this name is found");
    };
    match primitive {
        // The generic the methods package set up for a primitive has the primitive as its
        // default method, and is the one its dispatch uses once methods are on.
        Some(function) => {
            let default = handles::get_attribute(
                context,
                generic,
                handles::symbol(|symbols| symbols.default),
            );
            if !default.is(function)
                || crate::dispatch::primitive_methods(context, function)
                    .is_some_and(|(found, _)| !found.is(generic))
            {
                bail!(
                    skip,
                    "the primitive dispatches to a different generic than the methods package's own"
                );
            }
        }
        None if !has_closure_default(context, generic)? => bail!(
            skip,
            "the generic's default method is a primitive or an internal function"
        ),
        None => {}
    }
    // `getGeneric()` caches a generic it finds that is also the global binding.
    if let Some(global) = quiet_value(context, name_symbol, handles::global_environment())?
        && crate::methods::is_function(global)
    {
        let cached = match methods_value(context, ".genericTable")?
            .and_then(|table| table.downcast::<Environment>())
        {
            Some(table) => quiet_value(context, name_symbol, table)?,
            None => None,
        };
        if !global.is(generic) || !cached.is_some_and(|cached| cached.is(generic)) {
            bail!(
                skip,
                "a different function of this name is bound in the global environment, or the generic is not cached"
            );
        }
    }
    let generic_name = slot_text(context, generic, "generic")?;
    let generic_package = slot_text(context, generic, "package")?;
    let table_symbol = table_meta_symbol(context, &generic_name, &generic_package)?;
    let sealed_check_table = match visible {
        _ if implicit.is_some() => None,
        None => None,
        Some(function) if primitive.is_some_and(|primitive| primitive.is(function)) => None,
        Some(function) if function.is(generic) => {
            match quiet_value(context, table_symbol, place)? {
                Some(table) => match table.downcast::<Environment>() {
                    Some(table) => Some(table),
                    None => bail!(
                        skip,
                        "the generic's method table is bound to something other than an environment"
                    ),
                },
                None => None,
            }
        }
        _ => bail!(skip, "the visible function of this name is not the generic"),
    };

    let arguments = slot(context, generic, known(|symbols| symbols.signature))?;
    let Some(arguments) = arguments.standard::<Str>() else {
        bail!(
            skip,
            "the generic's signature is not a plain character vector"
        );
    };
    let Some(signature) = forced_arg(context, frame, "signature")? else {
        bail!(skip, "`signature` is missing");
    };
    let Some(signature) = match_signature(context, signature, arguments)? else {
        bail!(
            skip,
            "the signature names a class that is not defined yet, or names an argument the generic does not have"
        );
    };
    if primitive.is_some() && sealed_primitive_method(context, &name_text, signature)? {
        bail!(
            skip,
            "the method is for a primitive and its signature names only basic classes, which seals it"
        );
    }
    let Some(definition) = forced_arg(context, frame, "definition")? else {
        bail!(skip, "`definition` is missing");
    };
    let class_symbol = handles::symbol(|symbols| symbols.class);
    let Some(definition) = definition.downcast::<Closure>().filter(|definition| {
        !handles::is_s4(definition.value())
            && handles::get_attribute(context, *definition, class_symbol).r_type() == SexpType::Nil
    }) else {
        bail!(skip, "`definition` is not a plain R function");
    };
    let Some(definition) =
        conform_definition(context, definition, generic_function, signature, arguments)?
    else {
        bail!(
            skip,
            "the method's formals differ from the generic's by a renamed or omitted argument, or a different order"
        );
    };
    let env = context.root(generic_function.read(context).environment());
    let (Some(methods_table), Some(all_table)) = (
        quiet_value(context, known(|symbols| symbols.mtable), env)?,
        quiet_value(context, known(|symbols| symbols.all_mtable), env)?,
    ) else {
        bail!(skip, "the generic's environment has no methods tables");
    };
    let (Some(methods_table), Some(all_table)) = (
        methods_table.downcast::<Environment>(),
        all_table.downcast::<Environment>(),
    ) else {
        bail!(skip, "the generic's methods tables are not environments");
    };
    let Some(signature_length) = quiet_value(context, known(|symbols| symbols.sig_length), env)?
    else {
        bail!(skip, "the generic's signature length is not a number");
    };
    let Ok(signature_length) = usize::try_from(handles::integer_scalar(context, signature_length))
    else {
        bail!(skip, "the generic's signature length is not a number");
    };
    let Some(signature) = match_signature_length(context, signature, signature_length)? else {
        bail!(
            skip,
            "the signature is longer than the arguments the generic dispatches on"
        );
    };
    let label = signature_label(context, signature)?;
    if let Some(table) = sealed_check_table
        && let Some(existing) = quiet_value(context, label, table)?
        && (existing.r_type() == SexpType::Environment
            || handles::inherits(context, existing, "SealedMethodDefinition"))
    {
        bail!(skip, "a sealed method for this signature exists");
    }
    if !no_methods_lists(context)?
        || !cache_on_assign(context, place)?
        || duplicate_classes(context)?
    {
        bail!(
            skip,
            "methods lists are on, `where` does not cache on assign, or two packages define a class of the same name"
        );
    }
    let meta_table = match quiet_value(context, table_symbol, place)? {
        _ if implicit.is_some() && !assignable(context, place, table_symbol) => bail!(
            skip,
            "the implicit generic's method table cannot be assigned in this namespace"
        ),
        Some(_) if implicit.is_some() => {
            bail!(skip, "an implicit generic already has a method table here")
        }
        Some(table) => match table.downcast::<Environment>() {
            Some(table) => Some(table),
            None => bail!(
                skip,
                "the generic's method table is bound to something other than an environment"
            ),
        },
        None => None,
    };
    // `.resetInheritedMethods()` turns a `MethodWithNext` it keeps back into a plain method
    // with `as()`, which runs R code.
    let label_symbol = handles::permanent(label);
    let direct = with_label(
        handles::bound_symbols(context, methods_table, true),
        label_symbol,
    );
    let all = with_label(
        handles::bound_symbols(context, all_table, true),
        label_symbol,
    );
    let copy_all = direct
        .iter()
        .any(|symbol| !all.iter().any(|other| other.is(*symbol)));
    for &symbol in &direct {
        if symbol.is(label_symbol) {
            continue;
        }
        let source = if copy_all { methods_table } else { all_table };
        match quiet_value(context, symbol, source)? {
            Some(method) if !handles::inherits(context, method, "MethodWithNext") => {}
            _ => bail!(
                skip,
                "an inherited method has a `callNextMethod()` chain to reset"
            ),
        }
    }

    // `.GenericAssign()`: the implicit generic goes into `where`, the generic cache and the
    // implicit generic cache, with a copy of its methods table as `where`'s metadata.
    let meta_table = match implicit {
        Some(made) => {
            eval::define_variable(context, name_symbol, generic, place)?;
            eval::define_variable(context, name_symbol, generic, made.generic_table)?;
            eval::define_variable(context, name_symbol, generic, made.implicit_table)?;
            eval::define_variable(context, table_symbol, made.meta_table.value(), place)?;
            Some(made.meta_table)
        }
        None => meta_table,
    };
    let method = method_definition(context, definition, signature, generic, arguments)?;
    eval::define_variable(context, label, method, methods_table)?;
    eval::define_variable(context, label, method, all_table)?;
    let meta_table = match meta_table {
        Some(table) => table,
        None => {
            let table = hashed_env(context, env)?;
            eval::define_variable(context, table_symbol, table.value(), place)?;
            table
        }
    };
    eval::define_variable(context, label, method, meta_table)?;
    reset_inherited_methods(context, methods_table, all_table)?;
    if let Some(table) = generic_table {
        eval::define_variable(context, name_symbol, generic, table)?;
    }
    if let Some(primitive) = primitive {
        crate::dispatch::set_primitive_methods(primitive, "reset", generic, handles::null())?;
    }
    handles::logical_constant(context, 1)
}

/// The closure `setMethod()` makes of a method definition, before `asMethodDefinition()`.
/// Formals that match the generic's by name keep the method as it is, except that
/// `matchDefaults()` gives an argument without a default the generic's default. Other formals go
/// through `conformMethod()` and `rematchDefinition()`: a method that only leaves out arguments
/// but keeps `...` takes the generic's formals, and any other becomes `.local` inside a closure on
/// the generic's formals, which calls it with the arguments both share. `None` leaves the R code
/// to warn about the renamed argument of a one-argument generic, expand the signature for an
/// omitted argument the signature names, or signal its error. `signature_arguments` is the
/// generic's `signature` slot.
fn conform_definition<'s>(
    context: &mut Cx<'s>,
    definition: Local<'s, Closure>,
    generic: Local<'s, Closure>,
    signature: Local<'s, Str>,
    signature_arguments: Local<'s, Str>,
) -> R<Option<Local<'s, Closure>>> {
    let null = handles::null();
    let fields = definition.read(context);
    let (method_formals, body, env) = (
        context.root(fields.formals()),
        context.root(fields.body()),
        context.root(fields.environment()),
    );
    let generic_formals = context.root(generic.read(context).formals());
    let method_names = formal_names(context, method_formals);
    let generic_names = formal_names(context, generic_formals);
    let dots = handles::symbol(|symbols| symbols.dots);
    if same_symbols(&method_names, &generic_names) {
        if same_formals(context, method_formals, generic_formals) {
            return Ok(Some(definition));
        }
        // `formals<-` makes a plain closure, so the method's attributes go.
        let mut formals = Vec::with_capacity(method_names.len());
        let (mut method_cell, mut generic_cell) = (method_formals, generic_formals);
        while let Some(method_pair) = method_cell.downcast::<Pairlist>() {
            let method_fields = method_pair.read(context);
            let generic_pair = generic_cell.downcast::<Pairlist>();
            let default = if method_fields.head().is(handles::missing_argument()) {
                generic_pair.map_or(null, |pair| context.root(pair.read(context).head()))
            } else {
                context.root(method_fields.head())
            };
            formals.push((context.root(method_fields.tag()), default));
            method_cell = context.root(method_fields.rest());
            generic_cell =
                generic_pair.map_or(null, |pair| context.root(pair.read(context).rest()));
        }
        let formals = tagged_pairlist(context, &formals)?;
        return handles::plain_closure(context, formals, body, env).map(Some);
    }
    if method_names.len() == 1 && generic_names.len() == 1 {
        return Ok(None);
    }
    let keeps_dots = method_names.iter().any(|name| name.is(dots));
    let position_in_method = |name: Local<'s, Symbol>| {
        method_names
            .iter()
            .position(|method_name| method_name.is(name))
    };

    // `conformMethod()`: an omitted argument the signature names changes the signature or is an
    // error, and an order the generic does not share is an error.
    if signature_arguments.len() < signature.len() {
        return Ok(None);
    }
    let mut last = None;
    for &name in &generic_names {
        if name.is(dots) && !keeps_dots {
            continue;
        }
        let Some(position) = position_in_method(name) else {
            let text = name.read(context).name().bytes();
            if signature_arguments
                .iter(context)
                .take(signature.len())
                .any(|argument| argument.bytes() == text)
            {
                return Ok(None);
            }
            continue;
        };
        if last.is_some_and(|last| position < last) {
            return Ok(None);
        }
        last = Some(position);
    }

    // `rematchDefinition()`.
    let in_generic = |name: &Local<'s, Symbol>| generic_names.iter().any(|other| other.is(*name));
    let added = method_names.iter().any(|name| !in_generic(name));
    if !added && keeps_dots {
        // `formals(definition) <- formals(generic)`, which makes a plain closure.
        let mut formals = Vec::with_capacity(generic_names.len());
        let mut cell = generic_formals;
        while let Some(pair) = cell.downcast::<Pairlist>() {
            let pair = pair.read(context);
            formals.push((context.root(pair.tag()), context.root(pair.head())));
            cell = context.root(pair.rest());
        }
        let formals = tagged_pairlist(context, &formals)?;
        return handles::plain_closure(context, formals, body, env).map(Some);
    }
    let dots_position = generic_names.iter().position(|name| name.is(dots));
    if added && dots_position.is_none() {
        return Ok(None);
    }
    let used: Vec<bool> = generic_names
        .iter()
        .map(|name| method_names.iter().any(|other| other.is(*name)))
        .collect();
    let call_arguments: Vec<Local<'s, Symbol>> = generic_names
        .iter()
        .zip(&used)
        .filter(|&(name, &used)| used || name.is(dots))
        .map(|(&name, _)| name)
        .collect();
    let mut call_names: Option<Vec<Option<Local<'s, Symbol>>>> = None;
    let trailing = match dots_position {
        Some(position) if keeps_dots || added => generic_names.len() - position - 1,
        _ => 0,
    };
    if trailing > 0 {
        let generic_tail = &generic_names[generic_names.len() - trailing..];
        if method_names.len() < trailing
            || !same_symbols(&method_names[method_names.len() - trailing..], generic_tail)
        {
            return Ok(None);
        }
        let mut names = vec![None; call_arguments.len()];
        let start = names.len() - trailing;
        for (name, &tail) in names[start..].iter_mut().zip(generic_tail) {
            *name = Some(tail);
        }
        call_names = Some(names);
    }
    // An argument from the first `missing` signature element on, up to `...`, is passed by name.
    // As in R, the signature position is compared with the position among the formals.
    let missing = signature
        .iter(context)
        .position(|class| class.bytes() == b"missing");
    if let Some(missing) = missing {
        let by_name: Vec<Local<'s, Symbol>> = (0..generic_names.len())
            .filter(|&index| {
                used[index]
                    && missing <= index
                    && index < dots_position.unwrap_or(generic_names.len())
            })
            .map(|index| generic_names[index])
            .collect();
        if !by_name.is_empty() {
            let names = call_names.get_or_insert_with(|| vec![None; call_arguments.len()]);
            for name in by_name {
                if let Some(index) = call_arguments.iter().position(|argument| argument.is(name)) {
                    names[index] = Some(name);
                }
            }
        }
    }
    let arguments: Vec<(Local<'s>, Local<'s>)> = call_arguments
        .iter()
        .enumerate()
        .map(|(index, &argument)| {
            let tag = call_names
                .as_ref()
                .and_then(|names| names[index])
                .map_or(null, |name| name.value());
            (tag, argument.value())
        })
        .collect();
    let local = symbol_named(context, b".local")?;
    let arguments = tagged_pairlist(context, &arguments)?;
    let call = handles::language(context, local.value(), arguments)?;
    let definition_cell = handles::cons(context, null, definition.value(), null)?;
    let assigned = handles::cons(context, null, local.value(), definition_cell)?;
    let assignment = handles::language(context, known(|symbols| symbols.assign).value(), assigned)?;
    let call_cell = handles::cons(context, null, call.value(), null)?;
    let statements = handles::cons(context, null, assignment.value(), call_cell)?;
    let block = handles::language(context, known(|symbols| symbols.brace).value(), statements)?;

    // `.copyMethodDefaults()` and then `matchDefaults()`: a default the method gives wins unless
    // it is a symbol or missing.
    let mut formals = Vec::with_capacity(generic_names.len());
    let mut cell = generic_formals;
    while let Some(pair) = cell.downcast::<Pairlist>() {
        let pair = pair.read(context);
        let tag = pair.tag();
        let mut default = pair.head();
        if let Some(position) = tag
            .downcast::<Symbol>()
            .and_then(|tag| method_names.iter().position(|name| name.is(tag)))
        {
            let mut method_cell = method_formals.read(context);
            for _ in 0..position {
                method_cell = method_cell
                    .downcast::<Pairlist>()
                    .map_or(null.read(context), |method_pair| method_pair.rest());
            }
            let method_default = method_cell
                .downcast::<Pairlist>()
                .map_or(null.read(context), |method_pair| method_pair.head());
            if method_default.r_type() != SexpType::Symbol {
                default = method_default;
            }
        }
        formals.push((context.root(tag), context.root(default)));
        cell = context.root(pair.rest());
    }
    let formals = tagged_pairlist(context, &formals)?;
    handles::plain_closure(context, formals, block.value(), env).map(Some)
}

/// Whether two lists of symbols are the same symbols in the same order.
fn same_symbols(left: &[Local<'_, Symbol>], right: &[Local<'_, Symbol>]) -> bool {
    left.len() == right.len() && left.iter().zip(right).all(|(left, right)| left.is(*right))
}

/// A pairlist of `(tag, value)` pairs, a `NULL` tag leaving its cell untagged.
fn tagged_pairlist<'s>(context: &mut Cx<'s>, cells: &[(Local<'s>, Local<'s>)]) -> R<Local<'s>> {
    let mut list = handles::null();
    for &(tag, value) in cells.iter().rev() {
        list = handles::cons(context, tag, value, list)?;
    }
    Ok(list)
}

/// `.isSealedMethod()` for a primitive: a method on basic classes only is sealed, because the
/// primitive dispatches only when an argument is an S4 object. Subset operators look at every
/// argument class, the others at the first one. `%*%` and the cross products take the second
/// argument into account too, so they count as sealed here.
fn sealed_primitive_method<'s>(
    context: &mut Cx<'s>,
    name: &[u8],
    signature: Local<'s, Str>,
) -> R<bool> {
    if signature.is_empty() || matches!(name, b"%*%" | b"crossprod" | b"tcrossprod") {
        return Ok(true);
    }
    let Some(basic) = basic_classes(context)? else {
        return Ok(false);
    };
    let is_basic = |index: usize| {
        let class = signature.get(context, index).bytes();
        basic.iter(context).any(|basic| basic.bytes() == class)
    };
    Ok(if matches!(name, b"[" | b"[[" | b"[<-" | b"[[<-") {
        (0..signature.len()).all(is_basic)
    } else {
        is_basic(0)
    })
}

/// `.resetInheritedMethods(fenv, mtable)` once no kept method is a `MethodWithNext`: drops the
/// inherited methods from `.AllMTable`, and copies the direct ones in again when one is missing.
fn reset_inherited_methods(
    context: &mut Cx<'_>,
    methods_table: Local<'_, Environment>,
    all_table: Local<'_, Environment>,
) -> R<()> {
    let direct = handles::bound_symbols(context, methods_table, true);
    let all = handles::bound_symbols(context, all_table, true);
    for &symbol in &all {
        if !direct.iter().any(|other| other.is(symbol)) {
            handles::remove_binding(context, all_table, symbol)?;
        }
    }
    if direct
        .iter()
        .any(|symbol| !all.iter().any(|other| other.is(*symbol)))
    {
        for &symbol in &direct {
            if let Some(value) = eval::frame_content(context, methods_table, symbol)? {
                eval::define_variable(context, handles::interned_symbol(symbol), value, all_table)?;
            }
        }
    }
    Ok(())
}

/// The `MethodDefinition` that `asMethodDefinition(definition, signature)` makes, with its
/// `generic` slot set: a copy of the closure with the signature as its `target` and `defined`
/// slots, named by the generic's `signature` slot `arguments`.
fn method_definition<'s>(
    context: &mut Cx<'s>,
    definition: Local<'s, Closure>,
    signature: Local<'s, Str>,
    generic: Local<'s>,
    arguments: Local<'s, Str>,
) -> R<Local<'s>> {
    let env = context.root(definition.read(context).environment());
    let mut method = handles::rebound_closure(context, definition, env)?;
    let target = signature_object(context, signature, arguments)?;
    let generic_name = context.root(handles::get_attribute(
        context,
        generic,
        handles::symbol(|symbols| symbols.generic),
    ));
    let class = methods_class(context, "MethodDefinition")?;
    for (attribute, value) in [
        ("target", target),
        ("defined", target),
        ("generic", generic_name),
        ("class", class),
    ] {
        let symbol = handles::install_bytes(context, attribute.as_bytes())?;
        handles::set_attribute(context, &mut method, symbol, value)?;
    }
    append_attributes(context, definition.value(), &mut method)?;
    handles::mark_s4(context, &mut method);
    Ok(method.finish())
}

/// A `signature` object for a matched signature: its class names, named by the generic's
/// signature arguments `arguments` (which `.MakeSignature()` names them by when padding dropped
/// the names `matchSignature()` gave, the same ones), with their packages.
fn signature_object<'s>(
    context: &mut Cx<'s>,
    signature: Local<'s, Str>,
    arguments: Local<'s, Str>,
) -> R<Local<'s>> {
    let count = signature.len();
    let mut object = context.alloc::<Str>(count)?;
    let mut names = context.alloc::<Str>(count)?;
    for index in 0..count {
        object.set(context, index, signature.get(context, index));
        let name = if index < arguments.len() {
            arguments.get(context, index)
        } else {
            handles::na()
        };
        names.set(context, index, name);
    }
    let names = names.finish();
    let mut object = object.owned();
    let package_symbol = handles::symbol(|symbols| symbols.package);
    handles::set_attribute(
        context,
        &mut object,
        handles::symbol(|symbols| symbols.names),
        names.value(),
    )?;
    let packages = context.root(handles::get_attribute(context, signature, package_symbol));
    handles::set_attribute(context, &mut object, package_symbol, packages)?;
    let class = methods_class(context, "signature")?;
    handles::set_attribute(
        context,
        &mut object,
        handles::symbol(|symbols| symbols.class),
        class,
    )?;
    handles::mark_s4(context, &mut object);
    Ok(object.finish().value())
}

/// `matchSignature(signature, generic, where)` for an unnamed or exactly named character
/// signature: one class name per signature argument `arguments` (the generic's `signature`
/// slot), `ANY` for the ones left out and trailing ones dropped, named by the arguments, with
/// the classes' packages as its `package` attribute. Classes come from the class cache; `None`
/// for anything else.
fn match_signature<'s>(
    context: &mut Cx<'s>,
    signature: Local<'s>,
    arguments: Local<'s, Str>,
) -> R<Option<Local<'s, Str>>> {
    let count = handles::length(context, signature);
    if signature.r_type() != SexpType::String
        && !(signature.r_type() == SexpType::Nil || count == 0)
    {
        return Ok(None);
    }
    let names_symbol = handles::symbol(|symbols| symbols.names);
    let package_symbol = handles::symbol(|symbols| symbols.package);
    if handles::attribute_cells(context, signature)
        .any(|(tag, _)| !tag.is(names_symbol) && !tag.is(package_symbol))
    {
        return Ok(None);
    }
    if count == 0 {
        return Ok(Some(context.alloc::<Str>(0)?.finish()));
    }
    let Some(signature) = signature.standard::<Str>() else {
        return Ok(None);
    };
    if count > arguments.len() {
        return Ok(None);
    }
    let given_packages = handles::get_attribute(context, signature, package_symbol);
    let given_packages = match given_packages.standard::<Str>() {
        _ if given_packages.r_type() == SexpType::Nil => None,
        Some(packages) if packages.len() == count => Some(context.root(packages)),
        _ => return Ok(None),
    };
    let mut classes: Vec<Local<'s, Chars>> = Vec::with_capacity(count);
    let mut packages: Vec<Local<'s, Chars>> = Vec::with_capacity(count);
    for index in 0..count {
        let class = signature.get(context, index);
        if handles::is_na(class) {
            return Ok(None);
        }
        let class = context.root(class);
        let given =
            given_packages.map_or(handles::blank(), |packages| packages.get(context, index));
        let package = if given.bytes().is_empty() {
            let mut name = context.alloc::<Str>(1)?;
            name.set(context, 0, class);
            let name = name.finish();
            let Some(definition) = cached_class(context, name.value())? else {
                return Ok(None);
            };
            let package = slot(context, definition, known(|symbols| symbols.package))?;
            let Some(package) = package
                .standard::<Str>()
                .filter(|package| package.len() == 1)
            else {
                return Ok(None);
            };
            context.root(package.get(context, 0))
        } else {
            context.root(given)
        };
        classes.push(class);
        packages.push(package);
    }
    // Named elements go to the arguments of the same name, unnamed ones to the rest in order,
    // as `match.call()` matches them; a partial or unknown name is left to the R code.
    let argument_count = arguments.len();
    let mut positions = vec![usize::MAX; count];
    let mut taken = vec![false; argument_count];
    let names = handles::get_attribute(context, signature, names_symbol);
    if names.r_type() != SexpType::Nil {
        let Some(names) = names.standard::<Str>().filter(|names| names.len() == count) else {
            return Ok(None);
        };
        for index in 0..count {
            let name = names.get(index).bytes();
            if name.is_empty() {
                continue;
            }
            let Some(position) = arguments
                .iter(context)
                .position(|argument| argument.bytes() == name)
            else {
                return Ok(None);
            };
            if taken[position] {
                return Ok(None);
            }
            taken[position] = true;
            positions[index] = position;
        }
    }
    let mut next = 0;
    for position in &mut positions {
        if *position != usize::MAX {
            continue;
        }
        while next < argument_count && taken[next] {
            next += 1;
        }
        if next == argument_count {
            return Ok(None);
        }
        taken[next] = true;
        *position = next;
    }
    // The class each argument gets, as an index into `classes`, `None` for `ANY`.
    let mut chosen = vec![None; argument_count];
    for (index, &position) in positions.iter().enumerate() {
        chosen[position] = Some(index);
    }
    let mut kept = argument_count;
    while kept > 1 && chosen[kept - 1].is_none_or(|index| classes[index].bytes(context) == b"ANY") {
        kept -= 1;
    }
    let defaults = handles::text_vector(context, &["ANY", "methods"])?;
    let mut result = context.alloc::<Str>(kept)?;
    let mut result_names = context.alloc::<Str>(kept)?;
    let mut result_packages = context.alloc::<Str>(kept)?;
    for (index, chosen) in chosen.iter().take(kept).enumerate() {
        match *chosen {
            Some(class) => {
                result.set(context, index, classes[class]);
                result_packages.set(context, index, packages[class]);
            }
            None => {
                result.set(context, index, defaults.get(context, 0));
                result_packages.set(context, index, defaults.get(context, 1));
            }
        }
        result_names.set(context, index, arguments.get(context, index));
    }
    let (result_names, result_packages) = (result_names.finish(), result_packages.finish());
    let mut result = result.owned();
    handles::set_attribute(context, &mut result, names_symbol, result_names.value())?;
    handles::set_attribute(
        context,
        &mut result,
        package_symbol,
        result_packages.value(),
    )?;
    Ok(Some(result.finish()))
}

/// `.matchSigLength(signature, ...)` for a generic that dispatches on `signature_length`
/// arguments: pads with `ANY` or drops trailing `ANY`s. `None` when the signature is longer,
/// which makes the R code rebuild the generic's tables.
fn match_signature_length<'s>(
    context: &mut Cx<'s>,
    signature: Local<'s, Str>,
    signature_length: usize,
) -> R<Option<Local<'s, Str>>> {
    let count = signature.len();
    let mut kept = count;
    while kept > signature_length && signature.get(context, kept - 1).bytes() == b"ANY" {
        kept -= 1;
    }
    if kept > signature_length {
        return Ok(None);
    }
    let package_symbol = handles::symbol(|symbols| symbols.package);
    let packages = handles::get_attribute(context, signature, package_symbol);
    let Some(packages) = packages
        .standard::<Str>()
        .filter(|packages| packages.len() == count)
    else {
        return Ok(None);
    };
    let packages = context.root(packages);
    let size = signature_length.max(kept);
    let mut result = context.alloc::<Str>(size)?;
    let mut result_packages = context.alloc::<Str>(size)?;
    let defaults = handles::text_vector(context, &["ANY", "methods"])?;
    for index in 0..size {
        if index < kept {
            result.set(context, index, signature.get(context, index));
            result_packages.set(context, index, packages.get(context, index));
        } else {
            result.set(context, index, defaults.get(context, 0));
            result_packages.set(context, index, defaults.get(context, 1));
        }
    }
    let result_packages = result_packages.finish();
    let mut result = result.owned();
    handles::set_attribute(
        context,
        &mut result,
        package_symbol,
        result_packages.value(),
    )?;
    Ok(Some(result.finish()))
}

/// `symbols` with `label` added at the end unless it is among them.
fn with_label(
    mut symbols: Vec<Gc<'static, Symbol>>,
    label: Gc<'static, Symbol>,
) -> Vec<Gc<'static, Symbol>> {
    if !symbols.iter().any(|symbol| symbol.is(label)) {
        symbols.push(label);
    }
    symbols
}

/// `setClass(Class, ...)` for a new class of the package `where` belongs to, given by `slots`
/// (or named `representation` entries) of defined classes, a `prototype` list of slot values,
/// and `contains` naming classes of the same package, or as `representation = "VIRTUAL"` alone.
/// Builds the definition `makeClassRepresentation()`, `completeClassDefinition()` and `setIs()`
/// build, with the same extension objects and their coerce and replace methods, and makes the
/// same changes: binds the definitions of the class and of each class it extends, which records
/// the new subclass, in `where` and in the class cache, and returns the generator function.
///
/// The shapes taken are the ones in which the R code computes the inheritance graph by
/// appending: the first superclass may have superclasses of its own, later ones may not, and no
/// class is reached twice. Every class involved is defined by the package itself, so its
/// definition is rebound where it lives.
fn do_set_class<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    report_fallback(context, args, "setClass", "Class", set_class)
}

fn set_class<'s>(context: &mut Cx<'s>, frame: Local<'s, Environment>) -> R<Local<'s>> {
    let skip = handles::logical_constant(context, 0)?;
    if !native_definitions() {
        bail!(
            skip,
            "`RY_METHODS_NATIVE=0` turns the native definitions off"
        );
    }
    for name in [
        handles::symbol(|symbols| symbols.access),
        handles::symbol(|symbols| symbols.version),
        handles::symbol(|symbols| symbols.sealed),
        handles::symbol(|symbols| symbols.package),
        handles::symbol(|symbols| symbols.s3_methods),
    ] {
        if !eval::formal_is_missing(context, name, frame.read(context))? {
            bail!(
                skip,
                "an `access`, `version`, `sealed`, `package` or `S3methods` argument is given"
            );
        }
    }
    let Some(class) = forced_arg(context, frame, "Class")? else {
        bail!(skip, "`Class` is missing");
    };
    let Some(class) = class
        .standard::<Str>()
        .filter(|_| is_plain_name(context, class))
    else {
        bail!(skip, "`Class` is not a single plain string");
    };
    let Some(place) = forced_arg(context, frame, "where")? else {
        bail!(skip, "`where` is missing");
    };
    let Some(place) = place
        .downcast::<Environment>()
        .filter(|place| !place.read(context).has_flag(gp::FRAME_LOCKED))
    else {
        bail!(skip, "`where` is not an environment, or is locked");
    };
    let Some(package) = package_name(context, place)? else {
        bail!(skip, "the package name of `where` needs a search");
    };
    if !is_loaded_namespace(context, package, place)? {
        bail!(skip, "`where` is not the namespace of a loaded package");
    }
    if !cache_on_assign(context, place)? || duplicate_classes(context)? {
        bail!(
            skip,
            "`where` does not cache on assign, or two packages define a class of the same name"
        );
    }
    let Some(class_table) = methods_value(context, ".classTable")? else {
        bail!(skip, "the methods package's class table is missing");
    };
    let Some(class_table) = class_table.downcast::<Environment>() else {
        bail!(skip, "the class is already defined");
    };
    if crate::methods::cached_class_definition(context, class.value(), class_table)?.r_type()
        != SexpType::Nil
    {
        bail!(skip, "the class is already defined");
    }
    let name = context.root(class.get(context, 0));
    let name_text = text_of(context, name);
    let meta = class_meta_symbol(context, &name_text)?;
    if bound_from(context, meta, place) || !assignable(context, place, meta) {
        bail!(
            skip,
            "a definition of the class is already visible from `where`, or its binding there is locked"
        );
    }

    // `setClass()` takes the unnamed elements of a representation as superclasses ahead of
    // `contains`, and the superclass `VIRTUAL` as the mark of a virtual class.
    let mut own: Vec<SlotClass<'s>> = Vec::new();
    let mut super_names: Vec<Local<'s, Chars>> = Vec::new();
    if !argument_missing(context, frame, |symbols| symbols.slots)? {
        if !argument_missing(context, frame, |symbols| symbols.representation)? {
            bail!(skip, "both `slots` and `representation` are given");
        }
        let Some(slots) = forced_arg(context, frame, "slots")? else {
            bail!(skip, "`slots` is missing");
        };
        let Some(pairs) = named_classes(context, slots)? else {
            bail!(
                skip,
                "`slots` is not a named character vector of distinct slot names"
            );
        };
        own = pairs;
    } else if !argument_missing(context, frame, |symbols| symbols.representation)? {
        let Some(representation) = forced_arg(context, frame, "representation")? else {
            bail!(skip, "`representation` is missing");
        };
        let Some((pairs, listed)) = representation_parts(context, representation)? else {
            if handles::inherits(context, representation, "ClassUnionRepresentation") {
                // `setClassUnion()`'s R code defines the union this way, and has said why.
                LAST_BAIL.with(|last| last.set((UNREPORTED, "")));
                return Ok(skip);
            }
            bail!(skip, "`representation` is not a list of single class names");
        };
        own = pairs;
        super_names = listed;
    }
    if !argument_missing(context, frame, |symbols| symbols.contains)? {
        let Some(contains) = forced_arg(context, frame, "contains")? else {
            bail!(skip, "`contains` is missing");
        };
        let contains = match crate::methods::strings(context, contains)? {
            Some(strings) if contains.attributes(context).r_type() == SexpType::Nil => strings,
            _ => bail!(skip, "`contains` is not a plain character vector"),
        };
        for index in 0..contains.len() {
            super_names.push(context.root(contains.get(context, index)));
        }
    }
    let virtual_class = super_names
        .iter()
        .any(|superclass| superclass.bytes(context) == b"VIRTUAL");
    super_names.retain(|superclass| superclass.bytes(context) != b"VIRTUAL");
    let prototype = if argument_missing(context, frame, |symbols| symbols.prototype)? {
        None
    } else {
        match forced_arg(context, frame, "prototype")? {
            Some(value) if value.r_type() == SexpType::Nil => None,
            Some(value) if handles::is_s4(value) => match prototype_def_list(context, value)? {
                Some(list) => Some(list),
                None => bail!(skip, "a `prototype()` with a data part or unset slots"),
            },
            Some(value) => Some(value),
            None => bail!(skip, "`prototype` is missing"),
        }
    };
    // `.makeValidityMethod()` keeps a function whose one argument is `object` as it is.
    let validity = if argument_missing(context, frame, |symbols| symbols.validity)? {
        handles::null()
    } else {
        match forced_arg(context, frame, "validity")? {
            Some(value) if value.r_type() == SexpType::Nil => value,
            Some(value) if is_object_function(context, value)? => value,
            _ => bail!(
                skip,
                "`validity` is not a function whose only argument is `object`"
            ),
        }
    };
    let mut prototype_names: Vec<Local<'s, Chars>> = Vec::new();
    let mut prototype_values = None;
    if let Some(list) = prototype {
        let names = handles::names_of(context, list)?;
        let more_attributes = list
            .attributes(context)
            .downcast::<Pairlist>()
            .is_some_and(|cell| cell.rest().r_type() != SexpType::Nil);
        if list.r_type() != SexpType::List
            || handles::is_s4(list)
            || names.r_type() != SexpType::String
            || more_attributes
        {
            bail!(skip, "`prototype` is not a plain named list");
        }
        let (Some(elements), Some(names)) = (
            handles::dense::<List>(context, list)?,
            handles::dense::<Str>(context, names)?,
        ) else {
            bail!(skip, "`prototype` is not a plain named list");
        };
        if names.len() != elements.len() {
            bail!(skip, "`prototype` is not a plain named list");
        }
        for index in 0..elements.len() {
            prototype_names.push(context.root(names.get(context, index)));
        }
        if !distinct_names(context, &prototype_names) {
            bail!(skip, "`prototype` names a slot twice");
        }
        prototype_values = Some(elements);
    }
    if virtual_class && (!own.is_empty() || prototype.is_some()) {
        bail!(skip, "a virtual class with slots or a prototype");
    }
    if !virtual_class && own.is_empty() && super_names.is_empty() {
        bail!(
            skip,
            "a class without slots or superclasses, which R makes virtual"
        );
    }

    let mut supers: Vec<Super<'s>> = Vec::new();
    for (index, &super_name) in super_names.iter().enumerate() {
        let super_text = super_name.bytes(context);
        if handles::is_na(super_name.read(context))
            || supers
                .iter()
                .any(|superclass| superclass.name.bytes(context) == super_text)
            || super_text == name_text.as_slice()
        {
            bail!(
                skip,
                "a superclass is `NA`, is listed twice, or is the class itself"
            );
        }
        let definition = match local_class(context, super_name, package, place)? {
            Ok(definition) => definition,
            Err(reason) => bail!(skip, reason),
        };
        let superclasses = slot(context, definition, known(|symbols| symbols.contains))?;
        if index > 0 && handles::length(context, superclasses) > 0 {
            bail!(
                skip,
                "a superclass after the first has superclasses of its own"
            );
        }
        supers.push(Super {
            name: super_name,
            definition,
        });
    }
    // The superclasses of the first superclass, which the new class extends through it, and
    // the first superclass's extension to each.
    let mut ancestors: Vec<Super<'s>> = Vec::new();
    let mut ancestor_extensions: Vec<Local<'s>> = Vec::new();
    if let Some(first) = supers.first() {
        let extensions = slot(context, first.definition, known(|symbols| symbols.contains))?;
        for (ancestor_name, extension) in list_entries(context, extensions)? {
            let ancestor_text = ancestor_name.bytes(context);
            if supers
                .iter()
                .any(|superclass| superclass.name.bytes(context) == ancestor_text)
            {
                bail!(
                    skip,
                    "a listed superclass is also a superclass of the first one"
                );
            }
            let definition = match local_class(context, ancestor_name, package, place)? {
                Ok(definition) => definition,
                Err(reason) => bail!(skip, reason),
            };
            if !plain_extension(context, extension)? {
                bail!(
                    skip,
                    "the first superclass extends one of its superclasses conditionally or through a data part"
                );
            }
            ancestors.push(Super {
                name: ancestor_name,
                definition,
            });
            ancestor_extensions.push(extension);
        }
    }
    let mut lineage: Vec<Local<'s, Chars>> =
        supers.iter().map(|superclass| superclass.name).collect();
    lineage.extend(ancestors.iter().map(|ancestor| ancestor.name));
    for superclass in supers.iter().chain(&ancestors) {
        let subclasses = slot(
            context,
            superclass.definition,
            known(|symbols| symbols.subclasses),
        )?;
        if element(context, subclasses, &name_text)?.is_some() {
            bail!(skip, "a superclass already lists this class as a subclass");
        }
        if is_class_union(context, superclass.definition)? == Some(true)
            && !recachable(context, superclass.definition)?
        {
            bail!(
                skip,
                "a member of a class union the class extends is not defined yet, or is at a distance that is not a number"
            );
        }
    }

    let Some(needed) = methods_value(context, ".NeedPrimitiveMethods")? else {
        bail!(
            skip,
            "the methods package's list of classes needing primitive methods is missing"
        );
    };
    let needed = handles::names_of(context, needed)?;
    for &superclass in &lineage {
        let superclass_text = text_of(context, superclass);
        if position_of(context, needed, &superclass_text)?.is_some() {
            bail!(skip, "a superclass needs primitive methods set up");
        }
    }
    if !definition_caches(context, &name_text, &lineage, prototype.is_some())? {
        bail!(
            skip,
            "the dispatch caches are not filled yet, or a coerce method that `setIs()` would replace exists"
        );
    }

    // The slots: the class's own, then each superclass's, which include their superclasses'.
    let mut slots: Vec<Entry<'s>> = Vec::with_capacity(own.len());
    let mut slot_names: FxHashSet<Name> = own
        .iter()
        .map(|&(slot_name, _)| text_of(context, slot_name))
        .collect();
    for &(slot_name, slot_class) in &own {
        let class_string = scalar_of(context, slot_class)?;
        let Some(definition) = cached_class(context, class_string.value())? else {
            bail!(skip, "a slot class is not defined yet");
        };
        let class_package = slot(context, definition, known(|symbols| symbols.package))?;
        let qualified = with_package(context, slot_class, class_package)?;
        slots.push((slot_name, qualified));
    }
    for superclass in &supers {
        let super_slots = slot(
            context,
            superclass.definition,
            known(|symbols| symbols.slots),
        )?;
        for (slot_name, slot_class) in list_entries(context, super_slots)? {
            let slot_text = text_of(context, slot_name);
            if matches!(slot_text.as_slice(), b".Data" | b".S3Class")
                || !slot_names.insert(slot_text)
            {
                bail!(
                    skip,
                    "a superclass has a `.Data` or `.S3Class` slot, or two classes define the same slot"
                );
            }
            slots.push((slot_name, slot_class));
        }
    }
    if prototype_names.iter().any(|&prototype_name| {
        !slots
            .iter()
            .any(|&(slot_name, _)| slot_name.bytes(context) == prototype_name.bytes(context))
    }) {
        bail!(skip, "`prototype` names a slot the class does not have");
    }

    let Some(default_prototype) = methods_value(context, ".defaultPrototype")? else {
        bail!(skip, "the methods package's default prototype is missing");
    };
    let mut prototype_object = handles::deep_copy(context, default_prototype)?;
    let null_slot = s4_null(context)?;
    if let Some(elements) = prototype_values {
        for (index, &prototype_name) in prototype_names.iter().enumerate() {
            let value = context.root(elements.get(context, index));
            let stored = if value.r_type() == SexpType::Nil {
                null_slot.value()
            } else {
                value
            };
            let symbol = handles::install_name(context, prototype_name)?;
            handles::set_attribute(context, &mut prototype_object, symbol, stored)?;
        }
    }
    // Without a prototype list, `reconcilePropertiesAndPrototype()` fills the missing own slots
    // before `defaultPrototype()` copies the superclasses' slots. With one, it turns the list
    // into a `classPrototypeDef` and fills them in as attributes of that wrapper instead, so the
    // object gets them only after the superclasses' slots.
    let own_first = prototype.is_none();
    for phase in [true, false] {
        if phase == own_first {
            for &(slot_name, slot_class) in &own {
                let symbol = handles::install_name(context, slot_name)?;
                if has_attribute(context, prototype_object.get(), symbol) {
                    continue;
                }
                let Some(value) = try_new(context, slot_class, place)? else {
                    bail!(
                        skip,
                        "the default value of a slot needs an `initialize` method or other R code to make"
                    );
                };
                let stored = if value.r_type() == SexpType::Nil {
                    null_slot.value()
                } else {
                    value
                };
                handles::set_attribute(context, &mut prototype_object, symbol, stored)?;
            }
        } else {
            for superclass in &supers {
                let super_prototype = slot(
                    context,
                    superclass.definition,
                    known(|symbols| symbols.prototype),
                )?;
                let super_slots = slot(
                    context,
                    superclass.definition,
                    known(|symbols| symbols.slots),
                )?;
                let super_slots = handles::names_of(context, super_slots)?;
                let Some(super_slots) = crate::methods::strings(context, super_slots)? else {
                    continue;
                };
                for index in 0..super_slots.len() {
                    let symbol = handles::install_name_at(context, super_slots, index)?;
                    if !has_attribute(context, prototype_object.get(), symbol) {
                        let value =
                            context.root(handles::get_attribute(context, super_prototype, symbol));
                        handles::set_attribute(context, &mut prototype_object, symbol, value)?;
                    }
                }
            }
        }
    }
    for &(slot_name, slot_class) in &slots {
        let symbol = handles::install_name(context, slot_name)?;
        let value = context.root(handles::get_attribute(
            context,
            prototype_object.get(),
            symbol,
        ));
        if value.is(null_slot) {
            continue;
        }
        let Some(slot_class) = crate::methods::strings(context, slot_class)?
            .filter(|slot_class| !slot_class.is_empty())
        else {
            bail!(skip, "a slot class is not defined yet");
        };
        let slot_class = context.root(slot_class.get(context, 0));
        let class_string = scalar_of(context, slot_class)?;
        let Some(class_definition) = cached_class(context, class_string.value())? else {
            bail!(skip, "a slot class is not defined yet");
        };
        let virtual_flag = slot(context, class_definition, known(|symbols| symbols.virtual_))?;
        if is_true(context, virtual_flag) {
            continue;
        }
        let value_class = class_names(context, value)?;
        if value_class.is_empty() {
            bail!(
                skip,
                "a prototype value does not belong to its slot's class"
            );
        }
        let first_class = context.root(value_class.get(context, 0));
        let first_class = scalar_of(context, first_class)?;
        let first_definition = cached_class(context, first_class.value())?;
        let wanted = text_of(context, slot_class);
        if name_extends(context, first_class, first_definition, &wanted)? != Some(true) {
            bail!(
                skip,
                "a prototype value does not belong to its slot's class"
            );
        }
    }
    handles::mark_s4(context, &mut prototype_object);
    let prototype_object = prototype_object.finish();

    let Some(representation_class) = cached_class_named(context, b"classRepresentation")? else {
        bail!(skip, "the class `classRepresentation` is not defined yet");
    };
    let Some(extension_class) = cached_class_named(context, b"SClassExtension")? else {
        bail!(skip, "the class `SClassExtension` is not defined yet");
    };
    let class_name = with_package(context, name, package.value())?;

    // The direct extensions, as `setIs()` makes them once the class is complete.
    let slot_names: Vec<Local<'s, Chars>> = slots.iter().map(|&(slot_name, _)| slot_name).collect();
    let mut directs: Vec<Local<'s>> = Vec::with_capacity(supers.len());
    for superclass in &supers {
        let extension = direct_extension(
            context,
            extension_class,
            class_name,
            package,
            &slot_names,
            superclass,
            place,
        )?;
        directs.push(extension);
    }
    // The extensions through the first superclass: one in the new class's `contains`, and one
    // in each ancestor's `subclasses`, whose replace method names the superclass with its
    // package.
    let mut through_contains = Vec::with_capacity(ancestors.len());
    let mut through_subclasses = Vec::with_capacity(ancestors.len());
    if let (Some(first), Some(&direct)) = (supers.first(), directs.first()) {
        let first_class_name = slot(
            context,
            first.definition,
            known(|symbols| symbols.class_name),
        )?;
        for (ancestor, &to_extension) in ancestors.iter().zip(&ancestor_extensions) {
            let plain = scalar_of(context, first.name)?;
            let ancestor_name = scalar_of(context, ancestor.name)?;
            let contained = combine_extensions(
                context,
                direct,
                to_extension,
                plain.value(),
                ancestor_name.value(),
                first.definition,
            )?;
            let subclass = combine_extensions(
                context,
                direct,
                to_extension,
                first_class_name,
                ancestor_name.value(),
                first.definition,
            )?;
            let (Some(contained), Some(subclass)) = (contained, subclass) else {
                bail!(
                    skip,
                    "an extension through the first superclass is conditional or into a data part"
                );
            };
            through_contains.push(contained);
            through_subclasses.push(subclass);
        }
    }

    let mut contains_entries: Vec<Entry<'s>> = supers
        .iter()
        .zip(&directs)
        .map(|(superclass, &extension)| (superclass.name, extension))
        .collect();
    contains_entries.extend(
        ancestors
            .iter()
            .zip(&through_contains)
            .map(|(ancestor, &extension)| (ancestor.name, extension)),
    );
    sort_by_distance(context, &mut contains_entries)?;
    // `contains[["VIRTUAL"]] <- NULL` leaves the list's names behind.
    let contains_list = if !contains_entries.is_empty() || virtual_class {
        named_list(context, &contains_entries)?
    } else {
        context.alloc::<List>(0)?.finish().value()
    };
    let slots_list = if slots.is_empty() {
        context.alloc::<List>(0)?.finish().value()
    } else {
        named_list(context, &slots)?
    };
    let definition = crate::methods::new_object(context, representation_class)?;
    let version = handles::null_external_pointer(context)?;
    let virtual_flag = handles::logical_constant(context, i32::from(virtual_class))?;
    let access = context.alloc::<List>(0)?.finish().value();
    let sealed = handles::logical_constant(context, 0)?;
    let subclasses = context.alloc::<List>(0)?.finish().value();
    for (slot_name, value) in [
        ("className", class_name),
        ("slots", slots_list),
        ("contains", contains_list),
        ("prototype", prototype_object),
        ("virtual", virtual_flag),
        ("validity", validity),
        ("access", access),
        ("package", package.value()),
        ("versionKey", version),
        ("sealed", sealed),
        ("subclasses", subclasses),
    ] {
        let symbol = handles::install_bytes(context, slot_name.as_bytes())?;
        crate::subset::set_slot_in_place(context, definition, symbol, value)?;
    }

    let mut rebuilt = Vec::with_capacity(supers.len());
    let lookup = |context: &mut Cx<'s>, class: Local<'s, Chars>| -> R<Option<Local<'s>>> {
        if class.bytes(context) == name_text.as_slice() {
            return Ok(None);
        }
        let class = scalar_of(context, class)?;
        cached_class(context, class.value())
    };
    for (superclass, &direct) in supers.iter().zip(&directs) {
        let Some(subclasses) =
            walked_subclasses(context, superclass.definition, name, direct, &lookup)?
        else {
            bail!(
                skip,
                "a superclass has a subclass whose definition is unknown, or one it extends conditionally or through a data part"
            );
        };
        rebuilt.push(subclasses);
    }
    // `setClass()` calls `setIs()` for each direct superclass in turn. For the first, its
    // `completeSubclasses()` first calls `setIs()` for each ancestor, and only then assigns the
    // definition of the first superclass it read before them. Assigning a class union's definition
    // makes `.recacheSubclasses()` give each of the union's subclasses the union's extension for
    // it, in the class cache only, so the order decides which of those changes last.
    for (ancestor, &extension) in ancestors.iter().zip(&through_subclasses) {
        // `completeSubclasses()` adds the class to an ancestor only when `possibleExtends()`
        // finds no relation yet, and for a class union that is any of the class and its direct
        // superclasses among the union's subclasses.
        let existing = slot(
            context,
            ancestor.definition,
            known(|symbols| symbols.subclasses),
        )?;
        if is_class_union(context, ancestor.definition)? == Some(true) {
            let mut related = element(context, existing, &name_text)?.is_some();
            for &super_name in &super_names {
                if related {
                    break;
                }
                let super_text = text_of(context, super_name);
                related = element(context, existing, &super_text)?.is_some();
            }
            if related {
                continue;
            }
            let mut subclasses = list_entries(context, existing)?;
            subclasses.push((name, extension));
            record_subclasses(context, ancestor, &subclasses, true, place, class_table)?;
            recache_subclasses(context, ancestor.name, &subclasses, name, class_table)?;
        } else {
            let mut subclasses = list_entries(context, existing)?;
            subclasses.push((name, extension));
            record_subclasses(context, ancestor, &subclasses, true, place, class_table)?;
        }
    }
    for (index, (superclass, subclasses)) in supers.iter().zip(&rebuilt).enumerate() {
        record_subclasses(
            context,
            superclass,
            subclasses,
            index > 0,
            place,
            class_table,
        )?;
        if is_class_union(context, superclass.definition)? == Some(true) {
            recache_subclasses(context, superclass.name, subclasses, name, class_table)?;
        }
    }
    eval::define_variable(context, meta, definition, place)?;
    let class_symbol = chars_symbol(context, name)?;
    eval::define_variable(context, class_symbol, definition, class_table)?;
    if !supers.is_empty() {
        cache_extends(context, name, contains_list)?;
    }

    let generator = class_generator(context, class_name, package.value(), place)?;
    if trace_bails() {
        eprintln!(
            "methods fast path completes setClass(\"{}\")",
            String::from_utf8_lossy(&name_text)
        );
    }
    Ok(generator)
}

/// `classGeneratorFunction(definition, place)`: the function that calls `new()` for the class.
fn class_generator<'s>(
    context: &mut Cx<'s>,
    class_name: Local<'s>,
    package: Local<'s>,
    place: Local<'s, Environment>,
) -> R<Local<'s>> {
    let dots = known(|symbols| symbols.dots);
    let formals = handles::cons(
        context,
        dots.value(),
        handles::missing_argument(),
        handles::null(),
    )?;
    let new = symbol_named(context, b"new")?;
    let arguments = handles::cons(context, handles::null(), dots.value(), handles::null())?;
    let arguments = handles::cons(context, handles::null(), class_name, arguments)?;
    let body = handles::language(context, new.value(), arguments)?;
    let generator = handles::plain_closure(context, formals, body.value(), place)?;
    let mut generator = handles::unshared(context, generator.value())?;
    let generator_class = methods_class(context, "classGeneratorFunction")?;
    for (attribute, value) in [
        ("className", class_name),
        ("package", package),
        ("class", generator_class),
    ] {
        let symbol = handles::install_bytes(context, attribute.as_bytes())?;
        handles::set_attribute(context, &mut generator, symbol, value)?;
    }
    handles::mark_s4(context, &mut generator);
    Ok(generator.finish())
}

/// `setClassUnion(name, members, where)` for a new union of the package `where` belongs to.
/// Builds the union's definition as `setClass()` does for the `ClassUnionRepresentation` the R
/// code makes, then does what `setIs(member, name)` does for each member in turn, `NULL` first:
/// adds the member and its subclasses to the union's subclasses, puts the union among the
/// superclasses of each of them in the class cache, rebinds the member's definition with the
/// union among its superclasses where `findClass()` finds it, and, for a member of the same
/// package, rebinds its subclasses' definitions too, as `.checkSubclasses()` does.
///
/// Each member's step reads the definitions the earlier steps changed, so the fast path keeps
/// its changes in a [`Pending`] overlay and writes them only once every step has succeeded.
fn do_set_class_union<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    report_fallback(context, args, "setClassUnion", "name", set_class_union)
}

fn set_class_union<'s>(context: &mut Cx<'s>, frame: Local<'s, Environment>) -> R<Local<'s>> {
    let skip = handles::logical_constant(context, 0)?;
    if !native_definitions() {
        bail!(
            skip,
            "`RY_METHODS_NATIVE=0` turns the native definitions off"
        );
    }
    // GNU R forces `members`, then `where`, then `name`, which shows when a promise has effects.
    for argument in ["members", "where"] {
        forced_arg(context, frame, argument)?;
    }
    let Some(class) = forced_arg(context, frame, "name")? else {
        bail!(skip, "`name` is missing");
    };
    let Some(class) = class
        .standard::<Str>()
        .filter(|_| is_plain_name(context, class))
    else {
        bail!(skip, "`name` is not a single plain string");
    };
    let Some(members) = forced_arg(context, frame, "members")? else {
        bail!(skip, "`members` is missing");
    };
    let members = match crate::methods::strings(context, members)? {
        Some(strings)
            if members.attributes(context).r_type() == SexpType::Nil && !strings.is_empty() =>
        {
            strings
        }
        _ => bail!(skip, "`members` is not a plain, non-empty character vector"),
    };
    let mut member_names: Vec<Local<'s, Chars>> = Vec::with_capacity(members.len());
    for index in 0..members.len() {
        member_names.push(context.root(members.get(context, index)));
    }
    if !distinct_names(context, &member_names) {
        bail!(skip, "`members` lists a class twice");
    }
    if let Some(index) = member_names
        .iter()
        .position(|member| member.bytes(context) == b"NULL")
    {
        let null = member_names.remove(index);
        member_names.insert(0, null);
    }
    let Some(place) = forced_arg(context, frame, "where")? else {
        bail!(skip, "`where` is missing");
    };
    let Some(place) = place.downcast::<Environment>().filter(|place| {
        !place.read(context).has_flag(gp::FRAME_LOCKED)
            && crate::envir::is_namespace_environment(context, place.read(context).value())
    }) else {
        bail!(skip, "`where` is not a package namespace, or is locked");
    };
    let Some(package) = package_name(context, place)? else {
        bail!(skip, "the package name of `where` needs a search");
    };
    if !is_loaded_namespace(context, package, place)? {
        bail!(skip, "`where` is not the namespace of a loaded package");
    }
    if !cache_on_assign(context, place)? || duplicate_classes(context)? {
        bail!(
            skip,
            "`where` does not cache on assign, or two packages define a class of the same name"
        );
    }
    let Some(class_table) = methods_value(context, ".classTable")? else {
        bail!(skip, "the methods package's class table is missing");
    };
    let Some(class_table) = class_table.downcast::<Environment>() else {
        bail!(skip, "the class is already defined");
    };
    if crate::methods::cached_class_definition(context, class.value(), class_table)?.r_type()
        != SexpType::Nil
    {
        bail!(skip, "the class is already defined");
    }
    let name = context.root(class.get(context, 0));
    let name_text = text_of(context, name);
    let meta = class_meta_symbol(context, &name_text)?;
    if bound_from(context, meta, place) || !assignable(context, place, meta) {
        bail!(
            skip,
            "a definition of the class is already visible from `where`, or its binding there is locked"
        );
    }
    if member_names
        .iter()
        .any(|member| member.bytes(context) == name_text.as_slice())
    {
        bail!(skip, "the union lists itself as a member");
    }
    if !definition_caches(context, &name_text, &member_names, false)? {
        bail!(
            skip,
            "the dispatch caches are not filled yet, or a coerce method that `setIs()` would replace exists"
        );
    }
    let Some(initialize) = union_initialize(context)? else {
        bail!(
            skip,
            "`new()` of the union would run an `initialize` method other than the default, or one that lazy definitions may still add"
        );
    };
    let union_class = cached_class_named(context, b"ClassUnionRepresentation")?;
    let extension_class = cached_class_named(context, b"SClassExtension")?;
    let (Some(union_class), Some(extension_class)) = (union_class, extension_class) else {
        bail!(
            skip,
            "the class `ClassUnionRepresentation` or `SClassExtension` is not defined yet"
        );
    };
    let class_name = with_package(context, name, package.value())?;

    // `makeClassRepresentation(name, package = package)` wrapped as a union, which `setClass()`
    // completes unchanged and binds.
    let definition = crate::methods::new_object(context, union_class)?;
    let version = handles::null_external_pointer(context)?;
    let slots = context.alloc::<List>(0)?.finish().value();
    let contains = context.alloc::<List>(0)?.finish().value();
    let virtual_flag = handles::logical_constant(context, 1)?;
    let access = context.alloc::<List>(0)?.finish().value();
    let sealed = handles::logical_constant(context, 0)?;
    let subclasses = context.alloc::<List>(0)?.finish().value();
    for (slot_name, value) in [
        ("className", class_name),
        ("slots", slots),
        ("contains", contains),
        ("prototype", handles::null()),
        ("virtual", virtual_flag),
        ("validity", handles::null()),
        ("access", access),
        ("package", package.value()),
        ("versionKey", version),
        ("sealed", sealed),
        ("subclasses", subclasses),
    ] {
        let symbol = handles::install_bytes(context, slot_name.as_bytes())?;
        crate::subset::set_slot_in_place(context, definition, symbol, value)?;
    }
    let mut pending = Pending::default();
    pending.bind(place, meta, definition);
    pending.cache(name, definition, false);

    for &member in &member_names {
        let added = add_union_member(
            context,
            &mut pending,
            member,
            name,
            package,
            place,
            extension_class,
        )?;
        if !added {
            // The helper recorded why.
            return Ok(skip);
        }
    }

    pending.commit(context, class_table)?;
    if let UnionInitialize::Inherit { method, table } = initialize {
        let symbol = symbol_named(context, b"ClassUnionRepresentation")?;
        eval::define_variable(context, symbol, method, table)?;
    }
    let generator = class_generator(context, class_name, package.value(), place)?;
    if trace_bails() {
        eprintln!(
            "methods fast path completes setClassUnion(\"{}\")",
            String::from_utf8_lossy(&name_text)
        );
    }
    Ok(generator)
}

/// Changes to class definitions that a definition fast path has made but not yet written: the
/// bindings of class metadata objects and the entries of the class cache, in the order the R
/// code makes them. Reads go through the overlay, so a later step sees an earlier one's changes.
#[derive(Default)]
struct Pending<'s> {
    bindings: Vec<(Local<'s, Environment>, Local<'s, Symbol>, Local<'s>)>,
    /// A class name, its definition, and whether `.cacheClass()` also calls `.cache_class()`,
    /// which it does when it replaces an entry.
    cached: Vec<(Local<'s, Chars>, Local<'s>, bool)>,
}

impl<'s> Pending<'s> {
    fn bind(
        &mut self,
        env: Local<'s, Environment>,
        symbol: Local<'s, Symbol>,
        definition: Local<'s>,
    ) {
        self.bindings.push((env, symbol, definition));
    }

    fn cache(&mut self, name: Local<'s, Chars>, definition: Local<'s>, extends: bool) {
        self.cached.push((name, definition, extends));
    }

    /// `getClassDef(name)` when the class cache answers it.
    fn class(&self, context: &mut Cx<'s>, name: Local<'s, Chars>) -> R<Option<Local<'s>>> {
        let text = name.bytes(context);
        if let Some(&(_, definition, _)) = self
            .cached
            .iter()
            .rev()
            .find(|entry| entry.0.bytes(context) == text)
        {
            return Ok(Some(definition));
        }
        let class = scalar_of(context, name)?;
        cached_class(context, class.value())
    }

    /// The value bound to `symbol` in `env`'s own frame.
    fn bound(
        &self,
        context: &mut Cx<'s>,
        env: Local<'s, Environment>,
        symbol: Local<'s, Symbol>,
    ) -> R<Option<Local<'s>>> {
        if let Some(&(_, _, definition)) = self
            .bindings
            .iter()
            .rev()
            .find(|entry| entry.0.is(env) && entry.1.is(symbol))
        {
            return Ok(Some(definition));
        }
        quiet_value(context, symbol, env)
    }

    /// Writes the changes. A locked binding is assigned over, as `assignClassDef(force = TRUE)`
    /// does, and stays locked.
    fn commit(self, context: &mut Cx<'s>, class_table: Local<'s, Environment>) -> R<()> {
        for (env, symbol, definition) in self.bindings {
            match handles::frame_binding(context, env, symbol) {
                Some(binding) if binding.is_locked() => {
                    let binding = context.root(binding);
                    handles::set_binding_locked(binding, false);
                    let written = context.set_binding_value(binding, definition);
                    handles::set_binding_locked(binding, true);
                    written.map_err(|failure| error(failure.to_string()))?;
                }
                _ => eval::define_variable(context, symbol, definition, env)?,
            }
        }
        for (name, definition, extends) in self.cached {
            let symbol = chars_symbol(context, name)?;
            eval::define_variable(context, symbol, definition, class_table)?;
            if extends {
                let contains = slot(context, definition, known(|symbols| symbols.contains))?;
                cache_extends(context, name, contains)?;
            }
        }
        Ok(())
    }
}

/// `setIs(member, union, where = place)` for a member of a union `setClassUnion()` is defining,
/// recorded in `pending`. `false` when the step takes a shape the native core does not build.
fn add_union_member<'s>(
    context: &mut Cx<'s>,
    pending: &mut Pending<'s>,
    member: Local<'s, Chars>,
    union: Local<'s, Chars>,
    package: Local<'s, Str>,
    place: Local<'s, Environment>,
    extension_class: Local<'s>,
) -> R<bool> {
    let Some(union_definition) = pending.class(context, union)? else {
        bail!(false, "the union is not defined yet");
    };
    let Some(member_definition) = pending.class(context, member)? else {
        bail!(false, "a member class is not defined yet");
    };
    let union_text = text_of(context, union);
    let member_text = text_of(context, member);
    let member_contains = slot(
        context,
        member_definition,
        known(|symbols| symbols.contains),
    )?;
    let union_subclasses = slot(
        context,
        union_definition,
        known(|symbols| symbols.subclasses),
    )?;
    // A member that already extends the union, through an earlier member, has a relation for
    // `setIs()` to revise.
    if element(context, member_contains, &union_text)?.is_some()
        || element(context, union_subclasses, &member_text)?.is_some()
        || !first_class_is(context, member_definition, b"classRepresentation")?
    {
        bail!(
            false,
            "a member already extends the union, or is not a plain class"
        );
    }
    let member_package = slot(context, member_definition, known(|symbols| symbols.package))?;
    let Some(member_package_strings) =
        crate::methods::strings(context, member_package)?.filter(|strings| !strings.is_empty())
    else {
        bail!(false, "a member's package is not a character string");
    };
    let member_package_text = first_copy(context, member_package_strings);
    let member_class_name = with_package(context, member, member_package)?;
    let union_super = Super {
        name: union,
        definition: union_definition,
    };
    let extension = direct_extension(
        context,
        extension_class,
        member_class_name,
        package,
        &[],
        &union_super,
        place,
    )?;
    let subclasses = {
        let lookup = |context: &mut Cx<'s>, class: Local<'s, Chars>| pending.class(context, class);
        walked_subclasses(context, union_definition, member, extension, &lookup)?
    };
    let Some(subclasses) = subclasses else {
        bail!(
            false,
            "a member has a subclass whose definition is unknown, or one it extends conditionally or through a data part"
        );
    };
    let mut union_updated = handles::shallow_copy(context, union_definition)?;
    let subclass_list = named_list(context, &subclasses)?;
    crate::subset::store_slot(
        context,
        &mut union_updated,
        handles::symbol(|symbols| symbols.subclasses),
        subclass_list,
    )?;
    // The union's prototype: `NULL` once `NULL` is a member, otherwise the first member's.
    let member_virtual_flag = slot(
        context,
        member_definition,
        known(|symbols| symbols.virtual_),
    )?;
    let member_virtual = is_true(context, member_virtual_flag);
    let prototype_symbol = handles::symbol(|symbols| symbols.prototype);
    if member_text.as_slice() == b"NULL" || element(context, member_contains, b"NULL")?.is_some() {
        crate::subset::store_slot(
            context,
            &mut union_updated,
            prototype_symbol,
            handles::null(),
        )?;
    } else if slot(
        context,
        union_definition,
        known(|symbols| symbols.prototype),
    )?
    .r_type()
        == SexpType::Nil
        && !subclasses
            .iter()
            .any(|entry| entry.0.bytes(context) == b"NULL")
    {
        let prototype = if member_virtual {
            slot(
                context,
                member_definition,
                known(|symbols| symbols.prototype),
            )?
        } else {
            crate::methods::new_object(context, member_definition)?
        };
        crate::subset::store_slot(context, &mut union_updated, prototype_symbol, prototype)?;
    }
    let union_updated = union_updated.finish();

    // `assignClassDef(union, ...)`: binds it, then `.recacheSubclasses()` puts the union among
    // the superclasses of each subclass in the cache, ordered by distance.
    let union_meta = class_meta_symbol(context, &union_text)?;
    pending.bind(place, union_meta, union_updated);
    let contains_symbol = handles::symbol(|symbols| symbols.contains);
    for &(subclass, subclass_extension) in &subclasses {
        let Some(subclass_definition) = pending.class(context, subclass)? else {
            bail!(false, "a subclass of the union is not defined yet");
        };
        // GNU R tests whether the subclass's own name is among its superclasses, which it never
        // is, so every subclass gets the union's extension, replacing one it has.
        let subclass_contains = slot(
            context,
            subclass_definition,
            known(|symbols| symbols.contains),
        )?;
        let mut contains = list_entries(context, subclass_contains)?;
        match contains
            .iter_mut()
            .find(|entry| entry.0.bytes(context) == union_text.as_slice())
        {
            Some(entry) => entry.1 = subclass_extension,
            None => contains.push((union, subclass_extension)),
        }
        sort_by_distance(context, &mut contains)?;
        let recached = with_slot_list(context, subclass_definition, contains_symbol, &contains)?;
        pending.cache(subclass, recached, true);
    }
    pending.cache(union, union_updated, true);

    // `.findOrCopyClass(member)`: the first environment from `place` outward that binds the
    // member's metadata object, of the member's package when more than one does.
    let member_meta = class_meta_symbol(context, &member_text)?;
    let mut homes: Vec<Local<'s, Environment>> = Vec::new();
    let mut frame = Some(place.read(context));
    while let Some(env) = frame.filter(|env| !env.is(handles::empty_environment())) {
        if handles::frame_binding(context, env, member_meta).is_some() {
            homes.push(context.root(env));
        }
        frame = env.enclosure();
    }
    let home = if homes.len() == 1 {
        homes.first().copied()
    } else {
        let mut found = None;
        for &frame in &homes {
            // `get()` forces a lazy-loaded binding, such as metadata an imported package
            // exports, which only reads the package's database.
            if let Some(binding) = handles::frame_binding(context, frame, member_meta) {
                let content = context.root(binding.content());
                if lazy_load_promise(context, content)?
                    && let Some(promise) = content.downcast::<Promise>()
                {
                    eval::promise_value(context, promise)?;
                }
            }
            let Some(bound) = pending.bound(context, frame, member_meta)? else {
                bail!(
                    false,
                    "a member's definition is bound in several environments and one of them holds none"
                );
            };
            if !handles::is_s4(bound) {
                bail!(
                    false,
                    "a member's definition is bound in several environments and one of them holds no class definition"
                );
            }
            if slot_text(context, bound, "package")?.as_slice() == member_package_text.as_slice() {
                found = Some(frame);
                break;
            }
        }
        found
    };
    let Some(home) = home else {
        bail!(
            false,
            "no environment from `where` outward binds the member's definition from its own package"
        );
    };
    if !cache_on_assign(context, home)? {
        bail!(
            false,
            "the environment that holds a member's definition does not cache on assign"
        );
    }

    // `.newDirectSuperclass()` appends the union, which has no superclasses, and
    // `completeExtends()` walks the superclasses again.
    let conflicts = handles::install_bytes(context, b"conflicts")?;
    if has_attribute(context, member_contains, conflicts) {
        bail!(false, "a member's superclasses have unresolved conflicts");
    }
    let mut directs: Vec<Entry<'s>> = Vec::new();
    for (superclass, superclass_extension) in list_entries(context, member_contains)? {
        let by = slot(context, superclass_extension, known(|symbols| symbols.by))?;
        if handles::length(context, by) == 0 {
            directs.push((superclass, superclass_extension));
        }
    }
    directs.push((union, extension));
    let mut contains = directs.clone();
    for &(superclass, superclass_extension) in &directs {
        let Some(by_definition) = pending.class(context, superclass)? else {
            bail!(false, "a superclass of a member is not defined yet");
        };
        let ancestors = slot(context, by_definition, known(|symbols| symbols.contains))?;
        if has_attribute(context, ancestors, conflicts) {
            bail!(
                false,
                "a superclass of a member has unresolved conflicts among its own superclasses"
            );
        }
        let plain = scalar_of(context, superclass)?;
        for (ancestor, ancestor_extension) in list_entries(context, ancestors)? {
            if directs
                .iter()
                .any(|known| known.0.bytes(context) == ancestor.bytes(context))
            {
                continue;
            }
            let ancestor_name = scalar_of(context, ancestor)?;
            let Some(combined) = combine_extensions(
                context,
                superclass_extension,
                ancestor_extension,
                plain.value(),
                ancestor_name.value(),
                by_definition,
            )?
            else {
                bail!(
                    false,
                    "a member reaches a superclass conditionally or through a data part"
                );
            };
            contains.push((ancestor, combined));
        }
    }
    sort_by_distance(context, &mut contains)?;
    if contains
        .iter()
        .any(|entry| entry.0.bytes(context) == member_text.as_slice())
    {
        bail!(false, "a member would become its own superclass");
    }
    let contains_names: Vec<Local<'s, Chars>> = contains.iter().map(|entry| entry.0).collect();
    if !distinct_names(context, &contains_names) {
        let Some(removed) = resolved_superclasses(context, pending, member, &directs, &contains)?
        else {
            bail!(
                false,
                "a member reaches a superclass twice, in orders that conflict"
            );
        };
        let mut position = 0;
        contains.retain(|_| {
            position += 1;
            !removed.contains(&(position - 1))
        });
    }
    // `.S3Extends()`, for an extension of an S3 class with slots of its own, rewrites the
    // coerce and replace methods of each indirect superclass that is itself a registered S3
    // class listed in its own `.S3Class`.
    if contains
        .iter()
        .any(|entry| entry.0.bytes(context) == b"oldClass")
    {
        let member_slots = slot(context, member_definition, known(|symbols| symbols.slots))?;
        if handles::length(context, member_slots) > 1 {
            let s3_class_symbol = handles::install_bytes(context, b".S3Class")?;
            for &(superclass, superclass_extension) in &contains {
                let distance = slot(
                    context,
                    superclass_extension,
                    known(|symbols| symbols.distance),
                )?;
                if handles::real_scalar(context, distance) == 1.0 {
                    continue;
                }
                let Some(superclass_definition) = pending.class(context, superclass)? else {
                    bail!(false, "a superclass of a member is not defined yet");
                };
                let superclass_slots = slot(
                    context,
                    superclass_definition,
                    known(|symbols| symbols.slots),
                )?;
                if element(context, superclass_slots, b".S3Class")?.is_some() {
                    let prototype = slot(
                        context,
                        superclass_definition,
                        known(|symbols| symbols.prototype),
                    )?;
                    let s3_class =
                        context.root(handles::get_attribute(context, prototype, s3_class_symbol));
                    if let Some(s3_class) = crate::methods::strings(context, s3_class)?
                        && s3_class
                            .iter(context)
                            .any(|text| text.bytes() == superclass.bytes(context))
                    {
                        bail!(
                            false,
                            "a member with slots extends a registered S3 class indirectly"
                        );
                    }
                }
            }
        }
    }
    let member_updated = with_slot_list(context, member_definition, contains_symbol, &contains)?;

    // `completeExtends()` calls `setIs()` for each subclass of the member that does not extend
    // the union yet; the recaching above gave every one the union.
    let member_subclass_list = slot(
        context,
        member_definition,
        known(|symbols| symbols.subclasses),
    )?;
    let member_subclasses = list_entries(context, member_subclass_list)?;
    for &(subclass, _) in &member_subclasses {
        if !subclasses
            .iter()
            .any(|entry| entry.0.bytes(context) == subclass.bytes(context))
        {
            bail!(
                false,
                "a subclass of a member does not extend the union yet"
            );
        }
    }

    let same_package = member_package_strings.len() == 1
        && !package.is_empty()
        && member_package_text.as_slice() == first(context, package);
    if same_package {
        // `.checkSubclasses()`: the member's subclasses of the same package get the union in
        // their bound definitions, appended.
        for &(subclass, subclass_extension) in &member_subclasses {
            if subclass.bytes(context) == union_text.as_slice() {
                continue;
            }
            let sub_class = slot(
                context,
                subclass_extension,
                known(|symbols| symbols.sub_class),
            )?;
            let subclass_package = context.root(handles::get_attribute(
                context,
                sub_class,
                handles::symbol(|symbols| symbols.package),
            ));
            let same = crate::methods::strings(context, subclass_package)?.is_some_and(|strings| {
                strings.len() == 1 && first(context, strings) == member_package_text.as_slice()
            });
            if !same {
                continue;
            }
            let subclass_text = text_of(context, subclass);
            let subclass_meta = class_meta_symbol(context, &subclass_text)?;
            if handles::frame_binding(context, place, subclass_meta).is_none() {
                bail!(
                    false,
                    "a subclass of a member from the same package has no definition bound in `where`"
                );
            }
            let Some(bound) = pending.bound(context, place, subclass_meta)? else {
                bail!(
                    false,
                    "a subclass of a member from the same package has no definition bound in `where`"
                );
            };
            let union_subclasses =
                slot(context, union_updated, known(|symbols| symbols.subclasses))?;
            let Some(union_extension) = element(context, union_subclasses, &subclass_text)? else {
                bail!(
                    false,
                    "a subclass of a member is missing from the union's subclasses"
                );
            };
            let bound_contains_list = slot(context, bound, known(|symbols| symbols.contains))?;
            let mut bound_contains = list_entries(context, bound_contains_list)?;
            if bound_contains
                .iter()
                .any(|entry| entry.0.bytes(context) == union_text.as_slice())
            {
                continue;
            }
            if !is_plain_representation(context, bound)?
                || pending.class(context, subclass)?.is_none()
            {
                bail!(
                    false,
                    "a subclass of a member is not a plain class, or is not defined yet"
                );
            }
            bound_contains.push((union, union_extension));
            let rebound = with_slot_list(context, bound, contains_symbol, &bound_contains)?;
            pending.bind(place, subclass_meta, rebound);
            pending.cache(subclass, rebound, true);
        }
    } else {
        // `.recacheSubclasses(member)` overwrites the member's entry in each subclass's
        // superclasses with the member's extension for it, re-sorts them by distance, and caches
        // the result.
        let updated_subclasses =
            slot(context, member_updated, known(|symbols| symbols.subclasses))?;
        for (subclass, extension) in list_entries(context, updated_subclasses)? {
            let Some(subclass_definition) = pending.class(context, subclass)? else {
                bail!(false, "a subclass of a member is not defined yet");
            };
            match recached(context, subclass_definition, member, extension)? {
                Recache::Unchanged => {}
                Recache::Changed(definition) => pending.cache(subclass, definition, true),
                Recache::Unsupported => bail!(
                    false,
                    "a subclass of a member needs its superclasses recomputed in a way the fast path does not cover"
                ),
            }
        }
    }
    pending.bind(home, member_meta, member_updated);
    pending.cache(member, member_updated, true);
    Ok(true)
}

/// `.resolveSuperclasses()`: the positions in `contains`, sorted by distance, to drop so that
/// each superclass appears once, choosing the first combination of kept occurrences whose order
/// agrees with the superclass order of every direct superclass. `None` when there is no such
/// combination, which GNU R records as a conflict, or when a conditional extension takes part.
fn resolved_superclasses<'s>(
    context: &mut Cx<'s>,
    pending: &Pending<'s>,
    member: Local<'s, Chars>,
    directs: &[Entry<'s>],
    contains: &[Entry<'s>],
) -> R<Option<Vec<usize>>> {
    for &(_, extension) in contains {
        if !first_class_is(context, extension, b"SClassExtension")? {
            return Ok(None);
        }
    }
    let contains_names: Vec<Name> = contains
        .iter()
        .map(|entry| text_of(context, entry.0))
        .collect();
    // Each duplicated name, in order of its first occurrence, with all its positions.
    let mut duplicates: Vec<Vec<usize>> = Vec::new();
    for (index, name) in contains_names.iter().enumerate() {
        if contains_names[..index].contains(name) {
            continue;
        }
        let positions: Vec<usize> = (index..contains_names.len())
            .filter(|&later| contains_names[later] == *name)
            .collect();
        if positions.len() > 1 {
            duplicates.push(positions);
        }
    }
    let mut orderings: Vec<Vec<Name>> = Vec::new();
    for (index, &(direct, extension)) in directs.iter().enumerate() {
        let distance = slot(context, extension, known(|symbols| symbols.distance))?;
        if handles::real_scalar(context, distance) != 1.0
            || directs[..index]
                .iter()
                .any(|earlier| earlier.0.bytes(context) == direct.bytes(context))
        {
            continue;
        }
        let ordering = match pending.class(context, direct)? {
            Some(definition) => {
                let superclasses = slot(context, definition, known(|symbols| symbols.contains))?;
                let mut names = Vec::new();
                for (name, superclass_extension) in list_entries(context, superclasses)? {
                    if first_class_is(context, superclass_extension, b"SClassExtension")? {
                        names.push(text_of(context, name));
                    }
                }
                names
            }
            None => vec![text_of(context, direct)],
        };
        orderings.push(ordering);
    }
    let combinations = duplicates.iter().try_fold(1usize, |product, positions| {
        product.checked_mul(positions.len())
    });
    let Some(combinations) = combinations.filter(|&count| count <= 4096) else {
        return Ok(None);
    };
    let member_text = text_of(context, member);
    // `.choosePos()` enumerates the combinations with the first duplicate varying fastest.
    for combination in 0..combinations {
        let mut removed = Vec::new();
        let mut rest = combination;
        for positions in &duplicates {
            let kept = rest % positions.len();
            rest /= positions.len();
            removed.extend(
                positions
                    .iter()
                    .enumerate()
                    .filter(|&(index, _)| index != kept)
                    .map(|(_, &position)| position),
            );
        }
        let names: Vec<&Name> = std::iter::once(&member_text)
            .chain(
                contains_names
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| !removed.contains(index))
                    .map(|(_, name)| name),
            )
            .collect();
        let mut consistent = true;
        for ordering in &orderings {
            let mut previous = 0;
            for name in ordering {
                let Some(position) = names.iter().position(|known| *known == name) else {
                    return Ok(None);
                };
                if position < previous {
                    consistent = false;
                }
                previous = position;
            }
        }
        if consistent {
            return Ok(Some(removed));
        }
    }
    Ok(None)
}

/// `cacheMetaData(where, attach = TRUE)` for a namespace. The loops over the classes and the
/// generics run here, item by item in GNU R's order, and an item takes the R code of its loop
/// body (`Template::CacheClassItem`, `Template::CacheGenericItem`) unless it is one of the
/// shapes below, whose effects this writes directly: a plain class, union or reference class
/// whose cached definition is of the same package, and a standard generic of the package's own whose methods table merge needs no
/// new method objects. Load actions run in R. `false` only before anything has run.
fn do_cache_meta_data<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let frame = frame_argument(args, 0)?;
    let skip = handles::logical_constant(context, 0)?;
    if !native_definitions() {
        bail!(skip);
    }
    let (Some(place), Some(attach), Some(do_check)) = (
        forced_arg(context, frame, "where")?,
        forced_arg(context, frame, "attach")?,
        forced_arg(context, frame, "doCheck")?,
    ) else {
        bail!(skip);
    };
    let Some(place) = place.downcast::<Environment>() else {
        bail!(skip);
    };
    if !is_true(context, attach) || !is_true(context, do_check) {
        bail!(skip);
    }
    let search_where = forced_arg(context, frame, "searchWhere")?;
    if !search_where.is_some_and(|value| value.is(place))
        || std::env::var_os("_R_TRACE_LOADNAMESPACE_").is_some_and(|value| !value.is_empty())
    {
        bail!(skip);
    }
    // `.requireCachedGenerics`, which `setOldClass()` with a prototype leaves to ask for `Ops`,
    // joins the generics as `c(generics, others)` with its `package` attribute.
    let mut required = Vec::new();
    let required_symbol = handles::install_bytes(context, b".requireCachedGenerics")?;
    if let Some(others) = crate::methods::frame_forced(context, place, required_symbol)? {
        let others_packages = context.root(handles::get_attribute(
            context,
            others,
            handles::symbol(|symbols| symbols.package),
        ));
        let count = handles::length(context, others);
        let others_strings = crate::methods::strings(context, others)?;
        let others_list = match others_strings {
            Some(_) => None,
            None => handles::dense::<List>(context, others)?,
        };
        let Some(others_packages) = crate::methods::strings(context, others_packages)?
            .filter(|packages| packages.len() == count)
        else {
            bail!(skip);
        };
        if others_strings.is_none() && others_list.is_none() {
            bail!(skip);
        }
        for index in 0..count {
            let name = match (others_strings, others_list) {
                (Some(strings), _) => strings.get(context, index),
                (None, Some(list)) => {
                    let item = context.root(list.get(context, index));
                    match crate::methods::strings(context, item)? {
                        Some(item) if item.len() == 1 => item.get(context, 0),
                        _ => bail!(skip),
                    }
                }
                (None, None) => bail!(skip),
            };
            let name_package = others_packages.get(context, index);
            if handles::is_na(name) || handles::is_na(name_package) {
                bail!(skip);
            }
            required.push((name.bytes().to_vec(), name_package.bytes().to_vec()));
        }
    }
    let package_symbol = handles::symbol(|symbols| symbols.dot_package_name);
    let Some(package) = crate::methods::frame_forced(context, place, package_symbol)? else {
        bail!(skip);
    };
    let Some(package) = package
        .standard::<Str>()
        .filter(|_| is_plain_name(context, package))
    else {
        bail!(skip);
    };
    let package_name = first_copy(context, package);
    let (Some(class_table), Some(generic_table)) = (
        methods_value(context, ".classTable")?,
        methods_value(context, ".genericTable")?,
    ) else {
        bail!(skip);
    };
    let (Some(class_table), Some(generic_table)) = (
        class_table.downcast::<Environment>(),
        generic_table.downcast::<Environment>(),
    ) else {
        bail!(skip);
    };

    // `getClasses(where)` lists the frame unsorted, `.getGenerics(where)` sorted; a generic
    // whose methods table name does not split into a name and a package takes the R code.
    let place_value = place.value();
    let classes: Vec<Gc<'static, Symbol>> =
        crate::envir::environment_symbols(context, place_value.read(context), true, false)
            .into_iter()
            .filter(|symbol| symbol.name().bytes().starts_with(b".__C__"))
            .collect();
    let mut generics = Vec::new();
    for symbol in crate::envir::environment_symbols(context, place_value.read(context), true, true)
    {
        let Some(rest) = symbol.name().bytes().strip_prefix(b".__T__") else {
            continue;
        };
        let Some(colon) = rest.iter().rposition(|&byte| byte == b':') else {
            bail!(skip);
        };
        if colon + 1 == rest.len() {
            bail!(skip);
        }
        generics.push((rest[..colon].to_vec(), rest[colon + 1..].to_vec()));
    }
    generics.extend(required);
    // `generics[!dups]` with `dups <- duplicated(generics) & duplicated(packages)` drops a
    // generic, but `packages` keeps every entry, so the generic after a dropped one is paired
    // with the package at its old position.
    let packages: Vec<Vec<u8>> = generics.iter().map(|entry| entry.1.clone()).collect();
    let kept: Vec<Vec<u8>> = generics
        .iter()
        .enumerate()
        .filter(|&(index, entry)| {
            !(generics[..index].iter().any(|earlier| earlier.0 == entry.0)
                && packages[..index].contains(&entry.1))
        })
        .map(|(_, entry)| entry.0.clone())
        .collect();

    let Some(namespace) = handles::methods_namespace(context) else {
        bail!(skip);
    };
    let templates = handles::methods_templates(context);
    let Some(templates) = handles::dense::<List>(context, templates)?
        .filter(|templates| templates.len() > Template::CacheGenericItem as usize)
    else {
        bail!(skip);
    };
    let class_item = context.root(templates.get(context, Template::CacheClassItem as usize));
    let generic_item = context.root(templates.get(context, Template::CacheGenericItem as usize));
    for symbol in classes {
        let name = &symbol.name().bytes()[b".__C__".len()..];
        if !cache_class_item(context, symbol, name, place, class_table)? {
            trace_delegate(line!());
            let name = string(context, name)?;
            let arguments =
                handles::cons(context, handles::null(), place.value(), handles::null())?;
            let arguments = handles::cons(context, handles::null(), name.value(), arguments)?;
            let item = handles::language(context, class_item, arguments)?;
            handles::evaluate(context, item.value(), namespace)?;
        }
    }
    for (index, name) in kept.iter().enumerate() {
        let Some(generic_package) = packages.get(index) else {
            break;
        };
        // A generic a loader holds back on its own is cached when it runs.
        if lazily_deferred(name) {
            continue;
        }
        if generic_package.as_slice() == package_name.as_slice()
            && cache_own_generic(context, name, &package_name, place, generic_table)?
        {
            continue;
        }
        if generic_package.as_slice() != package_name.as_slice()
            && cache_foreign_generic(context, name, generic_package, place, generic_table)?
        {
            continue;
        }
        trace_delegate(line!());
        let name = string(context, name)?;
        let generic_package = string(context, generic_package)?;
        let package_text = string(context, &package_name)?;
        let arguments = handles::cons(context, handles::null(), place.value(), handles::null())?;
        let arguments = handles::cons(context, handles::null(), place.value(), arguments)?;
        let arguments = handles::cons(context, handles::null(), package_text.value(), arguments)?;
        let arguments =
            handles::cons(context, handles::null(), generic_package.value(), arguments)?;
        let arguments = handles::cons(context, handles::null(), name.value(), arguments)?;
        let item = handles::language(context, generic_item, arguments)?;
        handles::evaluate(context, item.value(), namespace)?;
    }
    let load_actions = symbol_named(context, b".doLoadActions")?;
    let flag = handles::logical_constant(context, 1)?;
    let arguments = handles::cons(context, handles::null(), flag, handles::null())?;
    let arguments = handles::cons(context, handles::null(), place.value(), arguments)?;
    let call = handles::language(context, load_actions.value(), arguments)?;
    handles::evaluate(context, call.value(), namespace)?;
    handles::logical_constant(context, 1)
}

/// `.Internal(ryS4CacheGeneric(where, name))`: what `cacheMetaData(where)` does for the package's
/// own generic `name`, for a generic whose definitions ran after the rest, when its effects can
/// be written directly. `FALSE` before any effect otherwise, and the caller runs the R code.
fn do_cache_generic<'s>(context: &mut Cx<'s>, args: &Args<'_, 's>) -> R<Local<'s>> {
    let (place, name) = (args.value(0), args.value(1));
    let skip = handles::logical_constant(context, 0)?;
    if !native_definitions() {
        bail!(skip);
    }
    let (Some(place), Some(name)) = (
        place.downcast::<Environment>(),
        name.standard::<Str>()
            .filter(|_| is_plain_name(context, name)),
    ) else {
        bail!(skip);
    };
    let package_symbol = handles::symbol(|symbols| symbols.dot_package_name);
    let Some(package) = quiet_value(context, package_symbol, place)? else {
        bail!(skip);
    };
    let Some(generic_table) = methods_value(context, ".genericTable")? else {
        bail!(skip);
    };
    let (Some(package), Some(generic_table)) = (
        package
            .standard::<Str>()
            .filter(|_| is_plain_name(context, package)),
        generic_table.downcast::<Environment>(),
    ) else {
        bail!(skip);
    };
    let name_text = first_copy(context, name);
    let package_text = first_copy(context, package);
    let cached = cache_own_generic(context, &name_text, &package_text, place, generic_table)?;
    handles::logical_constant(context, i32::from(cached))
}

fn lazily_deferred(name: &[u8]) -> bool {
    interp()
        .globals
        .deferred_definitions
        .iter()
        .any(|definitions| definitions.lazy.contains(name))
}

fn trace_delegate(line: u32) {
    if trace_bails() {
        eprintln!("methods fast path runs an item in R at methods_core.rs:{line}");
    }
}

/// `.cacheClass(name, definition, is(definition, "ClassUnionRepresentation"), place)` for the
/// class bound to `symbol` in `place`, with its effects written directly. `false`, before any
/// effect, when the definition is not a plain class, union or reference class representation,
/// or when the class table holds a definition of the name from another package.
fn cache_class_item<'s>(
    context: &mut Cx<'s>,
    symbol: Gc<'static, Symbol>,
    name: &[u8],
    place: Local<'s, Environment>,
    class_table: Local<'s, Environment>,
) -> R<bool> {
    let Some(definition) = crate::methods::frame_forced(context, place, symbol)? else {
        bail!(false);
    };
    let Some(class) = class_attribute(context, definition)? else {
        bail!(false);
    };
    if class.len() != 1 || !handles::is_s4(definition) {
        bail!(false);
    }
    let union = match first(context, class) {
        b"classRepresentation" | b"refClassRepresentation" => false,
        b"ClassUnionRepresentation" => true,
        _ => bail!(false),
    };
    let name_strings = string(context, name)?;
    let name_text = context.root(name_strings.get(context, 0));
    let mut pending = Pending::default();
    // `.recacheSubclasses()` gives every subclass the union's extension for it.
    if union {
        let subclasses = slot(context, definition, known(|symbols| symbols.subclasses))?;
        for (member, extension) in list_entries(context, subclasses)? {
            let member_class = scalar_of(context, member)?;
            let Some(member_definition) = cached_class(context, member_class.value())? else {
                bail!(false);
            };
            match recached(context, member_definition, name_text, extension)? {
                Recache::Unchanged => {}
                Recache::Changed(updated) => pending.cache(member, updated, true),
                Recache::Unsupported => bail!(false),
            }
        }
    }
    let name_symbol = chars_symbol(context, name_text)?;
    match quiet_value(context, name_symbol, class_table)? {
        None => pending.cache(name_text, definition, false),
        Some(previous) if previous.is(definition) => {}
        Some(previous) => {
            let package = handles::symbol(|symbols| symbols.package);
            if !handles::is_s4(previous) {
                bail!(false);
            }
            let previous_package = context.root(handles::get_attribute(context, previous, package));
            let package_now = context.root(handles::get_attribute(context, definition, package));
            if !handles::identical(context, previous_package, package_now) {
                bail!(false);
            }
            if !handles::identical(context, previous, definition) {
                pending.cache(name_text, definition, true);
            }
        }
    }
    pending.commit(context, class_table)?;
    Ok(true)
}

/// What `.recacheSubclasses()` makes of the class `definition` when it gives it `extension` for
/// `superclass`.
enum Recache<'s> {
    /// The definition holds that extension, by value, in sorted order already.
    Unchanged,
    /// The new definition, to cache under the class's name.
    Changed(Local<'s>),
    /// A distance that is not a number, which the native sort does not order as R's does.
    Unsupported,
}

/// `.recacheSubclasses()` for one class: `contains[[superclass]] <- extension`, which replaces an
/// entry in place or appends one, and a stable sort by distance.
fn recached<'s>(
    context: &mut Cx<'s>,
    definition: Local<'s>,
    superclass: Local<'s, Chars>,
    extension: Local<'s>,
) -> R<Recache<'s>> {
    let contains_list = slot(context, definition, known(|symbols| symbols.contains))?;
    let mut contains = list_entries(context, contains_list)?;
    let mut unchanged = true;
    match contains
        .iter_mut()
        .find(|entry| entry.0.bytes(context) == superclass.bytes(context))
    {
        Some(entry) => {
            if !same_extension(context, entry.1, extension) {
                entry.1 = extension;
                unchanged = false;
            }
        }
        None => {
            contains.push((superclass, extension));
            unchanged = false;
        }
    }
    let mut distances = Vec::with_capacity(contains.len());
    for &(_, entry_extension) in &contains {
        let distance = slot(context, entry_extension, known(|symbols| symbols.distance))?;
        let distance = handles::real_scalar(context, distance);
        if distance.is_nan() {
            return Ok(Recache::Unsupported);
        }
        distances.push(distance);
    }
    // Subsetting to sort keeps only the names, so a `conflicts` attribute goes too.
    let only_names = {
        let mut attributes = handles::attribute_cells(context, contains_list);
        match (attributes.next(), attributes.next()) {
            (None, _) => true,
            (Some((tag, _)), None) => tag.is(handles::symbol(|symbols| symbols.names)),
            _ => false,
        }
    };
    if distances.is_sorted() {
        if unchanged && only_names {
            return Ok(Recache::Unchanged);
        }
    } else {
        let mut order: Vec<usize> = (0..contains.len()).collect();
        order.sort_by(|&left, &right| distances[left].total_cmp(&distances[right]));
        contains = order.into_iter().map(|index| contains[index]).collect();
    }
    let contains_symbol = handles::symbol(|symbols| symbols.contains);
    let updated = with_slot_list(context, definition, contains_symbol, &contains)?;
    Ok(Recache::Changed(updated))
}

/// Whether two extension objects hold the same value. Overwriting one with the other is then
/// invisible, because an extension holds no environment of its own that identity could expose.
fn same_extension(context: &mut Cx<'_>, left: Local<'_>, right: Local<'_>) -> bool {
    left.is(right)
        || handles::identical_with(
            context,
            left,
            right,
            &crate::sort::IdenticalFlags {
                num_eq: false,
                single_na: false,
                attributes_as_set: false,
                ..Default::default()
            },
        )
}

/// The generic loop's body for a standard generic `name` of the package's own, bound in
/// `place`: `.cacheGeneric()`, the merge of the package's methods table into the generic's
/// (`.updateMethodsInTable()`), and `.resetInheritedMethods()`; `cacheGenericsMetaData()` does
/// nothing for such a generic. `false`, before any effect, for every other shape.
fn cache_own_generic<'s>(
    context: &mut Cx<'s>,
    name: &[u8],
    package: &[u8],
    place: Local<'s, Environment>,
    generic_table: Local<'s, Environment>,
) -> R<bool> {
    // `.getGeneric()` renames `as.double`, and finds a generic bound in the global environment
    // a second time to cache it.
    if name == b"as.double" {
        bail!(false);
    }
    let symbol = handles::install_bytes(context, name)?;
    if handles::frame_binding(context, handles::global_environment(), symbol).is_some() {
        bail!(false);
    }
    let Some(generic) = quiet_value(context, symbol, place)? else {
        bail!(false);
    };
    if !is_standard_generic(context, generic, false)?
        || !has_closure_default(context, generic)?
        || slot_text(context, generic, "package")?.as_slice() != package
    {
        bail!(false);
    }
    let default = slot(context, generic, known(|symbols| symbols.default))?;
    if default.r_type() != SexpType::Nil && default.r_type() != SexpType::Closure {
        bail!(false);
    }
    let Some(environment) = generic_environment(context, generic) else {
        bail!(false);
    };
    let Some((methods_table, all_table, signature_length)) =
        signature_tables(context, environment)?
    else {
        bail!(false);
    };
    // `.cacheGeneric()`: nothing when the table holds this generic, a new entry when it holds
    // none.
    let cached = match handles::frame_binding(context, generic_table, symbol) {
        None => false,
        Some(_) => {
            if !quiet_value(context, symbol, generic_table)?.is_some_and(|value| value.is(generic))
            {
                bail!(false);
            }
            true
        }
    };
    let table_symbol = methods_table_symbol(context, generic)?;
    let mut merged: Vec<(Gc<'static, Symbol>, Local<'s>)> = Vec::new();
    if handles::frame_binding(context, place, table_symbol).is_some() {
        let Some(package_table) = quiet_value(context, table_symbol, place)? else {
            bail!(false);
        };
        let Some(package_table) = package_table.downcast::<Environment>() else {
            bail!(false);
        };
        if duplicate_classes(context)? {
            bail!(false);
        }
        for label in table_labels(context, package_table) {
            let Some(method) = quiet_value(context, label, package_table)? else {
                bail!(false);
            };
            if !is_method_definition(context, method)? {
                bail!(false);
            }
            let defined = context.root(handles::get_attribute(
                context,
                method,
                handles::symbol(|symbols| symbols.defined),
            ));
            if handles::length(context, defined) as f64 != signature_length {
                bail!(false);
            }
            merged.push((label, method));
        }
    }
    let direct_before = table_labels(context, methods_table);
    let all_before = table_labels(context, all_table);
    // What `.resetInheritedMethods()` leaves in `.AllMTable` for each direct label, to rule out
    // a `MethodWithNext` it would convert.
    let mut direct = direct_before.clone();
    for &(label, _) in &merged {
        if !has_label(&direct, label) {
            direct.push(label);
        }
    }
    let mut all_after = all_before.clone();
    for &(label, _) in &merged {
        if has_label(&direct_before, label) && !has_label(&all_after, label) {
            all_after.push(label);
        }
    }
    let refill = direct.iter().any(|&label| !has_label(&all_after, label));
    for &label in &direct {
        let value = if let Some(&(_, method)) = merged.iter().rev().find(|entry| entry.0.is(label))
        {
            Some(method)
        } else if refill || !has_label(&all_after, label) {
            quiet_value(context, label, methods_table)?
        } else {
            quiet_value(context, label, all_table)?
        };
        let Some(value) = value else {
            bail!(false);
        };
        if handles::is_s4(value) && !is_method_definition(context, value)? {
            bail!(false);
        }
    }

    if !cached {
        eval::define_variable(
            context,
            handles::interned_symbol(symbol),
            generic,
            generic_table,
        )?;
    }
    for &(label, method) in &merged {
        let label_symbol = handles::interned_symbol(label);
        if has_label(&direct_before, label) {
            eval::define_variable(context, label_symbol, method, all_table)?;
        }
        eval::define_variable(context, label_symbol, method, methods_table)?;
    }
    for &label in &all_after {
        if !has_label(&direct, label) {
            handles::remove_binding(context, all_table, label)?;
        }
    }
    if refill {
        refill_all_table(
            context,
            methods_table,
            all_table,
            table_labels(context, methods_table),
        )?;
    }
    Ok(true)
}

/// What `cacheMetaData(where)` does for a generic of another package that the namespace holds
/// no methods for, such as the `Ops` that `setOldClass()` asks for: `.cacheGeneric()` finds the
/// generic cached already, `.updateMethodsInTable()` resets the inherited methods of the generic
/// and of every member of its group, and `cacheGenericsMetaData()` sets the methods of each
/// primitive member. `false`, before any effect, unless every generic of the group is cached,
/// holds its methods tables, agrees on the signature length (so `.checkGroupSigLength()` resets
/// nothing) and has no table in the namespace to merge.
fn cache_foreign_generic<'s>(
    context: &mut Cx<'s>,
    name: &[u8],
    generic_package: &[u8],
    place: Local<'s, Environment>,
    generic_table: Local<'s, Environment>,
) -> R<bool> {
    let symbol = handles::install_bytes(context, name)?;
    let global = handles::global_environment();
    if handles::frame_binding(context, place, symbol).is_some()
        || handles::frame_binding(context, global, symbol).is_some()
    {
        bail!(false);
    }
    // `getGeneric(f, FALSE, searchWhere, fpkg)` searches from the namespace, not the cache.
    let generic = crate::methods::visible_generic(context, symbol, place)?;
    if generic.r_type() != SexpType::Closure
        || slot_text(context, generic, "package")?.as_slice() != generic_package
    {
        bail!(false);
    }
    let cached = quiet_value(context, symbol, generic_table)?;
    let group_symbol = handles::install_bytes(context, b"group")?;
    let group = context.root(handles::get_attribute(context, generic, group_symbol));
    if !same_generic(context, cached, generic) || handles::length(context, group) != 0 {
        bail!(false);
    }
    // `.updateMethodsInTable()` finds the members in the generic cache and
    // `cacheGenericsMetaData()` searches for them from the namespace; both must give the
    // generics checked here.
    let mut tables = Vec::new();
    let mut primitives = Vec::new();
    let mut pending = vec![generic];
    let mut signature_length = None;
    while let Some(node) = pending.pop() {
        let Some(environment) = generic_environment(context, node) else {
            bail!(false);
        };
        let Some((methods_table, all_table, length_value)) =
            signature_tables(context, environment)?
        else {
            bail!(false);
        };
        if *signature_length.get_or_insert(length_value) != length_value {
            bail!(false);
        }
        let table_symbol = methods_table_symbol(context, node)?;
        if handles::frame_binding(context, place, table_symbol).is_some() {
            bail!(false);
        }
        tables.push((methods_table, all_table));
        if handles::inherits(context, node, "groupGenericFunction") {
            let members_symbol = handles::install_bytes(context, b"groupMembers")?;
            let members = context.root(handles::get_attribute(context, node, members_symbol));
            if members.r_type() != SexpType::List {
                bail!(false);
            }
            let Some(members) = handles::dense::<List>(context, members)? else {
                bail!(false);
            };
            for index in 0..members.len() {
                let member = context.root(members.get(context, index));
                let Some(member) =
                    crate::methods::strings(context, member)?.filter(|member| member.len() == 1)
                else {
                    bail!(false);
                };
                let member_symbol = handles::install_name_at(context, member, 0)?;
                if handles::frame_binding(context, global, member_symbol).is_some() {
                    bail!(false);
                }
                // `getGeneric()` answers from the generic table first, which is the only place
                // the generic of a primitive member such as `&` lives.
                let cached = quiet_value(context, member_symbol, generic_table)?;
                let visible = crate::methods::visible_generic(context, member_symbol, place)?;
                let visible = match (cached, visible.r_type()) {
                    (Some(cached), SexpType::Nil | SexpType::Builtin | SexpType::Special)
                        if cached.r_type() == SexpType::Closure =>
                    {
                        cached
                    }
                    (_, SexpType::Closure) if same_generic(context, cached, visible) => visible,
                    _ => bail!(false),
                };
                pending.push(visible);
            }
        } else {
            let default = slot(context, node, known(|symbols| symbols.default))?;
            if matches!(default.r_type(), SexpType::Builtin | SexpType::Special) {
                primitives.push((default, node, methods_table));
            } else if !node.is(generic)
                || handles::inherits(context, default, "internalDispatchMethod")
            {
                bail!(false);
            }
        }
    }
    // `.resetInheritedMethods()`: `.AllMTable` keeps the direct methods only, refilled from
    // `.MTable` when one is missing. A `MethodWithNext` among them would be converted back.
    let mut plans = Vec::with_capacity(tables.len());
    for &(methods_table, all_table) in &tables {
        let direct = table_labels(context, methods_table);
        let all = table_labels(context, all_table);
        let refill = direct.iter().any(|&label| !has_label(&all, label));
        for &label in &direct {
            let source = if refill { methods_table } else { all_table };
            let Some(value) = quiet_value(context, label, source)? else {
                bail!(false);
            };
            if handles::is_s4(value) && !is_method_definition(context, value)? {
                bail!(false);
            }
        }
        let removed: Vec<Gc<'static, Symbol>> = all
            .into_iter()
            .filter(|&label| !has_label(&direct, label))
            .collect();
        plans.push((methods_table, all_table, removed, refill.then_some(direct)));
    }

    for (methods_table, all_table, removed, refill) in plans {
        for label in removed {
            handles::remove_binding(context, all_table, label)?;
        }
        refill_all_table(
            context,
            methods_table,
            all_table,
            refill.unwrap_or_default(),
        )?;
    }
    for (primitive, node, methods_table) in primitives {
        crate::dispatch::set_primitive_methods(primitive, "set", node, methods_table.value())?;
    }
    Ok(true)
}

/// The environment of the generic function `generic`, which holds its methods tables.
fn generic_environment<'s>(context: &Cx<'s>, generic: Local<'s>) -> Option<Local<'s, Environment>> {
    let closure = generic.downcast::<Closure>()?;
    Some(context.root(closure.read(context).environment()))
}

/// The `.MTable`, the `.AllMTable` and the signature length a generic's environment binds,
/// when both tables are environments, the second unlocked, and the length is one number.
fn signature_tables<'s>(
    context: &mut Cx<'s>,
    environment: Local<'s, Environment>,
) -> R<Option<(Local<'s, Environment>, Local<'s, Environment>, f64)>> {
    let (Some(methods_table), Some(all_table), Some(signature_length)) = (
        quiet_value(
            context,
            handles::symbol(|symbols| symbols.mtable),
            environment,
        )?,
        quiet_value(
            context,
            handles::symbol(|symbols| symbols.all_mtable),
            environment,
        )?,
        quiet_value(
            context,
            handles::symbol(|symbols| symbols.sig_length),
            environment,
        )?,
    ) else {
        return Ok(None);
    };
    let (Some(methods_table), Some(all_table)) = (
        methods_table.downcast::<Environment>(),
        all_table.downcast::<Environment>(),
    ) else {
        return Ok(None);
    };
    if all_table.read(context).has_flag(gp::FRAME_LOCKED)
        || handles::length(context, signature_length) != 1
        || !matches!(
            signature_length.r_type(),
            SexpType::Integer | SexpType::Real
        )
    {
        return Ok(None);
    }
    let signature_length = handles::real_scalar(context, signature_length);
    Ok(Some((methods_table, all_table, signature_length)))
}

/// The symbol `.__T__generic:package` of the methods table a package keeps for `generic`.
fn methods_table_symbol<'s>(context: &mut Cx<'s>, generic: Local<'s>) -> R<Gc<'static, Symbol>> {
    let mut table_name = b".__T__".to_vec();
    table_name.extend_from_slice(&slot_text(context, generic, "generic")?);
    table_name.push(b':');
    table_name.extend_from_slice(&slot_text(context, generic, "package")?);
    handles::install_bytes(context, &table_name)
}

/// The names a methods table binds, unsorted.
fn table_labels<'s>(context: &Cx<'s>, table: Local<'s, Environment>) -> Vec<Gc<'static, Symbol>> {
    let table = table.value();
    crate::envir::environment_symbols(context, table.read(context), true, false)
}

fn has_label(labels: &[Gc<'static, Symbol>], label: Gc<'static, Symbol>) -> bool {
    labels.iter().any(|known| known.is(label))
}

/// Binds each of `labels` in `all_table` to its method in `methods_table`, as
/// `.resetInheritedMethods()` refills `.AllMTable`.
fn refill_all_table<'s>(
    context: &mut Cx<'s>,
    methods_table: Local<'s, Environment>,
    all_table: Local<'s, Environment>,
    labels: Vec<Gc<'static, Symbol>>,
) -> R<()> {
    for label in labels {
        let Some(value) = quiet_value(context, label, methods_table)? else {
            return Err(error("a methods table holds an unforced promise"));
        };
        eval::define_variable(context, handles::interned_symbol(label), value, all_table)?;
    }
    Ok(())
}

/// Whether the generic cache holds `generic` as `identical()` sees it, which is how
/// `.cacheGenericTable()` decides that nothing changes. The two are often distinct copies of
/// one generic: equal slots and the same environment, so the same methods tables.
fn same_generic<'s>(context: &mut Cx<'s>, cached: Option<Local<'s>>, generic: Local<'s>) -> bool {
    cached.is_some_and(|cached| cached.is(generic) || handles::identical(context, cached, generic))
}

/// Whether `value` is a method object of class `MethodDefinition` or `derivedDefaultMethod`,
/// neither of which is a `MethodWithNext`.
fn is_method_definition<'s>(context: &mut Cx<'s>, value: Local<'s>) -> R<bool> {
    if value.r_type() != SexpType::Closure || !handles::is_s4(value) {
        return Ok(false);
    }
    Ok(class_attribute(context, value)?.is_some_and(|class| {
        class.len() == 1
            && matches!(
                first(context, class),
                b"MethodDefinition" | b"derivedDefaultMethod"
            )
    }))
}

/// What `initialize`'s dispatch for `ClassUnionRepresentation` does when the R code's `new()` of
/// the union's representation runs it.
enum UnionInitialize<'s> {
    /// The default method is cached already, so dispatch changes nothing.
    Cached,
    /// The default method is inherited, and dispatch caches this copy of it in `table`.
    Inherit {
        method: Local<'s>,
        table: Local<'s, Environment>,
    },
}

/// How the union's `new()` would dispatch `initialize`, or `None` when it would run a method
/// other than the default one, or the lookup needs R. Only the default method leaves nothing
/// for the native union to run, and a package may define `initialize` for
/// `classRepresentation` or `ANY`, which dispatch would then call.
fn union_initialize<'s>(context: &mut Cx<'s>) -> R<Option<UnionInitialize<'s>>> {
    let Some((_, all_table)) = generic_tables(context, "initialize")? else {
        return Ok(None);
    };
    let label = string(context, b"ClassUnionRepresentation")?;
    let symbol = symbol_at(context, label, 0)?;
    if let Some(method) = quiet_value(context, symbol, all_table)? {
        return Ok(is_default_initialize(context, method)?.then_some(UnionInitialize::Cached));
    }
    // Lazy definitions still to run may add an `initialize` method that dispatch would prefer.
    if crate::methods::first_units_pending() {
        return Ok(None);
    }
    let Some(generic) = methods_value(context, "initialize")? else {
        return Ok(None);
    };
    let Some(method) = find_inherited_method(context, &[label.value()], generic)? else {
        return Ok(None);
    };
    Ok(
        is_default_initialize(context, method)?.then_some(UnionInitialize::Inherit {
            method,
            table: all_table,
        }),
    )
}

/// A class the new one extends, by name, with its definition.
#[derive(Clone, Copy)]
struct Super<'s> {
    name: Local<'s, Chars>,
    definition: Local<'s>,
}

/// The definition of the class `name` when `setIs()` may rebind it in `place`: a plain class or
/// a class union of `package` that is bound there, unsealed, without a data part, a test or a
/// coercion of its own toward its superclasses, and with a prototype for a virtual class to give
/// its subclasses unless it has `NULL` among them.
fn local_class<'s>(
    context: &mut Cx<'s>,
    name: Local<'s, Chars>,
    package: Local<'s, Str>,
    place: Local<'s, Environment>,
) -> R<Result<Local<'s>, &'static str>> {
    let class = scalar_of(context, name)?;
    let Some(definition) = cached_class(context, class.value())? else {
        return Ok(Err("a superclass is not in the class cache"));
    };
    let name_text = text_of(context, name);
    let meta = class_meta_symbol(context, &name_text)?;
    let union = sole_class_is(context, definition, b"ClassUnionRepresentation")?;
    if !(is_plain_representation(context, definition)? || union) {
        return Ok(Err("a superclass has a special representation"));
    }
    // `getClassDef()` reads the class cache first, so the R code works on the cached definition
    // and assigns it back over the binding. The two can differ: `setClassUnion()` orders a
    // subclass's extensions differently in the cache than in the namespace, in GNU R too.
    let defined_in = slot_text(context, definition, "package")?;
    if package.is_empty() || defined_in.as_slice() != first(context, package) {
        return Ok(Err(
            "a superclass is a basic class or comes from another package",
        ));
    }
    if quiet_value(context, meta, place)?.is_none() || !assignable(context, place, meta) {
        return Ok(Err(
            "a superclass is not defined in this package's namespace",
        ));
    }
    let sealed = slot(context, definition, known(|symbols| symbols.sealed))?;
    if !is_false(context, sealed) {
        return Ok(Err("a superclass is sealed"));
    }
    let slots = slot(context, definition, known(|symbols| symbols.slots))?;
    if element(context, slots, b".Data")?.is_some()
        || element(context, slots, b".S3Class")?.is_some()
    {
        return Ok(Err("a superclass has a data part or is an S3 class"));
    }
    let contains = slot(context, definition, known(|symbols| symbols.contains))?;
    let contains_count = handles::length(context, contains);
    if contains_count > 0 {
        let Some(extensions) = handles::dense::<List>(context, contains)? else {
            return Ok(Err(
                "a superclass extends a class through a test or a coercion",
            ));
        };
        for index in 0..extensions.len() {
            let extension = context.root(extensions.get(context, index));
            if !plain_extension(context, extension)? {
                return Ok(Err(
                    "a superclass extends a class through a test or a coercion",
                ));
            }
        }
    }
    let virtual_flag = slot(context, definition, known(|symbols| symbols.virtual_))?;
    let is_virtual = is_true(context, virtual_flag);
    // `setIs()` gives a virtual class without a prototype the prototype of its first subclass,
    // unless `NULL` is among its subclasses.
    if is_virtual {
        let prototype = slot(context, definition, known(|symbols| symbols.prototype))?;
        if prototype.r_type() == SexpType::Nil {
            let subclasses = slot(context, definition, known(|symbols| symbols.subclasses))?;
            if element(context, subclasses, b"NULL")?.is_none() {
                return Ok(Err("a virtual superclass has no prototype yet"));
            }
        }
    }
    // A class without slots of its own is virtual unless it extends a class, so a
    // non-virtual one without slots has superclasses that are all virtual.
    if !is_virtual && handles::length(context, slots) == 0 && contains_count == 0 {
        return Ok(Err("a superclass has neither slots nor superclasses"));
    }
    Ok(Ok(definition))
}

/// Whether an extension is a simple `SClassExtension` that is not to a data part.
fn plain_extension<'s>(context: &mut Cx<'s>, extension: Local<'s>) -> R<bool> {
    if !sole_class_is(context, extension, b"SClassExtension")? || !simple(context, extension)? {
        return Ok(false);
    }
    let data_part = slot(context, extension, known(|symbols| symbols.data_part))?;
    Ok(is_false(context, data_part))
}

/// The subclass list of the class `definition` defines once the class `name` is its direct
/// subclass through `direct`, as `setIs()` builds it with `completeSubclasses()`: it drops the
/// indirect entries, then `.walkClassGraph()` adds each direct subclass's own subclasses that are
/// not direct ones, combined with `.combineExtends()`, and orders the list by distance. Every
/// indirect entry is rebuilt, and a class reached through two direct subclasses appears twice.
/// A `name` that `lookup` does not know is a new class, without subclasses. `None` when a
/// definition is unknown or an extension is one the native core does not combine.
fn walked_subclasses<'s>(
    context: &mut Cx<'s>,
    definition: Local<'s>,
    name: Local<'s, Chars>,
    direct: Local<'s>,
    lookup: &dyn Fn(&mut Cx<'s>, Local<'s, Chars>) -> R<Option<Local<'s>>>,
) -> R<Option<Vec<Entry<'s>>>> {
    // `subclasses[[name]] <- direct` replaces an entry in place or appends one.
    let subclasses = slot(context, definition, known(|symbols| symbols.subclasses))?;
    let mut entries = list_entries(context, subclasses)?;
    let name_text = text_of(context, name);
    match entries
        .iter_mut()
        .find(|entry| entry.0.bytes(context) == name_text.as_slice())
    {
        Some(entry) => entry.1 = direct,
        None => entries.push((name, direct)),
    }
    let mut directs: Vec<Entry<'s>> = Vec::new();
    for (subclass, extension) in entries {
        let by = slot(context, extension, known(|symbols| symbols.by))?;
        if handles::length(context, by) == 0 {
            directs.push((subclass, extension));
        }
    }
    let class_name = slot(context, definition, known(|symbols| symbols.class_name))?;
    let Some(class_name_strings) =
        crate::methods::strings(context, class_name)?.filter(|strings| !strings.is_empty())
    else {
        return Ok(None);
    };
    let class_name_text = first_copy(context, class_name_strings);
    let mut walked = directs.clone();
    for &(subclass, extension) in &directs {
        let by_definition = match lookup(context, subclass)? {
            Some(by_definition) => by_definition,
            None if subclass.bytes(context) == name_text.as_slice() => continue,
            None => return Ok(None),
        };
        let plain = scalar_of(context, subclass)?;
        let by_subclasses = slot(context, by_definition, known(|symbols| symbols.subclasses))?;
        for (deeper, deeper_extension) in list_entries(context, by_subclasses)? {
            if directs
                .iter()
                .any(|entry| entry.0.bytes(context) == deeper.bytes(context))
            {
                continue;
            }
            // `.walkClassGraph()` stops at a class that would become its own subclass.
            if deeper.bytes(context) == class_name_text.as_slice() {
                return Ok(None);
            }
            let Some(combined) = combine_extensions(
                context,
                deeper_extension,
                extension,
                plain.value(),
                class_name,
                by_definition,
            )?
            else {
                return Ok(None);
            };
            walked.push((deeper, combined));
        }
    }
    sort_by_distance(context, &mut walked)?;
    Ok(Some(walked))
}

/// Whether the dispatch caches the R code fills while defining the class are full already,
/// and no coerce method from the new class to the classes it extends exists for `setIs()` to
/// replace.
fn definition_caches<'s>(
    context: &mut Cx<'s>,
    name: &[u8],
    lineage: &[Local<'s, Chars>],
    prototype: bool,
) -> R<bool> {
    let Some(generics) = methods_value(context, ".genericTable")? else {
        return Ok(false);
    };
    let Some(generics) = generics.downcast::<Environment>() else {
        return Ok(false);
    };
    let mut initialize_labels = vec![&b"classRepresentation"[..], b"SClassExtension"];
    if prototype {
        initialize_labels.push(b"classPrototypeDef");
    }
    let requirements: [(&str, &[&[u8]]); 3] = [
        ("initialize", &initialize_labels),
        (
            "coerce",
            &[b"NULL#OptionalFunction", b"function#classGeneratorFunction"],
        ),
        ("coerce<-", &[b"classGeneratorFunction#function"]),
    ];
    for (generic_name, labels) in requirements {
        if generic_name != "initialize" {
            let symbol = handles::install_bytes(context, generic_name.as_bytes())?;
            if quiet_value(context, symbol, generics)?.is_none() {
                return Ok(false);
            }
        }
        let Some((methods_table, all_table)) = generic_tables(context, generic_name)? else {
            return Ok(false);
        };
        for label in labels {
            let symbol = handles::install_bytes(context, label)?;
            let Some(method) = quiet_value(context, symbol, all_table)? else {
                return Ok(false);
            };
            // A package may define `initialize` for `classRepresentation` or
            // `SClassExtension`, and the R code's `new()` of the definition would call it.
            if generic_name == "initialize" && !is_default_initialize(context, method)? {
                return Ok(false);
            }
        }
        if generic_name != "initialize" {
            for &known_class in lineage {
                let mut label = name.to_vec();
                label.push(b'#');
                label.extend_from_slice(known_class.bytes(context));
                let symbol = handles::install_bytes(context, &label)?;
                if handles::frame_binding(context, methods_table, symbol).is_some()
                    || handles::frame_binding(context, all_table, symbol).is_some()
                {
                    return Ok(false);
                }
            }
        }
    }
    Ok(true)
}

/// The `.MTable` and `.AllMTable` of a generic of the methods package.
fn generic_tables<'s>(
    context: &mut Cx<'s>,
    generic_name: &str,
) -> R<Option<(Local<'s, Environment>, Local<'s, Environment>)>> {
    let Some(generic) = methods_value(context, generic_name)? else {
        return Ok(None);
    };
    let Some(environment) = generic_environment(context, generic) else {
        return Ok(None);
    };
    let methods_table = quiet_value(context, known(|symbols| symbols.mtable), environment)?;
    let all_table = quiet_value(context, known(|symbols| symbols.all_mtable), environment)?;
    let (Some(methods_table), Some(all_table)) = (
        methods_table.and_then(|table| table.downcast::<Environment>()),
        all_table.and_then(|table| table.downcast::<Environment>()),
    ) else {
        return Ok(None);
    };
    Ok(Some((methods_table, all_table)))
}

/// `tryNew(class, where)` for a defined slot class: a virtual class's prototype, or `new()` of
/// the class when no `initialize` method of its own could fail without arguments. `None` when
/// that needs R code that could fail.
fn try_new<'s>(
    context: &mut Cx<'s>,
    class: Local<'s, Chars>,
    place: Local<'s, Environment>,
) -> R<Option<Local<'s>>> {
    let class_vector = scalar_of(context, class)?;
    let Some(definition) = cached_class(context, class_vector.value())? else {
        return Ok(None);
    };
    let virtual_flag = slot(context, definition, known(|symbols| symbols.virtual_))?;
    if is_true(context, virtual_flag) {
        return slot(context, definition, known(|symbols| symbols.prototype)).map(Some);
    }
    let Some((methods_table, all_table)) = generic_tables(context, "initialize")? else {
        return Ok(None);
    };
    let contains = slot(context, definition, known(|symbols| symbols.contains))?;
    let mut labels: Vec<Name> = vec![text_of(context, class)];
    if let Some(contained) = names_strings(context, contains)? {
        labels.extend(
            contained
                .iter(context)
                .map(|text| Name::from_slice(text.bytes())),
        );
    }
    // The methods package's own `initialize` methods for `environment`, `matrix` and `array`
    // never fail without arguments, so `new()` gives what `tryNew()`'s `tryCatch()` would. Any
    // other method may fail (`envRefClass`'s calls the class's own), and then `tryNew()` falls
    // back to the prototype.
    let namespace = handles::methods_namespace(context);
    let mut own_initialize = false;
    for label in &labels {
        let symbol = handles::install_bytes(context, label)?;
        if handles::frame_binding(context, methods_table, symbol).is_some() {
            let Some(method) = quiet_value(context, symbol, methods_table)? else {
                return Ok(None);
            };
            let in_methods = match (method.downcast::<Closure>(), namespace) {
                (Some(closure), Some(namespace)) => {
                    let environment = closure.read(context).environment();
                    environment.is(namespace)
                        || environment
                            .enclosure()
                            .is_some_and(|enclosure| enclosure.is(namespace))
                }
                _ => false,
            };
            if !matches!(label.as_slice(), b"environment" | b"matrix" | b"array") || !in_methods {
                return Ok(None);
            }
            own_initialize = true;
        }
    }
    // `new(definition)` makes the object and calls `initialize()` on it without arguments. When
    // dispatch selects the default method for the object's class, that call returns the object,
    // so the object and the method dispatch caches are the whole result. The value becomes a
    // slot of the new class's prototype, and a shallow copy is enough for the reason
    // `new_object_copying` gives.
    if !own_initialize && !crate::methods::first_units_pending() {
        let value = crate::methods::new_object_copying(context, definition, false)?;
        let label = crate::methods::dispatch_class(context, value)?;
        let Some(label) =
            crate::methods::strings(context, label)?.filter(|label| !label.is_empty())
        else {
            return Ok(None);
        };
        let symbol = symbol_at(context, label, 0)?;
        let method = match quiet_value(context, symbol, all_table)? {
            Some(method) => Some(method),
            None => match methods_value(context, "initialize")? {
                Some(generic) => inherited_method(context, &[label.value()], generic, all_table)?,
                None => None,
            },
        };
        if let Some(method) = method
            && is_default_initialize(context, method)?
        {
            return Ok(Some(value));
        }
    }
    let Some(new) = methods_value(context, "new")? else {
        return Ok(None);
    };
    let call = handles::call_of(context, new, &[definition])?;
    handles::evaluate(context, call.value(), place).map(Some)
}

/// `.InheritForDispatch(classes, generic, table)` for a generic of one signature argument
/// outside any group, when one method is eligible: the closest of the class's superclasses
/// that has a method, or the default for `ANY`. Like the R code, it caches the method in
/// `table` under the class's label, as a copy whose `target` names the class. `None` when the
/// R code has to choose among methods, coerce the argument, or report that none applies.
pub(crate) fn inherited_method<'s>(
    context: &mut Cx<'s>,
    classes: &[Local<'s>],
    generic: Local<'s>,
    table: Local<'s, Environment>,
) -> R<Option<Local<'s>>> {
    let Some(method) = find_inherited_method(context, classes, generic)? else {
        return Ok(None);
    };
    let &[class] = classes else {
        return Ok(None);
    };
    let Some(class) = crate::methods::strings(context, class)?.filter(|class| !class.is_empty())
    else {
        return Ok(None);
    };
    let symbol = symbol_at(context, class, 0)?;
    eval::define_variable(context, symbol, method, table)?;
    Ok(Some(method))
}

/// The method `inherited_method` caches for `classes`, without caching it.
fn find_inherited_method<'s>(
    context: &mut Cx<'s>,
    classes: &[Local<'s>],
    generic: Local<'s>,
) -> R<Option<Local<'s>>> {
    if !native_definitions() {
        return Ok(None);
    }
    let &[class] = classes else {
        return Ok(None);
    };
    let Some(class_strings) =
        crate::methods::strings(context, class)?.filter(|strings| strings.len() == 1)
    else {
        return Ok(None);
    };
    let Some(generic_env) = generic_environment(context, generic) else {
        return Ok(None);
    };
    let group = slot(context, generic, known(|symbols| symbols.group))?;
    if handles::length(context, group) != 0 || duplicate_classes(context)? {
        return Ok(None);
    }
    let Some(methods_table) = quiet_value(context, known(|symbols| symbols.mtable), generic_env)?
        .and_then(|table| table.downcast::<Environment>())
    else {
        return Ok(None);
    };
    let arguments = slot(context, generic, known(|symbols| symbols.signature))?;
    let Some(argument_strings) =
        crate::methods::strings(context, arguments)?.filter(|strings| !strings.is_empty())
    else {
        return Ok(None);
    };
    let simple_only_symbol = handles::install_bytes(context, b"simpleOnly")?;
    let simple_only_flag = context.root(handles::get_attribute(
        context,
        arguments,
        simple_only_symbol,
    ));
    let simple_only = is_true(context, simple_only_flag);
    let Some(definition) = cached_class(context, class)? else {
        return Ok(None);
    };
    // The labels `.findInheritedMethods()` looks up after the exact one: the superclasses
    // whose inheritance holds without a test, nearest first, then `ANY`.
    let mut found: Vec<(Local<'s, Chars>, Local<'s>, Local<'s>)> = Vec::new();
    let mut seen: Vec<Name> = vec![first_copy(context, class_strings)];
    let contains = slot(context, definition, known(|symbols| symbols.contains))?;
    let mut candidates = list_entries(context, contains)?;
    let any = string(context, b"ANY")?;
    let any = context.root(any.get(context, 0));
    let truth = handles::logical_constant(context, 1)?;
    candidates.push((any, truth));
    for (label, extension) in candidates {
        let eligible = if extension.r_type() == SexpType::Logical {
            is_true(context, extension)
        } else if simple(context, extension)? {
            true
        } else if simple_only {
            false
        } else {
            let test = slot(context, extension, known(|symbols| symbols.test))?;
            closure_expression(context, test).is_some_and(|body| is_true(context, body))
        };
        let label_text = text_of(context, label);
        if !eligible || seen.contains(&label_text) {
            continue;
        }
        seen.push(label_text);
        let symbol = chars_symbol(context, label)?;
        if let Some(binding) = handles::frame_binding(context, methods_table, symbol) {
            let binding = context.root(binding);
            let Some(method) = quiet_binding(context, binding, 0)? else {
                return Ok(None);
            };
            found.push((label, extension, method));
        }
    }
    if found.len() > 1 {
        found.retain(|(label, _, _)| label.bytes(context) != b"ANY");
    }
    let [(label, extension, method)] = found[..] else {
        return Ok(None);
    };
    let method = if is_method_definition(context, method)? {
        // `.inheritedArgsExpression()` adds a coercion of the argument to the class the method
        // is defined for unless the class extends it simply.
        let defined = context.root(handles::get_attribute(
            context,
            method,
            handles::symbol(|symbols| symbols.defined),
        ));
        let defined_here = match crate::methods::strings(context, defined)? {
            Some(defined) if defined.len() == 1 => first(context, defined) == label.bytes(context),
            _ => false,
        };
        if !defined_here
            || (label.bytes(context) != b"ANY"
                && extension.r_type() != SexpType::Logical
                && !simple(context, extension)?)
        {
            return Ok(None);
        }
        let package = context.root(handles::get_attribute(
            context,
            class,
            handles::symbol(|symbols| symbols.package),
        ));
        let package = match crate::methods::strings(context, package)? {
            Some(package) if package.len() == 1 => {
                let text = context.root(package.get(context, 0));
                scalar_of(context, text)?
            }
            None if package.r_type() == SexpType::Nil => string(context, b"methods")?,
            _ => return Ok(None),
        };
        let mut target = context.alloc::<Str>(1)?;
        target.set(context, 0, class_strings.get(context, 0));
        let mut target = target.owned();
        let signature_class = methods_class(context, "signature")?;
        let argument_name = context.root(argument_strings.get(context, 0));
        let argument_name = scalar_of(context, argument_name)?;
        handles::set_attribute(
            context,
            &mut target,
            handles::symbol(|symbols| symbols.class),
            signature_class,
        )?;
        handles::set_attribute(
            context,
            &mut target,
            handles::symbol(|symbols| symbols.names),
            argument_name.value(),
        )?;
        handles::set_attribute(
            context,
            &mut target,
            handles::symbol(|symbols| symbols.package),
            package.value(),
        )?;
        handles::mark_s4(context, &mut target);
        let target = target.finish();
        let mut copy = handles::shallow_copy(context, method)?;
        handles::set_attribute(
            context,
            &mut copy,
            handles::symbol(|symbols| symbols.target),
            target.value(),
        )?;
        copy.finish()
    } else if matches!(method.r_type(), SexpType::Builtin | SexpType::Special) {
        method
    } else {
        return Ok(None);
    };
    Ok(Some(method))
}

/// Whether `method` is the default `initialize` method or a copy of it that inherited dispatch
/// cached for some class. Only those carry the native prologue (`install_fast_paths`), so its
/// `.Internal(ryS4Initialize(...))` call identifies them without comparing whole bodies.
fn is_default_initialize<'s>(context: &mut Cx<'s>, method: Local<'s>) -> R<bool> {
    let Some(body) = closure_expression(context, method) else {
        return Ok(false);
    };
    let Some([(_, prologue), _]) = call_args::<2>(context, body, "{")? else {
        return Ok(false);
    };
    let Some([(_, condition), _]) = call_args::<2>(context, prologue, "if")? else {
        return Ok(false);
    };
    let Some([(_, internal)]) = call_args::<1>(context, condition, ".Internal")? else {
        return Ok(false);
    };
    let initialize = handles::symbol(|symbols| symbols.ry_s4_initialize);
    Ok(internal
        .downcast::<Language>()
        .is_some_and(|call| call.read(context).head().is(initialize)))
}

/// The extension from the new class to a superclass that `makeExtends()` makes once the class
/// is complete: a simple one, whose coerce method rebuilds or relabels the object and whose
/// replace method copies the superclass's slots back. To a virtual class, it coerces by
/// returning the object and replaces only with a value of that class.
fn direct_extension<'s>(
    context: &mut Cx<'s>,
    extension_class: Local<'s>,
    class_name: Local<'s>,
    package: Local<'s, Str>,
    slot_names: &[Local<'s, Chars>],
    superclass: &Super<'s>,
    place: Local<'s, Environment>,
) -> R<Local<'s>> {
    let super_name = slot(
        context,
        superclass.definition,
        known(|symbols| symbols.class_name),
    )?;
    let simple_coerce = methods_value(context, ".simpleExtCoerce")?;
    let simple_test = methods_value(context, ".simpleExtTest")?;
    let simple_replace = methods_value(context, ".simpleExtReplace")?;
    let (Some(simple_coerce), Some(simple_test), Some(simple_replace)) =
        (simple_coerce, simple_test, simple_replace)
    else {
        return Err(error("the methods package lacks its extension functions"));
    };
    let (Some(coerce_template), Some(replace_template)) = (
        simple_coerce.downcast::<Closure>(),
        simple_replace.downcast::<Closure>(),
    ) else {
        return Err(error("the methods package lacks its extension functions"));
    };
    let virtual_flag = slot(
        context,
        superclass.definition,
        known(|symbols| symbols.virtual_),
    )?;
    let (coerce, replace) = if is_true(context, virtual_flag) {
        let body = template(
            context,
            Template::ReplaceVirtual,
            &[("FROM", class_name), ("TO", super_name)],
        )?;
        let replace = closure_with(context, replace_template, body, place)?;
        (simple_coerce, replace)
    } else {
        let super_slots = slot(
            context,
            superclass.definition,
            known(|symbols| symbols.slots),
        )?;
        let super_slots = handles::names_of(context, super_slots)?;
        let super_count = handles::length(context, super_slots);
        let mut same_slots = slot_names.len() == super_count;
        if same_slots {
            for &slot_name in slot_names {
                let text = text_of(context, slot_name);
                if position_of(context, super_slots, &text)?.is_none() {
                    same_slots = false;
                    break;
                }
            }
        }
        let coerce_body = if same_slots {
            template(context, Template::CoerceSame, &[("CLASS", super_name)])?
        } else if super_count == 0 {
            template(context, Template::CoerceStrip, &[("CLASS", super_name)])?
        } else {
            let class = scalar_of(context, superclass.name)?;
            template(
                context,
                Template::CoerceNew,
                &[("CLASS", class.value()), ("TOSLOTS", super_slots)],
            )?
        };
        // A class without slots has superclasses without slots, which `makeExtends()` takes
        // as the same representation, so replacing relabels the value.
        let replace_body = if slot_names.is_empty() {
            template(context, Template::ReplaceClass, &[("FROM", class_name)])?
        } else {
            template(context, Template::ReplaceSlots, &[("TOSLOTS", super_slots)])?
        };
        (
            closure_with(context, coerce_template, coerce_body, place)?,
            closure_with(context, replace_template, replace_body, place)?,
        )
    };
    let extension = crate::methods::new_object(context, extension_class)?;
    let truth = handles::logical_constant(context, 1)?;
    let by = context.alloc::<Str>(0)?.finish().value();
    let falsity = handles::logical_constant(context, 0)?;
    let mut distance = context.alloc::<Real>(1)?;
    distance.as_mut_slice()[0] = 1.0;
    let distance = distance.finish().value();
    for (slot_name, value) in [
        (handles::symbol(|symbols| symbols.sub_class), class_name),
        (handles::symbol(|symbols| symbols.super_class), super_name),
        (handles::symbol(|symbols| symbols.package), package.value()),
        (handles::symbol(|symbols| symbols.coerce), coerce),
        (handles::symbol(|symbols| symbols.test), simple_test),
        (handles::symbol(|symbols| symbols.replace), replace),
        (handles::symbol(|symbols| symbols.simple), truth),
        (handles::symbol(|symbols| symbols.by), by),
        (handles::symbol(|symbols| symbols.data_part), falsity),
        (handles::symbol(|symbols| symbols.distance), distance),
    ] {
        crate::subset::set_slot_in_place(context, extension, slot_name, value)?;
    }
    Ok(extension)
}

/// `.combineExtends(by_extension, to_extension, by, to, TRUE)`: the extension from the subclass
/// of `by_extension` through the class `by` (whose definition is `by_definition`) to the class
/// `to` of `to_extension`. `by` and `to` are character vectors kept with their attributes. `None`
/// for a conditional extension, or a simple one into a data part, which the native core does not
/// combine.
fn combine_extensions<'s>(
    context: &mut Cx<'s>,
    by_extension: Local<'s>,
    to_extension: Local<'s>,
    by: Local<'s>,
    to: Local<'s>,
    by_definition: Local<'s>,
) -> R<Option<Local<'s>>> {
    for extension in [by_extension, to_extension] {
        if !sole_class_is(context, extension, b"SClassExtension")? {
            return Ok(None);
        }
    }
    let from = handles::interned_symbol(handles::symbol(|symbols| symbols.from)).value();
    let to_coerce = slot(context, to_extension, known(|symbols| symbols.coerce))?;
    let by_coerce = slot(context, by_extension, known(|symbols| symbols.coerce))?;
    let (Some(to_coerce_closure), Some(to_body), Some(by_body)) = (
        to_coerce.downcast::<Closure>(),
        closure_expression(context, to_coerce),
        closure_expression(context, by_coerce),
    ) else {
        return Ok(None);
    };
    let both_simple = simple(context, by_extension)? && simple(context, to_extension)?;
    let coerce = if both_simple {
        let by_data_part = slot(context, by_extension, known(|symbols| symbols.data_part))?;
        let body = if is_true(context, by_data_part) {
            template(
                context,
                Template::CombineCoerceDataPart,
                &[("EXPR", to_body)],
            )?
        } else {
            let to_data_part = slot(context, to_extension, known(|symbols| symbols.data_part))?;
            if is_true(context, to_data_part) {
                return Ok(None);
            } else if by_body.is(from) && to_body.is(from) {
                from
            } else {
                template(
                    context,
                    Template::CombineCoerce,
                    &[("E1", by_body), ("E2", to_body)],
                )?
            }
        };
        let environment = closure_environment(context, to_coerce_closure);
        closure_with(context, to_coerce_closure, body, environment)?
    } else if !by_body.is(from) {
        let body = template(
            context,
            Template::CombineCoerceAs,
            &[("BY", by), ("TO", to_body)],
        )?;
        let environment = closure_environment(context, to_coerce_closure);
        closure_with(context, to_coerce_closure, body, environment)?
    } else {
        to_coerce
    };
    let to_test = slot(context, to_extension, known(|symbols| symbols.test))?;
    let by_test = slot(context, by_extension, known(|symbols| symbols.test))?;
    let Some(by_test_body) = closure_expression(context, by_test) else {
        return Ok(None);
    };
    let test = if is_true(context, by_test_body) {
        to_test
    } else {
        let (Some(to_test_closure), Some(to_test_body)) = (
            to_test.downcast::<Closure>(),
            closure_expression(context, to_test),
        ) else {
            return Ok(None);
        };
        if !is_true(context, to_test_body) {
            return Ok(None);
        }
        let environment = closure_environment(context, to_test_closure);
        closure_with(context, to_test_closure, by_test_body, environment)?
    };
    let by_replace = slot(context, by_extension, known(|symbols| symbols.replace))?;
    let (Some(by_replace_closure), Some(by_replace_body)) = (
        by_replace.downcast::<Closure>(),
        closure_expression(context, by_replace),
    ) else {
        return Ok(None);
    };
    let by_virtual = slot(context, by_definition, known(|symbols| symbols.virtual_))?;
    let replace = if is_true(context, by_virtual) {
        // The replace method goes through the extension from `by` to `to`, when `by` has one.
        let by_contains = slot(context, by_definition, known(|symbols| symbols.contains))?;
        let Some(to_strings) =
            crate::methods::strings(context, to)?.filter(|strings| !strings.is_empty())
        else {
            return Ok(None);
        };
        let to_text = first_copy(context, to_strings);
        match element(context, by_contains, &to_text)? {
            Some(skip) => {
                let skip_replace = slot(context, skip, known(|symbols| symbols.replace))?;
                let Some(skip_body) = closure_expression(context, skip_replace) else {
                    return Ok(None);
                };
                let sub_class = slot(context, by_extension, known(|symbols| symbols.sub_class))?;
                let body = template(
                    context,
                    Template::CombineReplaceVirtual,
                    &[("BODY", skip_body), ("TO", sub_class)],
                )?;
                let environment = closure_environment(context, by_replace_closure);
                closure_with(context, by_replace_closure, body, environment)?
            }
            None => by_replace,
        }
    } else {
        let strict = handles::logical_constant(context, 1)?;
        let body = template(
            context,
            Template::CombineReplace,
            &[
                ("BY", by),
                ("TO", to),
                ("STRICT", strict),
                ("BYEXPR", by_replace_body),
            ],
        )?;
        let environment = closure_environment(context, by_replace_closure);
        closure_with(context, by_replace_closure, body, environment)?
    };
    let to_distance = slot(context, to_extension, known(|symbols| symbols.distance))?;
    let by_distance = slot(context, by_extension, known(|symbols| symbols.distance))?;
    let distance =
        handles::real_scalar(context, to_distance) + handles::real_scalar(context, by_distance);
    let mut combined = handles::shallow_copy(context, to_extension)?;
    if !both_simple {
        let falsity = handles::logical_constant(context, 0)?;
        crate::subset::store_slot(
            context,
            &mut combined,
            handles::symbol(|symbols| symbols.simple),
            falsity,
        )?;
    }
    let by_class = slot(context, to_extension, known(|symbols| symbols.sub_class))?;
    let sub_class = slot(context, by_extension, known(|symbols| symbols.sub_class))?;
    let mut distance_value = context.alloc::<Real>(1)?;
    distance_value.as_mut_slice()[0] = distance;
    let distance_value = distance_value.finish().value();
    let package = slot(context, by_extension, known(|symbols| symbols.package))?;
    for (slot_name, value) in [
        ("coerce", coerce),
        ("test", test),
        ("replace", replace),
        ("by", by_class),
        ("subClass", sub_class),
        ("distance", distance_value),
        ("package", package),
    ] {
        let symbol = handles::install_bytes(context, slot_name.as_bytes())?;
        crate::subset::store_slot(context, &mut combined, symbol, value)?;
    }
    Ok(Some(combined.finish()))
}

/// Rebinds the definition of a class the new one extends, with `subclasses` as its list of
/// subclasses, where it lives and in the class cache, as `assignClassDef()` does.
fn record_subclasses<'s>(
    context: &mut Cx<'s>,
    superclass: &Super<'s>,
    subclasses: &[Entry<'s>],
    fresh: bool,
    place: Local<'s, Environment>,
    class_table: Local<'s, Environment>,
) -> R<()> {
    // A `fresh` step reads the definition again, which a class union's recache may have
    // replaced since `superclass` was read; the first superclass's step keeps the one it read
    // first.
    let current = if fresh {
        let class = scalar_of(context, superclass.name)?;
        cached_class(context, class.value())?
    } else {
        None
    };
    let source = current.unwrap_or(superclass.definition);
    let mut definition = handles::shallow_copy(context, source)?;
    let list = named_list(context, subclasses)?;
    crate::subset::store_slot(
        context,
        &mut definition,
        handles::symbol(|symbols| symbols.subclasses),
        list,
    )?;
    let definition = definition.finish();
    let name_text = text_of(context, superclass.name);
    let meta = class_meta_symbol(context, &name_text)?;
    eval::define_variable(context, meta, definition, place)?;
    let symbol = chars_symbol(context, superclass.name)?;
    eval::define_variable(context, symbol, definition, class_table)?;
    let contains = slot(context, definition, known(|symbols| symbols.contains))?;
    cache_extends(context, superclass.name, contains)
}

/// Whether `.recacheSubclasses()` for the class union `definition` takes only shapes
/// [`recache_subclasses`] builds: every subclass is in the class cache, and every distance it
/// sorts by is a number.
fn recachable<'s>(context: &mut Cx<'s>, definition: Local<'s>) -> R<bool> {
    let subclasses = slot(context, definition, known(|symbols| symbols.subclasses))?;
    for (member, extension) in list_entries(context, subclasses)? {
        let class = scalar_of(context, member)?;
        let Some(member_definition) = cached_class(context, class.value())? else {
            return Ok(false);
        };
        if !numeric_distance(context, extension)? {
            return Ok(false);
        }
        let contains = slot(
            context,
            member_definition,
            known(|symbols| symbols.contains),
        )?;
        for (_, member_extension) in list_entries(context, contains)? {
            if !numeric_distance(context, member_extension)? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Whether the distance of `extension` is a number.
fn numeric_distance<'s>(context: &mut Cx<'s>, extension: Local<'s>) -> R<bool> {
    let distance = slot(context, extension, known(|symbols| symbols.distance))?;
    Ok(!handles::real_scalar(context, distance).is_nan())
}

/// `.recacheSubclasses(union)` once `setIs()` has recorded the class `name` among the union's
/// `subclasses`: every other subclass's cached definition gets the union's extension for it,
/// re-sorted by distance. [`recachable`] has checked the shapes.
fn recache_subclasses<'s>(
    context: &mut Cx<'s>,
    union: Local<'s, Chars>,
    subclasses: &[Entry<'s>],
    name: Local<'s, Chars>,
    class_table: Local<'s, Environment>,
) -> R<()> {
    let name_text = text_of(context, name);
    for &(member, extension) in subclasses {
        if member.bytes(context) == name_text.as_slice() {
            continue;
        }
        let class = scalar_of(context, member)?;
        let Some(definition) = cached_class(context, class.value())? else {
            return Err(error(format!(
                "the cached definition of class \"{}\" disappeared while recaching a class union",
                String::from_utf8_lossy(member.bytes(context))
            )));
        };
        match recached(context, definition, union, extension)? {
            Recache::Unchanged => {}
            Recache::Changed(updated) => {
                let symbol = chars_symbol(context, member)?;
                eval::define_variable(context, symbol, updated, class_table)?;
                let contains = slot(context, updated, known(|symbols| symbols.contains))?;
                cache_extends(context, member, contains)?;
            }
            Recache::Unsupported => {
                return Err(error(
                    "a distance became a non-number while recaching a class union",
                ));
            }
        }
    }
    Ok(())
}

/// `.cache_class(name, extends(definition))`: the class and the names of what it extends.
fn cache_extends<'s>(context: &mut Cx<'s>, name: Local<'s, Chars>, contains: Local<'s>) -> R<()> {
    let contained = names_strings(context, contains)?;
    let count = contained.map_or(0, |contained| contained.len());
    let mut extends = context.alloc::<Str>(count + 1)?;
    extends.set(context, 0, name);
    if let Some(contained) = contained {
        for index in 0..count {
            extends.set(context, index + 1, contained.get(context, index));
        }
    }
    let extends = extends.finish();
    let key: Box<[u8]> = name.bytes(context).into();
    interp().globals.s4_extends.insert(key, extends.raw());
    Ok(())
}

/// A list entry: an element's name and its value.
type Entry<'s> = (Local<'s, Chars>, Local<'s>);

/// A slot's name and the name of its class.
type SlotClass<'s> = (Local<'s, Chars>, Local<'s, Chars>);

/// The bytes of `name` as a copy, for a caller that allocates while it holds them.
fn text_of<'s>(context: &Cx<'s>, name: Local<'s, Chars>) -> Name {
    Name::from_slice(name.bytes(context))
}

/// A new character vector of the one string `name`.
fn scalar_of<'s>(context: &mut Cx<'s>, name: Local<'s, Chars>) -> R<Local<'s, Str>> {
    let mut vector = context.alloc::<Str>(1)?;
    vector.set(context, 0, name);
    Ok(vector.finish())
}

/// A new character vector of the one string `name`, with `package` as its `package` attribute.
fn with_package<'s>(
    context: &mut Cx<'s>,
    name: Local<'s, Chars>,
    package: Local<'s>,
) -> R<Local<'s>> {
    let mut vector = context.alloc::<Str>(1)?;
    vector.set(context, 0, name);
    let mut vector = vector.owned();
    handles::set_attribute(
        context,
        &mut vector,
        handles::symbol(|symbols| symbols.package),
        package,
    )?;
    Ok(vector.finish().value())
}

/// The symbol spelled `name`.
fn chars_symbol<'s>(context: &mut Cx<'s>, name: Local<'s, Chars>) -> R<Local<'s, Symbol>> {
    let symbol = handles::install_name(context, name)?;
    Ok(handles::interned_symbol(symbol))
}

/// Whether the formal `pick` names is missing in the call `frame` belongs to.
fn argument_missing(
    context: &mut Cx<'_>,
    frame: Local<'_, Environment>,
    pick: impl FnOnce(&values::Symbols) -> Sexp,
) -> R<bool> {
    let environment = frame.read(context);
    eval::formal_is_missing(context, handles::symbol(pick), environment)
}

/// Whether `place` is the namespace of the loaded package named by `package`.
fn is_loaded_namespace<'s>(
    context: &mut Cx<'s>,
    package: Local<'s, Str>,
    place: Local<'s, Environment>,
) -> R<bool> {
    if package.is_empty() {
        return Ok(false);
    }
    let symbol = handles::install_name_at(context, package, 0)?;
    let registry = context.root(handles::namespace_registry());
    Ok(quiet_value(context, symbol, registry)?.is_some_and(|namespace| namespace.is(place)))
}

/// Whether `value` is a closure whose only formal is `object`.
fn is_object_function<'s>(context: &mut Cx<'s>, value: Local<'s>) -> R<bool> {
    let Some(closure) = value.downcast::<Closure>() else {
        return Ok(false);
    };
    let object = handles::install_bytes(context, b"object")?;
    let formals = closure.read(context).formals();
    Ok(formals
        .downcast::<Pairlist>()
        .is_some_and(|formal| formal.rest().r_type() == SexpType::Nil && formal.tag().is(object)))
}

/// Whether the first name in the class attribute of `value` is `name`.
fn first_class_is<'s>(context: &mut Cx<'s>, value: Local<'s>, name: &[u8]) -> R<bool> {
    Ok(class_attribute(context, value)?
        .is_some_and(|class| !class.is_empty() && first(context, class) == name))
}

/// Whether the class attribute of `value` is the one name `name`.
fn sole_class_is<'s>(context: &mut Cx<'s>, value: Local<'s>, name: &[u8]) -> R<bool> {
    Ok(class_attribute(context, value)?
        .is_some_and(|class| class.len() == 1 && first(context, class) == name))
}

/// A shallow copy of the class `definition` with `entries` as its list in the slot `slot_name`.
fn with_slot_list<'s>(
    context: &mut Cx<'s>,
    definition: Local<'s>,
    slot_name: Gc<'static, Symbol>,
    entries: &[Entry<'s>],
) -> R<Local<'s>> {
    let mut copy = handles::shallow_copy(context, definition)?;
    let list = named_list(context, entries)?;
    crate::subset::store_slot(context, &mut copy, slot_name, list)?;
    Ok(copy.finish())
}

/// The expression the body of the closure `value` was defined with, or `None` for a value that
/// is not a closure.
fn closure_expression<'s>(context: &Cx<'s>, value: Local<'s>) -> Option<Local<'s>> {
    let closure = value.downcast::<Closure>()?;
    let source = handles::closure_source(closure.read(context))?;
    Some(context.root(source))
}

/// The environment `closure` was defined in.
fn closure_environment<'s>(
    context: &Cx<'s>,
    closure: Local<'s, Closure>,
) -> Local<'s, Environment> {
    context.root(closure.read(context).environment())
}

/// A new closure with the formals of `formals_from`, the body `body` and the environment
/// `environment`.
fn closure_with<'s>(
    context: &mut Cx<'s>,
    formals_from: Local<'s, Closure>,
    body: Local<'s>,
    environment: Local<'s, Environment>,
) -> R<Local<'s>> {
    let formals = context.root(formals_from.read(context).formals());
    Ok(handles::plain_closure(context, formals, body, environment)?.value())
}

/// The slot names and classes of a `slots` argument or a `representation` list: a character
/// vector or a list of single strings, every element named, the names distinct.
fn named_classes<'s>(context: &mut Cx<'s>, value: Local<'s>) -> R<Option<Vec<SlotClass<'s>>>> {
    if handles::is_s4(value)
        || !matches!(value.r_type(), SexpType::String | SexpType::List)
        || handles::attribute_cells(context, value).count() != 1
    {
        return Ok(None);
    }
    let Some(names) = names_strings(context, value)? else {
        return Ok(None);
    };
    let count = handles::length(context, value);
    if count == 0 || names.len() < count {
        return Ok(None);
    }
    let mut classes: Vec<Local<'s, Chars>> = Vec::with_capacity(count);
    if let Some(strings) = handles::dense::<Str>(context, value)? {
        classes.extend((0..count).map(|index| context.root(strings.get(context, index))));
    } else if let Some(items) = handles::dense::<List>(context, value)? {
        for index in 0..count {
            let item = context.root(items.get(context, index));
            let Some(class) = plain_name_text(context, item) else {
                return Ok(None);
            };
            classes.push(class);
        }
    } else {
        return Ok(None);
    }
    let mut pairs = Vec::with_capacity(count);
    for (index, class) in classes.into_iter().enumerate() {
        if handles::is_na(class.read(context)) || class.bytes(context).is_empty() {
            return Ok(None);
        }
        pairs.push((context.root(names.get(context, index)), class));
    }
    let slot_names: Vec<Local<'s, Chars>> = pairs.iter().map(|&(slot_name, _)| slot_name).collect();
    if !distinct_names(context, &slot_names) || reserved_slot_name(context, &slot_names) {
        return Ok(None);
    }
    Ok(Some(pairs))
}

/// The slots and superclasses of a `representation` argument: a single class name, which is a
/// superclass, or a character vector or list of single class names, the named ones slots and
/// the others superclasses. Slot names and superclass names are each distinct.
#[allow(clippy::type_complexity)]
fn representation_parts<'s>(
    context: &mut Cx<'s>,
    value: Local<'s>,
) -> R<Option<(Vec<SlotClass<'s>>, Vec<Local<'s, Chars>>)>> {
    // `representation()` returns a list; the only character vector `setClass()` accepts is a
    // single unnamed class name.
    if value.r_type() == SexpType::String {
        if !is_plain_name(context, value) {
            return Ok(None);
        }
        let names = handles::names_of(context, value)?;
        if names.r_type() != SexpType::Nil {
            return Ok(None);
        }
        return Ok(plain_name_text(context, value).map(|class| (Vec::new(), vec![class])));
    }
    let names = handles::names_of(context, value)?;
    let cells = handles::attribute_cells(context, value).count();
    if (cells != 0 && (names.r_type() == SexpType::Nil || cells != 1)) || handles::is_s4(value) {
        return Ok(None);
    }
    let count = handles::length(context, value);
    let mut slots = Vec::new();
    let mut supers: Vec<Local<'s, Chars>> = Vec::new();
    if count > 0 {
        let Some(items) = handles::dense::<List>(context, value)? else {
            return Ok(None);
        };
        let names = if names.r_type() == SexpType::Nil {
            None
        } else {
            match crate::methods::strings(context, names)? {
                Some(names) if names.len() >= count => Some(names),
                _ => return Ok(None),
            }
        };
        for index in 0..count {
            let item = context.root(items.get(context, index));
            let Some(class) = plain_name_text(context, item) else {
                return Ok(None);
            };
            let item_names = handles::names_of(context, item)?;
            if item_names.r_type() != SexpType::Nil {
                return Ok(None);
            }
            let name = match names {
                Some(names) => {
                    let name = names.get(context, index);
                    if handles::is_na(name) {
                        return Ok(None);
                    }
                    (!name.bytes().is_empty()).then(|| context.root(name))
                }
                None => None,
            };
            match name {
                Some(name) => slots.push((name, class)),
                None => {
                    if supers
                        .iter()
                        .any(|known| known.bytes(context) == class.bytes(context))
                    {
                        return Ok(None);
                    }
                    supers.push(class);
                }
            }
        }
    }
    let slot_names: Vec<Local<'s, Chars>> = slots.iter().map(|&(slot_name, _)| slot_name).collect();
    if !distinct_names(context, &slot_names) || reserved_slot_name(context, &slot_names) {
        return Ok(None);
    }
    Ok(Some((slots, supers)))
}

/// The one string of `value` when it is a plain class name (see [`is_plain_name`]).
fn plain_name_text<'s>(context: &Cx<'s>, value: Local<'s>) -> Option<Local<'s, Chars>> {
    if !is_plain_name(context, value) {
        return None;
    }
    let strings = value.standard::<Str>()?;
    Some(context.root(strings.get(context, 0)))
}

/// Whether a slot name is one `setClass()` reserves: `.Data`, `class` or `.S3Class`.
fn reserved_slot_name<'s>(context: &Cx<'s>, slot_names: &[Local<'s, Chars>]) -> bool {
    slot_names
        .iter()
        .any(|slot_name| matches!(slot_name.bytes(context), b".Data" | b"class" | b".S3Class"))
}

/// Whether names are non-empty, not `NA` and distinct.
fn distinct_names<'s>(context: &Cx<'s>, names: &[Local<'s, Chars>]) -> bool {
    names.iter().enumerate().all(|(index, &name)| {
        let text = name.bytes(context);
        !handles::is_na(name.read(context))
            && !text.is_empty()
            && !names[..index]
                .iter()
                .any(|earlier| earlier.bytes(context) == text)
    })
}

/// The names and elements of a list.
fn list_entries<'s>(context: &mut Cx<'s>, list: Local<'s>) -> R<Vec<Entry<'s>>> {
    if list.r_type() != SexpType::List {
        return Ok(Vec::new());
    }
    let Some(names) = names_strings(context, list)? else {
        return Ok(Vec::new());
    };
    let Some(elements) = handles::dense::<List>(context, list)? else {
        return Ok(Vec::new());
    };
    let count = elements.len().min(names.len());
    Ok((0..count)
        .map(|index| {
            (
                context.root(names.get(context, index)),
                context.root(elements.get(context, index)),
            )
        })
        .collect())
}

/// The list `prototype(...)` was called with, from the `classPrototypeDef` it returns, when
/// the call named only slots. `reconcilePropertiesAndPrototype()` turns a prototype list into
/// that same object with `do.call("prototype", list)`, so the two forms define the same class.
/// `None` for a data part, or for a slot whose value is `NULL` and so left no attribute.
fn prototype_def_list<'s>(context: &mut Cx<'s>, value: Local<'s>) -> R<Option<Local<'s>>> {
    if !sole_class_is(context, value, b"classPrototypeDef")? {
        return Ok(None);
    }
    let object_symbol = symbol_named(context, b"object")?;
    let object = slot(context, value, object_symbol)?;
    let slots_symbol = symbol_named(context, b"slots")?;
    let slot_names = slot(context, value, slots_symbol)?;
    let data_part_symbol = symbol_named(context, b"dataPart")?;
    let data_part = slot(context, value, data_part_symbol)?;
    if !is_false(context, data_part) || object.r_type() != SexpType::Object {
        return Ok(None);
    }
    let Some(slot_names) = crate::methods::strings(context, slot_names)? else {
        return Ok(None);
    };
    let mut entries: Vec<Entry<'s>> = Vec::new();
    for (tag, value) in handles::attribute_cells(context, object) {
        let Some(tag) = tag.downcast::<Symbol>() else {
            return Ok(None);
        };
        entries.push((context.root(tag.name()), context.root(value)));
    }
    if entries.len() != slot_names.len()
        || entries.iter().enumerate().any(|(index, &(name, _))| {
            name.bytes(context) != slot_names.get(context, index).bytes()
        })
    {
        return Ok(None);
    }
    named_list(context, &entries).map(Some)
}

/// A new list of the values of `entries`, named by their names.
fn named_list<'s>(context: &mut Cx<'s>, entries: &[Entry<'s>]) -> R<Local<'s>> {
    let mut list = context.alloc::<List>(entries.len())?;
    for (index, &(_, value)) in entries.iter().enumerate() {
        list.set(context, index, value);
    }
    let mut list = list.owned();
    let mut names = context.alloc::<Str>(entries.len())?;
    for (index, &(name, _)) in entries.iter().enumerate() {
        names.set(context, index, name);
    }
    let names = names.finish();
    handles::set_attribute(
        context,
        &mut list,
        handles::symbol(|symbols| symbols.names),
        names.value(),
    )?;
    Ok(list.finish().value())
}

/// Orders extensions by distance, keeping the order of equal ones, as `sort.list()` does.
fn sort_by_distance<'s>(context: &mut Cx<'s>, entries: &mut [Entry<'s>]) -> R<()> {
    let mut keyed = Vec::with_capacity(entries.len());
    for &(name, extension) in entries.iter() {
        let distance = slot(context, extension, known(|symbols| symbols.distance))?;
        keyed.push((handles::real_scalar(context, distance), name, extension));
    }
    keyed.sort_by(|left, right| left.0.total_cmp(&right.0));
    for (entry, (_, name, extension)) in entries.iter_mut().zip(keyed) {
        *entry = (name, extension);
    }
    Ok(())
}

/// The template `which` with its placeholders replaced, as `substitute()` replaces them: every
/// call is copied and the values go in as they are.
fn template<'s>(
    context: &mut Cx<'s>,
    which: Template,
    bindings: &[(&str, Local<'s>)],
) -> R<Local<'s>> {
    let templates = handles::methods_templates(context);
    let templates = match handles::dense::<List>(context, templates)? {
        Some(templates) if templates.len() > which as usize => templates,
        _ => return Err(error("the methods templates are not loaded")),
    };
    let mut symbols = Vec::with_capacity(bindings.len());
    for &(placeholder, value) in bindings {
        symbols.push((
            handles::install_bytes(context, placeholder.as_bytes())?,
            value,
        ));
    }
    let expression = context.root(templates.get(context, which as usize));
    substitute_symbols(context, expression, &symbols)
}

/// `expression` with each symbol of `bindings` replaced by its value, every call and pairlist
/// along the way copied.
fn substitute_symbols<'s>(
    context: &mut Cx<'s>,
    expression: Local<'s>,
    bindings: &[(Gc<'static, Symbol>, Local<'s>)],
) -> R<Local<'s>> {
    let kind = expression.r_type();
    match kind {
        SexpType::Symbol => Ok(bindings
            .iter()
            .find(|&&(symbol, _)| expression.is(symbol))
            .map_or(expression, |&(_, value)| value)),
        SexpType::Language | SexpType::Pairlist => {
            let mut cells = handles::Cells::new(kind);
            let mut cell = expression;
            while let Some((value, tag, rest)) = handles::cell_fields(cell.read(context)) {
                let (value, tag, rest) =
                    (context.root(value), context.root(tag), context.root(rest));
                let value = substitute_symbols(context, value, bindings)?;
                cells.push(context, tag, value)?;
                cell = rest;
            }
            Ok(cells
                .finish()
                .map_or_else(handles::null, |cells| cells.get()))
        }
        _ => Ok(expression),
    }
}

/// The R expressions the native class definitions fill in, in the order of
/// `METHODS_TEMPLATES`.
#[derive(Clone, Copy)]
enum Template {
    CoerceSame,
    CoerceNew,
    ReplaceSlots,
    ReplaceVirtual,
    CombineCoerce,
    CombineReplaceVirtual,
    CombineReplace,
    CoerceStrip,
    ReplaceClass,
    CombineCoerceDataPart,
    CombineCoerceAs,
    CacheClassItem,
    CacheGenericItem,
}

/// The expressions of `.simpleCoerceExpr()`, `.simpleReplaceExpr()`, `makeExtends()` and
/// `.combineExtends()` in R 4.6, with the placeholders their `substitute()` calls fill in, and
/// then the bodies of `cacheMetaData()`'s two loops, for attaching, as functions of one item.
const METHODS_TEMPLATES: &str = r#"list(
    quote({class(from) <- CLASS; from}),
    quote({ value <- methods::new(CLASS)
            for(what in TOSLOTS)
                methods::slot(value, what) <- methods::slot(from, what)
            value }),
    quote({
        for(what in TOSLOTS)
            methods::slot(from, what) <- methods::slot(value, what)
        from
    }),
    quote({
        if(!is(value, TO))
            stop(gettextf("the computation: 'as(object,\"%s\") <- value' is valid when object has class %s only if 'is(value, \"%s\")' is TRUE ('class(value)' was %s)\n",
                 TO, dQuote(FROM), TO, dQuote(class(value))), domain = NA)
        value
    }),
    quote({from <- E1; E2}),
    quote(methods::as(BODY, TO)),
    quote({
        .value <- methods::as(from, BY, STRICT)
        methods::as(.value, TO) <- value
        value <- .value
        BYEXPR
    }),
    quote({ attributes(from) <- NULL; class(from) <- CLASS; from}),
    quote({class(value) <- FROM; value}),
    quote({if(strict) from <- from@.Data; EXPR}),
    quote({from <- as(from, BY, strict = strict); TO}),
    function(cl, where) {
        cldef <- get(classMetaName(cl), where)
        if(is(cldef, "classRepresentation"))
            .cacheClass(cl, cldef, is(cldef, "ClassUnionRepresentation"), where)
        invisible()
    },
    function(f, fpkg, pkg, where, searchWhere) {
        if(!identical(fpkg, pkg)) {
            env <- as.environment(where)
            if(exists(f, envir = env, inherits = FALSE)) {
                def <- get(f, envir = env)
                fdef <- .genericOrImplicit(f, fpkg, env)
                if(is.function(def) && !is.primitive(def)) {
                    if(identical(environment(def), environment(fdef)))
                        return(invisible())
                    else if(is(fdef, "genericFunction"))
                        .assignOverBinding(f, fdef, env, FALSE)
                }
            }
            else
                fdef <- getGeneric(f, FALSE, searchWhere, fpkg)
        }
        else
            fdef <- getGeneric(f, FALSE, searchWhere, fpkg)
        if(!is(fdef, "genericFunction"))
            return(invisible())
        .cacheGeneric(f, fdef)
        methods <- .updateMethodsInTable(fdef, where, TRUE)
        cacheGenericsMetaData(f, fdef, TRUE, where, fdef@package, methods)
        invisible()
    }
)"#;

/// Whether the native definitions are on. Setting `RY_METHODS_NATIVE=0` makes every
/// definition run its R code, for comparing the two.
fn native_definitions() -> bool {
    static NATIVE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *NATIVE.get_or_init(|| std::env::var_os("RY_METHODS_NATIVE").is_none_or(|value| value != "0"))
}

// Definition helpers.

/// Runs the definition fast path `define` for the frame the `.Internal` call passes, and reports
/// a definition that runs the methods package's R code instead, which is many times slower, when
/// load reports are on: `options(ry.load.verbose = TRUE)` or `RY_LOAD_VERBOSE=true`. The report
/// names the definition, the reason, and the bail's source line for a contributor.
fn report_fallback<'s>(
    context: &mut Cx<'s>,
    args: &Args<'_, 's>,
    function: &str,
    argument: &str,
    define: fn(&mut Cx<'s>, Local<'s, Environment>) -> R<Local<'s>>,
) -> R<Local<'s>> {
    // A fallback that records no reason must not print the one an earlier call left behind.
    LAST_BAIL.with(|last| last.set((0, "")));
    let frame = frame_argument(args, 0)?;
    let value = define(context, frame)?;
    if !is_false(context, value) || !load_verbose(context) {
        return Ok(value);
    }
    let (line, reason) = LAST_BAIL.with(|last| last.get());
    if line == UNREPORTED {
        return Ok(value);
    }
    let symbol = handles::install_bytes(context, argument.as_bytes())?;
    let name = match quiet_value(context, symbol, frame)? {
        Some(name) => match crate::methods::strings(context, name)? {
            Some(name) if !name.is_empty() => {
                format!("\"{}\"", String::from_utf8_lossy(first(context, name)))
            }
            _ => "...".to_string(),
        },
        None => "...".to_string(),
    };
    if reason.is_empty() {
        eprintln!(
            "ry: {function}({name}) runs the methods package's R code: a case the fast path does not cover"
        );
    } else {
        eprintln!(
            "ry: {function}({name}) runs the methods package's R code: {reason} (methods_core.rs:{line})"
        );
    }
    Ok(value)
}

fn load_verbose(context: &mut Cx<'_>) -> bool {
    let option = handles::option(context, "ry.load.verbose");
    if option.r_type() != SexpType::Nil {
        return is_true(context, option);
    }
    std::env::var("RY_LOAD_VERBOSE").is_ok_and(|value| value.eq_ignore_ascii_case("true"))
}

// Reads on handles. Every helper below roots what it returns in the caller's scope.

/// The frame a fast path's `.Internal` call passes as argument `index`.
fn frame_argument<'s>(args: &Args<'_, 's>, index: usize) -> R<Local<'s, Environment>> {
    args.value(index)
        .downcast::<Environment>()
        .ok_or_else(|| error("a methods fast path was called without its frame"))
}

/// The symbol spelled `name`.
fn symbol_named<'s>(context: &mut Cx<'s>, name: &[u8]) -> R<Local<'s, Symbol>> {
    let symbol = handles::install_bytes(context, name)?;
    Ok(handles::interned_symbol(symbol))
}

/// One of the interpreter's well-known symbols.
fn known<'s>(pick: impl FnOnce(&values::Symbols) -> Sexp) -> Local<'s, Symbol> {
    handles::permanent_symbol(pick)
}

/// The symbol spelled by element `index` of the strings `names`.
fn symbol_at<'s>(
    context: &mut Cx<'s>,
    names: Local<'s, Str>,
    index: usize,
) -> R<Local<'s, Symbol>> {
    let symbol = handles::install_name_at(context, names, index)?;
    Ok(handles::interned_symbol(symbol))
}

/// The value bound to `symbol` in `frame` when getting it runs no code and cannot fail: a plain
/// value, a forced promise, or a promise of a constant or of a variable bound to such a value,
/// which is forced as the R code would force it. `None` for anything else, a missing argument
/// included.
fn quiet_value<'s>(
    context: &mut Cx<'s>,
    symbol: impl Pointer<Symbol>,
    frame: Local<'_, Environment>,
) -> R<Option<Local<'s>>> {
    let Some(binding) = handles::frame_binding(context, frame, symbol) else {
        return Ok(None);
    };
    let binding = context.root(binding);
    quiet_binding(context, binding, 0)
}

fn quiet_binding<'s>(
    context: &mut Cx<'s>,
    binding: Local<'s, Binding>,
    depth: u32,
) -> R<Option<Local<'s>>> {
    let fields = binding.read(context);
    let content = fields.content();
    if fields.is_active() || handles::is_unbound(content) || content.is(handles::missing_argument())
    {
        return Ok(None);
    }
    let Some(promise) = content.downcast::<Promise>() else {
        return Ok(Some(context.root(content)));
    };
    let result = promise.result();
    if !handles::is_unbound(result) {
        return Ok(Some(context.root(result)));
    }
    let code = promise.code();
    let variable = match code.r_type() {
        SexpType::Language | SexpType::Promise | SexpType::Bytecode | SexpType::Dots => {
            return Ok(None);
        }
        SexpType::Symbol => code.downcast::<Symbol>().map(handles::permanent),
        _ => None,
    };
    let promise = context.root(promise);
    if let Some(variable) = variable {
        if depth >= 4 || variable.is(handles::symbol(|symbols| symbols.dots)) {
            return Ok(None);
        }
        let environment =
            context.root_answer(|context| eval::promise_environment(context, promise))?;
        let Some(environment) = environment.downcast::<Environment>() else {
            return Ok(None);
        };
        let Ok(Some(inner)) = eval::visible_binding(context, variable, environment.read(context))
        else {
            return Ok(None);
        };
        let inner = context.root(inner);
        if quiet_binding(context, inner, depth + 1)?.is_none() {
            return Ok(None);
        }
    }
    eval::promise_value(context, promise).map(Some)
}

/// The slot `symbol` of `object`.
fn slot<'s>(context: &mut Cx<'s>, object: Local<'s>, symbol: Local<'s, Symbol>) -> R<Local<'s>> {
    crate::subset::slot_of(context, object, symbol, Some(handles::null()))
}

/// `list[[name]]` for a name, which matches exactly: `None` for `NULL`, and for a value that is
/// not a list.
fn element<'s>(context: &mut Cx<'s>, list: Local<'s>, name: &[u8]) -> R<Option<Local<'s>>> {
    let Some(elements) = list.standard::<List>() else {
        return element_expanded(context, list, name);
    };
    let found = match handles::stored_names(context, list) {
        Some(names) if names.r_type() == SexpType::Nil => return Ok(None),
        Some(names) => match names.standard::<Str>() {
            Some(names) => names
                .elements()
                .iter()
                .position(|text| text.bytes() == name),
            None => return element_expanded(context, list, name),
        },
        None => return element_expanded(context, list, name),
    };
    let Some(index) = found.filter(|&index| index < elements.len()) else {
        return Ok(None);
    };
    let value = elements.get(context, index);
    Ok((value.r_type() != SexpType::Nil).then(|| context.root(value)))
}

/// [`element`] for a list or names that are ALTREP vectors.
#[cold]
#[inline(never)]
fn element_expanded<'s>(
    context: &mut Cx<'s>,
    list: Local<'s>,
    name: &[u8],
) -> R<Option<Local<'s>>> {
    if list.r_type() != SexpType::List {
        return Ok(None);
    }
    let Some(names) = names_strings(context, list)? else {
        return Ok(None);
    };
    let Some(index) = names.iter(context).position(|text| text.bytes() == name) else {
        return Ok(None);
    };
    let Some(elements) = handles::dense::<List>(context, list)? else {
        return Ok(None);
    };
    if index >= elements.len() {
        return Ok(None);
    }
    let value = elements.get(context, index);
    Ok((value.r_type() != SexpType::Nil).then(|| context.root(value)))
}

/// The names of `value` as a character vector, when it has some.
fn names_strings<'s>(context: &mut Cx<'s>, value: Local<'s>) -> R<Option<Local<'s, Str>>> {
    let names = handles::names_of(context, value)?;
    crate::methods::strings(context, names)
}

/// The position of the first element of the character vector `strings` that is `name`: `None`
/// when there is none, or when `strings` is not a character vector.
fn position_of(context: &mut Cx<'_>, strings: Local<'_>, name: &[u8]) -> R<Option<usize>> {
    if let Some(strings) = strings.standard::<Str>() {
        return Ok(strings.iter(context).position(|text| text.bytes() == name));
    }
    if strings.r_type() != SexpType::String {
        return Ok(None);
    }
    let strings = context.root(strings);
    let Some(strings) = handles::dense::<Str>(context, strings.value())? else {
        return Ok(None);
    };
    Ok(strings.iter(context).position(|text| text.bytes() == name))
}

/// Whether `object` has the attribute `symbol`, whatever its value.
fn has_attribute(context: &Cx<'_>, object: Local<'_>, symbol: impl Pointer<Symbol>) -> bool {
    handles::attribute_cells(context, object).any(|(tag, _)| tag.is(symbol))
}

fn is_true(context: &mut Cx<'_>, value: Local<'_>) -> bool {
    is_logical(context, value, 1)
}

fn is_false(context: &mut Cx<'_>, value: Local<'_>) -> bool {
    is_logical(context, value, 0)
}

/// Whether `value` is a logical vector of the one element `expected`.
fn is_logical(context: &mut Cx<'_>, value: Local<'_>, expected: i32) -> bool {
    value.r_type() == SexpType::Logical
        && handles::length(context, value) == 1
        && handles::logical_scalar(context, value) == expected
}

/// `value` as a character vector of one element, the only shape a class name has here.
fn single_string<'s>(context: &mut Cx<'s>, value: Local<'s>) -> R<Option<Local<'s, Str>>> {
    match crate::methods::strings(context, value)? {
        Some(strings) if strings.len() == 1 => Ok(Some(strings)),
        _ => Ok(None),
    }
}

/// The bytes of the first element of `strings`, which must have one.
fn first<'a, 's>(context: &'a Cx<'s>, strings: Local<'s, Str>) -> &'a [u8] {
    strings.get(context, 0).bytes()
}

/// The bytes of the first element of `strings` as a copy, for a caller that allocates while it
/// holds them.
fn first_copy<'s>(context: &Cx<'s>, strings: Local<'s, Str>) -> Name {
    Name::from_slice(first(context, strings))
}

/// A class or slot name copied out of the heap.
type Name = SmallVec<[u8; 32]>;

/// A new character vector holding the first element of `strings`, without attributes.
fn first_only<'s>(context: &mut Cx<'s>, strings: Local<'s, Str>) -> R<Local<'s, Str>> {
    let mut single = context.alloc::<Str>(1)?;
    let text = strings.get(context, 0);
    single.set(context, 0, text);
    Ok(single.finish())
}

/// The class vector `class()` reports, as strings.
fn class_names<'s>(context: &mut Cx<'s>, object: Local<'s>) -> R<Local<'s, Str>> {
    let class = crate::dispatch::class_of(context, object)?;
    handles::dense::<Str>(context, class)?
        .ok_or_else(|| error("an object's class is not a character vector"))
}

/// The class names of a class attribute, or `None` when it is not a character vector.
fn class_attribute<'s>(context: &mut Cx<'s>, object: Local<'s>) -> R<Option<Local<'s, Str>>> {
    let class = context.root(handles::get_attribute(
        context,
        object,
        handles::symbol(|symbols| symbols.class),
    ));
    crate::methods::strings(context, class)
}

/// A new character vector of the one string `text`.
fn string<'s>(context: &mut Cx<'s>, text: &[u8]) -> R<Local<'s, Str>> {
    handles::text_vector(context, &[String::from_utf8_lossy(text)])
}

/// `getClassDef(class)` when the class cache answers it: the definition of the class the
/// string `class` names (with its `package` attribute), or a class definition passed in.
/// `None` when the R code would look further, in the environments or packages it searches.
fn cached_class<'s>(context: &mut Cx<'s>, class: Local<'s>) -> R<Option<Local<'s>>> {
    let Some(table) = crate::methods::class_table(context)? else {
        return Ok(None);
    };
    cached_class_in(context, table, class)
}

/// [`cached_class`] for the class named `name`.
fn cached_class_named<'s>(context: &mut Cx<'s>, name: &[u8]) -> R<Option<Local<'s>>> {
    let class = string(context, name)?;
    cached_class(context, class.value())
}

/// [`cached_class`] in a class table the caller has looked up.
fn cached_class_in<'s>(
    context: &mut Cx<'s>,
    table: Local<'s, Environment>,
    class: Local<'s>,
) -> R<Option<Local<'s>>> {
    let definition = crate::methods::cached_class_definition(context, class, table)?;
    // More than one package defines the class: the R code picks one by where it is called from.
    if definition.r_type() == SexpType::Nil
        || (definition.r_type() == SexpType::List && !handles::is_s4(definition))
    {
        return Ok(None);
    }
    Ok(Some(definition))
}

/// Whether `.requirePackage(package)` returns without loading anything: the package is loaded,
/// or it names the global environment or the methods package.
fn package_loaded<'s>(context: &mut Cx<'s>, package: Local<'s>) -> R<bool> {
    let Some(package) = single_string(context, package)? else {
        return Ok(false);
    };
    match first(context, package) {
        b".GlobalEnv" | b"methods" => return Ok(true),
        b"" => return Ok(false),
        _ => {}
    }
    let symbol = handles::install_name_at(context, package, 0)?;
    Ok(handles::frame_binding(context, handles::namespace_registry(), symbol).is_some())
}

/// The methods package's `.BasicClasses`.
fn basic_classes<'s>(context: &mut Cx<'s>) -> R<Option<Local<'s, Str>>> {
    let Some(namespace) = handles::methods_namespace(context) else {
        return Ok(None);
    };
    let symbol = handles::install_bytes(context, b".BasicClasses")?;
    match crate::methods::frame_forced(context, namespace, symbol)? {
        Some(classes) => crate::methods::strings(context, classes),
        None => Ok(None),
    }
}

/// Whether `.BasicClasses` names `class`.
fn is_basic_class(context: &mut Cx<'_>, class: &[u8]) -> R<bool> {
    Ok(basic_classes(context)?
        .is_some_and(|classes| classes.iter(context).any(|text| text.bytes() == class)))
}

/// The tags and values of the arguments of a call to `function` with exactly `N` arguments.
fn call_args<'s, const N: usize>(
    context: &mut Cx<'s>,
    call: Local<'s>,
    function: &str,
) -> R<Option<[(Local<'s>, Local<'s>); N]>> {
    let Some(language) = call.downcast::<Language>() else {
        return Ok(None);
    };
    let head = symbol_named(context, function.as_bytes())?;
    let fields = language.read(context);
    if !fields.head().is(head) {
        return Ok(None);
    }
    let mut args = [(handles::null(), handles::null()); N];
    let mut cell = fields.rest();
    for arg in &mut args {
        let Some(pair) = cell.downcast::<Pairlist>() else {
            return Ok(None);
        };
        *arg = (context.root(pair.tag()), context.root(pair.head()));
        cell = pair.rest();
    }
    Ok((cell.r_type() == SexpType::Nil).then_some(args))
}

/// The code a `switch()` fast path returns: `1` for `FALSE`, `2` for `TRUE`, `0` to run the R
/// body.
fn answer<'s>(context: &mut Cx<'s>, result: Option<bool>) -> R<Local<'s>> {
    handles::integer(
        context,
        match result {
            None => BAIL,
            Some(false) => 1,
            Some(true) => 2,
        },
    )
}

// Class relations.

/// What `possibleExtends()` returns.
enum Relation {
    No,
    Yes,
    /// Through an `SClassExtension` object, which may have a test or a coercion of its own.
    Via,
}

/// `is(object, class2)`, or `None` where the answer needs R code.
fn is_instance<'s>(context: &mut Cx<'s>, object: Local<'s>, class2: Local<'s>) -> R<Option<bool>> {
    // The table comes first: forcing a lazy-loaded table allocates.
    let Some(table) = crate::methods::class_table(context)? else {
        return Ok(None);
    };
    let classes = class_names(context, object)?;
    let mut s3_case = classes.len() > 1;
    let class1 = if s3_case {
        first_only(context, classes)?
    } else {
        classes
    };
    if class1.is_empty() {
        return Ok(None);
    }
    let (class2_name, given_definition) = match class2.r_type() {
        SexpType::String => match single_string(context, class2)? {
            Some(name) => (name, None),
            None => return Ok(None),
        },
        SexpType::Object if handles::is_s4(class2) => {
            let name = context.root(handles::get_attribute(
                context,
                class2,
                handles::symbol(|symbols| symbols.class_name),
            ));
            match single_string(context, name)? {
                Some(name) => (name, Some(class2)),
                None => return Ok(None),
            }
        }
        _ => return Ok(None),
    };
    let Some(definition1) = cached_class_in(context, table, class1.value())? else {
        return Ok(None);
    };
    let definition2 = match given_definition {
        Some(definition) => definition,
        None => match cached_class_in(context, table, class2_name.value())? {
            Some(definition) => definition,
            None => return Ok(None),
        },
    };
    let name2 = first_copy(context, class2_name);
    s3_case = s3_case
        || (has_attribute(context, object, handles::symbol(|symbols| symbols.class))
            && !handles::is_s4(object));
    if s3_case {
        let old_class = is_basic_class(context, &name2)?
            || match class_extends(context, definition2, b"oldClass")? {
                Some(extends) => extends,
                None => return Ok(None),
            };
        if old_class {
            if handles::is_s4(object) {
                return Ok(None);
            }
            let classes = class_names(context, object)?;
            return Ok(Some(
                classes.iter(context).any(|text| text.bytes() == &name2[..]),
            ));
        }
    }
    let name1 = first_copy(context, class1);
    if name1 == name2 || &name2[..] == b"ANY" {
        return Ok(Some(true));
    }
    let contains = slot(context, definition1, known(|symbols| symbols.contains))?;
    if let Some(extension) = element(context, contains, &name2)? {
        return Ok(simple(context, extension)?.then_some(true));
    }
    let subclasses = slot(context, definition2, known(|symbols| symbols.subclasses))?;
    if !is_plain_representation(context, definition2)? {
        match is_class_union(context, definition2)? {
            None => return Ok(None),
            Some(true) => {
                let found = match names_strings(context, subclasses)? {
                    None => false,
                    Some(subclass_names) => {
                        let contained = names_strings(context, contains)?;
                        let listed = |text: &[u8]| {
                            subclass_names
                                .iter(context)
                                .any(|name| name.bytes() == text)
                        };
                        listed(&name1)
                            || contained.is_some_and(|contained| {
                                contained.iter(context).any(|name| listed(name.bytes()))
                            })
                    }
                };
                return Ok(Some(found));
            }
            Some(false) => {}
        }
    }
    match element(context, subclasses, &name1)? {
        None => Ok(Some(false)),
        Some(extension) => Ok(simple(context, extension)?.then_some(true)),
    }
}

/// Whether `as()` has cached the coerce method from `from` to `to` that returns its argument,
/// which it does for a simple extension such as a class union's member.
fn identity_coerce(context: &mut Cx<'_>, from: &[u8], to: &[u8]) -> R<bool> {
    let Some(coerce) = methods_value(context, "coerce")? else {
        return Ok(false);
    };
    let Some(coerce) = coerce.downcast::<Closure>() else {
        return Ok(false);
    };
    let environment = context.root(coerce.read(context).environment());
    let Some(table) = quiet_value(context, known(|symbols| symbols.all_mtable), environment)?
        .and_then(|table| table.downcast::<Environment>())
    else {
        return Ok(false);
    };
    let label = class_label(context, from, to)?;
    let Some(method) = quiet_value(context, label, table)? else {
        return Ok(false);
    };
    Ok(method.downcast::<Closure>().is_some_and(|method| {
        handles::closure_source(method.read(context))
            .is_some_and(|body| body.is(handles::symbol(|symbols| symbols.from)))
    }))
}

/// The symbol `from#to` that labels a methods table's entry for a signature of two classes.
fn class_label<'s>(context: &mut Cx<'s>, from: &[u8], to: &[u8]) -> R<Local<'s, Symbol>> {
    let mut label = Name::from_slice(from);
    label.push(b'#');
    label.extend_from_slice(to);
    symbol_named(context, &label)
}

/// `possibleExtends(class1, class2, definition1, definition2)`, where `None` stands for a `NULL`
/// definition. `None` when deciding needs R code.
fn possible_extends<'s>(
    context: &mut Cx<'s>,
    class1: Local<'s, Str>,
    class2: &[u8],
    definition1: Option<Local<'s>>,
    definition2: Option<Local<'s>>,
) -> R<Option<Relation>> {
    if class1.is_empty() {
        return Ok(None);
    }
    if first(context, class1) == class2 || class2 == b"ANY" {
        return Ok(Some(Relation::Yes));
    }
    let Some(definition1) = definition1 else {
        return Ok(Some(Relation::No));
    };
    let contains = slot(context, definition1, known(|symbols| symbols.contains))?;
    if element(context, contains, class2)?.is_some() {
        return Ok(Some(Relation::Via));
    }
    let Some(definition2) = definition2 else {
        return Ok(Some(Relation::No));
    };
    let subclasses = slot(context, definition2, known(|symbols| symbols.subclasses))?;
    if !is_plain_representation(context, definition2)? {
        match is_class_union(context, definition2)? {
            None => return Ok(None),
            Some(true) => {
                let found = match names_strings(context, subclasses)? {
                    None => false,
                    Some(subclass_names) => {
                        let contained = names_strings(context, contains)?;
                        let listed = |text: &[u8]| {
                            subclass_names
                                .iter(context)
                                .any(|name| name.bytes() == text)
                        };
                        class1.iter(context).any(|name| listed(name.bytes()))
                            || contained.is_some_and(|contained| {
                                contained.iter(context).any(|name| listed(name.bytes()))
                            })
                    }
                };
                return Ok(Some(if found { Relation::Yes } else { Relation::No }));
            }
            Some(false) => {}
        }
    }
    for index in 0..class1.len() {
        let name = Name::from_slice(class1.get(context, index).bytes());
        if element(context, subclasses, &name)?.is_some() {
            return Ok(Some(Relation::Via));
        }
    }
    Ok(Some(Relation::No))
}

/// `extends(class1, class2)` with `maybe = TRUE`, for the class named by the string `class1`
/// whose definition the caller looked up.
fn name_extends<'s>(
    context: &mut Cx<'s>,
    class1: Local<'s, Str>,
    definition1: Option<Local<'s>>,
    class2: &[u8],
) -> R<Option<bool>> {
    if class1.is_empty() {
        return Ok(None);
    }
    if first(context, class1) == class2 || class2 == b"ANY" {
        return Ok(Some(true));
    }
    if let Some(definition1) = definition1 {
        let contains = slot(context, definition1, known(|symbols| symbols.contains))?;
        if element(context, contains, class2)?.is_some() {
            return Ok(Some(true));
        }
    }
    let Some(definition2) = cached_class_named(context, class2)? else {
        return Ok(None);
    };
    let relation = possible_extends(context, class1, class2, definition1, Some(definition2))?;
    Ok(relation.map(|relation| !matches!(relation, Relation::No)))
}

/// `extends(definition, class2)` for a class definition.
fn class_extends<'s>(
    context: &mut Cx<'s>,
    definition: Local<'s>,
    class2: &[u8],
) -> R<Option<bool>> {
    let name = slot(context, definition, known(|symbols| symbols.class_name))?;
    let Some(name) = crate::methods::strings(context, name)? else {
        return Ok(None);
    };
    name_extends(context, name, Some(definition), class2)
}

/// `isClassUnion(definition)`: whether the class of the definition extends
/// `ClassUnionRepresentation`.
fn is_class_union<'s>(context: &mut Cx<'s>, definition: Local<'s>) -> R<Option<bool>> {
    let Some(class) = class_attribute(context, definition)? else {
        return Ok(None);
    };
    if class.len() != 1 {
        return Ok(None);
    }
    let Some(class_definition) = cached_class(context, class.value())? else {
        return Ok(None);
    };
    name_extends(
        context,
        class,
        Some(class_definition),
        b"ClassUnionRepresentation",
    )
}

/// Whether the definition's class is `classRepresentation` itself, which `is()` and
/// `possibleExtends()` take as never being a class union.
fn is_plain_representation<'s>(context: &mut Cx<'s>, definition: Local<'s>) -> R<bool> {
    Ok(class_attribute(context, definition)?
        .is_some_and(|class| class.len() == 1 && first(context, class) == b"classRepresentation"))
}

/// Whether an `SClassExtension` is simple: no test or coercion of its own.
fn simple<'s>(context: &mut Cx<'s>, extension: Local<'s>) -> R<bool> {
    let flag = slot(context, extension, known(|symbols| symbols.simple))?;
    Ok(is_true(context, flag))
}

/// Whether `value` is an unforced promise of `lazyLoadDBfetch()`, the binding a lazy-loaded
/// namespace or its imports hold until first use.
fn lazy_load_promise(context: &mut Cx<'_>, value: Local<'_>) -> R<bool> {
    let Some(promise) = value.downcast::<Promise>() else {
        return Ok(false);
    };
    let fetch = handles::install_bytes(context, b"lazyLoadDBfetch")?;
    let fields = promise.read(context);
    Ok(handles::is_unbound(fields.result())
        && fields
            .code()
            .downcast::<Language>()
            .is_some_and(|code| code.head().is(fetch)))
}

// Definition helpers.

/// The value of the argument `name` in `frame`, forced as the R body forces it at this point,
/// which runs whatever code the promise holds. `None` when the argument is missing.
fn forced_arg<'s>(
    context: &mut Cx<'s>,
    frame: Local<'s, Environment>,
    name: &str,
) -> R<Option<Local<'s>>> {
    let symbol = handles::install_bytes(context, name.as_bytes())?;
    let Some(binding) = handles::frame_binding(context, frame, symbol) else {
        return Ok(None);
    };
    let content = binding.content();
    if binding.is_active()
        || handles::is_unbound(content)
        || content.is(handles::missing_argument())
    {
        return Ok(None);
    }
    let content = context.root(content);
    if let Some(promise) = content.downcast::<Promise>()
        && let Some(place) = default_where(context, frame, promise)?
    {
        handles::forcing(context, promise)?;
        return eval::settle(context, promise, place).map(Some);
    }
    handles::force(context, content).map(Some)
}

/// The value of `promise` when it is the unforced default `where = topenv(parent.frame())` of
/// the methods function running in `frame`, worked out directly: `topenv()` of the frame that
/// called that function, stopping at the `topLevelEnvironment` option. Both functions only read
/// the call stack, so the result is the one evaluating the promise gives.
fn default_where<'s>(
    context: &mut Cx<'s>,
    frame: Local<'s, Environment>,
    promise: Local<'s, Promise>,
) -> R<Option<Local<'s>>> {
    let Some(namespace) = handles::methods_namespace(context) else {
        return Ok(None);
    };
    let fields = promise.read(context);
    if !handles::is_unbound(fields.result())
        || !fields.environment().is(frame)
        || !frame
            .read(context)
            .enclosure()
            .is_some_and(|enclosure| enclosure.is(namespace))
    {
        return Ok(None);
    }
    let code = context.root(fields.code());
    let Some([(tag, inner)]) = call_args::<1>(context, code, "topenv")? else {
        return Ok(None);
    };
    let parent_frame = symbol_named(context, b"parent.frame")?;
    let plain_call = inner.downcast::<Language>().is_some_and(|inner| {
        let inner = inner.read(context);
        inner.head().is(parent_frame) && inner.rest().r_type() == SexpType::Nil
    });
    if tag.r_type() != SexpType::Nil || !plain_call {
        return Ok(None);
    }
    for name in [&b"topenv"[..], b"parent.frame"] {
        let symbol = symbol_named(context, name)?;
        if handles::frame_binding(context, frame, symbol).is_some()
            || handles::frame_binding(context, namespace, symbol).is_some()
        {
            return Ok(None);
        }
    }
    let Some(position) = interp()
        .frames
        .iter()
        .rposition(|record| record.owns(frame.raw()))
    else {
        return Ok(None);
    };
    let caller =
        handles::frame_sys_parent(context, position, eval::Reify::Site(eval::Site::S4Dispatch))?;
    let Some(caller) = caller.downcast::<Environment>() else {
        return Ok(None);
    };
    let target = handles::option(context, "topLevelEnvironment");
    Ok(Some(
        crate::envir::top_environment(context, caller, target)?
            .map_or_else(handles::null, Local::value),
    ))
}

/// A single, non-empty string without attributes.
fn is_plain_name(context: &Cx<'_>, value: Local<'_>) -> bool {
    value.standard::<Str>().is_some_and(|strings| {
        strings.len() == 1
            && value.attributes(context).r_type() == SexpType::Nil
            && plain_text(strings.get(context, 0))
    })
}

/// Whether `text` is neither `NA` nor empty.
fn plain_text(text: Gc<'_, Chars>) -> bool {
    !handles::is_na(text) && !text.bytes().is_empty()
}

/// The value bound to `name` in the methods namespace. Its bindings are lazy-load promises, and
/// forcing one only reads the saved value, as the R code reading the variable would.
fn methods_value<'s>(context: &mut Cx<'s>, name: &str) -> R<Option<Local<'s>>> {
    let Some(namespace) = handles::methods_namespace(context) else {
        return Ok(None);
    };
    let symbol = handles::install_bytes(context, name.as_bytes())?;
    if handles::frame_binding(context, namespace, symbol).is_some_and(|binding| binding.is_active())
    {
        return Ok(None);
    }
    crate::methods::frame_forced(context, namespace, symbol)
}

/// `inBasicFuns(name)`: whether the methods package keeps an implicit generic for the base
/// function `name`, which `setGeneric()` treats specially.
fn in_basic_funs(context: &mut Cx<'_>, name: &[u8]) -> R<bool> {
    let Some(functions) = methods_value(context, ".BasicFunsList")? else {
        return Ok(true);
    };
    Ok(match element(context, functions, name)? {
        None => false,
        Some(value) => !is_false(context, value),
    })
}

/// Whether `.BasicFunsList` has an entry for `name` at all, a generic or `FALSE` for a function
/// whose methods are prohibited, which `genericForBasic()` reads.
fn in_basic_funs_entry(context: &mut Cx<'_>, name: &[u8]) -> R<bool> {
    let Some(functions) = methods_value(context, ".BasicFunsList")? else {
        return Ok(true);
    };
    Ok(element(context, functions, name)?.is_some())
}

/// `getFunction(name, mustFind = FALSE, where = env)`: the first function bound to `symbol` from
/// `env` outward, up to the base namespace for a namespace and up to the base environment
/// otherwise. Bindings are forced as `get0()` forces them.
fn visible_function<'s>(
    context: &mut Cx<'s>,
    symbol: Local<'s, Symbol>,
    env: Local<'s, Environment>,
) -> R<Option<Local<'s>>> {
    let last = if crate::envir::is_namespace_environment(context, env.read(context).value()) {
        handles::base_namespace()
    } else {
        handles::base_environment()
    };
    let mut frame = env;
    loop {
        if let Some(value) = crate::methods::frame_forced(context, frame, symbol)?
            && crate::methods::is_function(value)
        {
            return Ok(Some(value));
        }
        if frame.is(last) || frame.is(handles::empty_environment()) {
            return Ok(None);
        }
        let Some(enclosure) = frame.read(context).enclosure() else {
            return Ok(None);
        };
        frame = context.root(enclosure);
    }
}

/// `.getFromStandardPackages(name)` finding nothing: `Some(false)` when no standard package
/// namespace defines a function `name`, `None` when the namespaces are not loaded yet, which the
/// R code does first.
fn standard_packages_define<'s>(
    context: &mut Cx<'s>,
    symbol: Local<'s, Symbol>,
) -> R<Option<bool>> {
    let Some(namespaces) = methods_value(context, ".standardPackageNamespaces")?
        .and_then(|namespaces| namespaces.downcast::<Environment>())
    else {
        return Ok(None);
    };
    let names = handles::bound_symbols(context, namespaces, true);
    if names.is_empty() {
        return Ok(None);
    }
    for name in names {
        let Some(namespace) = crate::methods::frame_forced(context, namespaces, name)?
            .and_then(|namespace| namespace.downcast::<Environment>())
        else {
            return Ok(None);
        };
        if crate::methods::frame_forced(context, namespace, symbol)?
            .is_some_and(crate::methods::is_function)
        {
            return Ok(Some(true));
        }
    }
    Ok(Some(false))
}

/// Whether `body` is exactly the call `standardGeneric("name")`.
fn is_standard_generic_call<'s>(context: &mut Cx<'s>, body: Local<'s>, name: &[u8]) -> R<bool> {
    let Some([(tag, argument)]) = call_args::<1>(context, body, "standardGeneric")? else {
        return Ok(false);
    };
    Ok(tag.r_type() == SexpType::Nil
        && is_plain_name(context, argument)
        && argument
            .standard::<Str>()
            .is_some_and(|argument| first(context, argument) == name))
}

/// `getPackageName(env)` where the answer needs no search: the environment's `.packageName`, or
/// `.GlobalEnv` for the global environment.
fn package_name<'s>(
    context: &mut Cx<'s>,
    env: Local<'s, Environment>,
) -> R<Option<Local<'s, Str>>> {
    let package_symbol = known(|symbols| symbols.dot_package_name);
    if env.is(handles::global_environment()) {
        if handles::frame_binding(context, env, package_symbol).is_some() {
            return Ok(None);
        }
        return string(context, b".GlobalEnv").map(Some);
    }
    let Some(name) = quiet_value(context, package_symbol, env)? else {
        return Ok(None);
    };
    match name.standard::<Str>() {
        Some(strings)
            if strings.len() == 1
                && name.attributes(context).r_type() == SexpType::Nil
                && !handles::is_na(strings.get(context, 0)) =>
        {
            Ok(Some(strings))
        }
        _ => Ok(None),
    }
}

/// `classMetaName(name)`: the symbol `.__C__name`.
fn class_meta_symbol<'s>(context: &mut Cx<'s>, name: &[u8]) -> R<Local<'s, Symbol>> {
    let mut text = Name::from_slice(b".__C__");
    text.extend_from_slice(name);
    symbol_named(context, &text)
}

/// `.TableMetaName(name, package)`: the symbol `.__T__name:package`.
fn table_meta_symbol<'s>(
    context: &mut Cx<'s>,
    name: &[u8],
    package: &[u8],
) -> R<Local<'s, Symbol>> {
    let mut text = Name::from_slice(b".__T__");
    text.extend_from_slice(name);
    text.push(b':');
    text.extend_from_slice(package);
    symbol_named(context, &text)
}

/// Whether `assign(symbol, value, env)` succeeds without calling an active binding.
fn assignable(context: &Cx<'_>, env: Local<'_, Environment>, symbol: impl Pointer<Symbol>) -> bool {
    match handles::frame_binding(context, env, symbol) {
        Some(binding) => !binding.is_locked() && !binding.is_active(),
        None => !env.read(context).has_flag(gp::FRAME_LOCKED),
    }
}

/// Whether `symbol` is bound in `env` or an environment it encloses.
fn bound_from(context: &Cx<'_>, symbol: impl Pointer<Symbol>, env: Local<'_, Environment>) -> bool {
    let symbol = handles::permanent(symbol);
    let mut scope = Some(env.read(context));
    while let Some(frame) = scope.filter(|frame| !frame.is(handles::empty_environment())) {
        if handles::frame_binding(context, frame, symbol).is_some() {
            return true;
        }
        scope = frame.enclosure();
    }
    false
}

/// The names of a formals pairlist, as symbols.
fn formal_names<'s>(context: &Cx<'s>, formals: Local<'s>) -> Vec<Local<'s, Symbol>> {
    let mut names = Vec::new();
    let mut cell = formals.read(context);
    while let Some(pair) = cell.downcast::<Pairlist>() {
        if let Some(name) = pair.tag().downcast::<Symbol>() {
            names.push(handles::interned_symbol(name));
        }
        cell = pair.rest();
    }
    names
}

/// Whether a method's formals have the generic's names and give no argument a default the
/// generic's lacks, so `matchDefaults()` leaves the method as it is.
fn same_formals(context: &Cx<'_>, method: Local<'_>, generic: Local<'_>) -> bool {
    let missing = handles::missing_argument();
    let (mut method, mut generic) = (method.read(context), generic.read(context));
    while let (Some(method_cell), Some(generic_cell)) = (
        method.downcast::<Pairlist>(),
        generic.downcast::<Pairlist>(),
    ) {
        if !method_cell.tag().is(generic_cell.tag())
            || (method_cell.head().is(missing) && !generic_cell.head().is(missing))
        {
            return false;
        }
        method = method_cell.rest();
        generic = generic_cell.rest();
    }
    method.r_type() == SexpType::Nil && generic.r_type() == SexpType::Nil
}

/// `new.env(TRUE, parent)`, whose hash table size decides the order its names list in.
fn hashed_env<'s>(
    context: &mut Cx<'s>,
    parent: Local<'_, Environment>,
) -> R<Local<'s, Environment>> {
    let env = handles::new_environment(context, parent)?;
    handles::set_frame_hashed(context, env, 29);
    Ok(env)
}

/// The symbol a `NULL` slot holds.
fn s4_null<'s>(context: &mut Cx<'s>) -> R<Local<'s, Symbol>> {
    symbol_named(context, b"\x01NULL\x01")
}

/// A class attribute for a class of the methods package.
fn methods_class<'s>(context: &mut Cx<'s>, class: &str) -> R<Local<'s>> {
    let package = handles::text_vector(context, &["methods"])?;
    let value = handles::text_vector(context, &[class])?;
    let mut value = handles::unshared(context, value.value())?;
    handles::set_attribute(
        context,
        &mut value,
        handles::symbol(|symbols| symbols.package),
        package.value(),
    )?;
    Ok(value.finish())
}

/// Appends the attributes of `from` that `to` lacks, after its own: setting the data part of an
/// S4 function keeps the function's attributes, such as its `srcref`, after the slots.
fn append_attributes<'s>(context: &mut Cx<'s>, from: Local<'s>, to: &mut Owned<'s>) -> R<()> {
    let mut cell = context.root(from.attributes(context));
    while let Some(pair) = cell.downcast::<Pairlist>() {
        let fields = pair.read(context);
        let next = context.root(fields.rest());
        if let Some(tag) = fields.tag().downcast::<Symbol>().map(handles::permanent)
            && !has_attribute(context, to.get(), tag)
        {
            let value = context.root(fields.head());
            handles::set_attribute(context, to, tag, value)?;
        }
        cell = next;
    }
    Ok(())
}

/// Whether `generic` is a plain `standardGeneric`, or with `nonstandard` also a
/// `nonstandardGenericFunction`, whose methods dispatch through its own tables: not a group
/// generic or a member of a group.
fn is_standard_generic<'s>(context: &mut Cx<'s>, generic: Local<'s>, nonstandard: bool) -> R<bool> {
    if generic.r_type() != SexpType::Closure || !handles::is_s4(generic) {
        return Ok(false);
    }
    let Some(class) = class_attribute(context, generic)? else {
        return Ok(false);
    };
    if class.len() != 1 {
        return Ok(false);
    }
    match first(context, class) {
        b"standardGeneric" => {}
        b"nonstandardGenericFunction" if nonstandard => {}
        _ => return Ok(false),
    }
    let group = handles::get_attribute(context, generic, handles::symbol(|symbols| symbols.group));
    if !group
        .standard::<List>()
        .is_some_and(|group| group.is_empty())
    {
        return Ok(false);
    }
    for name in [&b"generic"[..], b"package"] {
        let symbol = handles::install_bytes(context, name)?;
        let value = handles::get_attribute(context, generic, symbol);
        if !value
            .standard::<Str>()
            .is_some_and(|value| value.len() == 1)
        {
            return Ok(false);
        }
    }
    Ok(handles::get_attribute(
        context,
        generic,
        handles::symbol(|symbols| symbols.signature),
    )
    .r_type()
        == SexpType::String)
}

/// Whether the default method of `generic` is an R function, not a primitive or the
/// `.Internal` function of an internal generic, which dispatch from C code.
fn has_closure_default<'s>(context: &mut Cx<'s>, generic: Local<'s>) -> R<bool> {
    let default = context.root(handles::get_attribute(
        context,
        generic,
        handles::symbol(|symbols| symbols.default),
    ));
    Ok(
        !matches!(default.r_type(), SexpType::Builtin | SexpType::Special)
            && !handles::inherits(context, default, "internalDispatchMethod"),
    )
}

/// The text of a slot that holds a single string, copied.
fn slot_text(context: &mut Cx<'_>, object: Local<'_>, name: &str) -> R<Name> {
    let symbol = handles::install_bytes(context, name.as_bytes())?;
    let value = handles::get_attribute(context, object, symbol);
    Ok(value
        .standard::<Str>()
        .filter(|value| !value.is_empty())
        .map(|value| Name::from_slice(value.get(0).bytes()))
        .unwrap_or_default())
}

/// `.sigLabel(signature)`: the class names joined by `#`, as a symbol.
fn signature_label<'s>(context: &mut Cx<'s>, signature: Local<'s, Str>) -> R<Local<'s, Symbol>> {
    let mut text = Name::new();
    for (index, class) in signature.iter(context).enumerate() {
        if index > 0 {
            text.push(b'#');
        }
        text.extend_from_slice(class.bytes());
    }
    symbol_named(context, &text)
}

/// `.noMlists()`: methods lists are off. R 4.6 removed them, and with them the flag that turned
/// them off, so a methods package without the flag has none.
fn no_methods_lists(context: &mut Cx<'_>) -> R<bool> {
    Ok(match methods_value(context, ".noMlistsFlag")? {
        None => true,
        Some(value) => is_true(context, value),
    })
}

/// `cacheOnAssign(env)`: the environment's `.cacheOnAssign` is unset or `TRUE`.
fn cache_on_assign<'s>(context: &mut Cx<'s>, env: Local<'s, Environment>) -> R<bool> {
    let symbol = symbol_named(context, b".cacheOnAssign")?;
    if handles::frame_binding(context, env, symbol).is_none() {
        return Ok(true);
    }
    Ok(match quiet_value(context, symbol, env)? {
        None => false,
        Some(value) => value.r_type() == SexpType::Nil || is_true(context, value),
    })
}

/// `.duplicateClassesExist()`: whether two packages define a class of the same name, which makes
/// the methods tables key methods by package too. Unknown counts as yes.
fn duplicate_classes(context: &mut Cx<'_>) -> R<bool> {
    let Some(table) =
        methods_value(context, ".classTable")?.and_then(|table| table.downcast::<Environment>())
    else {
        return Ok(true);
    };
    let symbol = symbol_named(context, b"#HAS_DUPLICATE_CLASS_NAMES")?;
    Ok(match quiet_value(context, symbol, table)? {
        None => true,
        Some(value) => !is_false(context, value),
    })
}
