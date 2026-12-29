//! The primitive and internal function table. A primitive is bound in the base environment, as
//! `.Primitive("name")` finds it; an internal hangs off its symbol, where `.Internal(name(...))`
//! finds it, as GNU R keeps it in `INTERNAL(sym)`. Builtins receive evaluated arguments,
//! specials the unevaluated ones.
//!
//! Each module that implements builtins exports a `BUILTINS` table; [`install_all`] registers
//! them, and the host adds its own with [`crate::register_builtins`].

use {
    crate::{
        interp,
        unwind::{R, error, error_in},
        values::{self, nil},
    },
    heap::{
        activity,
        object::{Sexp, SexpType},
    },
    smallvec::{SmallVec, smallvec},
    std::borrow::Cow,
    syntax::native_values::ACCEPTS_NATIVE,
};

/// How a builtin is called.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// A primitive whose arguments are evaluated first.
    Builtin,
    /// A primitive that receives its arguments unevaluated.
    Special,
    /// An internal (reached through `.Internal`) whose arguments are evaluated first.
    Internal,
    /// An internal that receives its arguments unevaluated.
    InternalSpecial,
}

/// Whether a call leaves its value visible, as GNU R's `PRINT` column says.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Visibility {
    On,
    Off,
    /// The builtin decides, by setting `interp().visible` itself.
    Keep,
}

/// Which dispatch a builtin performs before running, if its arguments are objects.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Generic {
    None,
    /// S3 and S4 dispatch on the first argument (`length`, `[`, `as.character`, ...).
    Internal,
    Ops,
    /// `%*%`, which dispatches on either operand through the `matrixOps` group.
    MatrixOps,
    Math,
    Summary,
    Complex,
}

/// One argument: its tag (`R_NilValue` when unnamed) and its value, or for a special its
/// unevaluated expression.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct Arg {
    pub tag: Sexp,
    pub value: Sexp,
}

/// What a builtin receives.
pub struct Call<'a> {
    pub call: Sexp,
    /// The primitive object being called.
    pub op: Sexp,
    pub args: &'a [Arg],
    /// The environment the call was made from, or `NULL` when it was made from the slot frame
    /// at `frame`, which has no environment yet. Read it through [`Call::env`] to hand the
    /// environment on, or [`Call::frame_index`] to read the calling frame's record.
    pub rho: Sexp,
    /// The calling frame's position in the frame stack when `rho` is `NULL`.
    pub frame: u32,
    /// The first argument when the binding this call's result is assigned to holds its only
    /// reference, as in `d <- Dict.insert(d, k, v)`: the builtin may then update it in place.
    pub reusable: Option<Sexp>,
}

impl Call<'_> {
    /// The environment the call was made from, made from the calling slot frame's slots first
    /// if it has none (`docs/src/content/docs/development/design/slot-frames.md`).
    #[inline]
    pub unsafe fn env(&self) -> R<Sexp> {
        if self.rho != nil() || self.frame == crate::NO_SLOTS {
            return Ok(self.rho);
        }
        crate::eval::frame_env(
            self.frame as usize,
            crate::eval::Reify::Builtin(self.op.primitive_index()),
        )
    }

    /// The position in the frame stack of the slot frame the call was made from, while that
    /// frame has no environment.
    pub fn slot_frame(&self) -> Option<usize> {
        (self.rho == nil()
            && self.frame != crate::NO_SLOTS
            && crate::interp().frames[self.frame as usize].env.raw() == nil())
        .then_some(self.frame as usize)
    }

    /// The position in the frame stack of the closure frame the call was made from, without
    /// giving a slot frame its environment; `None` when it was made from no closure frame.
    pub fn frame_index(&self) -> Option<usize> {
        if self.rho == nil() {
            return (self.frame != crate::NO_SLOTS).then_some(self.frame as usize);
        }
        crate::envir::frame_of(self.rho)
    }
}

