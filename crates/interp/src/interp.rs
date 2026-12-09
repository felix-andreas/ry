//! ry's R interpreter. R source becomes R language objects (`lower`), exactly as GNU R's parser
//! builds them, because `quote`, `substitute`, `deparse`, `body` and `match.call` expose them.
//! Closures run through a tier-0 bytecode interpreter (`bytecode`) with inline caches and type
//! feedback, which falls back to the language-object evaluator (`eval`) for anything it does not
//! compile. Base R's primitives and internals are Rust (`builtins` and the modules it lists); base
//! R's R code is loaded at runtime from the user's GNU R installation (`session`).
//!
//! The interpreter does not own the heap. Whoever does (the `libr` crate, or a test harness)
//! hands it over with [`install`] and registers the services that need native code, such as
//! `.Call`, as extra builtins with [`register_builtins`]. R's API is single-threaded, so the
//! interpreter state is one process-wide value, as GNU R's is.
//!
//! **Rooting.** Every value the interpreter allocates or evaluates is rooted in the heap's handle
//! stack, and every builtin call, closure call and loop iteration runs in a handle scope that
//! truncates the stack on exit and re-roots its result ([`scope`]). A Rust local therefore stays
//! alive for as long as the scope that produced it, and builtins can be written without manual
//! protection.

// The interpreter dereferences raw handles everywhere, so an `unsafe` block inside each
// `unsafe fn` would only add noise.
#![allow(unsafe_op_in_unsafe_fn)]
// Every `unsafe fn` here has one contract: the handles it takes are live objects of this heap.
#![allow(clippy::missing_safety_doc)]
// The bytecode interpreter's op handlers chain with guaranteed tail calls (`become`), which is
// what keeps its state in registers between instructions. The toolchain is a pinned nightly.
#![feature(explicit_tail_calls)]
#![cfg_attr(unix, feature(unix_mkfifo))]
#![allow(incomplete_features)]
// Numeric ports (loess, splines, fft, linpack) keep the reference algorithms' index-based loops and
// literal constants so they stay comparable line by line with the C and Fortran originals, and the
// byte-level readers keep explicit chunk sizes.
#![allow(
    clippy::needless_range_loop,
    clippy::manual_memcpy,
    clippy::excessive_precision,
    clippy::explicit_counter_loop,
    clippy::neg_cmp_op_on_partial_ord,
    clippy::int_plus_one,
    clippy::manual_range_contains,
    clippy::assign_op_pattern,
    clippy::chunks_exact_to_as_chunks,
    clippy::type_complexity
)]

pub mod ahead;
pub mod annotations;
pub mod apply_results;
mod approximate;
pub mod arith;
pub mod arrays;
pub mod attribute_access;
pub mod base_fast_paths;
pub mod builtin_libraries;
pub mod builtins;
pub mod bytecode;
mod callgrind;
pub mod capture;
pub mod code_image;
pub mod coerce;
pub mod combine;
pub mod conditions;
pub mod connections;
pub mod console_server;
pub mod crash;
pub mod debugger;
pub mod deparse;
pub mod dispatch;
pub mod distributions;
pub mod effects;
pub mod element_access;
pub mod envir;
pub mod eval;
pub mod extensions;
pub mod file_removal;
#[cfg(unix)]
pub mod fork;
pub mod format;
pub mod handles;
pub mod help_server;
pub mod http;
pub mod image;
pub mod kernels;
pub mod latex;
pub mod linalg;
pub mod lower;
#[path = "../../rcmd/src/makeconf.rs"]
mod makeconf;
pub mod methods;
pub mod methods_core;
pub mod moves;
pub mod native;
pub mod numbers;
mod package_fast_paths;
pub mod parallel;
pub mod parse_data;
mod pcre;
pub mod platform;
pub mod print;
pub mod profile_summary;
pub mod random;
pub mod rd;
pub mod records;
pub mod replay;
pub mod serialize;
pub mod session;
pub mod sort;
pub mod standard_library;
pub mod strings;
pub mod subset;
pub mod system;
pub mod testing;
pub mod time_limits;
pub mod tools;
mod tre;
pub mod unwind;
pub mod utils;
pub mod values;

pub use {
    crate::unwind::{Jump, RError},
    numeric::{linpack, long_double, rmath, vector_math},
};
use {
    crate::{
        base_fast_paths::{Entry, RoutinePlan},
        builtins::{Arg, BuiltinDef, Kind},
        conditions::{Handler, HandlerStack, RestartStack},
        handles::{Alt, Chars, Cx, Held, Local, Owned},
        unwind::{R, Unwind},
    },
    heap::{
        Heap, Liveness, Marker, RootSource, activity,
        object::{NA_INTEGER, Sexp, SexpType},
    },
    rustc_hash::FxHashMap,
    std::{cell::UnsafeCell, rc::Rc},
    thin_vec::ThinVec,
};

/// One closure call: GNU R's function context.
pub struct Frame {
    /// The call as written, which `sys.call` returns.
    pub call: Held,
    pub function: Held,
    /// The environment the closure body runs in. A slot frame (see [`Frame::slots`]) runs in
    /// its slots and holds `NULL` here until one of its variables moves into a binding cell of
    /// [`Frame::pending`], which is its environment from then on. Read it through
    /// [`eval::frame_env`] wherever the environment is handed on.
    pub env: Held,
    /// The environment the call was evaluated in, which `parent.frame` returns, or `NULL` when
    /// the caller is a slot frame that had no environment when it made the call: the caller is
    /// then the frame at [`Frame::caller`] ([`eval::frame_sys_parent`]).
    pub sys_parent: Held,
    /// For a slot frame, the register that holds its environment once it has one, followed by
    /// its slots (`docs/src/content/docs/development/design/slot-frames.md`); [`NO_SLOTS`] for
    /// a frame that has an environment from the start.
    pub slots: u32,
    /// For a slot frame, bit `i` is set while formal `i` is missing (`missing()`).
    pub missing: u64,
    /// The position of the frame the call was made from when [`Frame::sys_parent`] is `NULL`.
    /// Promise code runs in its caller's slots while deeper frames are live, so the caller is
    /// not always the frame just below.
    pub caller: u32,
    /// The environment that stands for a slot frame, made the first time anything asks for it:
    /// promises and closures of the frame name it, and `environment()`, `parent.frame()` and
    /// `sys.frame()` return it. It binds nothing while every variable is in its slot
    /// ([`heap::object::gp::PENDING_FRAME`]), takes a variable into a binding cell when
    /// something reads that variable through it ([`heap::object::gp::PARTIAL_FRAME`], from when
    /// it is [`Frame::env`] too), and takes them all if it outlives the frame.
    pub pending: Held,
    pub role: FrameRole,
    /// The number of what last asked for the slot frame's environment ([`eval::Site`]), while a
    /// profile summary is collected; [`NOT_REIFIED`] otherwise.
    pub reified_by: u32,
    /// Where the call's arguments (values or promises, with the tags the call gave them) start
    /// in [`Interp::frame_args`]; they run up to the next frame's start. `sys.function`'s
    /// pairlist of them is built only when dispatch asks for it, so a call allocates none.
    pub args: u32,
    /// `on.exit` expressions, in the order they run. A thin vector is one word and allocates
    /// nothing while empty, which keeps the frame small enough to copy without a `memcpy` call.
    pub on_exit: ThinVec<Held>,
    pub handlers: HandlerStack,
    pub restarts: RestartStack,
    /// The srcref current when the call was made (`R_Srcref`), which `sys.call` and `traceback`
    /// attach to the call, and which is current again once the call returns.
    pub srcref: Held,
    /// Where this call's entries in [`Interp::method_vars`] start; they run up to the next
    /// frame's start.
    pub method_vars: u32,
    /// Where this call's entries in [`Interp::frame_closures`] start.
    pub closures: u32,
    /// The handle stack's height when the frame is pushed: [`eval::leave`] releases what the
    /// call rooted, its default promises included, down to it.
    pub handle_mark: u32,
    /// [`Interp::slot_owner`] when the frame was pushed, which [`eval::leave`] restores.
    pub previous_owner: u32,
    /// [`Interp::references_used`] when the frame was pushed: the argument references a slot
    /// frame makes for its own defaults sit from here up, and go back to the pool when the
    /// frame returns.
    pub references: u32,
}

