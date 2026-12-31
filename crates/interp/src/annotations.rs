//! Type annotations at run time. The lowering erases every annotation from the language
//! objects (`body()`, `formals()` and `deparse()` show the plain R program), and a function's
//! parameter and return types become checks at its boundary instead.
//! A function's signature is the
//! one `syntax::annotation` resolves, which the checker resolves the same way, so a type counts
//! whether it is written on the function, on the name it is assigned to, or in a `#:` block above
//! it.
//!
//! A check is first-order: it tests the value's storage type against the set of `typeof`s the
//! annotation admits, following the typing reference's promotion order, so `double` admits
//! `logical`, `integer` and `double`. A type the runtime cannot decide from storage alone (an
//! alias, a class, a type parameter, `Any`) is not checked, which keeps every runtime verdict
//! looser than the static checker's. A parameter is checked when its promise is forced, never
//! earlier, so laziness, `missing()` and `substitute()` behave exactly as without the annotation.
//!
//! **Where a signature lives.** It is keyed by the definition's formals pairlist (or its body,
//! for a function without parameters), which every closure made from that definition shares,
//! including copies made by `environment<-`. The signature also records the definition's body,
//! and a closure matches it only when it has that same body too, because code that builds a
//! closure from another function's formals (`rlang::new_function(formals(f), body)`) defines a
//! new, untyped function. The key carries [`gp::TYPED_DEFINITION`], so an
//! untyped call pays one bit test. The registry maps the key to a weak reference whose key is
//! that object and whose value is the signature, so an entry can never outlive its definition
//! and be mistaken for another object at a reused address.

use {
    crate::{
        RError, conditions,
        handles::{self, Bytecode, Closure, Gc, Local},
        interp, own_arguments,
        unwind::{ErrorClass, R},
        values::{self, nil},
    },
    heap::{
        Marker,
        object::{NA_LOGICAL, Sexp, SexpType, gp},
    },
    rustc_hash::{FxHashMap, FxHashSet},
    smallvec::SmallVec,
    std::{cell::RefCell, sync::OnceLock},
    syntax::{SyntaxKind, SyntaxNode, annotation::signature},
};

/// The runtime's annotation state.
pub struct State {
    /// Whether the lowering turns inline annotations into checks. A host turns it off when the
    /// project turns inline annotations off (`[check] inline-annotations = false`).
    pub enabled: bool,
    /// Definition key to a weak reference holding its signature.
    signatures: FxHashMap<Sexp, Sexp>,
    /// Registry size after the last sweep of dead entries.
    swept_at: usize,
    /// Parameter promises whose value is checked when they are forced, in frame order: a frame
    /// registers its entries after every frame below it, and moves them to `escaped` as it exits.
    pending: Vec<Pending>,
    /// The checks of promises still unforced when their frame exited, which a closure or an
    /// environment may still reach. The collector drops the entries of a promise that died
    /// ([`State::clear_dead`]), so a promise at a reused address is never checked.
    escaped: FxHashMap<Sexp, SmallVec<[Pending; 1]>>,
    /// The number of checks registered so far, which orders a promise's checks across
    /// `pending` and `escaped`.
    registered: u64,
}

impl Default for State {
    fn default() -> State {
        State {
            enabled: true,
            signatures: FxHashMap::default(),
            swept_at: 64,
            pending: Vec::new(),
            escaped: FxHashMap::default(),
            registered: 0,
        }
    }
}

impl State {
    /// Whether no signature is registered and no check is pending.
    pub(crate) fn is_empty(&self) -> bool {
        self.signatures.is_empty() && self.pending.is_empty() && self.escaped.is_empty()
    }

    pub unsafe fn trace(&self, marker: &mut Marker<'_>) {
        for &weak in self.signatures.values() {
            marker.mark(weak);
        }
        for pending in &self.pending {
            marker.mark(pending.promise);
            marker.mark(pending.call);
            marker.mark(pending.signature);
        }
        // An escaped promise is held weakly, and what checks it lives as long as the entry.
        for pending in self.escaped.values().flatten() {
            marker.mark(pending.call);
            marker.mark(pending.signature);
        }
    }

    /// Drops the escaped checks of promises the collection found dead, before their addresses
    /// can be reused.
    pub fn clear_dead(&mut self, is_live: impl Fn(Sexp) -> bool) {
        self.escaped.retain(|&promise, _| is_live(promise));
    }

    /// Whether `promise` has a check left, live or escaped.
    fn is_checked(&self, promise: Sexp) -> bool {
        self.pending.iter().any(|entry| entry.promise == promise)
            || self.escaped.contains_key(&promise)
    }
}

struct Pending {
    promise: Sexp,
    call: Sexp,
    signature: Sexp,
    slot: usize,
    /// The frame depth of the call that registered it, so the call's exit can move it.
    depth: usize,
    /// Its place among all registered checks, so a promise's checks run outermost first.
    order: u64,
}

/// The `typeof`s a check admits, as bits indexed by `SexpType` code. Zero means unchecked.
type Mask = u32;

const fn bit(kind: SexpType) -> Mask {
    1 << kind as u32
}