pub type BuiltinFn = unsafe fn(&Call<'_>) -> R<Sexp>;

/// Whether `value` is a ry record or `I64`, which a builtin that refuses ry values raises an
/// error for, so a [`UnaryFn`] declines it.
pub unsafe fn is_native_value(value: Sexp) -> bool {
    matches!(value.kind(), SexpType::Record | SexpType::I64)
}

/// A builtin's result for one argument value when that takes no dispatch, no checks and no
/// handle scope, or `None` for the full call (see [`BuiltinDef::unary`]). The caller holds the
/// argument, in a register or under a root, until the entry returns.
pub type UnaryFn = unsafe fn(Sexp) -> R<Option<Sexp>>;

/// A builtin's result for the call and its argument values in formal order when that takes no
/// dispatch, no checks and no handle scope of its own, or `None` for the full call (see
/// [`BuiltinDef::direct`]). Most entries ignore the call, which only names the builtin's
/// context, as `.Call` needs for its traceback. An entry registered to read names
/// ([`DirectNames::Read`]) takes them from the tags of the call's argument cells, which list the
/// values one for one. The caller holds every argument value, in a register or under a root,
/// until the entry returns.
pub type DirectFn = unsafe fn(Sexp, &[Sexp]) -> R<Option<Sexp>>;

pub struct BuiltinDef {
    pub name: &'static str,
    pub kind: Kind,
    /// The number of arguments an internal takes, checked before the call; -1 for any.
    pub arity: i32,
    pub visibility: Visibility,
    pub generic: Generic,
    /// Empty arguments reach the builtin as `R_MissingArg` instead of being an error, as `[`
    /// needs for `x[, 1]`.
    pub keep_missing: bool,
    /// Whether a ry record, tuple, tag, dictionary or set may reach the builtin as a top-level
    /// argument: set by [`BuiltinDef::accepting_native`], or at registration from
    /// [`ACCEPTS_NATIVE`].
    pub accepts_native: bool,
    /// Whether the builtin updates its first argument in place when the caller owns it, so
    /// `x <- f(x, ...)` offers it through [`Call::reusable`]: set by
    /// [`BuiltinDef::reusing_first_argument`].
    pub reuses_first_argument: bool,
    /// Whether the internal is a fast-path prologue (`base_fast_paths.rs`), which a compiled
    /// body calls through [`crate::bytecode::Op::Prologue`]: set by [`BuiltinDef::prologue`].
    pub prologue: bool,
    /// Whether a call of the builtin is ry code (`own_arguments::is_own`): at registration for
    /// every builtin of ry's own packages, and by [`BuiltinDef::written_in_ry`] for one in base.
    pub own: bool,
    /// The type R code and C code see where it differs from `kind`, which says how ry calls the
    /// builtin: set by [`BuiltinDef::seen_as`] and read through [`visible_type`].
    pub seen_as: Option<SexpType>,
    /// Whether the builtin only fills in for a closure of base R in a host that never loads it:
    /// set by [`BuiltinDef::stand_in`]. `.Primitive` and the deparser do not know it.
    pub stand_in: bool,
    /// Derived from the fields above by [`register`].
    pub checks: Checks,
    pub function: BuiltinFn,
    /// The result for one untagged argument in the common case, which a compiled call tries
    /// before the full call: set by [`BuiltinDef::unary`] on builtins such as `is.null` and
    /// `length` whose call costs several times their work. It must decline every value the
    /// full call would treat differently (an object that dispatches, a ry value the builtin
    /// refuses, an ALTREP vector), and its result is visible.
    pub unary: Option<UnaryFn>,
    /// The result for non-empty arguments in the common case, which a compiled call tries before
    /// the full call, and a complex assignment tries for a replacement whose only tag is the
    /// trailing `value`: set by [`BuiltinDef::direct`]. `direct_names` decides which calls with
    /// named arguments the entry takes. Like `unary`, it must decline
    /// every value the full call treats differently (an object that dispatches, ALTREP, a ry
    /// value, an argument the full call reports an error for), and its result is visible unless
    /// the builtin is invisible. The caller releases the handles it roots.
    pub direct: Option<DirectFn>,
    /// What [`BuiltinDef::direct`] does with a call whose arguments are named.
    pub direct_names: DirectNames,
    pub object: Option<Sexp>,
    /// The symbol of `name`, set at registration so that dispatch looks methods up without
    /// hashing the name on every call.
    pub symbol: Option<Sexp>,
}

/// What a builtin's direct entry does with a call whose arguments are named.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DirectNames {
    /// The entry takes untagged arguments only, and a named one takes the full call.
    Refused,
    /// The builtin passes its arguments on by position whatever they are called, as `.Call`
    /// does ([`BuiltinDef::direct_by_position`]). The one name it reads, `PACKAGE`, takes the
    /// full call.
    Ignored,
    /// The entry reads each argument's name from the call it is given, as `list` does
    /// ([`BuiltinDef::direct_named`]).
    Read,
}

