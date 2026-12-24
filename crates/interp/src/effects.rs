//! The effect-free fact: whether calling a closure can change a binding outside its own frame
//! or read its frame through anything but its own code.
//!
//! A closure is effect-free when its defaults and body assign only to its own locals and call
//! only itself, base builtins from [`EFFECT_FREE_BUILTINS`] and other effect-free closures. Such
//! a call can still signal a condition, and a builtin it calls can still run R code: an S3 or
//! S4 method when it dispatches on an object, or an active binding when it reads an
//! environment. So the fact alone never lets a call bind a formal to a value read when the
//! call starts: each formal's [`order_words`] say which arguments must be plain values for no
//! R code to run before its first read ([`demoted`]). The fact has two halves:
//!
//! - The syntactic half is stored with the closure's compiled body (the `SUMMARY` constant, see
//!   [`summarize`]): `NULL` when the body assigns outside its frame or calls something that is
//!   not a symbol, otherwise the cache slot the resolved half lives in, each formal's order
//!   words, and the symbols the body calls.
//! - The resolved half says what those symbols name from the closure's enclosure. Code objects
//!   are shared by every closure a `function` expression creates, so it is kept per enclosure in
//!   one of the code's inline caches, with the binding epoch it was proven at and the lookup
//!   stamp of every symbol it depends on, its callees' included (see [`effect_free`]).
//!
//! Tier 0 reads the fact to bind plain values instead of promises (promise elision), and the
//! optimizing tier reads it, with the bindings it depends on, to call a closure directly.

use {
    crate::{
        bytecode::{self, CacheSlot, SUMMARY},
        eval,
        handles::{self, Cx, Environment, Gc, Language, Promise, Symbol},
        interp,
        unwind::R,
        values::{self, nil, symbol_name, unbound},
    },
    heap::object::{Sexp, SexpType, gp},
    rustc_hash::FxHashSet,
    smallvec::SmallVec,
    std::sync::atomic::{AtomicBool, Ordering},
};

/// A function lookup that compiled code, or the effect-free fact, assumes still resolves as it
/// did when it was made.
#[derive(Clone, Debug)]
pub struct Speculation {
    pub symbol: Sexp,
    /// The environment the lookup starts from, which differs from the compiled body's enclosure
    /// for a function an inlined closure looks up from its own environment.
    pub env: Sexp,
    /// The binding cell the lookup found.
    pub cell: Sexp,
    pub function: Sexp,
}

/// Base builtins that assign nothing and run R code only by dispatching on an object or by
/// reading an active binding of an environment they are given, which the order of evaluation
/// ([`order_words`]) accounts for.
pub const EFFECT_FREE_BUILTINS: &[&str] = &[
    "{",
    "(",
    "if",
    "for",
    "while",
    "repeat",
    "break",
    "next",
    "return",
    "invisible",
    "+",
    "-",
    "*",
    "/",
    "^",
    "%%",
    "%/%",
    "==",
    "!=",
    "<",
    ">",
    "<=",
    ">=",
    "!",
    "&",
    "|",
    "&&",
    "||",
    "sqrt",
    "exp",
    "log",
    "abs",
    "floor",
    "ceiling",
    "trunc",
    "round",
    "signif",
    "sin",
    "cos",
    "tan",
    "log2",
    "log10",
    "log1p",
    "expm1",
    "length",
    "[",
    "[[",
    "c",
    "is.na",
    "is.null",
    "sum",
    "prod",
    "max",
    "min",
    "cumsum",
    "cumprod",
    "seq_len",
    "seq_along",
    ":",
    "vector",
    "numeric",
    "integer",
    "double",
    "logical",
    "character",
    "rep",
    "rep.int",
    "rep_len",
    "nchar",
    "any",
    "all",
    "which",
    "rev",
    "as.integer",
    "as.numeric",
    "as.double",
    "as.logical",
    "is.numeric",
    "is.character",
    "is.logical",
    "identical",
    "range",
    "pmin",
    "pmax",
    "$",
    "list",
    "switch",
];

/// The deepest chain of effect-free closures calling each other that the resolved half follows.
const MAX_DEPTH: usize = 8;