const LOGICAL: Mask = bit(SexpType::Logical);
const INTEGER: Mask = LOGICAL | bit(SexpType::Integer);
const DOUBLE: Mask = INTEGER | bit(SexpType::Real);
const COMPLEX: Mask = DOUBLE | bit(SexpType::Complex);
const CHARACTER: Mask = bit(SexpType::String);
const RAW: Mask = bit(SexpType::Raw);
const NULL: Mask = bit(SexpType::Nil);
const LIST: Mask = bit(SexpType::List);
const NATIVE: Mask = bit(SexpType::Record);
/// ry's `I64`. A whole R number converts to one at the boundary (see [`check_value`]).
const I64: Mask = bit(SexpType::I64);
/// ry's `F64`, which is an R double without attributes.
const F64: Mask = bit(SexpType::Real);
const FUNCTION: Mask = bit(SexpType::Closure) | bit(SexpType::Builtin) | bit(SexpType::Special);
/// `Array<T>`: the value must carry the Array bit, and its storage must be one the item type
/// admits (any storage when the item type is not decidable from storage).
const ARRAY: Mask = 1 << 31;
/// The annotation is scalar-like (`double`, not `double[]`). No check tests a value's length,
/// because the typing reference lets a value typed scalar hold several elements, so the bit only
/// tells a compiler what to expect before it has seen a value.
const SCALAR: Mask = 1 << 30;

/// A signature is a list: the masks by slot, the annotation texts by slot, the formal names by
/// formal position, the definition's body, and the text of its type parameter list (`<T>`, or
/// `""` for a signature that is not generic).
const MASKS: usize = 0;
pub(crate) const TEXTS: usize = 1;
const NAMES: usize = 2;
const BODY: usize = 3;
pub(crate) const BINDERS: usize = 4;

/// Slot 0 of a signature is the return value, slot 1 the rest parameter, and slot `2 + i` the
/// formal at position `i`.
pub(crate) const RETURN_SLOT: usize = 0;
const REST_SLOT: usize = 1;
pub(crate) const FIRST_FORMAL_SLOT: usize = 2;

/// Records the checks a function literal's signature asks for, keyed by the formals or body the
/// lowering just built for it. The signature is the one [`syntax::annotation::signature`]
/// resolves, so a type counts the same wherever it is written: on the literal, on the name the
/// literal is assigned to, or in the `#:` block attached to its statement. With inline
/// annotations turned off, only the `#:` block counts. Does nothing for a literal without a
/// signature. One whose types the runtime cannot check (an alias, a tag union) is still
/// registered, so it is a typed closure that the typed core compiles.
pub unsafe fn register_definition(node: &SyntaxNode, formals: Sexp, body: Sexp) -> R<()> {
    let signature = signature(node, interp().annotations.enabled);
    if signature.is_untyped() {
        return Ok(());
    }
    let check = |ty: &Option<SyntaxNode>| match ty {
        Some(ty) => (mask_of(ty), one_line(ty)),
        None => (0, String::new()),
    };
    let mut slots: Vec<(Mask, String)> = vec![(0, String::new()); FIRST_FORMAL_SLOT];
    slots[RETURN_SLOT] = check(&signature.ret);
    let mut formal = formals;
    for ty in &signature.formals {
        let check = check(ty);
        // `...` is matched as a whole, so its type lives in the rest slot.
        if formal.kind() == SexpType::Pairlist && formal.tag() == values::symbols().dots {
            slots[REST_SLOT] = check.clone();
        }
        slots.push(check);
        if formal.kind() == SexpType::Pairlist {
            formal = formal.cdr();
        }
    }
    let key = if formals.kind() == SexpType::Pairlist {
        formals
    } else if body.kind() == SexpType::Language {
        body
    } else {
        // A body that is a symbol or `NULL` is shared with other definitions, so it cannot key
        // one. Only a parameterless function with such a body lands here.
        return Ok(());
    };
    let masks: Vec<i32> = slots.iter().map(|(mask, _)| *mask as i32).collect();
    let texts: Vec<&str> = slots.iter().map(|(_, text)| text.as_str()).collect();
    let mut names = Vec::new();
    let mut formal = formals;
    while formal.kind() == SexpType::Pairlist {
        names.push(values::symbol_name(formal.tag()).into_owned());
        formal = formal.cdr();
    }
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let masks = values::integer_vector(&masks)?;
    let texts = values::string_vector(&texts)?;
    let names = values::string_vector(&names)?;
    let binders = signature
        .binders
        .map_or_else(String::new, |binders| one_line(&binders));
    let binders = values::string_vector(&[binders.as_str()])?;
    let signature = values::list_vector(&[masks, texts, names, body, binders])?;
    register(key, signature)
}

/// The source of a type on one line without its comments, because it is shown inside a line of
/// code. No R string holds a NUL, which a type's string literal in a `#:` comment may.
fn one_line(ty: &SyntaxNode) -> String {
    let mut line = String::new();
    let mut blank = false;
    for token in ty.node_ref().tokens() {
        if token.kind().is_trivia() || token.kind() == SyntaxKind::ANNOTATION_MARKER {
            blank = !line.is_empty();
            continue;
        }
        if std::mem::take(&mut blank) {
            line.push(' ');
        }
        line.extend(token.text().chars().filter(|character| *character != '\0'));
    }
    line
}

/// The name of the attribute a serialized typed closure carries its signature under. A closure in
/// memory never has it: the registry holds the signature, keyed by the definition.
pub const STREAM_ATTRIBUTE: &str = ".ry_signature";

/// What a stream must carry for `function`'s signature to outlive the session: the masks, the
/// annotation texts, the formal names and, for a generic signature only, its type parameter
/// list, so a stream without type parameters has the shape every ry reads. `None` for an
/// untyped closure.
pub unsafe fn stream_signature(function: Sexp) -> R<Option<Sexp>> {
    let Some(signature) = signature_of(function) else {
        return Ok(None);
    };
    let binders = signature.element(BINDERS);
    let mut carried = vec![
        signature.element(MASKS),
        signature.element(TEXTS),
        signature.element(NAMES),
    ];
    if !values::string_elt(binders, 0).bytes().is_empty() {
        carried.push(binders);
    }
    Ok(Some(values::list_vector(&carried)?))
}