/// What a call checks before its builtin runs. The checks follow from the rest of the
/// definition, and registration derives them once, so that a call compares no names: the
/// comparisons were a fifth of the cost of calling a cheap builtin such as `length`.
#[derive(Clone, Copy)]
pub struct Checks {
    /// The call must pass exactly `arity` arguments.
    pub arity: bool,
    /// Argument names must match the formals base R records for the primitive.
    pub names: bool,
    /// How a direct call of a replacement primitive such as `class<-` copies its target first.
    pub replacement: Replacement,
    pub native: NativeArgs,
}

/// Which ry values a builtin refuses as top-level arguments.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum NativeArgs {
    Accepted,
    Refused,
    /// A single `I64` passes, as the arithmetic and comparison operators take it.
    RefusedExceptNumbers,
    /// A single `I64` passes when the first argument is an `Array`, which indexing takes it for.
    RefusedExceptArrayIndexes,
}

/// How a direct call such as `` `class<-`(x, "foo") `` copies its target, which the caller's
/// binding must keep unchanged.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Replacement {
    /// Not a replacement primitive.
    None,
    /// A replacement that writes the target's contents, which gets a shallow copy.
    Contents,
    /// A replacement that changes only attributes, as GNU R's `R_shallow_duplicate_attr`
    /// callers do: a long vector is copied under a wrapper that shares its data.
    Attributes,
}

impl Checks {
    const UNDERIVED: Checks = Checks {
        arity: false,
        names: false,
        replacement: Replacement::None,
        native: NativeArgs::Accepted,
    };

    fn of(definition: &BuiltinDef) -> Checks {
        let name = definition.name;
        Checks {
            arity: definition.arity >= 0
                && matches!(
                    definition.kind,
                    Kind::Internal | Kind::InternalSpecial | Kind::Builtin | Kind::Special
                ),
            names: matches!(definition.kind, Kind::Builtin | Kind::Special),
            replacement: match name {
                "attr<-" | "attributes<-" | "class<-" | "dimnames<-" | "names<-" | "oldClass<-" => {
                    Replacement::Attributes
                }
                "<-" | "<<-" => Replacement::None,
                _ if name.ends_with("<-") => Replacement::Contents,
                _ => Replacement::None,
            },
            native: if definition.accepts_native
                || !(matches!(definition.kind, Kind::Builtin | Kind::Internal)
                    || definition.is_dispatch_or_eval())
            {
                NativeArgs::Accepted
            } else if crate::numbers::takes_numbers(name) {
                NativeArgs::RefusedExceptNumbers
            } else if crate::arrays::indexes_by_numbers(name) {
                NativeArgs::RefusedExceptArrayIndexes
            } else {
                NativeArgs::Refused
            },
        }
    }
}

/// A table entry. The constructors below keep the tables short.
pub const fn builtin(name: &'static str, arity: i32, function: BuiltinFn) -> BuiltinDef {
    BuiltinDef {
        name,
        kind: Kind::Builtin,
        arity,
        visibility: Visibility::On,
        generic: Generic::None,
        keep_missing: false,
        accepts_native: false,
        reuses_first_argument: false,
        prologue: false,
        own: false,
        seen_as: None,
        stand_in: false,
        checks: Checks::UNDERIVED,
        function,
        unary: None,
        direct: None,
        direct_names: DirectNames::Refused,
        object: None,
        symbol: None,
    }
}

pub const fn special(name: &'static str, arity: i32, function: BuiltinFn) -> BuiltinDef {
    BuiltinDef {
        kind: Kind::Special,
        ..builtin(name, arity, function)
    }
}

pub const fn internal(name: &'static str, arity: i32, function: BuiltinFn) -> BuiltinDef {
    BuiltinDef {
        kind: Kind::Internal,
        ..builtin(name, arity, function)
    }
}

pub const fn internal_special(name: &'static str, arity: i32, function: BuiltinFn) -> BuiltinDef {
    BuiltinDef {
        kind: Kind::InternalSpecial,
        ..builtin(name, arity, function)
    }
}