impl Frame {
    /// Whether `env` is this frame's environment, which for a slot frame is the one that
    /// stands for it whether or not it binds anything yet.
    pub fn owns(&self, env: Sexp) -> bool {
        // The pending slot holds `NULL` until the frame's environment is made.
        self.env.raw() == env || (self.pending.raw() == env && env != values::nil())
    }
}

/// The attached debugger, if any. A call's fast path tests [`activity::hooks`] instead of
/// this field, so the slot is written only through [`DebuggerSlot::set`] and
/// [`DebuggerSlot::take`], which keep the [`activity::DEBUGGER`] bit equal to whether it is
/// occupied.
pub struct DebuggerSlot(Option<Box<debugger::Adapter>>);

impl DebuggerSlot {
    pub fn set(&mut self, adapter: Option<Box<debugger::Adapter>>) {
        activity::set_hook(activity::DEBUGGER, adapter.is_some());
        self.0 = adapter;
    }

    pub fn take(&mut self) -> Option<Box<debugger::Adapter>> {
        activity::set_hook(activity::DEBUGGER, false);
        self.0.take()
    }

    pub fn as_mut(&mut self) -> Option<&mut Box<debugger::Adapter>> {
        self.0.as_mut()
    }
}

impl std::ops::Deref for DebuggerSlot {
    type Target = Option<Box<debugger::Adapter>>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Says whether the session defines S4, R6 and reference classes ([`Interp::object_systems`]),
/// keeping the [`activity::NO_OBJECT_SYSTEMS`] bit that a call's fast path tests in step.
pub fn set_object_systems(allowed: bool) {
    interp().object_systems = allowed;
    activity::set_hook(activity::NO_OBJECT_SYSTEMS, !allowed);
}

/// The bits of [`activity::hooks`] that stand for interpreter state, computed from that state:
/// what the word must hold, apart from the profiling bits.
pub fn observer_bits() -> u8 {
    let state = interp();
    (if state.debugger.is_some() {
        activity::DEBUGGER
    } else {
        0
    }) | (if moves::tracking() {
        activity::MOVES
    } else {
        0
    }) | (if state.object_systems {
        0
    } else {
        activity::NO_OBJECT_SYSTEMS
    })
}

// A closure call hands its frame to `FrameStack::push` by value. Up to 128 bytes that move is a
// few vector moves; above that it becomes a `memcpy` call on every call.
const _: () = assert!(std::mem::size_of::<Frame>() <= 128);

/// The frames of the closure calls in progress, innermost last. A frame is written into its slot
/// and popped by lowering the depth, so a call never moves one out: a slot above the depth stays
/// allocated and owns nothing, because popping takes its `on.exit` list and condition stacks,
/// and the next call writes over it. Reads see the live frames as a slice.
pub struct FrameStack {
    slots: Vec<Frame>,
    /// How many slots hold live frames; never more than `slots.len()`.
    depth: usize,
}

impl FrameStack {
    pub const fn new() -> Self {
        Self {
            slots: Vec::new(),
            depth: 0,
        }
    }

    pub fn push(&mut self, frame: Frame) {
        self.push_with(|| frame);
    }

    /// Pushes the frame `build` makes. The slot is found first, so the frame is built in it
    /// rather than on the stack and copied.
    #[inline(always)]
    pub fn push_with(&mut self, build: impl FnOnce() -> Frame) {
        match self.slots.get_mut(self.depth) {
            // A slot above the depth owns nothing, so it is overwritten without being dropped.
            Some(slot) => unsafe { std::ptr::write(slot, build()) },
            None => self.slots.push(build()),
        }
        self.depth += 1;
    }

    /// Pops the top frame and hands back its condition stacks; read its other fields first. The
    /// frame's slot is left in place for the next call to write over.
    #[inline(always)]
    pub fn pop(&mut self) -> Option<(HandlerStack, RestartStack)> {
        let depth = self.depth.checked_sub(1)?;
        let frame = self.slots.get_mut(depth)?;
        self.depth = depth;
        if !frame.on_exit.is_empty() {
            frame.on_exit = ThinVec::new();
        }
        Some((frame.handlers.take(), frame.restarts.take()))
    }

    /// Keeps the first `depth` frames, releasing what the others own.
    pub fn truncate(&mut self, depth: usize) {
        if depth >= self.depth {
            return;
        }
        if let Some(popped) = self.slots.get_mut(depth..self.depth) {
            for frame in popped {
                release(frame);
            }
        }
        self.depth = depth;
    }

    pub fn clear(&mut self) {
        self.truncate(0);
    }

    /// The frames' address and count for a crash report, which reads them without trusting
    /// either: the count never exceeds the allocated slots, as the report must tolerate a
    /// corrupted stack.
    pub fn crash_view(&self) -> (*const Frame, usize) {
        (self.slots.as_ptr(), self.depth.min(self.slots.len()))
    }
}

impl Default for FrameStack {
    fn default() -> Self {
        Self::new()
    }
}

/// Drops what a popped frame owns, leaving only plain values in its slot.
#[inline(always)]
fn release(frame: &mut Frame) {
    if !frame.on_exit.is_empty() {
        frame.on_exit = ThinVec::new();
    }
    frame.handlers = None;
    frame.restarts = None;
}

impl std::ops::Deref for FrameStack {
    type Target = [Frame];