/// The syntactic half of the fact for a closure with `formals` and `body`, whose frame binds
/// exactly `locals` (`None` when the body reflects on its frame), stored in the cache slot
/// `slot`: `NULL` when no resolution of the names it calls can make it effect-free. Its first
/// element holds the slot and then each formal's [`Order`] words.
pub(crate) unsafe fn summarize(
    formals: Sexp,
    body: Sexp,
    locals: Option<&FxHashSet<Sexp>>,
    slot: u32,
) -> R<Sexp> {
    let Some(locals) = locals else {
        return Ok(nil());
    };
    if !SUMMARIES.load(Ordering::Relaxed) {
        return Ok(nil());
    }
    let mut calls: SmallVec<[Sexp; 16]> = SmallVec::new();
    let defaults = values::pairlist_items(formals);
    let syntactic = defaults
        .iter()
        .all(|&(_, default)| collect_calls(default, locals, &mut calls))
        && collect_calls(body, locals, &mut calls);
    if !syntactic {
        return Ok(nil());
    }
    let formals: SmallVec<[(Sexp, Gc<'_>); 8]> = defaults
        .iter()
        .map(|&(name, default)| (name, Gc::adopt(default)))
        .collect();
    let order = order(&formals, Gc::adopt(body));
    let summary = values::alloc(SexpType::List, 1 + calls.len())?;
    crate::heap().root(summary);
    let words = values::alloc(SexpType::Integer, 3 + order.len())?;
    values::set_elt(summary, 0, words);
    let ints = values::ints_mut(words);
    ints[0] = slot as i32;
    let (mut blocked, mut reads) = (0u32, 0u32);
    for (index, triple) in order.chunks(3).enumerate() {
        if triple.iter().any(|word| word & BLOCKED != 0) {
            blocked |= if index < ORDERED_FORMALS {
                1 << index
            } else {
                BLOCKED
            };
        }
        reads |= triple.iter().fold(0, |union, word| union | word) & (FORMALS as u32 | WARNED);
    }
    ints[1] = blocked as i32;
    ints[2] = reads as i32;
    for (index, word) in order.iter().enumerate() {
        ints[3 + index] = *word as i32;
    }
    for (index, symbol) in calls.iter().enumerate() {
        values::set_elt(summary, 1 + index, *symbol);
    }
    Ok(summary)
}

/// Whether bodies compiled from now on get summaries. Without one no closure is effect-free and
/// every call binds its arguments to promises, which `testing::check_eager_binding_agreement`
/// compares with eager binding.
static SUMMARIES: AtomicBool = AtomicBool::new(true);

/// Turns [`SUMMARIES`] on or off, for the eager binding agreement check.
pub fn set_summaries(enabled: bool) {
    SUMMARIES.store(enabled, Ordering::Relaxed);
}

/// The bit of a formal's [`Order`] words saying that R code can run before its first read
/// whatever the call's arguments are.
pub const BLOCKED: u32 = 1 << 31;

/// The bit of a formal's third [`Order`] word saying that a warning can be signalled before its
/// first read. A calling handler then runs R code, and the callee goes on after it. It goes on
/// after no error, so the values of its arguments cannot tell whether one came first.
pub const WARNED: u32 = 1 << 30;

/// How many formals [`Order`] tells apart, one bit each; a later formal counts as blocked.
pub const ORDERED_FORMALS: usize = 30;

/// The formals a call of an effect-free closure must not bind to values read when the call
/// starts, given the closure's [`order_words`] `order`, the formals bound to such values
/// (`eager`), those whose argument is a promise or missing (`lazy`), those whose value is an
/// object or an environment, on which a builtin dispatches or reads an active binding
/// (`objects`), and those whose value is not an atomic vector, whose elements can be objects
/// (`lists`). A formal it names is bound to a promise instead, which makes it lazy for the
/// others in turn. While a calling handler is established, `lists` includes [`WARNED`].
pub fn demoted(order: &[i32], eager: u32, lazy: u32, objects: u32, lists: u32) -> u32 {
    let [blocked, reads, order @ ..] = order else {
        return eager;
    };
    let (blocked, reads) = (*blocked as u32, *reads as u32);
    // No formal's first read follows one that is lazy, an object, a list or blocked, so
    // demoting the blocked ones changes nobody else's answer.
    if (lazy | objects | lists | blocked) & reads == 0 {
        let demoted = eager & blocked;
        if syntax::testing::invariants_enabled() {
            assert_eq!(
                demoted,
                demoted_in_order(order, eager, lazy, objects, lists),
                "the order check's shortcut disagrees with its fixpoint"
            );
        }
        return demoted;
    }
    demoted_in_order(order, eager, lazy, objects, lists)
}

/// [`demoted`] from the formals' words alone, to a fixpoint.
fn demoted_in_order(order: &[i32], eager: u32, lazy: u32, objects: u32, lists: u32) -> u32 {
    let mut lazy = lazy;
    let mut objects = objects | lazy | BLOCKED;
    let mut lists = lists | objects;
    let mut demoted = 0;
    loop {
        let before = demoted;
        let mut pending = eager & !demoted;
        while pending != 0 {
            let index = pending.trailing_zeros() as usize;
            let bit = pending.isolate_lowest_one();
            pending &= pending - 1;
            let safe = match order.get(3 * index..3 * index + 3) {
                Some(&[forced, plain, atomic]) => {
                    forced as u32 & lazy == 0
                        && plain as u32 & objects == 0
                        && atomic as u32 & lists == 0
                }
                _ => false,
            };
            if !safe {
                demoted |= bit;
                lazy |= bit;
                objects |= bit;
                lists |= bit;
            }
        }
        if demoted == before {
            return demoted;
        }
    }
}

/// The [`Order`] of the effect-free closure `function`'s formals: the formals [`BLOCKED`] for
/// any arguments (with [`BLOCKED`] itself for one past [`ORDERED_FORMALS`]), the formals any
/// formal's words name, then three words per formal: the formals read before its first read,
/// those that must be plain, and those that must also be atomic for no R code to run before it.
///
/// # Safety
///
/// `function` is a closure whose compiled body has a summary.
pub unsafe fn order_words(function: Sexp) -> &'static [i32] {
    let summary = function.cdr().cdr().element(SUMMARY);
    &values::ints(summary.element(0))[1..]
}

/// Whether a call of the effect-free closure `function` may bind every formal to a value read
/// when the call starts, whatever the arguments are: no formal's first read can follow R code
/// or another formal's. `order` is the closure's [`order_words`].
pub fn settles_alone(order: &[i32]) -> bool {
    let allowed = if calling_handler_established() {
        0
    } else {
        WARNED
    };
    matches!(order, [0, reads, ..] if *reads as u32 & !allowed == 0)
}

/// Where each formal's first read falls in the order the body is evaluated, as three words per
/// formal. Binding a formal to the value its argument has when the call starts, instead of a
/// promise, is invisible only when nothing between the start and that read runs R code, which
/// could change what the argument reads (an S3 method or an active binding assigning in the
/// caller, say). The first word holds the formals read before it, whose forcing runs R code
/// when they are promises. The second holds the formals a builtin dispatches on before it,
/// which runs R code when they are objects (or reads an active binding of an environment), and
/// [`BLOCKED`] when R code can run regardless: a closure call, a free variable, which can be an
/// active binding, or a builtin on a value the walk cannot follow. The third holds the formals
/// that must also be atomic vectors, because a builtin dispatches on an element of them.
///
/// The third word also holds [`WARNED`] when a builtin that can warn runs before the read.
///
/// A builtin evaluates its first argument, may dispatch on it, evaluates the rest and may
/// dispatch on any of them, which covers both the builtins that evaluate every argument before
/// dispatching (`+`, `c`) and those that dispatch on their first before evaluating the rest
/// (`[`). A loop's body is walked until what flows around it stops changing, and a formal's
/// default where its first read forces it.
///
/// The walk fails closed: a [`Value`] is plain or atomic only by proof, from a literal, a
/// formal the call checks, or a builtin whose result is plain or atomic whenever its arguments
/// are, and anything else it meets is unknown.
fn order(formals: &[(Sexp, Gc<'_>)], body: Gc<'_>) -> SmallVec<[u32; 24]> {
    let mut words: SmallVec<[u32; 24]> = SmallVec::from_elem(0, 3 * formals.len());
    let dots = values::symbols().dots;
    let mut walk = Order {
        formals,
        words: &mut words,
        budget: ORDER_BUDGET,
        forcing: 0,
        loops: SmallVec::new(),
    };
    let mut flow = Flow {
        forced: 0,
        plain: 0,
        read: 0,
        assigned: 0,
        // `...` stays out, so reading it, which forces its promises, reads an unknown value.
        values: formals
            .iter()
            .take(ORDERED_FORMALS)
            .enumerate()
            .filter(|&(_, &(name, _))| name != dots)
            .map(|(index, &(name, default))| {
                let bit = 1 << index;
                let formal = Value {
                    plain: bit,
                    atomic: bit | bit << 32,
                };
                // A literal default goes into the slot as it is, unchecked by the call.
                let value = match default.r_type() {
                    SexpType::Symbol | SexpType::Language => formal,
                    _ => join(formal, constant(default)),
                };
                (name, value)
            })
            .collect(),
    };
    walk_expression(&mut walk, &mut flow, body);
    let exhausted = walk.budget == 0;
    for (index, triple) in words.chunks_mut(3).enumerate() {
        // The elements of `...` are forced one at a time (`late(..2, ..1)`), so forcing one
        // can change what a later one reads, and no read of `...` itself marks when.
        if exhausted || index >= ORDERED_FORMALS || formals[index].0 == dots {
            triple[1] |= BLOCKED;
        }
    }
    words
}

/// How many expressions [`order`] visits before it gives up and blocks every formal: loops
/// nested deeply enough to walk their bodies many times.
const ORDER_BUDGET: u32 = 20_000;

/// The walk [`order`] makes.
struct Order<'w> {
    /// Each formal's name and default.
    formals: &'w [(Sexp, Gc<'w>)],
    words: &'w mut SmallVec<[u32; 24]>,
    budget: u32,
    /// The formals whose defaults are being walked, a read of which is a promise under
    /// evaluation.
    forcing: u32,
    /// The loops around the walk, innermost last.
    loops: SmallVec<[Jumps; 2]>,
}