/// Registers the signature a stream carried for `function`, as [`stream_signature`] wrote it. A
/// value of any other shape registers nothing, so the closure is untyped, as it would be read
/// by an R that knows no annotations.
pub unsafe fn restore_signature(function: Sexp, carried: Sexp) -> R<()> {
    let elements = values::length(carried);
    if carried.kind() != SexpType::List || !(3..=4).contains(&elements) {
        return Ok(());
    }
    let (masks, texts, names) = (carried.element(0), carried.element(1), carried.element(2));
    let binders = if elements == 4 {
        carried.element(3)
    } else {
        values::string_vector(&[""])?
    };
    let slots = values::length(masks);
    if masks.kind() != SexpType::Integer
        || texts.kind() != SexpType::String
        || names.kind() != SexpType::String
        || binders.kind() != SexpType::String
        || values::length(binders) != 1
        || slots < FIRST_FORMAL_SLOT
        || values::length(texts) != slots
        || values::length(names) + FIRST_FORMAL_SLOT != slots
    {
        return Ok(());
    }
    let formals = function.car();
    let body = crate::bytecode::closure_body(function);
    let key = if formals.kind() == SexpType::Pairlist {
        formals
    } else if body.kind() == SexpType::Language {
        body
    } else {
        return Ok(());
    };
    let signature = values::list_vector(&[masks, texts, names, body, binders])?;
    register(key, signature)
}

/// Makes `signature` the signature of the definition `key` names.
unsafe fn register(key: Sexp, signature: Sexp) -> R<()> {
    let weak = crate::heap().alloc_weak_ref(key, signature, nil(), 0, false)?;
    key.set_gp_bits(gp::TYPED_DEFINITION, true);
    let state = &mut interp().annotations;
    state.signatures.insert(key, weak);
    if state.signatures.len() > 2 * state.swept_at {
        state.signatures.retain(|&key, weak| weak.weak_key() == key);
        state.swept_at = state.signatures.len().max(64);
    }
    Ok(())
}

/// Checks a typed closure's arguments on entry, a value now and a promise when it is forced, and
/// then computes the arguments written in ry ([`own_arguments::compute`]).
/// Returns the signature, which [`check_return`] and [`leave`] take back, or `None` for an
/// untyped closure.
pub unsafe fn enter(call: Sexp, function: Sexp, env: Sexp, depth: usize) -> R<Option<Sexp>> {
    let Some(signature) = signature_of(function) else {
        return Ok(None);
    };
    let masks = values::ints(signature.element(MASKS));
    let checks = masks
        .get(FIRST_FORMAL_SLOT..)
        .is_some_and(|parameters| parameters.iter().any(|&mask| mask != 0));
    let heap = crate::heap();
    let mut formal = function.car();
    let mut slot = FIRST_FORMAL_SLOT;
    while checks && formal.kind() == SexpType::Pairlist {
        let mask = masks.get(slot).map_or(0, |&mask| mask as Mask);
        if mask != 0 {
            if formal.tag() == values::symbols().dots {
                if let Some(cell) = heap.frame_cell(env, formal.tag()) {
                    let mut dots = cell.cdr();
                    while dots.kind() == SexpType::Dots {
                        check_argument(
                            call,
                            signature,
                            REST_SLOT,
                            Holder::Dots(dots),
                            dots.car(),
                            depth,
                        )?;
                        dots = dots.cdr();
                    }
                }
            } else if let Some(cell) = heap.frame_cell(env, formal.tag()) {
                let mut value = cell.cdr();
                // A literal default is bound as a value rather than a promise, but it is checked
                // only when the body uses it, so it gets the promise it would otherwise skip.
                if cell.has_gp(gp::BINDING_MISSING) && value.kind() != SexpType::Promise {
                    value = crate::eval::make_promise(value, env)?;
                    heap.set_binding_value(cell, value)?;
                }
                check_argument(call, signature, slot, Holder::Binding(cell), value, depth)?;
            }
        }
        formal = formal.cdr();
        slot += 1;
    }
    handles::scoped(|context| {
        let (function, env) = (Local::adopt(function), Local::adopt(env));
        own_arguments::compute(context, handles::adopt(context, call), function, env)
    })?;
    Ok(Some(signature))
}

/// How a closure call's arguments meet the closure's annotations.
#[derive(Clone, Copy, Debug)]
pub enum Entry {
    /// [`enter`] checks the arguments bound in the new frame.
    Unchecked,
    /// The caller already checked them; holds the signature, `None` for an untyped closure.
    Checked(Option<Sexp>),
}

/// Decides ahead of time what a call binding arguments of storage types `kinds` positionally to
/// a closure's leading formals needs checked, for a compiler that knows those types before the
/// call runs (`None` is a type it does not know). [`Entry::Unchecked`] means the checks must
/// run with the values.
pub unsafe fn entry_for(function: Sexp, kinds: &[Option<SexpType>]) -> Entry {
    let Some(signature) = signature_of(function) else {
        return Entry::Checked(None);
    };
    let masks = signature.element(MASKS);
    let mut formal = function.car();
    let mut slot = FIRST_FORMAL_SLOT;
    while formal.kind() == SexpType::Pairlist {
        let mask = mask_at(masks, slot);
        if mask != 0 {
            match kinds.get(slot - FIRST_FORMAL_SLOT) {
                Some(&Some(kind))
                    if formal.tag() != values::symbols().dots && plain_admits(mask, kind) => {}
                _ => return Entry::Unchecked,
            }
        }
        formal = formal.cdr();
        slot += 1;
    }
    Entry::Checked(Some(signature))
}