    #[inline(always)]
    fn deref(&self) -> &[Frame] {
        // `depth` never exceeds `slots.len()`.
        unsafe { self.slots.get_unchecked(..self.depth) }
    }
}

impl std::ops::DerefMut for FrameStack {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut [Frame] {
        unsafe { self.slots.get_unchecked_mut(..self.depth) }
    }
}

impl<'a> IntoIterator for &'a FrameStack {
    type Item = &'a Frame;
    type IntoIter = std::slice::Iter<'a, Frame>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a> IntoIterator for &'a mut FrameStack {
    type Item = &'a mut Frame;
    type IntoIter = std::slice::IterMut<'a, Frame>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}

/// [`Frame::slots`] of a frame that keeps its variables in an environment.
pub const NO_SLOTS: u32 = u32::MAX;

/// What a [`Frame`] stands for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FrameRole {
    /// A closure call that runs the closure's body.
    Call,
    /// A closure call [`crate::eval::run_inlined`] runs without the closure's body, as for
    /// `do.call`: its slots hold the values of arguments that the generic path would have bound
    /// as promises, so a variable that moves into a binding cell is wrapped as one.
    Inlined,
    /// The context of a builtin's own call, which `sys.call()` shows and no closure runs in:
    /// `eval`'s, which holds the builtin, and an internal dispatch's, which holds the method
    /// whose own frame follows.
    Context,
}

/// [`Frame::reified_by`] of a frame nothing asked the environment of.
pub const NOT_REIFIED: u32 = u32::MAX;

/// The arguments of the frame at `index` (zero-based), as the call passed them.
pub fn frame_args(state: &Interp, index: usize) -> &[Arg] {
    let Some(frame) = state.frames.get(index) else {
        return &[];
    };
    let end = state
        .frames
        .get(index + 1)
        .map_or(state.frame_args.len(), |next| next.args as usize);
    state
        .frame_args
        .get(frame.args as usize..end)
        .unwrap_or(&[])
}

/// The S3 dispatch variables (`.Generic` and its kin) of the method slot frame at `index`,
/// which its environment binds once it has one.
pub fn method_vars(state: &Interp, index: usize) -> &[(Sexp, Sexp)] {
    let Some(frame) = state.frames.get(index) else {
        return &[];
    };
    let end = state
        .frames
        .get(index + 1)
        .map_or(state.method_vars.len(), |next| next.method_vars as usize);
    state
        .method_vars
        .get(frame.method_vars as usize..end)
        .unwrap_or(&[])
}

/// Where the closures that the slot frame at `owner` made over its environment sit in
/// [`Interp::pending_closures`]. The list is ordered by frame, and the frame that asks is
/// nearly always the innermost one with any, so the search runs from the end.
pub fn pending_closures_of(closures: &[(u32, Sexp)], owner: usize) -> std::ops::Range<usize> {
    let end = closures.len()
        - closures
            .iter()
            .rev()
            .take_while(|&&(frame, _)| frame as usize > owner)
            .count();
    let start = end
        - closures[..end]
            .iter()
            .rev()
            .take_while(|&&(frame, _)| frame as usize == owner)
            .count();
    start..end
}

/// Forgets the closures over the environments of the slot frames at `depth` and above
/// ([`Interp::pending_closures`]), which are popping.
#[inline(always)]
pub fn forget_pending_closures(state: &mut Interp, depth: usize) {
    while let Some(&(owner, _)) = state.pending_closures.last()
        && owner as usize >= depth
    {
        state.pending_closures.pop();
    }
}

/// Keeps the first `depth` frames and drops the rest with their arguments.
#[inline(always)]
pub fn truncate_frames(state: &mut Interp, depth: usize) {
    if activity::sample_ticked() {
        resolve_samples_before_truncating(state);
    }
    if let Some(frame) = state.frames.get(depth) {
        state.frame_args.truncate(frame.args as usize);
        state.method_vars.truncate(frame.method_vars as usize);
    }
    forget_pending_closures(state, depth);
    state.frames.truncate(depth);
    // An unwind to top level skips the releases of the calls it leaves, so their argument
    // references go back to the pool here, cleared, or the pool would keep what they held.
    if depth == 0 {
        bytecode::forget_resumes(&mut state.bytecode);
    }
    if depth == 0 && state.references_used != 0 {
        // SAFETY: `state` is the interpreter's own state, which `release_references` reads
        // through `interp()`, and it is not used after this call.
        unsafe { eval::release_references(0) };
    }
}

/// Files the profile summary's waiting samples under the frames as they stand, before any is
/// dropped.
#[cold]
#[inline(never)]
fn resolve_samples_before_truncating(state: &Interp) {
    // SAFETY: `state` is the interpreter's own state, which the reader reaches through
    // `interp()`, and every frame it reads is live until the caller truncates.
    unsafe { profile_summary::resolve_samples(state.frames.len()) };
}

/// A call that creates more closures than this, such as a loop of `lapply(x, function(i) ...)`,
/// keeps its frame for a collection to free, which bounds what the list roots.
pub const FRAME_CLOSURES: usize = 16;

/// Services the heap's owner provides because they need native code or process-wide state the
/// interpreter does not own. Each has a working default, so a test harness needs none.
#[derive(Clone, Copy)]
pub struct Hooks {
    /// Writes console output: the text, and whether it is error output.
    pub write_console: fn(&[u8], bool),
    /// Materializes an ALTREP vector into an ordinary one.
    pub materialize_altrep: for<'s> fn(&mut Cx<'s>, Local<'s, Alt>) -> R<Local<'s>>,
    /// An ordinary vector to read an ALTREP vector's elements from: the one its class keeps
    /// them in when there is one, which may carry other attributes and must not be written or
    /// kept, and a copy otherwise.
    pub altrep_storage: for<'s> fn(&mut Cx<'s>, Local<'s, Alt>) -> R<Local<'s>>,
    /// An ALTREP vector's length, from its class's `Length` method.
    pub altrep_length: fn(&mut Cx<'_>, Local<'_, Alt>) -> R<usize>,
    /// A compact sequence (GNU R's `compact_intseq` or `compact_realseq`) of an integer or
    /// double kind, a length, a first element and an increment of 1 or -1, or `None` when the
    /// host has no compact sequences.
    pub compact_sequence:
        for<'s> fn(&mut Cx<'s>, SexpType, usize, f64, f64) -> R<Option<Local<'s>>>,
    /// An ALTREP vector's read-only data pointer, from its class's `Dataptr` method, or `None`
    /// when the class has none. A class may expand into storage it keeps, as compact sequences
    /// do, so repeated reads do not copy the vector each time.
    pub altrep_dataptr: fn(&mut Cx<'_>, Local<'_, Alt>) -> R<Option<*const u8>>,
    /// GNU R's `DATAPTR_OR_NULL`: an ALTREP vector's data when its class holds it already, as a
    /// wrapper does, without expanding or copying anything, or `None`.
    pub altrep_dataptr_or_null: fn(&mut Cx<'_>, Local<'_, Alt>) -> R<Option<*const u8>>,
    /// Element `index` of an integer or logical ALTREP vector, from its class's `Elt` method,
    /// so that reading a few elements of a compact sequence never expands it.
    pub altrep_int_elt: fn(&mut Cx<'_>, Local<'_, Alt>, usize) -> R<i32>,
    /// Element `index` of a double ALTREP vector, from its class's `Elt` method.
    pub altrep_real_elt: fn(&mut Cx<'_>, Local<'_, Alt>, usize) -> R<f64>,
    /// Element `index` of a character ALTREP vector, a `CHARSXP` from its class's `Elt` method,
    /// so that reading one string of a deferred string vector converts only that element.
    pub altrep_string_elt: for<'s> fn(&mut Cx<'s>, Local<'s, Alt>, usize) -> R<Local<'s, Chars>>,
    /// An integer or double ALTREP vector's `sum`, `min` or `max` with the given `na.rm`, from
    /// its class's `Sum`, `Min` or `Max` method, or `None` when the class has no answer.
    pub altrep_summary:
        for<'s> fn(&mut Cx<'s>, Local<'s, Alt>, AltrepSummary, bool) -> R<Option<Local<'s>>>,
    /// Whether an ALTREP vector's class defines `Extract_subset`, so that `x[i]` hands it the
    /// selection instead of reading the elements.
    pub altrep_extracts_subsets: fn(Local<'_, Alt>) -> bool,
    /// `x[i]` of an ALTREP vector from its class's `Extract_subset`, given GNU R's subscript (an
    /// integer or double vector of 1-based positions) and the call, or `None` when the method
    /// declines and the interpreter selects the elements itself.
    pub altrep_extract_subset:
        for<'s> fn(&mut Cx<'s>, Local<'s, Alt>, Local<'s>, Local<'s>) -> R<Option<Local<'s>>>,
    /// An ALTREP vector's `*_IS_SORTED` and `*_NO_NA` metadata, GNU R's sortedness enum
    /// (`NA_INTEGER` when unknown) and whether it knows the vector holds no missing value.
    pub altrep_sortedness: fn(&mut Cx<'_>, Local<'_, Alt>) -> R<(i32, bool)>,
    /// `as.character` of an integer or double vector without attributes as a vector that
    /// converts each element when it is read, or `None` when the host has no such class.
    pub defer_strings: for<'s> fn(&mut Cx<'s>, Local<'s>) -> R<Option<Local<'s>>>,
    /// A character vector of usable strings (UTF-8, no `NA`) as one over a typed-core list of
    /// them, which typed code takes without converting, or `None` where sharing gains nothing,
    /// such as for a short vector, or when the host has no such class.
    pub share_strings: for<'s> fn(&mut Cx<'s>, Local<'s>) -> R<Option<Local<'s>>>,
    /// GNU R's `R_tryWrap` for an integer, logical, double, complex, raw or character vector:
    /// a wrapper that shares the data until something writes, or a copy when the host has no
    /// wrapper classes.
    pub altrep_wrap: for<'s> fn(&mut Cx<'s>, Local<'s>) -> R<Local<'s>>,
    /// GNU R's `R_tryUnwrap`: the data under a wrapper that vouches for nothing and that only
    /// its binding holds, with the wrapper's attributes moved onto it, or the value itself.
    pub altrep_unwrap: for<'s> fn(&mut Cx<'s>, Local<'s, Alt>) -> Local<'s>,
    /// GNU R's `ALTREP_DUPLICATE_EX`, shallow: the class's own copy with the attributes, or
    /// `None` where the class leaves copying to the default.
    pub altrep_duplicate: for<'s> fn(&mut Cx<'s>, Local<'_, Alt>) -> R<Option<Owned<'s>>>,
    /// Runs finalizers whose objects died, at a safe point.
    pub run_finalizers: fn(&mut Cx<'_>),
    /// Runs the finalizers registered with `onexit = TRUE`, as the session ends.
    pub run_exit_finalizers: fn(&mut Cx<'_>),
    /// Runs the top-level task callbacks after a task: the expression, its value, whether it
    /// succeeded, and whether the value was visible.
    pub run_task_callbacks: for<'s> fn(&mut Cx<'s>, Local<'s>, Local<'s>, bool, bool) -> R<()>,
    /// Base's task-callback routines, which keep their list in the host so that callbacks
    /// registered from R and from native code share one list and one numbering.
    pub task_callback_routine:
        for<'s> fn(&mut Cx<'s>, TaskCallbackRoutine, &[Local<'s>]) -> R<Local<'s>>,
    /// Calls a C method of a custom connection under the host's native-code boundary, which
    /// turns an R error the method raises into an unwind.
    pub connection_method:
        unsafe fn(connections::Rconnection, connections::NativeMethod<'_>) -> R<()>,
    /// Runs `body` as an entry from native code: the host's boundary turns an unwind into a
    /// `longjmp` into whatever native frame called the connection.
    pub enter_from_native: unsafe fn(&mut dyn FnMut() -> R<()>),
    /// Calls a graphics device or system callback, which may be C code, under the host's
    /// native-code boundary: a `longjmp` out of it becomes an `Err`, and the protection stack
    /// and handles it left behind are released.
    pub guard_native: unsafe fn(&mut dyn FnMut()) -> R<()>,
    /// The host's C `vfprintf` method for connections, which formats a C variadic argument
    /// list. Without a host no C code can call it, so it is `None`.
    pub connection_vfprintf: Option<connections::OpaqueMethod>,
    /// `R_FindSymbol(name, "", NULL)`: a routine of any loaded DLL, as `RNGkind("user-supplied")`
    /// finds `user_unif_rand`.
    pub find_native_symbol: fn(&str) -> Option<NativeSymbol>,
    /// `object` serialized as `saveRDS` writes it without compression (XDR, version 3), without
    /// evaluating R code: the boundary-call recorder serializes inputs of the program it
    /// records, and an error it raised through `eval` would reach that program's handlers.
    pub serialize: fn(&mut Cx<'_>, Local<'_>) -> R<Vec<u8>>,
    /// An ALTREP object read back from a stream: its class information, serialized state,
    /// attributes, levels and object bit. The host's class registry holds the classes packages
    /// register (s2's geographies), so it rebuilds the object, or `None` leaves the interpreter
    /// to materialize base R's classes itself.
    pub unserialize_altrep:
        for<'s> fn(&mut Cx<'s>, Local<'s>, Local<'s>, Local<'s>, u16, bool) -> R<Option<Local<'s>>>,
}

/// The ALTREP summary methods `sum`, `min` and `max` consult.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AltrepSummary {
    Sum,
    Min,
    Max,
}

/// A C routine as `R_FindSymbol` returns it, to be cast to its real signature.
pub type NativeSymbol = unsafe extern "C" fn() -> *mut std::ffi::c_void;

/// Base's native routines behind `addTaskCallback()`, `removeTaskCallback()` and
/// `getTaskCallbackNames()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskCallbackRoutine {
    Add,
    Remove,
    Names,
}

pub struct Interp {
    pub frames: FrameStack,
    /// The position of the slot frame whose slots the running byte code reads, which a `NULL`
    /// environment handed out by that code stands for; [`NO_SLOTS`] outside slot frames.
    pub slot_owner: u32,
    /// How many times an active binding's function has run to read its value. Compiled code
    /// compares it around a variable load to learn that the load called a binding, which it
    /// must then call again at every later read rather than reuse the value.
    pub active_binding_reads: u64,
    /// The frame whose fast-path prologue an [`crate::bytecode::Op::Prologue`] is running,
    /// which [`crate::base_fast_paths::finish`] answers by clearing it.
    pub(crate) prologue: Option<crate::base_fast_paths::ClosureFrame>,
    /// The arguments of every frame, back to back in frame order (see [`Frame::args`]).
    pub frame_args: Vec<Arg>,
    /// The dispatch variables of every method slot frame, back to back in frame order (see
    /// [`Frame::method_vars`]).
    pub method_vars: Vec<(Sexp, Sexp)>,
    /// The argument references calls have made and may reuse ([`eval::argument_reference`]):
    /// the first [`Interp::references_used`] are live, the rest wait for the next call.
    pub references: Vec<PooledReference>,
    pub references_used: u32,
    /// The closures each running call created in its own frame, at most
    /// [`FRAME_CLOSURES`] each, which the heap needs to release the frame when the call returns
    /// (`Heap::release_frame`).
    pub frame_closures: Vec<Sexp>,
    /// The closures slot frames made over the environments that stand for them, each with the
    /// index of its frame, at most [`FRAME_CLOSURES`] per frame. A frame that returns without
    /// its environment checks that none outlives it (`eval::finish_frame`). The entries are
    /// ordered by frame, so a frame's own are together ([`pending_closures_of`]) and the frames
    /// that pop give up theirs from the end ([`forget_pending_closures`]): a return never
    /// searches the list for the closures of the frames below it.
    pub pending_closures: Vec<(u32, Sexp)>,
    /// The foreign calls (`.Call`, `.External`, `.C`, `.Fortran`) in progress, each with the
    /// number of frames below it. GNU R gives them a builtin context, which tracebacks list and
    /// `sys.calls()` does not, so they live beside the frames rather than among them.
    pub foreign_calls: Vec<(Sexp, usize)>,
    /// Where the innermost top-level context (`R_ToplevelExec`, a finalizer) begins. A traceback
    /// lists only the calls above it, as GNU R's stops at a `CTXT_TOPLEVEL` context.
    pub toplevel: TopLevel,
    /// The handler and restart stacks in effect, which every frame saves and restores.
    pub handlers: HandlerStack,
    pub restarts: RestartStack,
    /// `globalCallingHandlers()`: the bottom of the handler stack, where every top-level task
    /// starts.
    pub global_handlers: HandlerStack,
    /// Stacks set aside while others are in effect, kept here so the collector still sees them:
    /// a calling handler runs with the handlers below its own entry, and code run as if at top
    /// level (`R_ToplevelExec`, `R_tryEval`, a help server handler) sees none. An entry set aside
    /// may hold the only reference to its handler closure. See [`conditions::set_aside`].
    pub suspended_handlers: Vec<(HandlerStack, RestartStack)>,
    /// Handler entries a frame exit released, which the next handlers established reuse, so a
    /// `tryCatch` in a loop makes no Rust allocation ([`conditions::restore_handlers`]).
    pub handler_pool: Vec<Rc<Handler>>,
    /// `R_Srcref`: the srcref of the statement being evaluated, or `NULL`. A `{` with source
    /// references sets it for each statement, and a closure call sets it to the closure's own.
    pub srcref: Sexp,
    pub builtins: Vec<BuiltinDef>,
    pub builtin_index: FxHashMap<&'static str, u32>,
    /// The formals `.ArgsEnv` or `.GenericArgsEnv` give each builtin, by builtin index and read
    /// on first use (`None` until then); an inner `None` is a builtin with `...` or with no
    /// entry, whose argument names go unchecked.
    pub primitive_formals: Vec<Option<Option<Box<[String]>>>>,
    pub symbols: values::Symbols,
    /// `R_Visible`: whether the value of the last top-level evaluation prints.
    pub visible: bool,
    /// The DataFrames whose `x[i, j, by]` queries are running, outermost first. An update of a
    /// frame that an outer query is still reading must not write into it.
    pub frame_queries: Vec<Sexp>,
    /// `returnValue()` for the `on.exit` code running innermost: the value its function
    /// returns, or `None` when the function is being left by an error or a jump past it.
    pub returned_values: Vec<Option<Sexp>>,
    /// The depth (one-based) of the frame of a typed closure whose runner replaces it with a
    /// self call in its tail position (`eval::self_tail_call`), or 0 for none.
    pub tail_call_frame: u32,
    /// The frame a running loop of `Tailcall()` continuations applied, as its depth
    /// (one-based) and call: a continuation that lands there goes back to the loop instead of
    /// starting another one (`eval::run_continuations`). Depth 0 for none.
    pub continuation_frame: (u32, Sexp),
    /// The innermost complex assignment running: its replacement call (or the target standing
    /// for one that was never built), the whole assignment, and the frame depth it runs at.
    /// GNU R evaluates the replacement inside a context whose call is the assignment, so a
    /// builtin replacement function reports its errors and warnings against `x[i] <- v`, not
    /// `` `[<-`(*tmp*, i, v) `` or the enclosing function's call. An inlined base wrapper
    /// ([`crate::eval::call_inlined_internal`]) stands in for the frame its call would have
    /// the same way, with the unbound marker as the replacement call, which no call equals.
    pub assignment_call: Option<(Sexp, Sexp, usize)>,
    /// The closures whose calls run natively, each with its native code, sorted by address
    /// (`base_fast_paths::native_entry`).
    pub native_entries: Vec<(Sexp, Entry)>,
    /// The argument plans of the routine entries in `native_entries`, each stored once.
    pub routine_plans: Vec<RoutinePlan>,
    /// Base R's `loadNamespace`, whose calls the collector treats as a namespace load
    /// (`Heap::enter_namespace_load`), or nil before base is loaded. Matched by identity and
    /// preserved, so a collected closure's address cannot be reused by another function.
    pub namespace_loader: Sexp,
    /// Base R's `do.call`, which a call site runs without its body when it can
    /// (`bytecode::call_do_call`), or nil before base is loaded. Matched by identity and
    /// preserved, as [`Interp::namespace_loader`] is.
    pub do_call: Sexp,
    /// The `*tmp*` of each complex assignment running, innermost last: the environment it runs
    /// in and the variable's value. GNU R binds `*tmp*` in that environment for the duration;
    /// ry answers a lookup that finds no binding from here instead, so an assignment neither
    /// adds a binding nor invalidates the lookup caches.
    pub tmp_values: Vec<(Sexp, Sexp)>,
    /// The loops the tree-walking interpreter is running, innermost last.
    pub loops: Vec<eval::LoopContext>,
    /// Warnings deferred to the end of the top-level call, with the calls they came from.
    pub warnings: Vec<(Sexp, String)>,
    /// Set while `warning(immediate. = TRUE)` signals, so the default handler prints at once.
    pub immediate_warning: bool,
    /// Where a condition raised by the instruction that is running is signalled.
    pub signalling: Signalling,
    /// The text `geterrmessage()` returns.
    pub error_message: String,
    /// Buffers builtins reuse to assemble each element of a character result
    /// ([`crate::strings::with_byte_buffer`]), one for each call that holds one at a time, so
    /// building a string allocates only when it is longer than any built before.
    pub text_buffers: Vec<Vec<u8>>,
    /// Whether the default error handler prints (`R_ShowErrorMessages`).
    pub show_error_messages: bool,
    /// The attached Debug Adapter Protocol server, which the evaluator consults before each
    /// statement.
    pub debugger: DebuggerSlot,
    /// Depth of nested default error handling, to stop an error in `options(error=)` looping.
    pub in_error: u32,
    /// Objects that live as long as the session: the options list, `.Random.seed` helpers, and
    /// tables the builtins keep.
    pub globals: values::Globals,
    pub hooks: Hooks,
    /// The host's `compact_intseq` and `compact_realseq` ALTREP classes, `NULL` until it makes
    /// them, so [`values::compact_sequence`] reads a sequence without a call into the host.
    pub compact_sequence_classes: [Sexp; 2],
    /// The host's `deferred_string` ALTREP class, `NULL` until it makes it. Its elements convert
    /// without running R code, so tier 0 may read one inline.
    pub deferred_string_class: Sexp,
    pub bytecode: bytecode::State,
    pub random: random::Rng,
    pub connections: connections::Table,
    /// Evaluation depth, for `expressions` and the C stack check.
    pub depth: u32,
    pub max_depth: u32,
    /// `options(matprod =, ry.blas =)`, which every matrix product reads, kept here by
    /// `set_option` as GNU R keeps `R_Matprod`, so a product does not walk the options.
    pub product_options: linalg::ProductOptions,
    /// The lowest address of the stack segment the interpreter runs on, or 0 before the first
    /// closure call learns it (see `eval::on_large_stack`).
    pub stack_floor: usize,
    /// An address at or above every interpreter frame on that segment, or 0 with the floor; a
    /// stack pointer above it runs on a segment some other code switched to.
    pub stack_ceiling: usize,
    /// Process start, for `proc.time`.
    pub started: std::time::Instant,
    /// `commandArgs()`.
    pub command_args: Vec<String>,
    /// `interactive()`: whether a person reads the output, as in a console.
    pub interactive: bool,
    /// The default packages' libraries `dyn.load` loaded, with the paths it was given.
    pub builtin_libraries: Vec<(&'static str, String)>,
    /// The native routine tables registered by crates above the interpreter, each with the
    /// default package it implements ([`builtin_libraries::register_routines`]).
    pub routine_tables: Vec<(
        &'static str,
        &'static [(&'static str, builtin_libraries::NativeFn)],
    )>,
    /// The implementation of each of the default packages' routines, in the order of the
    /// routine list, filled on the first native call and emptied when a table is registered.
    pub routine_implementations: Vec<Option<builtin_libraries::NativeFn>>,
    /// Inline type annotations turned into checks at function boundaries.
    pub annotations: annotations::State,
    /// A script's definitions compiled before the script runs (`ry run --aot`).
    pub ahead: ahead::State,
    /// Values moved out of a caller's variable into a closure's parameter.
    pub moves: moves::State,
    pub method_cache: dispatch::MethodCache,
    /// The replacement function's symbol for each getter symbol (`names<-` for `names`), so a
    /// complex assignment installs no name. Symbols are never freed, so entries need no tracing.
    pub replacement_symbols: FxHashMap<Sexp, Sexp>,
    pub library_tags: standard_library::Tags,
    /// Whether S4, R6 and Reference Class definitions in user code are allowed. A host turns it
    /// off when the project sets `[check] object-systems = false`.
    pub object_systems: bool,
    /// Whether the standard library is attached as `package:std`, so its names resolve bare. A
    /// host turns it off when the project sets `[check] prelude = false`, and then only
    /// `std::List.map` reaches the library.
    pub prelude: bool,
    /// An unwind raised where it cannot propagate (an ALTREP `Elt` method called through the
    /// infallible element accessor), raised by the next [`crate::unwind::poll_interrupt`].
    pub parked_unwind: Option<Unwind>,
    /// The unwinds running native frames hold for tier 0 to raise: each running JIT
    /// activation's pending unwind, pushed when compiled code is entered and popped when it
    /// returns. A frame between the failure and the raise allocates (a deoptimization boxes
    /// registers and flushes slots), and an exiting handler's result rides in the unwind as the
    /// value of a `return`, reachable from nothing else.
    pub held_unwinds: Vec<*const Option<Unwind>>,
    /// The evaluator polls left before the next one that delivers a pending user interrupt
    /// (see [`crate::unwind::poll_interrupt`]).
    pub interrupt_countdown: u32,
    /// `setTimeLimit()` and `setSessionTimeLimit()`.
    pub time_limits: time_limits::State,
    /// Closure calls the session has made, wrapping: the JIT's measure of how much work ran
    /// between two calls of a body, which does not change when a call allocates less.
    pub calls_ever: u32,
    /// The processes `parallel::mcfork` forked, and the pipe to the master in a forked child.
    #[cfg(unix)]
    pub forks: fork::Forks,
    /// The environment of `package:ry` (see [`crate::standard_library::builtins_env`]).
    pub builtins_env: Option<Sexp>,
    /// The compiled code images of installed packages ([`code_image`]).
    pub code_image: code_image::State,
    /// The records of typed-core values R holds unread ([`records::LazyRecords`]).
    pub lazy_records: records::LazyRecords,
    /// The graphics system, the tables and the data viewer, which crates above this one
    /// implement ([`extensions`]).
    pub extensions: extensions::Extensions,
}

/// An argument reference of the pool ([`Interp::references`]) and its frame target, the
/// three-element integer vector a reference to a slot frame's variable keeps as its attribute.
/// A reference to compiled code in an environment keeps the code there instead until it is
/// released ([`eval::release_references`]).
/// The frames and foreign calls in progress when a top-level context began.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct TopLevel {
    pub frames: usize,
    pub foreign_calls: usize,
}

#[derive(Clone, Copy)]
pub struct PooledReference {
    pub promise: Sexp,
    pub target: Sexp,
}

/// Where a condition is signalled. The optimizing tier runs a closure call without a frame
/// while nothing can tell, and a signal can: the default error handler, the `error` option and
/// the traceback read the stack. So while it runs one instruction of such a call, nothing is
/// signalled until the call has its frame.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Signalling {
    /// Where the condition is raised.
    Immediate,
    /// Not here: an error a builtin raises is returned unsignalled, for the tier to signal
    /// once the call has its frame.
    Deferred,
    /// As `Deferred`, after the instruction raised a condition that is signalled where it is
    /// raised: a warning whose signalling runs R code, as under `options(warn = 2)`, or an
    /// error with a class of its own, as a subscript out of bounds. The instruction gave up
    /// with an error that stands for nothing, and runs again once the call has its frame.
    Abandoned,
}