/// What holds at the `break`s and `next`s of a loop [`walk_loop`] walks, over every path that
/// reaches one: a `break` leaves the loop and a `next` goes on at its head.
#[derive(Default)]
struct Jumps {
    breaks: Option<Flow>,
    nexts: Option<Flow>,
}

/// What [`order`] knows at a point of the body, over every path that reaches it.
#[derive(Clone, PartialEq)]
struct Flow {
    /// Formals read on some path so far: forcing their promises can have run R code.
    forced: u32,
    /// Formals a builtin dispatched on on some path so far, halved as [`Value::plain`] is, and
    /// [`OPAQUE`] when R code can have run regardless. The upper half holds [`WARNED`] when a
    /// warning can have been signalled.
    plain: u64,
    /// Formals read on every path so far.
    read: u32,
    /// Formals assigned on every path so far, whose reads read the new value.
    assigned: u32,
    /// The value of each variable assigned so far, and of each formal but `...`.
    values: SmallVec<[(Sexp, Value); 8]>,
}

/// What a value is proven to be, as the formals the proof needs. In each word the lower half
/// names formals that must be plain and the upper half formals that must be atomic vectors;
/// [`OPAQUE`] means no arguments make the proof hold, and [`MAYBE_FREE`], in a variable's
/// value, that some path has not assigned it, so a read can find a variable outside the frame.
#[derive(Clone, Copy, PartialEq)]
struct Value {
    /// What makes the value plain: neither an object nor an environment, so a builtin given it
    /// runs no R code.
    plain: u64,
    /// What makes the value a plain atomic vector or `NULL`, whose elements are plain. It
    /// includes [`Value::plain`].
    atomic: u64,
}

const UNKNOWN: Value = Value {
    plain: OPAQUE,
    atomic: OPAQUE,
};

const PLAIN_ATOMIC: Value = Value {
    plain: 0,
    atomic: 0,
};

const PLAIN_LIST: Value = Value {
    plain: 0,
    atomic: OPAQUE,
};