impl BuiltinDef {
    /// Marks a fast-path prologue, which sets the visibility of the call it finishes itself.
    pub const fn prologue(self) -> BuiltinDef {
        BuiltinDef {
            prologue: true,
            visibility: Visibility::Keep,
            ..self
        }
    }

    pub const fn invisible(self) -> BuiltinDef {
        BuiltinDef {
            visibility: Visibility::Off,
            ..self
        }
    }

    pub const fn keep_visibility(self) -> BuiltinDef {
        BuiltinDef {
            visibility: Visibility::Keep,
            ..self
        }
    }

    pub const fn generic(self, generic: Generic) -> BuiltinDef {
        BuiltinDef { generic, ..self }
    }

    pub const fn unary(self, unary: UnaryFn) -> BuiltinDef {
        BuiltinDef {
            unary: Some(unary),
            ..self
        }
    }

    pub const fn direct(self, direct: DirectFn) -> BuiltinDef {
        BuiltinDef {
            direct: Some(direct),
            ..self
        }
    }

    pub const fn direct_by_position(self) -> BuiltinDef {
        BuiltinDef {
            direct_names: DirectNames::Ignored,
            ..self
        }
    }

    pub const fn direct_named(self) -> BuiltinDef {
        BuiltinDef {
            direct_names: DirectNames::Read,
            ..self
        }
    }

    /// GNU R's `DispatchOrEval`, for the specials `[`, `[[`, `[<-` and `[[<-`: the evaluator
    /// evaluates only the first argument before S3 dispatch, so a method receives the others as
    /// unevaluated promises, and the function itself runs on evaluated arguments as a builtin's
    /// does. `[.data.table` depends on this to evaluate `j` among the table's columns.
    pub const fn dispatch_or_eval(self) -> BuiltinDef {
        BuiltinDef {
            kind: Kind::Special,
            generic: Generic::Internal,
            keep_missing: true,
            ..self
        }
    }

    /// Whether this special is a [`BuiltinDef::dispatch_or_eval`] one.
    pub fn is_dispatch_or_eval(&self) -> bool {
        self.kind == Kind::Special && self.generic == Generic::Internal
    }

    pub const fn keep_missing(self) -> BuiltinDef {
        BuiltinDef {
            keep_missing: true,
            ..self
        }
    }

    /// Marks a builtin that takes ry values. The standard library's functions use this instead of
    /// a list in `syntax`, because their declarations in `types/std.Rtypes` already tell the
    /// checker the same fact.
    pub const fn accepting_native(self) -> BuiltinDef {
        BuiltinDef {
            accepts_native: true,
            ..self
        }
    }

    pub const fn written_in_ry(self) -> BuiltinDef {
        BuiltinDef { own: true, ..self }
    }

    /// Marks a primitive that GNU R calls the other way, such as `log`, which is a special
    /// there because it matches its arguments itself. Code that sorts primitives by `typeof`
    /// sees GNU R's answer.
    pub const fn seen_as(self, seen_as: SexpType) -> BuiltinDef {
        BuiltinDef {
            seen_as: Some(seen_as),
            ..self
        }
    }

    pub const fn stand_in(self) -> BuiltinDef {
        BuiltinDef {
            stand_in: true,
            ..self
        }
    }

    pub const fn reusing_first_argument(self) -> BuiltinDef {
        BuiltinDef {
            reuses_first_argument: true,
            ..self
        }
    }

    pub fn is_internal(&self) -> bool {
        matches!(self.kind, Kind::Internal | Kind::InternalSpecial)
    }

    fn copy(&self) -> BuiltinDef {
        BuiltinDef {
            name: self.name,
            kind: self.kind,
            arity: self.arity,
            prologue: self.prologue,
            visibility: self.visibility,
            generic: self.generic,
            keep_missing: self.keep_missing,
            accepts_native: self.accepts_native,
            reuses_first_argument: self.reuses_first_argument,
            own: self.own,
            seen_as: self.seen_as,
            stand_in: self.stand_in,
            checks: self.checks,
            function: self.function,
            unary: self.unary,
            direct: self.direct,
            direct_names: self.direct_names,
            object: self.object,
            symbol: self.symbol,
        }
    }
}