struct InterpState {
    heap: *mut Heap,
    interp: Option<Interp>,
}

/// A mutable process-wide value. R's API is single-threaded; every access happens on the thread
/// that runs R code.
struct Global<T>(UnsafeCell<T>);

// SAFETY: single-threaded access, see the type's documentation.
unsafe impl<T> Sync for Global<T> {}

static STATE: Global<InterpState> = Global(UnsafeCell::new(InterpState {
    heap: std::ptr::null_mut(),
    interp: None,
}));

/// The heap the interpreter runs on. Calling it before [`install`] is a host bug, which
/// faults on the null pointer.
#[allow(clippy::mut_from_ref)]
#[inline]
pub fn heap() -> &'static mut Heap {
    // SAFETY: single-threaded access; the pointer is set once by `install` and stays valid for the
    // life of the process, because the host keeps its heap in static storage.
    unsafe {
        let state = &*STATE.0.get();
        // Every `nil()` reads the heap, so a release check here costs about 3% of all
        // instructions in package code.
        debug_assert!(!state.heap.is_null(), "the interpreter is not installed");
        &mut *state.heap
    }
}

/// The classes of compact integer and double sequences, or `None` before the interpreter is
/// installed. It reads without [`interp`]'s panic path, so a hot caller such as the variable-read
/// feedback stays a leaf function that saves no registers.
#[inline]
pub fn compact_sequence_classes() -> Option<[Sexp; 2]> {
    // SAFETY: single-threaded access, as for `heap`.
    unsafe {
        let state = &*STATE.0.get();
        state
            .interp
            .as_ref()
            .map(|interp| interp.compact_sequence_classes)
    }
}