/// See [`Value`].
const MAYBE_FREE: u64 = 1 << 30;

/// [`BLOCKED`] as a value [`order`] tracks.
const OPAQUE: u64 = BLOCKED as u64;

/// [`WARNED`] in the upper half of [`Flow::plain`], which goes into a formal's third word.
const HEARD: u64 = (WARNED as u64) << 32;

/// The formals' bits of a value's lower half.
const FORMALS: u64 = (1 << ORDERED_FORMALS) - 1;

fn join(left: Value, right: Value) -> Value {
    Value {
        plain: left.plain | right.plain,
        atomic: left.atomic | right.atomic,
    }
}

/// What an element of `vector` is: an element of a plain atomic vector is plain and atomic,
/// but an element of a list can be anything.
fn element_of(vector: Value) -> Value {
    if vector.atomic & (OPAQUE | MAYBE_FREE) != 0 {
        return UNKNOWN;
    }
    Value {
        plain: vector.atomic,
        atomic: vector.atomic,
    }
}

/// What a constant in the code is: R code puts any value there (`bquote`, `body<-`).
fn constant(value: Gc<'_>) -> Value {
    if handles::is_object(value) {
        return UNKNOWN;
    }
    match value.r_type() {
        kind if kind.is_atomic() || kind == SexpType::Nil => PLAIN_ATOMIC,
        SexpType::List | SexpType::Expression => PLAIN_LIST,
        _ => UNKNOWN,
    }
}

fn merge(into: &mut Flow, other: &Flow) {
    into.forced |= other.forced;
    into.plain |= other.plain;
    into.read &= other.read;
    into.assigned &= other.assigned;
    let unassigned = Value {
        plain: OPAQUE | MAYBE_FREE,
        atomic: OPAQUE,
    };
    for (symbol, value) in into.values.iter_mut() {
        *value = join(
            *value,
            match other.values.iter().find(|(name, _)| name == symbol) {
                Some(&(_, theirs)) => theirs,
                None => unassigned,
            },
        );
    }
    for &(symbol, value) in &other.values {
        if !into.values.iter().any(|(name, _)| *name == symbol) {
            into.values.push((symbol, join(value, unassigned)));
        }
    }
}

/// Walks the evaluation of `expression`, recording each formal's first read, and returns what
/// its value is.
fn walk_expression(walk: &mut Order<'_>, flow: &mut Flow, expression: Gc<'_>) -> Value {
    if walk.budget == 0 {
        flow.plain |= OPAQUE;
        return UNKNOWN;
    }
    walk.budget -= 1;
    if let Some(call) = expression.downcast::<Language>() {
        return walk_call(walk, flow, call);
    }
    match expression.downcast::<Symbol>() {
        Some(symbol) => read_variable(walk, flow, symbol),
        None => constant(expression),
    }
}

fn read_variable(walk: &mut Order<'_>, flow: &mut Flow, symbol: Gc<'_, Symbol>) -> Value {
    if handles::is_missing_argument(symbol.value()) {
        return PLAIN_ATOMIC;
    }
    let symbol = symbol.raw();
    if let Some(index) = walk
        .formals
        .iter()
        .position(|&(formal, _)| formal == symbol)
    {
        // A default that reads its own formal reads a promise under evaluation, an error.
        if index >= ORDERED_FORMALS || walk.forcing & (1 << index) != 0 {
            flow.plain |= OPAQUE;
            return UNKNOWN;
        }
        let bit = 1 << index;
        if flow.read & bit == 0 && flow.assigned & bit == 0 {
            walk.words[3 * index] |= flow.forced;
            walk.words[3 * index + 1] |= flow.plain as u32;
            walk.words[3 * index + 2] |= (flow.plain >> 32) as u32;
            let default = walk.formals[index].1;
            let code = default.downcast::<Language>().is_some()
                || default
                    .downcast::<Symbol>()
                    .is_some_and(|name| !handles::is_missing_argument(name.value()));
            // The read forces either the caller's argument or, when the call left it out, the
            // default, whose code runs here.
            let missing = code.then(|| {
                let mut missing = flow.clone();
                walk.forcing |= bit;
                walk_expression(walk, &mut missing, default);
                walk.forcing &= !bit;
                missing
            });
            flow.forced |= bit;
            flow.read |= bit;
            if let Some(mut missing) = missing {
                missing.forced |= bit;
                missing.read |= bit;
                merge(flow, &missing);
            }
        }
    }
    match flow.values.iter().find(|(name, _)| *name == symbol) {
        Some(&(_, value)) if value.plain & MAYBE_FREE == 0 => value,
        // A variable the frame has not bound on some path, `...` and `..1` included, reads
        // what can be an active binding or a promise.
        _ => {
            flow.plain |= OPAQUE;
            UNKNOWN
        }
    }
}

fn walk_call<'a>(walk: &mut Order<'_>, flow: &mut Flow, call: Gc<'a, Language>) -> Value {
    let value = walk_evaluation(walk, flow, call);
    if can_warn(call) {
        flow.plain |= HEARD;
    }
    value
}