pub(crate) unsafe fn install_all() {
    let mut seen = rustc_hash::FxHashSet::default();
    let library = crate::standard_library::BUILTINS;
    let mut package_ry = None;
    for table in [
        crate::eval::BUILTINS,
        crate::envir::BUILTINS,
        crate::conditions::BUILTINS,
        crate::dispatch::BUILTINS,
        crate::methods_core::BUILTINS,
        crate::base_fast_paths::BUILTINS,
        crate::package_fast_paths::BUILTINS,
        crate::arith::BUILTINS,
        crate::linalg::BUILTINS,
        crate::coerce::BUILTINS,
        crate::subset::BUILTINS,
        crate::attribute_access::BUILTINS,
        crate::combine::BUILTINS,
        crate::strings::BUILTINS,
        crate::approximate::BUILTINS,
        crate::print::BUILTINS,
        crate::format::BUILTINS,
        crate::deparse::BUILTINS,
        crate::sort::BUILTINS,
        crate::random::BUILTINS,
        crate::distributions::BUILTINS,
        crate::serialize::BUILTINS,
        crate::connections::BUILTINS,
        crate::system::BUILTINS,
        crate::profile_summary::BUILTINS,
        crate::lower::BUILTINS,
        crate::bytecode::BUILTINS,
        crate::code_image::BUILTINS,
        crate::session::BUILTINS,
        crate::native::BUILTINS,
        crate::utils::BUILTINS,
        crate::records::BUILTINS,
        crate::arrays::BUILTINS,
        crate::replay::BUILTINS,
        library,
    ] {
        // `register` lets a later definition replace an earlier one, which the host relies on;
        // within the interpreter's own tables a repeated name is a stale copy shadowing the real
        // one, so it is a bug to catch at start-up.
        for definition in table {
            assert!(
                seen.insert((definition.name, definition.is_internal())),
                "`{}` is defined twice in the interpreter's builtin tables",
                definition.name
            );
        }
        // ry's own values, tables and standard library live in `package:ry`, not base, so that
        // plain R code which never names them sees exactly GNU R's base namespace.
        if [library, crate::records::BUILTINS]
            .iter()
            .any(|own| std::ptr::eq(table, *own))
        {
            register_in(
                table,
                *package_ry.get_or_insert_with(|| crate::standard_library::attach()),
            );
        } else {
            register(table);
        }
    }
    for name in ACCEPTS_NATIVE {
        assert!(
            seen.contains(&(*name, false)) || seen.contains(&(*name, true)),
            "`{name}` is listed as accepting ry values but is not a builtin"
        );
    }
}

pub(crate) unsafe fn register(definitions: &[BuiltinDef]) {
    register_in(definitions, crate::heap().known().base_env);
}

/// Registers `definitions`, binding the primitives in `package:ry`.
pub(crate) unsafe fn register_own(definitions: &[BuiltinDef]) {
    let env = interp()
        .builtins_env
        .unwrap_or_else(|| panic!("`package:ry` exists once the interpreter is installed"));
    register_in(definitions, env);
}

pub(crate) unsafe fn assert_undefined(definitions: &[BuiltinDef]) {
    for definition in definitions {
        let key = index_key(definition.name, definition.is_internal());
        assert!(
            !interp().builtin_index.contains_key(key),
            "`{}` is defined twice in the builtin tables",
            definition.name
        );
    }
}