/// The interpreter state.
#[allow(clippy::mut_from_ref)]
#[inline]
pub fn interp() -> &'static mut Interp {
    // SAFETY: single-threaded access, as for `heap`.
    unsafe {
        let state = &mut *STATE.0.get();
        state
            .interp
            .as_mut()
            .unwrap_or_else(|| panic!("the interpreter is not installed"))
    }
}

pub fn is_installed() -> bool {
    // SAFETY: single-threaded access, as for `heap`.
    unsafe { (*STATE.0.get()).interp.is_some() }
}

/// Installs the interpreter on `heap`, which must stay at this address for the life of the
/// process. Installing twice does nothing.
///
/// # Safety
/// `heap` must be valid and must not move or be dropped while the interpreter runs.
pub unsafe fn install(heap_pointer: *mut Heap, hooks: Hooks) {
    let state = &mut *STATE.0.get();
    if state.interp.is_some() {
        return;
    }
    state.heap = heap_pointer;
    heap::set_pending_resolver(crate::eval::resolve_pending_access);
    system::provide_emulated_r();
    let heap = &mut *heap_pointer;
    heap.inhibit_collection();
    let symbols = values::Symbols::install(heap);
    let connection_table = connections::Table::new(hooks.connection_vfprintf);
    state.interp = Some(Interp {
        frames: FrameStack::new(),
        slot_owner: NO_SLOTS,
        active_binding_reads: 0,
        prologue: None,
        frame_args: Vec::new(),
        method_vars: Vec::new(),
        references: Vec::new(),
        references_used: 0,
        frame_closures: Vec::new(),
        pending_closures: Vec::new(),
        foreign_calls: Vec::new(),
        toplevel: TopLevel::default(),
        handlers: None,
        restarts: None,
        global_handlers: None,
        suspended_handlers: Vec::new(),
        handler_pool: Vec::new(),
        srcref: heap.known().nil,
        compact_sequence_classes: [heap.known().nil; 2],
        deferred_string_class: heap.known().nil,
        builtins: Vec::new(),
        builtin_index: FxHashMap::default(),
        primitive_formals: Vec::new(),
        symbols,
        visible: true,
        returned_values: Vec::new(),
        tail_call_frame: 0,
        continuation_frame: (0, heap.known().nil),
        frame_queries: Vec::new(),
        assignment_call: None,
        native_entries: Vec::new(),
        routine_plans: Vec::new(),
        namespace_loader: heap.known().nil,
        do_call: heap.known().nil,
        tmp_values: Vec::new(),
        loops: Vec::new(),
        warnings: Vec::new(),
        immediate_warning: false,
        signalling: Signalling::Immediate,
        error_message: String::new(),
        text_buffers: Vec::new(),
        show_error_messages: true,
        debugger: DebuggerSlot(None),
        in_error: 0,
        globals: values::Globals::placeholder(),
        hooks,
        bytecode: bytecode::State::default(),
        random: random::Rng::default(),
        connections: connection_table,
        depth: 0,
        max_depth: 5000,
        product_options: linalg::ProductOptions::default(),
        stack_floor: 0,
        stack_ceiling: 0,
        started: std::time::Instant::now(),
        command_args: Vec::new(),
        interactive: false,
        builtin_libraries: Vec::new(),
        routine_tables: Vec::new(),
        routine_implementations: Vec::new(),
        annotations: annotations::State::default(),
        ahead: ahead::State::default(),
        moves: moves::State::default(),
        method_cache: dispatch::MethodCache::default(),
        replacement_symbols: FxHashMap::default(),
        library_tags: standard_library::Tags::default(),
        object_systems: true,
        prelude: true,
        parked_unwind: None,
        held_unwinds: Vec::new(),
        interrupt_countdown: crate::unwind::INTERRUPT_CHECK_INTERVAL,
        time_limits: time_limits::State::default(),
        calls_ever: 0,
        #[cfg(unix)]
        forks: fork::Forks::default(),
        builtins_env: None,
        code_image: code_image::State::default(),
        lazy_records: records::LazyRecords::default(),
        extensions: extensions::Extensions::default(),
    });
    heap.add_root_source(Rc::new(InterpRoots));
    values::Globals::install();
    builtins::install_all();
    heap.allow_collection();
}