/// Whether the builtin `call` calls can signal a warning. Every builtin but those that never do,
/// whatever plain arguments they get, counts: `[[` warns only about a partial match, which its
/// `exact` argument asks for.
fn can_warn(call: Gc<'_, Language>) -> bool {
    let Some(head) = call.head().downcast::<Symbol>() else {
        return true;
    };
    match head.name().bytes() {
        b"{" | b"(" | b"invisible" | b"return" | b"if" | b"&&" | b"||" | b"!" | b"for"
        | b"while" | b"repeat" | b"break" | b"next" | b"[" | b"length" | b"c" | b"list"
        | b"is.null" | b"identical" | b"is.character" | b"is.logical" | b"is.numeric"
        | b"seq_along" | b"abs" => false,
        b"[[" => {
            let mut cell = call.rest();
            while let Some((_, tag, rest)) = handles::cell_fields(cell) {
                if !tag.is(handles::null()) {
                    return true;
                }
                cell = rest;
            }
            false
        }
        b"<-" | b"=" => handles::cell_fields(call.rest())
            .is_none_or(|(target, _, _)| target.downcast::<Symbol>().is_none()),
        _ => true,
    }
}

fn walk_evaluation<'a>(walk: &mut Order<'_>, flow: &mut Flow, call: Gc<'a, Language>) -> Value {
    let arguments = call_arguments(call.rest());
    let Some(head) = call.head().downcast::<Symbol>() else {
        flow.plain |= OPAQUE;
        return UNKNOWN;
    };
    let name = head.name().bytes();
    match name {
        b"{" | b"(" | b"invisible" | b"return" => {
            let mut last = PLAIN_ATOMIC;
            for &argument in &arguments {
                last = walk_expression(walk, flow, argument);
            }
            last
        }
        b"if" => {
            if let Some(&condition) = arguments.first() {
                walk_expression(walk, flow, condition);
            }
            let mut otherwise = flow.clone();
            let value = match arguments.get(1) {
                Some(&then) => walk_expression(walk, flow, then),
                None => PLAIN_ATOMIC,
            };
            let alternative = match arguments.get(2) {
                Some(&alternative) => walk_expression(walk, &mut otherwise, alternative),
                None => PLAIN_ATOMIC,
            };
            merge(flow, &otherwise);
            join(value, alternative)
        }
        b"&&" | b"||" => {
            if let Some(&left) = arguments.first() {
                walk_expression(walk, flow, left);
            }
            if let Some(&right) = arguments.get(1) {
                let mut taken = flow.clone();
                walk_expression(walk, &mut taken, right);
                merge(flow, &taken);
            }
            PLAIN_ATOMIC
        }
        b"switch" => {
            let Some((&selector, alternatives)) = arguments.split_first() else {
                return PLAIN_ATOMIC;
            };
            walk_expression(walk, flow, selector);
            let unmatched = flow.clone();
            let mut value = PLAIN_ATOMIC;
            for &alternative in alternatives {
                let mut taken = unmatched.clone();
                value = join(value, walk_expression(walk, &mut taken, alternative));
                merge(flow, &taken);
            }
            value
        }
        b"for" => {
            let [variable, sequence, body] = arguments[..] else {
                flow.plain |= OPAQUE;
                return UNKNOWN;
            };
            let element = element_of(walk_expression(walk, flow, sequence));
            walk_loop(walk, flow, None, |walk, flow| {
                assign_variable(walk, flow, variable.raw(), element);
                walk_expression(walk, flow, body);
            });
            PLAIN_ATOMIC
        }
        b"while" | b"repeat" => {
            let (condition, body) = match name {
                b"while" => match arguments.split_first() {
                    Some((&condition, body)) => (Some(condition), body),
                    None => (None, &arguments[..]),
                },
                _ => (None, &arguments[..]),
            };
            walk_loop(walk, flow, condition, |walk, flow| {
                for &argument in body {
                    walk_expression(walk, flow, argument);
                }
            });
            PLAIN_ATOMIC
        }
        // The path goes on past the jump as if it fell through, which only adds paths.
        b"break" | b"next" => {
            if let Some(jumps) = walk.loops.last_mut() {
                let target = match name {
                    b"break" => &mut jumps.breaks,
                    _ => &mut jumps.nexts,
                };
                match target {
                    Some(target) => merge(target, flow),
                    None => *target = Some(flow.clone()),
                }
            }
            PLAIN_ATOMIC
        }
        b"<-" | b"=" => {
            let [target, value] = arguments[..] else {
                flow.plain |= OPAQUE;
                return UNKNOWN;
            };
            let assigned = walk_expression(walk, flow, value);
            if let Some(target) = target.downcast::<Symbol>() {
                assign_variable(walk, flow, target.raw(), assigned);
                return assigned;
            }
            // `x[i] <- value` reads `x` after the value, dispatches on it, then evaluates the
            // indices (`collect_calls` admits no other target). The result holds the value.
            let target_arguments = match target.downcast::<Language>() {
                Some(target) => call_arguments(target.rest()),
                None => SmallVec::new(),
            };
            let Some((variable, indices)) = target_arguments
                .split_first()
                .and_then(|(variable, indices)| Some((variable.downcast::<Symbol>()?, indices)))
            else {
                flow.plain |= OPAQUE;
                return UNKNOWN;
            };
            let subject = read_variable(walk, flow, variable);
            flow.plain |= subject.plain;
            for &index in indices {
                walk_expression(walk, flow, index);
            }
            assign_variable(walk, flow, variable.raw(), join(subject, assigned));
            assigned
        }
        b"$" => {
            let subject = match arguments.first() {
                Some(&subject) => walk_expression(walk, flow, subject),
                None => UNKNOWN,
            };
            flow.plain |= subject.plain;
            UNKNOWN
        }
        b"[" | b"[[" => {
            let Some((&subject, rest)) = arguments.split_first() else {
                flow.plain |= OPAQUE;
                return UNKNOWN;
            };
            let subject = walk_expression(walk, flow, subject);
            flow.plain |= subject.plain;
            for &argument in rest {
                walk_expression(walk, flow, argument);
            }
            if name == b"[" {
                subject
            } else {
                element_of(subject)
            }
        }
        // Builtins that never dispatch.
        b"list" | b"vector" | b"is.null" | b"identical" | b"is.character" | b"is.logical"
        | b"seq_len" | b"numeric" | b"integer" | b"double" | b"logical" | b"character" | b":"
        | b"rep.int" | b"rep_len" => {
            let mut values = SmallVec::<[Value; 4]>::new();
            for &argument in &arguments {
                values.push(walk_expression(walk, flow, argument));
            }
            match name {
                b"list" | b"vector" => PLAIN_LIST,
                // A factor's interaction, and a factor repeated.
                b":" => {
                    let plain = values.iter().fold(0, |union, value| union | value.plain);
                    Value {
                        plain,
                        atomic: plain,
                    }
                }
                b"rep.int" | b"rep_len" => values.first().copied().unwrap_or(PLAIN_ATOMIC),
                _ => PLAIN_ATOMIC,
            }
        }
        name if EFFECT_FREE_BUILTINS
            .iter()
            .any(|listed| listed.as_bytes() == name) =>
        {
            let mut value = PLAIN_ATOMIC;
            for (index, &argument) in arguments.iter().enumerate() {
                value = join(value, walk_expression(walk, flow, argument));
                if index == 0 {
                    flow.plain |= value.plain;
                }
            }
            flow.plain |= value.plain;
            // With no argument dispatched on, `c` and `rep` give a list when any argument is
            // one, and the other builtins an atomic vector or an error.
            match name {
                b"c" | b"rep" | b"rev" => value,
                _ => Value {
                    plain: value.plain,
                    atomic: value.plain,
                },
            }
        }
        // A closure, which can run R code before it forces any argument.
        _ => {
            flow.plain |= OPAQUE;
            for &argument in &arguments {
                walk_expression(walk, flow, argument);
            }
            UNKNOWN
        }
    }
}