/// Checks a typed closure's value, and returns the value the call returns (see [`check_value`]).
pub unsafe fn check_return(call: Sexp, signature: Sexp, value: Sexp) -> R<Sexp> {
    let mask = mask_at(signature.element(MASKS), RETURN_SLOT);
    if passes_unchanged(mask, value) {
        return Ok(value);
    }
    // `-> I64` converts a whole R number, as an `I64` parameter does.
    if let Some(converted) = converted(mask, value)? {
        return Ok(converted);
    }
    Err(failure(
        call,
        format!(
            "the function must return `{}`, not `{}`",
            text_at(signature, RETURN_SLOT),
            describe(value)
        ),
    ))
}

/// Whether any frame has registered a parameter promise for checking, which a returning frame
/// must then drop ([`leave`]).
#[inline(always)]
pub fn checks_pending() -> bool {
    !interp().annotations.pending.is_empty()
}

/// Moves the checks of the frame at `depth` whose promises were never forced to the escaped
/// checks, so a promise that outlives its call (in a closure, or in an environment handed out) is
/// checked whenever it is forced. Every closure exit calls it, because a frame whose entry check
/// failed may already have registered some.
///
/// An argument reference is dropped instead: the pool hands it to a later call once its call
/// returns, and one that outlives its call is detached into a promise before the frame that
/// passed it is gone, so an unforced reference here is one nothing else can force.
pub fn leave(depth: usize) {
    let state = &mut interp().annotations;
    while let Some(entry) = state.pending.last()
        && entry.depth >= depth
    {
        let Some(entry) = state.pending.pop() else {
            break;
        };
        let promise = entry.promise;
        // SAFETY: the interpreter traces the promises of pending checks, and the flag is a
        // header bit no reader keeps across a change.
        unsafe {
            if !crate::eval::is_reference(promise) {
                state.escaped.entry(promise).or_default().push(entry);
            } else if !state.is_checked(promise) {
                // A promise forwarded through `...` can be pending in an outer typed frame too.
                promise.set_gp_bits(gp::CHECKED_PROMISE, false);
            }
        }
    }
}

/// Checks the value a promise is about to hold, against every typed frame it was passed to.
/// Called only for a promise carrying [`gp::CHECKED_PROMISE`], before the value is stored: a
/// failed check leaves the promise unforced and still checked, as an error while evaluating it
/// would, so code that catches the error can never read the value unchecked. Returns the value
/// to store, which an `I64` annotation may have converted.
///
/// The checks run outermost first, the order in which R would force the promise each frame
/// binds. A check that may convert gets a promise of its own ([`check_argument`]), so it is the
/// first entry on its promise, and every frame after it sees its conversion.
pub unsafe fn check_forced(promise: Sexp, mut value: Sexp) -> R<Sexp> {
    let state = &interp().annotations;
    let live = state
        .pending
        .iter()
        .filter(|entry| entry.promise == promise);
    let mut checks: SmallVec<[(u64, Sexp, Sexp, usize); 2]> = match state.escaped.get(&promise) {
        Some(escaped) => escaped.iter().chain(live).map(check_of).collect(),
        None => live.map(check_of).collect(),
    };
    checks.sort_unstable_by_key(|&(order, ..)| order);
    for (_, call, signature, slot) in checks {
        value = check_value(call, signature, slot, value)?;
    }
    promise.set_gp_bits(gp::CHECKED_PROMISE, false);
    let state = &mut interp().annotations;
    state.pending.retain(|entry| entry.promise != promise);
    state.escaped.remove(&promise);
    Ok(value)
}

fn check_of(entry: &Pending) -> (u64, Sexp, Sexp, usize) {
    (entry.order, entry.call, entry.signature, entry.slot)
}

/// Whether every pending check of `promise` admits `value` as it is, so code that reads the
/// value ahead of forcing the promise may use it: settling the promise then passes its checks
/// and stores `value` unchanged.
pub unsafe fn accepts_unchanged(promise: Sexp, value: Sexp) -> bool {
    let state = &interp().annotations;
    let escaped = state.escaped.get(&promise).into_iter().flatten();
    state
        .pending
        .iter()
        .filter(|entry| entry.promise == promise)
        .chain(escaped)
        .all(|entry| {
            let mask = mask_at(entry.signature.element(MASKS), entry.slot);
            passes_unchanged(mask, value)
        })
}

/// What an annotation that admits exactly one of `logical`, `integer` or `double` declares
/// (each of these also admits the narrower ones, as R's coercions do), for a compiler that
/// takes it as the type to expect before it has seen a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Declared {
    pub kind: SexpType,
    /// Scalar-like, such as `double` rather than `double[]`.
    pub scalar: bool,
}

/// The type a typed closure declares it returns.
pub unsafe fn declared_return_type(function: Sexp) -> Option<Declared> {
    let signature = signature_of(function)?;
    declared(mask_at(signature.element(MASKS), RETURN_SLOT))
}

/// The annotation text of what a typed closure returns, such as `F64` or `Str`.
pub unsafe fn return_annotation(function: Sexp) -> Option<String> {
    let text = text_at(signature_of(function)?, RETURN_SLOT);
    (!text.is_empty()).then_some(text)
}

/// Whether the formal at `position` of a typed closure declares `I64`, so a whole R number
/// passed there converts to one (see [`check_value`]).
pub unsafe fn declares_i64(function: Sexp, position: usize) -> bool {
    signature_of(function).is_some_and(|signature| {
        mask_at(signature.element(MASKS), FIRST_FORMAL_SLOT + position) == I64 | SCALAR
    })
}