/// Replaces builtins with the host's versions, such as the foreign-function interface, whose
/// engine definitions report that the host has none.
pub unsafe fn register_builtins(definitions: &[BuiltinDef]) {
    builtins::register(definitions);
}

/// Adds the builtins of a crate above the interpreter. A name the interpreter already defines
/// would silently replace its builtin, so it is a bug to catch at start-up.
pub unsafe fn define_builtins(definitions: &[BuiltinDef]) {
    builtins::assert_undefined(definitions);
    builtins::register(definitions);
}

/// Adds builtins that belong to ry's own values, which `package:ry` binds instead of base, so
/// that plain R code which never names them sees exactly GNU R's base namespace.
pub unsafe fn define_own_builtins(definitions: &[BuiltinDef]) {
    builtins::assert_undefined(definitions);
    builtins::register_own(definitions);
}

/// The default hooks: console output to the process's stdout and stderr, no ALTREP classes, no
/// finalizers, and no task callbacks.
pub fn default_hooks() -> Hooks {
    Hooks {
        write_console: default_write_console,
        materialize_altrep: |_, _| Err(unwind::error("ALTREP objects need the libR host")),
        altrep_storage: |_, _| Err(unwind::error("ALTREP objects need the libR host")),
        altrep_length: |_, _| Err(unwind::error("ALTREP objects need the libR host")),
        compact_sequence: |_, _, _, _, _| Ok(None),
        altrep_dataptr: |_, _| Ok(None),
        altrep_dataptr_or_null: |_, _| Ok(None),
        altrep_int_elt: |_, _, _| Err(unwind::error("ALTREP objects need the libR host")),
        altrep_real_elt: |_, _, _| Err(unwind::error("ALTREP objects need the libR host")),
        altrep_string_elt: |_, _, _| Err(unwind::error("ALTREP objects need the libR host")),
        altrep_summary: |_, _, _, _| Ok(None),
        altrep_extracts_subsets: |_| false,
        altrep_extract_subset: |_, _, _, _| Ok(None),
        altrep_sortedness: |_, _| Ok((NA_INTEGER, false)),
        defer_strings: |_, _| Ok(None),
        share_strings: |_, _| Ok(None),
        altrep_wrap: |context, object| Ok(handles::shallow_copy(context, object)?.finish()),
        altrep_unwrap: |_, object| object.value(),
        altrep_duplicate: |_, _| Ok(None),
        run_finalizers: |_| {},
        run_exit_finalizers: |_| {},
        run_task_callbacks: |_, _, _, _, _| Ok(()),
        task_callback_routine: |_, _, _| {
            Err(unwind::error("top-level task callbacks need the libR host"))
        },
        connection_method: |_, _| Err(unwind::error("custom connections need the libR host")),
        enter_from_native: |body| {
            // Only native code calls this hook, and without the libR host there is none.
            if body().is_err() {
                panic!("an R error escaped into native code without the libR host");
            }
        },
        guard_native: |body| {
            body();
            Ok(())
        },
        connection_vfprintf: None,
        find_native_symbol: |_| None,
        serialize: |_, _| Err(unwind::error("serialization needs the libR host")),
        unserialize_altrep: |_, _, _, _, _, _| Ok(None),
    }
}