/// The arguments of a call whose arguments are the cells from `cell` on.
fn call_arguments(mut cell: Gc<'_>) -> SmallVec<[Gc<'_>; 4]> {
    let mut arguments = SmallVec::new();
    while let Some((argument, _, next)) = handles::cell_fields(cell) {
        arguments.push(argument);
        cell = next;
    }
    arguments
}

/// Walks a loop that evaluates `condition`, when it has one, and then its `body` any number of
/// times, leaving `flow` at what holds where the loop can exit: at its head (after the
/// condition, for `while`) or at a `break`. The head holds what holds before the loop, after
/// any pass and at any `next`.
fn walk_loop(
    walk: &mut Order<'_>,
    flow: &mut Flow,
    condition: Option<Gc<'_>>,
    mut body: impl FnMut(&mut Order<'_>, &mut Flow),
) {
    walk.loops.push(Jumps::default());
    loop {
        let mut after = flow.clone();
        if let Some(condition) = condition {
            walk_expression(walk, &mut after, condition);
        }
        body(walk, &mut after);
        let mut next = flow.clone();
        merge(&mut next, &after);
        if let Some(nexts) = walk.loops.last().and_then(|jumps| jumps.nexts.clone()) {
            merge(&mut next, &nexts);
        }
        let settled = next == *flow || walk.budget == 0;
        *flow = next;
        if settled {
            break;
        }
    }
    if let Some(condition) = condition {
        walk_expression(walk, flow, condition);
    }
    if let Some(breaks) = walk.loops.pop().and_then(|jumps| jumps.breaks) {
        merge(flow, &breaks);
    }
}

fn assign_variable(walk: &Order<'_>, flow: &mut Flow, variable: Sexp, value: Value) {
    if let Some(index) = walk
        .formals
        .iter()
        .position(|&(formal, _)| formal == variable)
        && index < ORDERED_FORMALS
    {
        flow.assigned |= 1 << index;
    }
    match flow.values.iter_mut().find(|(name, _)| *name == variable) {
        Some((_, current)) => *current = value,
        None => flow.values.push((variable, value)),
    }
}

/// Whether calling the closure `function` is effect-free, from its enclosure as things are
/// bound now. Cheap when nothing it depends on was rebound since the last answer for the same
/// enclosure; a body not compiled yet is never effect-free.
pub unsafe fn effect_free(function: Sexp) -> R<bool> {
    let code = function.cdr();
    if code.kind() != SexpType::Bytecode {
        return Ok(false);
    }
    let summary = code.cdr().element(SUMMARY);
    if summary == nil() {
        return Ok(false);
    }
    let slot = CacheSlot::of(code, values::ints(summary.element(0))[0] as usize);
    let enclosure = function.tag();
    let heap = crate::heap();
    let key = slot.key();
    let proof = slot.value();
    // The home is a walk up the enclosures, needed only when the proof was made for another
    // enclosure or must be made again, so the usual call from the same closure skips it.
    let current = key == enclosure || {
        let home = home_of(enclosure);
        key == home
            && match proof_kind(proof) {
                Proof::Fails => true,
                Proof::HoldsHere => false,
                Proof::HoldsFromHome => !frames_bind(enclosure, home, summary),
            }
    };
    if current {
        let epoch = heap.binding_epoch();
        let unchanged = || {
            let stamps = values::reals(proof.element(0));
            (1..values::length(proof))
                .all(|index| stamps[index].to_bits() == heap.lookup_stamp(proof.element(index)))
        };
        if slot.stamp() == epoch {
            if syntax::testing::invariants_enabled() {
                assert!(unchanged(), "a proof depends on a name nothing watches");
            }
            return Ok(proof_kind(proof) != Proof::Fails);
        }
        if unchanged() {
            slot.set_stamp(epoch);
            return Ok(proof_kind(proof) != Proof::Fails);
        }
    }
    let home = home_of(enclosure);
    let mut found = Lookups::new();
    let holds = resolve(function, &mut found, &mut SmallVec::new())?;
    // A failed proof stays sound for any enclosure, because a binding in a function frame on
    // the way could only make a call resolve to something else. A proof that holds carries over
    // to another enclosure with the same home only when no function frame on the way bound any
    // name the body calls.
    let (kind, key) = if !holds {
        (Proof::Fails, home)
    } else if frames_bind(enclosure, home, summary) {
        (Proof::HoldsHere, enclosure)
    } else {
        (Proof::HoldsFromHome, home)
    };
    let proof = values::alloc(SexpType::List, 1 + found.len())?;
    heap.root(proof);
    let stamps = values::alloc(SexpType::Real, 1 + found.len())?;
    values::set_elt(proof, 0, stamps);
    values::reals_mut(stamps)[0] = kind as u8 as f64;
    for (index, speculation) in found.iter().enumerate() {
        values::set_elt(proof, 1 + index, speculation.symbol);
        values::reals_mut(stamps)[1 + index] =
            f64::from_bits(heap.lookup_stamp(speculation.symbol));
    }
    slot.fill(key, proof, heap.binding_epoch());
    Ok(holds)
}

/// The function lookups a proof rests on: a body calls only a few functions.
pub type Lookups = SmallVec<[Speculation; 8]>;

/// Whether a calling handler is established, which could run R code in the middle of a call
/// and look at, or assign, what an argument reads before the callee forces it.
#[inline]
pub fn calling_handler_established() -> bool {
    crate::conditions::calling_established(&interp().handlers)
}

/// The closure a variable lookup of `symbol` from `start` finds when it is a function, without
/// forcing a promise or calling an active binding. A lookup that passes a binding holding a
/// non-function is `None`, because that binding could later hold a function without moving any
/// epoch or stamp: only the binding found is watched.
pub unsafe fn resolve_function(symbol: Sexp, start: Sexp) -> Option<Speculation> {
    let heap = crate::heap();
    let known = heap.known();
    let mut env = start;
    while env != known.empty_env && env != known.nil {
        // From the global environment on, the walk is the search path, whose first binding the
        // heap keeps per symbol under a stamp: walking the attached packages' frames costs about
        // 2,000 instructions, and the typed core's argument reads resolve a head on every call.
        let cell = if env == known.global_env {
            Some(heap.global_cell(symbol)?.0)
        } else {
            heap.frame_cell(env, symbol)
        };
        if let Some(cell) = cell {
            if cell.has_gp(gp::ACTIVE_BINDING) {
                return None;
            }
            let mut value = cell.cdr();
            if value.kind() == SexpType::Promise {
                if value.car() == unbound() {
                    return None;
                }
                value = value.car();
            }
            if !values::is_function(value) {
                return None;
            }
            return Some(Speculation {
                symbol,
                env: start,
                cell,
                function: value,
            });
        }
        env = env.enclosure();
    }
    None
}

/// The name of the base builtin `function`, when `symbol` names it.
pub unsafe fn base_builtin(function: Sexp, symbol: Sexp) -> Option<&'static str> {
    if !matches!(function.kind(), SexpType::Builtin | SexpType::Special) {
        return None;
    }
    let name = eval::builtin_def(function).ok()?.name;
    (*symbol_name(symbol) == *name).then_some(name)
}