/// Which formals of the definition `formals`/`body` declare `I64`, by position, and whether it
/// declares that it returns `I64`, for a compiler that inlines the definition and converts at
/// its boundary as a call would.
pub unsafe fn declared_i64(formals: Sexp, body: Sexp) -> (Vec<bool>, bool) {
    let Some(signature) = signature_for(formals, body) else {
        return (Vec::new(), false);
    };
    let masks = values::ints(signature.element(MASKS));
    let is_i64 = |mask: &i32| *mask as Mask == I64 | SCALAR;
    let formals = masks
        .get(FIRST_FORMAL_SLOT..)
        .unwrap_or(&[])
        .iter()
        .map(is_i64)
        .collect();
    (formals, masks.get(RETURN_SLOT).is_some_and(is_i64))
}

/// Whether a typed closure declares that it returns `I64`.
pub unsafe fn returns_i64(function: Sexp) -> bool {
    signature_of(function)
        .is_some_and(|signature| mask_at(signature.element(MASKS), RETURN_SLOT) == I64 | SCALAR)
}

/// Whether the formal at `position` of a typed closure declares a vector, such as `double[]`,
/// rather than a scalar, so that a compiler gives a value of length one a vector's type there.
pub unsafe fn declares_vector(function: Sexp, position: usize) -> bool {
    signature_of(function).is_some_and(|signature| {
        let mask = mask_at(signature.element(MASKS), FIRST_FORMAL_SLOT + position);
        mask != 0 && mask & (SCALAR | ARRAY) == 0
    })
}

/// The declared type of each formal of the definition `formals`/`body`, by position, and
/// whether every formal carries a checked annotation. An untyped definition declares nothing.
pub unsafe fn declared_formals(formals: Sexp, body: Sexp) -> (Vec<Option<Declared>>, bool) {
    let Some(signature) = signature_for(formals, body) else {
        return (Vec::new(), false);
    };
    let masks = values::ints(signature.element(MASKS));
    let formal_masks = masks.get(FIRST_FORMAL_SLOT..).unwrap_or(&[]);
    let types = formal_masks
        .iter()
        .map(|&mask| declared(mask as Mask))
        .collect();
    (types, formal_masks.iter().all(|&mask| mask != 0))
}

/// The annotation text of the formal at `position` of the definition `formals`/`body`, such as
/// `Dict<Str, F64>`, for a compiler that needs a type the value alone does not give.
pub unsafe fn formal_annotation(formals: Sexp, body: Sexp, position: usize) -> Option<String> {
    let signature = signature_for(formals, body)?;
    let text = text_at(signature, FIRST_FORMAL_SLOT + position);
    (!text.is_empty()).then_some(text)
}

fn declared(mask: Mask) -> Option<Declared> {
    let kind = match mask & !SCALAR {
        LOGICAL => SexpType::Logical,
        INTEGER => SexpType::Integer,
        DOUBLE => SexpType::Real,
        _ => return None,
    };
    Some(Declared {
        kind,
        scalar: mask & SCALAR != 0,
    })
}

/// Whether a call that binds values of storage types `arguments` to the formals of the
/// definition `formals`/`body`, one each in order, and returns a value of storage type `result`
/// passes all of that definition's checks. `true` beside a type marks an `Array`. A compiler that
/// inlines the call decides this before the call runs, and leaves a call that would fail to the
/// interpreter, which reports it. `None` is a type the compiler does not know.
pub unsafe fn admits_inline(
    formals: Sexp,
    body: Sexp,
    arguments: &[Option<(SexpType, bool)>],
    result: Option<(SexpType, bool)>,
) -> bool {
    let Some(signature) = signature_for(formals, body) else {
        return true;
    };
    let masks = values::ints(signature.element(MASKS));
    let admitted = |mask: i32, storage: Option<(SexpType, bool)>| {
        mask == 0 || storage.is_some_and(|(kind, array)| storage_admits(mask as Mask, kind, array))
    };
    let formal_masks = masks.get(FIRST_FORMAL_SLOT..).unwrap_or(&[]);
    formal_masks.len() == arguments.len()
        && formal_masks
            .iter()
            .zip(arguments)
            .all(|(&mask, &storage)| admitted(mask, storage))
        && admitted(masks.get(RETURN_SLOT).copied().unwrap_or(0), result)
}

/// Whether a closure's return annotation admits a plain value of storage type `kind`, which a
/// compiler that proves the result's type checks before the call runs.
pub unsafe fn return_admits(function: Sexp, kind: SexpType) -> bool {
    let Some(signature) = signature_of(function) else {
        return true;
    };
    let mask = mask_at(signature.element(MASKS), RETURN_SLOT);
    mask == 0 || plain_admits(mask, kind)
}

/// Whether a closure's annotations admit a call binding values of these storage types to its
/// formals, one each in order, and returning a value of storage type `result`. `true` beside a
/// type marks an `Array`, and `None` is a type with no R storage, which only an unchecked
/// annotation admits. A compiler that knows every type before the call runs decides the checks
/// here once, exactly as the checks would decide them for the values.
pub unsafe fn admits_storage(
    function: Sexp,
    arguments: &[Option<(SexpType, bool)>],
    result: Option<(SexpType, bool)>,
) -> bool {
    let Some(signature) = signature_of(function) else {
        return true;
    };
    let masks = signature.element(MASKS);
    let admitted = |mask: Mask, storage: Option<(SexpType, bool)>| {
        mask == 0 || storage.is_some_and(|(kind, array)| storage_admits(mask, kind, array))
    };
    let mut formal = function.car();
    let mut slot = FIRST_FORMAL_SLOT;
    while formal.kind() == SexpType::Pairlist {
        let mask = mask_at(masks, slot);
        if mask != 0 {
            match arguments.get(slot - FIRST_FORMAL_SLOT) {
                Some(&storage)
                    if formal.tag() != values::symbols().dots && admitted(mask, storage) => {}
                _ => return false,
            }
        }
        formal = formal.cdr();
        slot += 1;
    }
    admitted(mask_at(masks, RETURN_SLOT), result)
}