/// Registers `definitions`, binding the primitives in `env`.
unsafe fn register_in(definitions: &[BuiltinDef], env: Sexp) {
    let heap = crate::heap();
    let own = env != heap.known().base_env;
    heap.inhibit_collection();
    for definition in definitions {
        let key = index_key(definition.name, definition.is_internal());
        let state = interp();
        if let Some(&index) = state.builtin_index.get(key) {
            let existing = &mut state.builtins[index as usize];
            let object = existing.object;
            let symbol = existing.symbol;
            *existing = definition.copy();
            existing.symbol = symbol;
            existing.accepts_native =
                definition.accepts_native || ACCEPTS_NATIVE.contains(&definition.name);
            existing.own = own || definition.own;
            existing.checks = Checks::of(existing);
            existing.object = object;
            continue;
        }
        assert!(
            state.builtins.len() < activity::BUILTIN_SLOTS,
            "more builtins than a profile summary has counters for"
        );
        let index = state.builtins.len() as u32;
        let object_kind = match definition.kind {
            Kind::Builtin | Kind::Internal => SexpType::Builtin,
            Kind::Special | Kind::InternalSpecial => SexpType::Special,
        };
        let object = heap
            .alloc_primitive(object_kind, index)
            .unwrap_or_else(|failure| panic!("cannot create `{}`: {failure}", definition.name));
        // A primitive lives as long as the session, so the heap's global roots keep it instead of
        // a trace over every builtin on each collection.
        heap.add_global_root(object);
        let symbol = heap
            .install(definition.name.as_bytes())
            .unwrap_or_else(|failure| panic!("cannot install `{}`: {failure}", definition.name));
        if definition.is_internal() {
            heap.set_tag(symbol, object);
        } else {
            heap.define(env, symbol, object)
                .unwrap_or_else(|failure| panic!("cannot bind `{}`: {failure}", definition.name));
        }
        let mut entry = definition.copy();
        entry.accepts_native =
            definition.accepts_native || ACCEPTS_NATIVE.contains(&definition.name);
        entry.own = own || definition.own;
        entry.checks = Checks::of(&entry);
        entry.object = Some(object);
        entry.symbol = Some(symbol);
        state.builtins.push(entry);
        state.builtin_index.insert(key, index);
    }
    heap.allow_collection();
}

/// Internals and primitives share one index map, so an internal's key carries a marker that no
/// R name contains.
fn index_key(name: &'static str, internal: bool) -> &'static str {
    if internal {
        // Leaked once per internal name at registration, which is bounded by the table size.
        Box::leak(format!("\u{1}{name}").into_boxed_str())
    } else {
        name
    }
}

/// The type of `object` as `typeof`, `TYPEOF` and a serialized stream report it.
#[inline]
pub unsafe fn visible_type(object: Sexp) -> SexpType {
    let kind = object.kind();
    if !matches!(kind, SexpType::Builtin | SexpType::Special) {
        return kind;
    }
    interp()
        .builtin(object.primitive_index())
        .and_then(|definition| definition.seen_as)
        .unwrap_or(kind)
}

/// The internal function `.Internal(name(...))` calls, if any.
pub unsafe fn internal_function(symbol: Sexp) -> Option<Sexp> {
    let object = symbol.tag();
    matches!(object.kind(), SexpType::Builtin | SexpType::Special).then_some(object)
}

/// The primitive named `name`, as `.Primitive` returns it.
pub unsafe fn primitive(name: &str) -> Option<Sexp> {
    let interp = interp();
    let &index = interp.builtin_index.get(name)?;
    let definition = &interp.builtins[index as usize];
    definition.object.filter(|_| !definition.stand_in)
}

impl Call<'_> {
    pub fn len(&self) -> usize {
        self.args.len()
    }

    pub fn is_empty(&self) -> bool {
        self.args.is_empty()
    }

    /// Argument `index`'s value, or `NULL` when there are fewer arguments.
    pub fn arg(&self, index: usize) -> Sexp {
        self.args.get(index).map_or_else(nil, |arg| arg.value)
    }

    pub fn name(&self) -> &'static str {
        // SAFETY: `op` is a live primitive object.
        unsafe { values::primitive_name(self.op) }
    }

    /// An error reported against this call.
    pub fn error(&self, message: impl Into<String>) -> crate::unwind::Unwind {
        error_in(self.call, message)
    }

    /// Checks the argument count against `count`, with GNU R's message.
    pub fn check_arity(&self, count: usize) -> R<()> {
        if self.args.len() != count {
            return Err(self.error(format!(
                "{} argument{} passed to '{}' which requires {count}",
                self.args.len(),
                if self.args.len() == 1 { "" } else { "s" },
                self.name()
            )));
        }
        Ok(())
    }

    /// Matches the arguments to `formals` the way a closure would (exact, partial, then
    /// positional), for the primitives that take named arguments. A `...` formal collects the
    /// rest, which are returned separately.
    pub unsafe fn match_args(&self, formals: &[&str]) -> R<(Matched, Vec<Arg>)> {
        match_builtin_args(self.call, self.args, formals)
    }
}

/// The values a builtin's arguments matched, one per formal, `None` where none did.
pub type Matched = SmallVec<[Option<Sexp>; 8]>;