/// What a stored proof says, held as the first element of its stamps vector. A proof is
/// filled under its enclosure for [`Proof::HoldsHere`] and under the enclosure's home (see
/// [`home_of`]) otherwise, so that a closure made afresh by each call of its parent, such as a
/// helper defined inside a function, shares one proof.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Proof {
    Fails = 0,
    /// The fact holds, and some name the body calls resolved in a function frame.
    HoldsHere = 1,
    /// The fact holds, and every name the body calls resolved past the function frames.
    HoldsFromHome = 2,
}

unsafe fn proof_kind(proof: Sexp) -> Proof {
    if proof == nil() {
        return Proof::HoldsHere;
    }
    match values::reals(proof.element(0))[0] as u8 {
        0 => Proof::Fails,
        2 => Proof::HoldsFromHome,
        _ => Proof::HoldsHere,
    }
}

/// The first environment from `env` outward that is not a function frame: a namespace, the
/// global environment or another long-lived one.
unsafe fn home_of(mut env: Sexp) -> Sexp {
    let empty = crate::heap().known().empty_env;
    while env != empty && env.has_gp(gp::FUNCTION_FRAME) {
        env = env.enclosure();
    }
    env
}

/// Whether a function frame from `env` up to `home` binds a name the `summary` lists as called.
unsafe fn frames_bind(mut env: Sexp, home: Sexp, summary: Sexp) -> bool {
    let heap = crate::heap();
    let count = values::length(summary);
    while env != home {
        if (1..count).any(|index| heap.frame_cell(env, summary.element(index)).is_some()) {
            return true;
        }
        env = env.enclosure();
    }
    false
}