/// [`admits`] for a value known only by its storage type and whether it is an `Array`.
fn storage_admits(mask: Mask, kind: SexpType, array: bool) -> bool {
    if mask & ARRAY != 0 {
        let items = mask & !ARRAY;
        return array && (items == 0 || items & bit(kind) != 0);
    }
    mask & bit(kind) != 0
}

/// Whether a check admits a value of storage type `kind` that is not an `Array`.
fn plain_admits(mask: Mask, kind: SexpType) -> bool {
    mask & ARRAY == 0 && mask & bit(kind) != 0
}

/// Whether `function`'s definition may carry a signature: one bit test, which [`declared_formals`]
/// and the checks confirm.
pub unsafe fn is_typed(function: Sexp) -> bool {
    typed_closure(Gc::adopt(function))
}

/// [`is_typed`] on a closure handle.
pub fn typed_closure(function: Gc<'_, Closure>) -> bool {
    let formals = function.formals();
    let key = if formals.r_type() == SexpType::Pairlist {
        formals
    } else {
        let body = function.body();
        body.downcast::<Bytecode>()
            .and_then(|code| {
                handles::constants(code)?
                    .get(crate::bytecode::SOURCE)
                    .copied()
            })
            .unwrap_or(body)
    };
    key.has_flag(gp::TYPED_DEFINITION)
}

/// Whether `RY_TYPED_LOG` asks for the typed core's decisions on standard error.
pub fn typed_logging() -> bool {
    static LOGGING: OnceLock<bool> = OnceLock::new();
    *LOGGING.get_or_init(|| std::env::var_os("RY_TYPED_LOG").is_some())
}