fn default_write_console(text: &[u8], is_error: bool) {
    use std::io::Write;
    // Console output that cannot be written has nowhere else to go, as in GNU R.
    let written = if is_error {
        std::io::stdout()
            .flush()
            .and_then(|()| std::io::stderr().write_all(text))
    } else {
        std::io::stdout().write_all(text)
    };
    drop(written);
}

/// Writes console output: standard output goes where `sink` diverts it, errors and messages
/// where `sink(type = "message")` diverts them.
pub fn write_console(text: &[u8], is_error: bool) {
    if is_error {
        // SAFETY: the connection table only holds connections of this session.
        unsafe { connections::write_message(text) }
    } else {
        // SAFETY: the sink table only holds connections of this session.
        unsafe { connections::write_output(text) }
    }
}

/// Writes to the host's console, bypassing any `sink`.
pub fn write_terminal(text: &[u8], is_error: bool) {
    (interp().hooks.write_console)(&values::unescape_output(text), is_error)
}

/// Runs `body` in a handle scope: whatever it roots is released on exit, and its result (or the
/// objects its unwind carries) is rooted again in the enclosing scope.
#[inline]
pub unsafe fn scope<T: unwind::Rooted>(body: impl FnOnce() -> R<T>) -> R<T> {
    let heap = heap();
    let mark = heap.handle_mark();
    let result = body();
    let heap = self::heap();
    heap.release_handles(mark);
    match &result {
        Ok(value) => value.root(),
        Err(unwind) => unwind.root(),
    }
    result
}