/// Adds the symbols `expression` calls to `calls`; `false` when it calls something that is not
/// a symbol, calls a name its own frame binds, or assigns anything but a local variable or an
/// element of one.
unsafe fn collect_calls(
    expression: Sexp,
    locals: &FxHashSet<Sexp>,
    calls: &mut SmallVec<[Sexp; 16]>,
) -> bool {
    if expression.kind() != SexpType::Language {
        return true;
    }
    let head = expression.car();
    if head.kind() != SexpType::Symbol || locals.contains(&head) {
        return false;
    }
    let mut add = |symbol: Sexp| {
        if !calls.contains(&symbol) {
            calls.push(symbol);
        }
    };
    add(head);
    let arguments = values::pairlist_items(expression.cdr());
    if matches!(&*symbol_name(head), "<-" | "=") {
        // A local is all a symbol target binds; `x[i] <- v` also calls the replacement
        // function, and any other target could call a closure on the frame.
        match arguments.first() {
            Some(&(_, target)) if target.kind() == SexpType::Symbol => {}
            Some(&(_, target))
                if target.kind() == SexpType::Language
                    && target.car().kind() == SexpType::Symbol
                    && values::pairlist_items(target.cdr())
                        .first()
                        .is_some_and(|&(_, variable)| variable.kind() == SexpType::Symbol) =>
            {
                let replacement = match &*symbol_name(target.car()) {
                    "[" => "[<-",
                    "[[" => "[[<-",
                    _ => return false,
                };
                match values::install(replacement) {
                    Ok(symbol) => add(symbol),
                    Err(_) => return false,
                }
                if !values::pairlist_items(target.cdr())
                    .iter()
                    .skip(1)
                    .all(|&(_, index)| collect_calls(index, locals, calls))
                {
                    return false;
                }
                return arguments
                    .iter()
                    .skip(1)
                    .all(|&(_, value)| collect_calls(value, locals, calls));
            }
            _ => return false,
        }
    }
    arguments
        .iter()
        .all(|&(_, argument)| collect_calls(argument, locals, calls))
}

/// Resolves the names `function`'s body calls from its enclosure, adding each lookup to
/// `found`, and says whether every one names an effect-free base builtin or an effect-free
/// closure. `visiting` holds the code and enclosure of each closure whose resolution is under
/// way: a call back into one of them, recursion included, is effect-free exactly when the rest
/// of its body is, so it is assumed to be.
unsafe fn resolve(
    function: Sexp,
    found: &mut Lookups,
    visiting: &mut SmallVec<[(Sexp, Sexp); MAX_DEPTH]>,
) -> R<bool> {
    let code = function.cdr();
    if code.kind() != SexpType::Bytecode {
        return Ok(false);
    }
    let enclosure = function.tag();
    if visiting.contains(&(code, enclosure)) {
        return Ok(true);
    }
    let summary = code.cdr().element(SUMMARY);
    if summary == nil() || visiting.len() == MAX_DEPTH {
        return Ok(false);
    }
    visiting.push((code, enclosure));
    let mut holds = true;
    for index in 1..values::length(summary) {
        let symbol = summary.element(index);
        let Some(speculation) = resolve_function(symbol, enclosure) else {
            holds = false;
            break;
        };
        let callee = speculation.function;
        // The order of evaluation takes a listed name for the builtin, so a closure that
        // shadows one is not effect-free.
        let safe = if callee.kind() == SexpType::Closure {
            !listed(&symbol_name(symbol))
                && bytecode::compiled_body(callee)?.is_ok()
                && resolve(callee, found, visiting)?
        } else {
            match base_builtin(callee, symbol) {
                Some("<-" | "=" | "[<-" | "[[<-") => true,
                Some(name) => EFFECT_FREE_BUILTINS.contains(&name),
                None => false,
            }
        };
        speculation.symbol.set_gp_bits(gp::WATCHED, true);
        speculation.cell.set_gp_bits(gp::WATCHED, true);
        found.push(speculation);
        if !safe {
            holds = false;
            break;
        }
    }
    visiting.pop();
    Ok(holds)
}

fn listed(name: &str) -> bool {
    matches!(name, "<-" | "=" | "[<-" | "[[<-") || EFFECT_FREE_BUILTINS.contains(&name)
}

/// The value the variable `symbol` has from `env`, or its promise when that has no value yet.
/// `None` when the symbol is unbound, missing or an active binding, whose errors and calls have
/// to happen when something reads it. A call of an effect-free closure binds an argument to the
/// value instead of a new promise, but never to the promise, whose code `substitute()` shows
/// ([`has_value`]).
pub unsafe fn eager_argument(symbol: Sexp, env: Sexp) -> Option<Sexp> {
    handles::reading(|context| {
        eager_value(context, Gc::adopt(symbol), Gc::adopt(env)).map(|value| value.raw())
    })
}

/// Whether what [`eager_value`] found is a value and not a promise without one.
pub fn has_value(found: &Gc<'_>) -> bool {
    found.r_type() != SexpType::Promise
}

/// [`eager_argument`] for code on the handle types.
#[inline]
pub fn eager_value<'a>(
    context: &'a Cx<'_>,
    symbol: Gc<'_, Symbol>,
    environment: Gc<'_, Environment>,
) -> Option<Gc<'a>> {
    let binding = eval::visible_binding(context, symbol, environment).ok()??;
    if binding.is_active() {
        return None;
    }
    let value = binding.content();
    if handles::is_missing_argument(value) || handles::is_unbound(value) {
        return None;
    }
    match value.downcast::<Promise>() {
        Some(promise) if !handles::is_unbound(promise.result()) => Some(promise.result()),
        _ => Some(value),
    }
}