thread_local! {
    /// Why the native path declined the typed call being attempted, under `RY_TYPED_LOG`.
    static DECLINED: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Starts an attempt to run a typed call natively, forgetting why an earlier one declined.
pub fn attempt_native() {
    if typed_logging() {
        DECLINED.with_borrow_mut(|declined| *declined = None);
    }
}

/// Records why the native path declines the typed call being attempted. `reason` runs only under
/// `RY_TYPED_LOG`, so a decline on a hot path costs one test of a cached flag. The last reason
/// recorded wins, because the attempt's own decline comes after anything the calls it ran
/// recorded.
pub fn decline(reason: impl FnOnce() -> String) {
    if typed_logging() {
        let reason = reason();
        DECLINED.with_borrow_mut(|declined| *declined = Some(reason));
    }
}

/// Reports, once per name and reason, that a call of the typed closure `call` names runs in the
/// interpreter, with the reason the native path recorded. A typed function that should run
/// natively and shows up here has fallen off the native path, which is otherwise invisible
/// except as time.
pub unsafe fn log_interpreted(call: Sexp) {
    if !typed_logging() {
        return;
    }
    let reason = DECLINED
        .with_borrow_mut(Option::take)
        .unwrap_or_else(|| String::from("the native path recorded no reason, which is a bug"));
    log_fallback(call, &reason);
}

/// [`log_interpreted`] for a call whose reason the interpreter itself knows.
pub unsafe fn log_interpreted_because(call: Sexp, reason: &str) {
    if typed_logging() {
        log_fallback(call, reason);
    }
}

unsafe fn log_fallback(call: Sexp, reason: &str) {
    thread_local! {
        static LOGGED: RefCell<FxHashSet<String>> = Default::default();
    }
    let head = call.car();
    let name = if head.kind() == SexpType::Symbol {
        values::symbol_name(head).into_owned()
    } else {
        String::from("an anonymous function")
    };
    let line = format!("typed: `{name}` runs in the interpreter: {reason}");
    if LOGGED.with_borrow_mut(|logged| logged.insert(line.clone())) {
        eprintln!("{line}");
    }
}

pub(crate) unsafe fn signature_of(function: Sexp) -> Option<Sexp> {
    let formals = function.car();
    // Every closure call asks, and almost none is typed: the formals' bit answers before the
    // body's source is looked up.
    if formals.kind() == SexpType::Pairlist && !formals.has_gp(gp::TYPED_DEFINITION) {
        return None;
    }
    signature_for(formals, crate::bytecode::closure_body(function))
}

/// The signature of the definition with these formals and this body (as source).
unsafe fn signature_for(formals: Sexp, body: Sexp) -> Option<Sexp> {
    let key = if formals.kind() == SexpType::Pairlist {
        formals
    } else {
        body
    };
    if !key.has_gp(gp::TYPED_DEFINITION) {
        return None;
    }
    let weak = *interp().annotations.signatures.get(&key)?;
    if weak.weak_key() != key {
        return None;
    }
    let signature = weak.weak_value();
    (signature.element(BODY) == body).then_some(signature)
}

/// Where an argument's value is bound, so a value the check converts can replace it.
#[derive(Clone, Copy)]
enum Holder {
    /// A frame binding.
    Binding(Sexp),
    /// A `...` cell, which holds the element in its car.
    Dots(Sexp),
}

/// Checks the argument `value` that `holder` binds. A value the check converts replaces the
/// binding.
///
/// A promise may be the caller's own (an element of `...`), where GNU R binds a new promise that forces it. So a converted value goes
/// into a new promise, and a shared unforced promise whose check may convert is wrapped in one
/// before the check is registered: storing the conversion in the caller's promise would change
/// the caller's variable, and fail the check of an outer typed frame that binds the same
/// promise. `missing()` sees through the wrapper (`eval::value_is_missing`).
unsafe fn check_argument(
    call: Sexp,
    signature: Sexp,
    slot: usize,
    holder: Holder,
    value: Sexp,
    depth: usize,
) -> R<()> {
    let rebind = |value: Sexp| -> R<()> {
        match holder {
            Holder::Binding(cell) => crate::heap().set_binding_value(cell, value)?,
            Holder::Dots(cell) => crate::heap().set_car(cell, value),
        }
        Ok(())
    };
    if value.kind() != SexpType::Promise {
        if value == values::missing_arg() {
            return Ok(());
        }
        let checked = check_value(call, signature, slot, value)?;
        if checked != value {
            rebind(checked)?;
        }
        return Ok(());
    }
    if value.car() != values::unbound() {
        let checked = check_value(call, signature, slot, value.car())?;
        if checked != value.car() {
            rebind(crate::eval::forced_promise(value.cdr(), checked)?)?;
        }
        return Ok(());
    }
    let mut promise = value;
    // A promise made for this call is held by its binding alone. An argument reference holds
    // the value it is forced to itself, so its conversion never reaches the caller either.
    if may_convert(mask_at(signature.element(MASKS), slot))
        && value.refcount() > 1
        && !crate::eval::is_reference(value)
    {
        // Evaluating a promise forces it. The global environment, never a slot frame's, keeps
        // the wrapper an ordinary promise when it is forced.
        promise = crate::eval::make_promise(value, values::global_env())?;
        rebind(promise)?;
    }
    promise.set_gp_bits(gp::CHECKED_PROMISE, true);
    let state = &mut interp().annotations;
    state.registered += 1;
    let order = state.registered;
    state.pending.push(Pending {
        promise,
        call,
        signature,
        slot,
        depth,
        order,
    });
    Ok(())
}

/// Whether [`converted`] may replace a value checked against `mask`.
fn may_convert(mask: Mask) -> bool {
    mask & I64 != 0 || (mask & ARRAY == 0 && mask & CHARACTER != 0)
}

/// Checks `value` against the annotation in `slot`, and returns the value to bind: `value`
/// itself, or the `I64` an `I64` annotation converts a whole R number to.
unsafe fn check_value(call: Sexp, signature: Sexp, slot: usize, value: Sexp) -> R<Sexp> {
    let mask = mask_at(signature.element(MASKS), slot);
    if passes_unchanged(mask, value) {
        return Ok(value);
    }
    // R has no `I64` literal, so `f(10)` for `n: I64` passes the R double 10, which the checker
    // types as `I64`. The boundary converts every R double or integer that is exactly a whole
    // number, as the `I64` library functions do, so the body always sees an `I64`.
    if let Some(converted) = converted(mask, value)? {
        return Ok(converted);
    }
    // The checker accepts a whole-number `double` literal at an `integer` parameter (`f(10)` for
    // `n: integer`). Storage cannot tell a literal from a computed value, so every whole-number
    // `double` scalar passes, which keeps the check at least as loose as the static type. The
    // compilers decide from the argument's actual storage, so none of them assumes `integer` here.
    if slot != RETURN_SLOT
        && mask & ARRAY == 0
        && mask & bit(SexpType::Integer) != 0
        && is_whole_double_scalar(value)
    {
        return Ok(value);
    }
    let expected = text_at(signature, slot);
    let found = describe(value);
    let message = if slot == REST_SLOT {
        format!("every `...` argument must be `{expected}`, but one is `{found}`")
    } else {
        let name = values::string_at(signature.element(NAMES), slot - FIRST_FORMAL_SLOT)
            .map(|name| name.into_owned())
            .unwrap_or_default();
        format!("argument `{name}` must be `{expected}`, not `{found}`")
    };
    Err(failure(call, message))
}

/// `value` converted for its annotation `mask`, or `None` when no conversion applies.
///
/// - An `I64` or `List<I64>` annotation takes exactly whole numbers. An unsuffixed list literal
///   is an R double Array that the checker types `List<I64>`, so the list converts item by item,
///   as an annotated binding does.
/// - A `character` annotation takes a logical vector of nothing but `NA`. A bare `NA` and a
///   vector built from no data (`ifelse` over an empty test) are logical in R but fit any atomic
///   type, as the checker types them. `integer`, `double` and `complex` admit logical storage as
///   it is, so only `character` needs the conversion, which keeps the attributes as R's coercion
///   does.
unsafe fn converted(mask: Mask, value: Sexp) -> R<Option<Sexp>> {
    if mask & ARRAY == 0
        && mask & CHARACTER != 0
        && value.kind() == SexpType::Logical
        && !value.is_array()
        && values::ints(value).iter().all(|&item| item == NA_LOGICAL)
    {
        return crate::coerce::coerce_vector(value, SexpType::String).map(Some);
    }
    if mask & I64 == 0 {
        return Ok(None);
    }
    if mask & ARRAY == 0 {
        return match crate::numbers::r_source(value)
            .ok()
            .and_then(crate::numbers::convert)
        {
            Some(number) => crate::numbers::alloc(number).map(Some),
            None => Ok(None),
        };
    }
    if !value.is_array() || value.attrib() != nil() {
        return Ok(None);
    }
    let items: Option<Vec<i64>> = match value.kind() {
        SexpType::Real => values::reals(value)
            .iter()
            .map(|&number| {
                (!heap::object::is_na_real(number))
                    .then_some(crate::numbers::Source::F64(number))
                    .and_then(crate::numbers::convert)
            })
            .collect(),
        SexpType::Integer => values::ints(value)
            .iter()
            .map(|&number| (number != heap::object::NA_INTEGER).then_some(i64::from(number)))
            .collect(),
        SexpType::Logical if value.length() == 0 => Some(Vec::new()),
        _ => None,
    };
    match items {
        Some(items) => crate::numbers::list(&items).map(Some),
        None => Ok(None),
    }
}

/// Whether the annotation `mask` accepts `value` as it is, with no conversion; a mask of 0
/// declares nothing.
unsafe fn passes_unchanged(mask: Mask, value: Sexp) -> bool {
    mask == 0 || (admits(mask, value) && !lacks_item_type(mask, value))
}

/// Whether `value` is an empty list built without an item type (stored as `logical`, as
/// `List.map` over no items builds it) where the annotation expects `I64` items, which
/// [`converted`] then supplies.
unsafe fn lacks_item_type(mask: Mask, value: Sexp) -> bool {
    mask & I64 != 0 && mask & ARRAY != 0 && value.kind() == SexpType::Logical && value.length() == 0
}

unsafe fn failure(call: Sexp, message: String) -> crate::unwind::Unwind {
    conditions::signal_error(RError {
        message,
        call,
        class: ErrorClass::Simple,
    })
}

unsafe fn mask_at(masks: Sexp, slot: usize) -> Mask {
    values::ints(masks)
        .get(slot)
        .map_or(0, |&mask| mask as Mask)
}

unsafe fn text_at(signature: Sexp, slot: usize) -> String {
    values::string_at(signature.element(TEXTS), slot)
        .map(|text| text.into_owned())
        .unwrap_or_default()
}

unsafe fn admits(mask: Mask, value: Sexp) -> bool {
    if mask & ARRAY != 0 {
        let items = mask & !ARRAY;
        // An empty list has no item to decide its storage by, and is stored as `logical`.
        return value.is_array()
            && (items == 0 || value.length() == 0 || items & bit(value.kind()) != 0);
    }
    mask & bit(value.kind()) != 0
}

unsafe fn is_whole_double_scalar(value: Sexp) -> bool {
    value.kind() == SexpType::Real
        && !value.is_array()
        && value.attrib() == nil()
        && matches!(values::reals(value), [number] if number.is_finite() && number.fract() == 0.0)
}

/// A value's storage type as a reader of the annotation thinks of it.
unsafe fn describe(value: Sexp) -> String {
    match value.kind() {
        SexpType::List if value.is_array() => "Array".to_owned(),
        kind if value.is_array() => format!("Array<{}>", kind.name()),
        SexpType::Closure | SexpType::Builtin | SexpType::Special => "function".to_owned(),
        kind => kind.name().to_owned(),
    }
}

/// The storage types a type admits, or zero when storage alone cannot decide it.
fn mask_of(node: &SyntaxNode) -> Mask {
    match node.kind() {
        SyntaxKind::TYPE_REF => match node.first_token().as_ref().map(|token| token.text()) {
            Some("logical") => LOGICAL | SCALAR,
            Some("integer") => INTEGER | SCALAR,
            Some("double") => DOUBLE | SCALAR,
            Some("complex") => COMPLEX | SCALAR,
            Some("character") => CHARACTER | SCALAR,
            Some("raw") => RAW | SCALAR,
            Some("NULL") | Some("null") => NULL,
            Some("I64") => I64 | SCALAR,
            Some("F64") => F64 | SCALAR,
            _ => 0,
        },
        // A vector shape (`integer[]`, `integer[named]`) is not checked, only its storage.
        SyntaxKind::TYPE_VECTOR => node
            .children()
            .next()
            .map_or(0, |inner| mask_of(&inner) & !SCALAR),
        SyntaxKind::TYPE_PAREN => node.children().next().map_or(0, |inner| mask_of(&inner)),
        SyntaxKind::TYPE_UNION => {
            let mut mask = 0;
            let mut scalar = SCALAR;
            for member in node.children() {
                let member = mask_of(&member);
                // An Array member's storage overlaps a vector's, so a mixed union stays unchecked.
                if member == 0 || member & ARRAY != 0 {
                    return 0;
                }
                scalar &= member;
                mask |= member & !SCALAR;
            }
            mask | scalar
        }
        // A DataFrame is an external pointer to a table, so its columns are not in its storage,
        // and a plan or a grouping is no list either.
        SyntaxKind::TYPE_RECORD | SyntaxKind::TYPE_TUPLE
            if node.first_token().is_some_and(|token| {
                matches!(
                    token.text(),
                    "DataFrame" | "LazyFrame" | "GroupBy" | "LazyGroupBy"
                )
            }) =>
        {
            0
        }
        // A ry record or tuple is its own storage kind, not an R list.
        SyntaxKind::TYPE_RECORD | SyntaxKind::TYPE_TUPLE
            if node
                .first_token()
                .is_some_and(|token| matches!(token.text(), "Record" | "Tuple")) =>
        {
            NATIVE
        }
        SyntaxKind::TYPE_RECORD | SyntaxKind::TYPE_TUPLE | SyntaxKind::TYPE_LIST => LIST,
        SyntaxKind::TYPE_FUNCTION => FUNCTION,
        SyntaxKind::TYPE_APPLY
            if matches!(applied_name(node).as_deref(), Some("List" | "Array")) =>
        {
            let item = node
                .children()
                .find(|child| child.kind() == SyntaxKind::TYPE_ARG_LIST)
                .and_then(|arguments| arguments.children().next())
                .map_or(0, |item| mask_of(&item));
            // Records, tags, functions and nested lists are items of an R list.
            ARRAY
                | if item & (ARRAY | NATIVE | LIST | FUNCTION) != 0 {
                    LIST
                } else {
                    item & !SCALAR
                }
        }
        _ => 0,
    }
}

/// The name a generic type applies, such as `Array` in `Array<double>`.
fn applied_name(node: &SyntaxNode) -> Option<String> {
    node.children()
        .find(|child| child.kind() == SyntaxKind::NAME)
        .map(|name| name.text().to_string().trim().to_owned())
}