struct InterpRoots;

impl RootSource for InterpRoots {
    fn trace(&self, marker: &mut Marker<'_>) {
        // SAFETY: the collector runs on the interpreter's thread, and every handle traced here
        // belongs to a live frame, stack entry or table.
        unsafe {
            let interp = interp();
            for frame in &interp.frames {
                for object in [
                    frame.call.raw(),
                    frame.function.raw(),
                    frame.env.raw(),
                    frame.sys_parent.raw(),
                    frame.srcref.raw(),
                    frame.pending.raw(),
                ] {
                    marker.mark(object);
                }
                for expression in &frame.on_exit {
                    marker.mark(expression.raw());
                }
                conditions::trace_handlers(&frame.handlers, marker);
                conditions::trace_restarts(&frame.restarts, marker);
            }
            for arg in &interp.frame_args {
                marker.mark(arg.tag);
                marker.mark(arg.value);
            }
            for &(_, value) in &interp.method_vars {
                marker.mark(value);
            }
            for reference in &interp.references {
                marker.mark(reference.promise);
                marker.mark(reference.target);
            }
            for &closure in &interp.frame_closures {
                marker.mark(closure);
            }
            for &(_, closure) in &interp.pending_closures {
                marker.mark(closure);
            }
            for &(call, _) in &interp.foreign_calls {
                marker.mark(call);
            }
            conditions::trace_handlers(&interp.handlers, marker);
            conditions::trace_handlers(&interp.global_handlers, marker);
            conditions::trace_restarts(&interp.restarts, marker);
            for (handlers, restarts) in &interp.suspended_handlers {
                conditions::trace_handlers(handlers, marker);
                conditions::trace_restarts(restarts, marker);
            }
            marker.mark(interp.srcref);
            dispatch::trace_method_cache(&mut interp.method_cache, marker);
            (interp.extensions.graphics.trace)(marker);
            if let Some(unwind) = &interp.parked_unwind {
                crate::unwind::trace_unwind(unwind, marker);
            }
            for &held in &interp.held_unwinds {
                if let Some(unwind) = &*held {
                    crate::unwind::trace_unwind(unwind, marker);
                }
            }
            for value in interp.returned_values.iter().flatten() {
                marker.mark(*value);
            }
            if let Some((replacement, whole, _)) = interp.assignment_call {
                marker.mark(replacement);
                marker.mark(whole);
            }
            for &(env, value) in &interp.tmp_values {
                marker.mark(env);
                marker.mark(value);
            }
            for &(call, _) in &interp.warnings {
                marker.mark(call);
            }
            interp.globals.trace(marker);
            interp.bytecode.trace(marker);
            interp.connections.trace(marker);
            interp.annotations.trace(marker);
            interp.ahead.trace(marker);
            crate::replay::trace(marker);
            interp.moves.trace(marker);
            interp.library_tags.trace(marker);
        }
    }

    fn clear_dead(&self, liveness: &Liveness<'_>) {
        // SAFETY: as for `trace`.
        unsafe {
            let state = interp();
            state.bytecode.clear_dead(liveness);
            state.lazy_records.clear_dead(liveness);
            state
                .annotations
                .clear_dead(|object| liveness.is_live(object));
        }
    }
}

impl Interp {
    pub fn builtin(&self, index: u32) -> Option<&BuiltinDef> {
        self.builtins.get(index as usize)
    }

    pub fn builtin_named(&self, name: &str) -> Option<&BuiltinDef> {
        self.builtin_index
            .get(name)
            .and_then(|&index| self.builtins.get(index as usize))
    }

    /// The innermost closure frame, if any.
    pub fn current_frame(&self) -> Option<&Frame> {
        self.frames.last()
    }

    pub fn is_internal(&self, index: u32) -> bool {
        self.builtin(index).is_some_and(|definition| {
            matches!(definition.kind, Kind::Internal | Kind::InternalSpecial)
        })
    }
}