/// Argument matching for builtins: the same three passes as closures, over `Arg`s.
pub unsafe fn match_builtin_args(
    call: Sexp,
    args: &[Arg],
    formals: &[&str],
) -> R<(Matched, Vec<Arg>)> {
    let mut matched: Matched = smallvec![None; formals.len()];
    // Without names only the positional pass matches: the arguments fill the formals before
    // `...` in order, and the rest go to `...`.
    let named =
        |arg: &Arg| arg.tag.kind() == SexpType::Symbol && !values::symbol_name(arg.tag).is_empty();
    if !args.iter().any(named) {
        let positional = formals
            .iter()
            .take_while(|formal| **formal != "...")
            .count();
        if positional < formals.len() || args.len() <= positional {
            let mut rest = Vec::new();
            for (position, arg) in args.iter().enumerate() {
                match matched.get_mut(position) {
                    Some(slot) if position < positional => *slot = Some(arg.value),
                    _ => rest.push(*arg),
                }
            }
            return Ok((matched, rest));
        }
    }
    // One bit per argument, set once a formal has taken it.
    let mut used: SmallVec<[u64; 1]> = smallvec![0; args.len().div_ceil(64)];
    let is_used = |used: &[u64], index: usize| used[index / 64] & (1 << (index % 64)) != 0;
    let mark = |used: &mut [u64], index: usize| used[index / 64] |= 1 << (index % 64);
    let dots = formals.iter().position(|formal| *formal == "...");
    let names: SmallVec<[Option<Cow<'_, str>>; 8]> = args
        .iter()
        .map(|arg| {
            (arg.tag.kind() == SexpType::Symbol)
                .then(|| values::symbol_name(arg.tag))
                .filter(|name| !name.is_empty())
        })
        .collect();
    for (formal_index, formal) in formals.iter().enumerate() {
        if *formal == "..." {
            continue;
        }
        for (arg_index, name) in names.iter().enumerate() {
            if !is_used(&used, arg_index) && name.as_deref() == Some(*formal) {
                if matched[formal_index].is_some() {
                    return Err(error_in(
                        call,
                        format!(
                            "formal argument \"{formal}\" matched by multiple actual arguments"
                        ),
                    ));
                }
                matched[formal_index] = Some(args[arg_index].value);
                mark(&mut used, arg_index);
            }
        }
    }
    for (formal_index, formal) in formals.iter().enumerate() {
        if *formal == "..." {
            break;
        }
        if matched[formal_index].is_some() {
            continue;
        }
        for (arg_index, name) in names.iter().enumerate() {
            if !is_used(&used, arg_index)
                && let Some(name) = name
                && formal.starts_with(name.as_ref())
            {
                matched[formal_index] = Some(args[arg_index].value);
                mark(&mut used, arg_index);
                break;
            }
        }
    }
    let mut rest = Vec::new();
    let mut formal_index = 0;
    for (arg_index, arg) in args.iter().enumerate() {
        if is_used(&used, arg_index) {
            continue;
        }
        if names[arg_index].is_some() {
            if dots.is_some() {
                rest.push(*arg);
                continue;
            }
            return Err(error_in(
                call,
                format!(
                    "unused argument {}",
                    crate::deparse::unused_arguments(&[(names[arg_index].as_deref(), arg.value)])
                ),
            ));
        }
        // An empty argument matched by name leaves its formal to a positional one, as for a
        // closure (`eval::match_plan`).
        while formal_index < formals.len()
            && (present(matched[formal_index]).is_some() || formals[formal_index] == "...")
        {
            if formals[formal_index] == "..." {
                break;
            }
            formal_index += 1;
        }
        if formal_index < formals.len() && formals[formal_index] != "..." {
            matched[formal_index] = Some(arg.value);
            formal_index += 1;
        } else if dots.is_some() {
            rest.push(*arg);
        } else {
            return Err(error_in(
                call,
                format!(
                    "unused argument {}",
                    crate::deparse::unused_arguments(&[(None, arg.value)])
                ),
            ));
        }
    }
    Ok((matched, rest))
}

/// A missing argument has the value `R_MissingArg`; this reads one as `None`.
pub unsafe fn present(value: Option<Sexp>) -> Option<Sexp> {
    value.filter(|&value| value != values::missing_arg())
}

pub unsafe fn require(value: Option<Sexp>, name: &str) -> R<Sexp> {
    present(value).ok_or_else(|| error(format!("argument \"{name}\" is missing, with no default")))
}
