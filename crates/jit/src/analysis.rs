//! The speculation plan: what compiled code does at each tier-0 instruction.
//!
//! The analysis decodes a body's bytecode into blocks, computes which registers are live, and
//! runs an abstract interpretation over the blocks whose values are [`Ty`]s: what kind of R value
//! each register and each variable holds, which decides whether compiled code keeps it unboxed in
//! a machine register. Type feedback from tier 0 seeds the types wherever a value comes from code
//! the JIT does not see through (a variable read from the environment, a call), and every such
//! place becomes a guard that deoptimizes when the speculation is wrong. The result is one
//! [`Action`] per instruction plus the abstract state before it, which is everything code
//! generation and deoptimization need: the typed plan is the JIT's intermediate representation,
//! and Cranelift's frontend turns it into SSA.
//!
//! The plan is data-oriented and lives in one bump arena per compilation, dropped once code
//! generation is done: the abstract states are rows of one flat matrix addressed by
//! [`StateId`], liveness is a bitset per instruction, and instructions borrow their operands from
//! the bytecode words instead of copying them.
//!
//! Variables live in *slots*, one per symbol the body reads or assigns, instead of in the
//! environment. A slot's runtime status says where its value is: not loaded yet (the environment
//! is the truth), loaded from the activation's own frame, loaded from an enclosing environment,
//! or assigned by compiled code and not yet written back (dirty). The environment is brought up
//! to date before anything that can observe it runs, and slots are forgotten after anything that
//! can change it, so code outside the compiled body never sees the difference.

pub use interp::effects::{Speculation, base_builtin, resolve_function};
use {
    crate::{
        native::{self, Native},
        runtime::{NO_FRAMES, UNFORCED_FORMALS, elidable},
    },
    bumpalo::Bump,
    heap::{
        handle::Gc,
        object::{Header, Sexp, SexpType, gp},
    },
    interp::{
        annotations::{self, Declared},
        builtins::Arg,
        bytecode::{
            self, ARITHS, Arith, FEEDBACK, Op, PROFILE, TIER1, feedback, operand_count, profile,
        },
        element_access,
        eval::{self, DOTS_SOURCE, LITERAL_DEFAULT, MATCH_PER_CALL, direct_sources},
        values,
    },
    rustc_hash::{FxBuildHasher, FxHashSet},
    smallvec::{SmallVec, smallvec},
    std::{
        alloc::{AllocError, Allocator, Layout},
        cell::Cell,
        fmt,
        ptr::NonNull,
    },
};

/// A growable array in the compilation's arena.
pub type List<'a, T> = Vec<T, Arena<'a>>;
type Map<'a, K, V> = hashbrown::HashMap<K, V, FxBuildHasher, Arena<'a>>;

/// A compilation's bump arena as a std allocator. Freeing is a no-op, because the whole arena
/// is reset once the compilation is done. (bumpalo's own `allocator_api` feature would replace
/// the `allocator-api2` implementation Cranelift's register allocator relies on.)
#[derive(Clone, Copy)]
pub struct Arena<'a>(pub &'a Bump);

unsafe impl Allocator for Arena<'_> {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        let pointer = self.0.try_alloc_layout(layout).map_err(|_| AllocError)?;
        Ok(NonNull::slice_from_raw_parts(pointer, layout.size()))
    }

    unsafe fn deallocate(&self, _pointer: NonNull<u8>, _layout: Layout) {}
}

/// What compiled code knows about a value, which decides its machine representation.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Ty {
    /// No value: the register is dead or not yet written.
    Bottom,
    /// An attribute-free integer scalar, unboxed as an `i32` (`NA` included).
    Int,
    /// An attribute-free double scalar, unboxed as an `f64`.
    Dbl,
    /// An attribute-free logical scalar, unboxed as an `i32`.
    Lgl,
    /// An attribute-free integer or double scalar, as a join of the two produces: the value as
    /// an `f64` (an integer `NA` as the double `NA`) and a flag that is nonzero for an integer,
    /// so boxing it gives back exactly the R value it came from.
    Num,
    /// A boxed, attribute-free, non-ALTREP integer vector of any length.
    IntVec,
    /// A boxed, attribute-free compact integer sequence (`1:n`, `seq_len(n)`, `seq_along(x)`)
    /// or plain length-one integer vector, which `n:n` makes: compiled code computes an element
    /// from the sequence's first element and increment, which are the element and zero for the
    /// length-one vector, and never reads a sequence's storage, which it does not have. It
    /// joins with nothing else, so no vector operation or store sees one.
    IntSeq,
    /// A boxed, attribute-free compact double sequence (`as.double(1:n)`), read like
    /// [`Ty::IntSeq`].
    DblSeq,
    DblVec,
    LglVec,
    /// A boxed, attribute-free list.
    List,
    /// A boxed `Array<integer>`, `Array<double>` or `Array<logical>` of any length: a vector with
    /// the Array bit, which promises no attributes and no NA.
    IntArr,
    DblArr,
    LglArr,
    /// A boxed function known to be exactly this object.
    Fun(Sexp),
    /// A closure made by a `function` expression of this body, in this activation's
    /// environment: its formals and its body as source.
    Closure(Sexp, Sexp),
    /// A plain (attribute-free) record, tuple or tag of exactly this interned layout. Only native
    /// functions hold one, as a pointer to the object.
    Rec(u32),
    /// A plain record, tuple or tag of any layout, as a value of a tagged union is: native code
    /// reads its layout when it matches it.
    Obj,
    /// Any boxed value.
    Boxed,
}

impl Ty {
    pub fn is_unboxed(self) -> bool {
        matches!(self, Ty::Int | Ty::Dbl | Ty::Lgl)
    }

    /// Whether compiled code holds a value of this type in variables rather than as an object.
    pub fn in_variables(self) -> bool {
        matches!(self, Ty::Int | Ty::Dbl | Ty::Lgl | Ty::Num)
    }

    /// Whether every value of this type is a plain object, which no builtin dispatches on.
    pub fn is_plain(self) -> bool {
        !matches!(self, Ty::Boxed | Ty::Bottom | Ty::Closure(..))
    }

    pub fn is_numeric_scalar(self) -> bool {
        matches!(self, Ty::Int | Ty::Dbl | Ty::Lgl)
    }

    pub fn is_vector(self) -> bool {
        matches!(self, Ty::IntVec | Ty::DblVec | Ty::LglVec)
    }

    pub fn is_array(self) -> bool {
        matches!(self, Ty::IntArr | Ty::DblArr | Ty::LglArr)
    }

    /// Whether this is a plain record, tuple or tag, of a known layout or not.
    pub fn is_record(self) -> bool {
        matches!(self, Ty::Rec(_) | Ty::Obj)
    }

    /// The scalar type of one element.
    pub fn element(self) -> Ty {
        match self {
            Ty::IntVec | Ty::IntArr | Ty::Int => Ty::Int,
            Ty::DblVec | Ty::DblArr | Ty::Dbl => Ty::Dbl,
            Ty::LglVec | Ty::LglArr | Ty::Lgl => Ty::Lgl,
            _ => Ty::Boxed,
        }
    }

    /// The storage type of an unboxed scalar of this type.
    pub fn storage(self) -> Option<SexpType> {
        match self {
            Ty::Dbl => Some(SexpType::Real),
            Ty::Int => Some(SexpType::Integer),
            Ty::Lgl => Some(SexpType::Logical),
            _ => None,
        }
    }

    /// The vector type a boxed scalar of this type is an instance of.
    fn vector(self) -> Ty {
        match self {
            Ty::Int => Ty::IntVec,
            Ty::Dbl => Ty::DblVec,
            Ty::Lgl => Ty::LglVec,
            other => other,
        }
    }

    pub fn join(self, other: Ty) -> Ty {
        match (self, other) {
            (a, b) if a == b => a,
            (Ty::Bottom, b) => b,
            (a, Ty::Bottom) => a,
            // Joined, an integer and a double stay unboxed: the value widens to a double and a
            // flag remembers which it was, so a loop whose branches disagree stays compiled.
            (Ty::Int | Ty::Dbl | Ty::Num, Ty::Int | Ty::Dbl | Ty::Num) => Ty::Num,
            (a, b) if a.vector() == b.vector() && a.vector().is_vector() => a.vector(),
            _ => Ty::Boxed,
        }
    }
}

/// The type to expect of a value whose annotation declares `declared`.
fn declared_ty(declared: Declared) -> Ty {
    match (declared.kind, declared.scalar) {
        (SexpType::Logical, true) => Ty::Lgl,
        (SexpType::Integer, true) => Ty::Int,
        (SexpType::Real, true) => Ty::Dbl,
        (SexpType::Logical, false) => Ty::LglVec,
        (SexpType::Integer, false) => Ty::IntVec,
        (SexpType::Real, false) => Ty::DblVec,
        _ => Ty::Boxed,
    }
}

/// The type tier 0's feedback bits speculate on.
pub fn from_feedback(bits: u32) -> Ty {
    let bits = bits & !(feedback::ACTIVE_BINDING | feedback::HANDED_OFF);
    let within = |mask: u32| bits & !mask == 0;
    match bits {
        0 => Ty::Boxed,
        feedback::INTEGER_SCALAR => Ty::Int,
        feedback::DOUBLE_SCALAR => Ty::Dbl,
        feedback::LOGICAL_SCALAR => Ty::Lgl,
        _ if within(feedback::INTEGER_SCALAR | feedback::INTEGER_VECTOR) => Ty::IntVec,
        _ if within(feedback::DOUBLE_SCALAR | feedback::DOUBLE_VECTOR) => Ty::DblVec,
        _ if within(feedback::LOGICAL_SCALAR | feedback::LOGICAL_VECTOR) => Ty::LglVec,
        feedback::LIST => Ty::List,
        feedback::INTEGER_ARRAY => Ty::IntArr,
        feedback::DOUBLE_ARRAY => Ty::DblArr,
        feedback::LOGICAL_ARRAY => Ty::LglArr,
        // `a:b` with `a == b` makes a plain scalar, which a sequence's guard also passes.
        _ if within(feedback::INTEGER_SEQUENCE | feedback::INTEGER_SCALAR) => Ty::IntSeq,
        _ if within(feedback::DOUBLE_SEQUENCE | feedback::DOUBLE_SCALAR) => Ty::DblSeq,
        _ => Ty::Boxed,
    }
}

/// How compiled code stores `value` into the variable of type `target` by `x[i] <- value` or,
/// when `double`, `x[[i]] <- value`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Store {
    /// The target's type is known to take the scalar.
    Typed,
    /// The target's type is unknown or would change, as a logical vector's does when it takes
    /// an integer, so compiled code reads the vector's kind on every store and leaves only a
    /// conversion or anything but a plain vector to tier 0. `x <- vector(length = n)` filled by
    /// `x[[i]] <- i` converts once and then stores in place.
    Checked,
    /// `x[[i]] <- value` on a list, in place or appended within the list's spare capacity, so
    /// `x[[length(x) + 1]] <- value` in a loop leaves for tier 0 only when the list must grow.
    List,
}

/// Whether compiled code may do the store itself, and how.
pub fn sub_assign_store(target: Ty, value: Ty, double: bool) -> Option<Store> {
    let typed = match target {
        Ty::DblVec => value.is_numeric_scalar(),
        Ty::IntVec => matches!(value, Ty::Int | Ty::Lgl),
        Ty::LglVec => value == Ty::Lgl,
        // An Array takes only items of its own type; anything else turns it into an R vector,
        // which tier 0 does.
        Ty::IntArr | Ty::DblArr | Ty::LglArr => {
            return (value == target.element()).then_some(Store::Typed);
        }
        // `x[i] <- value` on a list stores the value's only element rather than the value.
        Ty::List => {
            return (double && !matches!(value, Ty::Num | Ty::Bottom)).then_some(Store::List);
        }
        Ty::Boxed | Ty::Bottom => false,
        _ => return None,
    };
    if typed {
        Some(Store::Typed)
    } else if matches!(value, Ty::Int | Ty::Dbl | Ty::Lgl) {
        Some(Store::Checked)
    } else {
        None
    }
}

/// Slot statuses, as bits of [`Slot::status`]. At run time a slot's status is the bit's index.
/// `ENCLOSING` is any value the frame does not own, so the first element assignment copies it:
/// an enclosing frame's variable, a promise's value, which the caller may hold too, or what a
/// caller passed an inlined call.
pub mod status {
    pub const NOT_LOADED: u8 = 1 << 0;
    pub const LOCAL: u8 = 1 << 1;
    pub const ENCLOSING: u8 = 1 << 2;
    pub const DIRTY: u8 = 1 << 3;
    pub const LOADED: u8 = LOCAL | ENCLOSING | DIRTY;

    pub const RUNTIME_LOCAL: i64 = 1;
    pub const RUNTIME_ENCLOSING: i64 = 2;
    pub const RUNTIME_DIRTY: i64 = 3;
}

/// What compiled code knows about a variable: the statuses it may have at run time, and the
/// type of its value when it has one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Slot {
    pub status: u8,
    pub ty: Ty,
}

impl Slot {
    const UNLOADED: Slot = Slot {
        status: status::NOT_LOADED,
        ty: Ty::Bottom,
    };

    fn join(self, other: Slot) -> Slot {
        let sequence = |side: Slot| matches!(side.ty, Ty::IntSeq | Ty::DblSeq);
        let ty = if self.status & status::LOADED == 0 && other.status & status::LOADED == 0 {
            // Both forgotten: the types are what a reload speculates on.
            self.ty.join(other.ty)
        } else if sequence(self) || sequence(other) {
            // A sequence forgotten on one side, as `inds <- 1:n` is across the `which()` that
            // replaces it on the other, is no plain vector, so the reload must expect both.
            self.ty.join(other.ty)
        } else if self.status & status::LOADED == 0 {
            other.ty
        } else if other.status & status::LOADED == 0 {
            self.ty
        } else {
            self.ty.join(other.ty)
        };
        // An unboxed local that the join needs as an object is forgotten on the way in, and
        // the next read loads the frame's own object again (see `box_slot` in codegen).
        let forgotten = |side: Slot| {
            side.ty.in_variables()
                && side.may_be(status::LOCAL)
                && ty != Ty::Bottom
                && !ty.in_variables()
        };
        let mut status = self.status | other.status;
        if forgotten(self) || forgotten(other) {
            status |= status::NOT_LOADED;
        }
        Slot { status, ty }
    }

    pub fn may_be(self, bits: u8) -> bool {
        self.status & bits != 0
    }
}

/// The abstract state the analysis works on: one mutable row, copied into [`States`] wherever
/// the plan keeps it.
#[derive(Clone, PartialEq, Debug)]
pub struct State<'a> {
    pub registers: List<'a, Ty>,
    pub slots: List<'a, Slot>,
    /// What `R_Visible` holds, when known, so redundant stores can be skipped.
    pub visible: Option<bool>,
}

impl<'a> State<'a> {
    fn bottom(arena: Arena<'a>, registers: usize, slots: usize) -> State<'a> {
        let mut state = State {
            registers: List::with_capacity_in(registers, arena),
            slots: List::with_capacity_in(slots, arena),
            visible: None,
        };
        state.registers.resize(registers, Ty::Bottom);
        state.slots.resize(slots, Slot::UNLOADED);
        state
    }

    /// Forgets every variable's value, after code that may have rebound any of them ran, but
    /// keeps its type, which a reload whose instruction has no feedback yet speculates on (and
    /// checks).
    fn forget_slots(&mut self) {
        for slot in &mut self.slots {
            slot.status = status::NOT_LOADED;
        }
    }

    /// Marks every dirty variable as written back.
    fn flushed(&mut self) {
        for slot in &mut self.slots {
            if slot.may_be(status::DIRTY) {
                slot.status = (slot.status & !status::DIRTY) | status::LOCAL;
            }
        }
    }

    /// Marks every dirty object as one a load may have written back. A load that reaches the
    /// runtime can force a promise, and the promise's code can look at the frame
    /// (`sys.frame()`), so the variables are written back before it. A scalar held in variables
    /// stays dirty: its write-back hands no reference over, so writing it again is harmless, and
    /// a scalar that may be clean is one a join forgets ([`Slot::join`]).
    fn exposed(&mut self) {
        for slot in &mut self.slots {
            if slot.may_be(status::DIRTY) && !slot.ty.in_variables() {
                slot.status |= status::LOCAL;
            }
        }
    }

    fn join(&mut self, other: &State) {
        for (mine, theirs) in self.registers.iter_mut().zip(&other.registers) {
            *mine = mine.join(*theirs);
        }
        for (mine, theirs) in self.slots.iter_mut().zip(&other.slots) {
            *mine = mine.join(*theirs);
        }
        if self.visible != other.visible {
            self.visible = None;
        }
    }
}

/// A row of [`States`].
pub type StateId = u32;

/// Every abstract state a plan keeps, as rows of one matrix: a row's registers, slots and
/// visibility sit at `id * width` in three parallel arrays.
pub struct States<'a> {
    registers: usize,
    slots: usize,
    types: List<'a, Ty>,
    slot_rows: List<'a, Slot>,
    visible: List<'a, Option<bool>>,
}

/// One row of [`States`].
#[derive(Clone, Copy, Debug)]
pub struct StateRef<'p> {
    pub id: StateId,
    pub registers: &'p [Ty],
    pub slots: &'p [Slot],
    pub visible: Option<bool>,
}

impl<'a> States<'a> {
    fn new_in(arena: Arena<'a>, registers: usize, slots: usize) -> States<'a> {
        States {
            registers,
            slots,
            types: List::new_in(arena),
            slot_rows: List::new_in(arena),
            visible: List::new_in(arena),
        }
    }

    fn rows(&self) -> usize {
        self.visible.len()
    }

    /// Makes room for `rows` more rows. Growing a list in the arena copies it and abandons the
    /// old buffer, so a pass that knows roughly how many rows it adds reserves them first.
    fn reserve(&mut self, rows: usize) {
        self.types.reserve(rows * self.registers);
        self.slot_rows.reserve(rows * self.slots);
        self.visible.reserve(rows);
    }

    fn push(&mut self, state: &State) -> StateId {
        let id = self.rows() as StateId;
        self.types.extend_from_slice(&state.registers);
        self.slot_rows.extend_from_slice(&state.slots);
        self.visible.push(state.visible);
        id
    }

    fn truncate(&mut self, rows: usize) {
        self.types.truncate(rows * self.registers);
        self.slot_rows.truncate(rows * self.slots);
        self.visible.truncate(rows);
    }

    pub fn get(&self, id: StateId) -> StateRef<'_> {
        let row = id as usize;
        StateRef {
            id,
            registers: &self.types[row * self.registers..(row + 1) * self.registers],
            slots: &self.slot_rows[row * self.slots..(row + 1) * self.slots],
            visible: self.visible[row],
        }
    }

    fn load(&self, id: StateId, into: &mut State) {
        let row = self.get(id);
        into.registers.copy_from_slice(row.registers);
        into.slots.copy_from_slice(row.slots);
        into.visible = row.visible;
    }

    fn store(&mut self, id: StateId, state: &State) {
        let row = id as usize;
        self.types[row * self.registers..(row + 1) * self.registers]
            .copy_from_slice(&state.registers);
        self.slot_rows[row * self.slots..(row + 1) * self.slots].copy_from_slice(&state.slots);
        self.visible[row] = state.visible;
    }

    /// Joins row `from` into row `into`, returning whether `into` changed.
    fn join_into(&mut self, into: StateId, from: StateId) -> bool {
        let (into, from) = (into as usize, from as usize);
        let mut changed = false;
        for register in 0..self.registers {
            let (target, source) = (
                into * self.registers + register,
                from * self.registers + register,
            );
            let joined = self.types[target].join(self.types[source]);
            changed |= joined != self.types[target];
            self.types[target] = joined;
        }
        for slot in 0..self.slots {
            let (target, source) = (into * self.slots + slot, from * self.slots + slot);
            let joined = self.slot_rows[target].join(self.slot_rows[source]);
            changed |= joined != self.slot_rows[target];
            self.slot_rows[target] = joined;
        }
        if self.visible[into] != self.visible[from] && self.visible[into].is_some() {
            self.visible[into] = None;
            changed = true;
        }
        changed
    }

    /// Prepares an edge's state for joining into the block it enters: registers dead there are
    /// dropped, and at a loop header every variable may also be unloaded, since on-stack
    /// replacement enters there with the environment as the truth.
    fn adapt_edge(&mut self, id: StateId, live: &[u64], loop_header: bool) {
        let row = id as usize;
        for register in 0..self.registers {
            if !bit(live, register) {
                self.types[row * self.registers + register] = Ty::Bottom;
            }
        }
        if loop_header {
            for slot in &mut self.slot_rows[row * self.slots..(row + 1) * self.slots] {
                *slot = slot.join(Slot::UNLOADED);
            }
        }
    }
}

/// Live registers before each instruction, one bitset row per instruction.
pub struct Live<'a> {
    words: usize,
    bits: List<'a, u64>,
}

impl Live<'_> {
    fn row(&self, position: usize) -> &[u64] {
        self.bits
            .get(position * self.words..(position + 1) * self.words)
            .unwrap_or(&[])
    }

    /// Whether `register` is live before the instruction at `position`; nothing is live past the
    /// last instruction.
    pub fn get(&self, position: usize, register: usize) -> bool {
        bit(self.row(position), register)
    }
}

pub(crate) fn bit(words: &[u64], index: usize) -> bool {
    words
        .get(index / 64)
        .is_some_and(|word| word & (1 << (index % 64)) != 0)
}

/// The loads whose pc [`Builder::collect_slots`] maps to the variable's slot, so that feedback
/// a compiled load records at that pc reaches the recompile's plan of the variable.
pub(crate) fn marks(op: Op) -> bool {
    matches!(op, Op::GetVar | Op::Argument | Op::Subscript)
}

/// Sets `slot` in a bitset that grows to hold it.
fn mark_slot(words: &mut List<'_, u64>, slot: usize) {
    let length = (slot + 1).div_ceil(64);
    if words.len() < length {
        words.resize(length, 0);
    }
    set_bit(words, slot, true);
}

fn set_bit(words: &mut [u64], index: usize, value: bool) {
    if let Some(word) = words.get_mut(index / 64) {
        if value {
            *word |= 1 << (index % 64);
        } else {
            *word &= !(1 << (index % 64));
        }
    }
}

/// One decoded instruction, whose operands are the bytecode's own words.
#[derive(Clone, Copy, Debug)]
pub struct Inst<'a> {
    pub pc: usize,
    pub op: Op,
    operands: &'a [i32],
}

impl Inst<'_> {
    pub fn operand(&self, index: usize) -> usize {
        self.operands[index] as usize
    }
}

/// How an instruction the JIT does not specialize affects the compiled activation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Effect {
    /// Reads and writes only its registers, and never signals a condition.
    Pure,
    /// Runs no R code unless one of these registers holds an object or an ALTREP vector (whose
    /// methods a package may write in R) or an environment (whose promises and active bindings
    /// a read may run), or a handler is established while the activation has its frame, since
    /// a warning runs the handler; in each case it is opaque. In a call inlined without its
    /// frame nothing is signalled, so a handler does not matter there.
    PureUnlessObserved,
    /// May run arbitrary R code, which may read or rebind the frame's variables.
    Opaque,
}

/// Whether a [`Action::Step`] first offers its instruction to tier 0's fast handler for it
/// (`bytecode::fast_step`), which runs an element read or store without the step's write-back,
/// validation and reload when its shape applies.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fast {
    No,
    /// A read of `[`, `[[` or `$`, which writes only its destination register.
    Read,
    /// `x$name` for an ASCII `name` (a `CHARSXP`, never `NA` or empty): compiled code finds the
    /// first element named exactly `name` in a list that is not an object or ALTREP by comparing
    /// the interned names by identity, as tier 0's fast handler does, and runs that handler for
    /// anything else.
    Field {
        name: Sexp,
    },
    /// A store into this slot's vector, which the handler finds in the frame and changes in
    /// place.
    Store(usize),
    /// No handler: compiled code answers a builtin call from the header of its one argument,
    /// in register `argument`, and steps only for a value the inspection leaves to the builtin.
    Inspect {
        argument: usize,
        inspection: Inspection,
    },
    /// `switch`'s arm: compiled code finds the arm of a string selector among the names of the
    /// `switch` whose table is `table`, a constant of the code with `constants`, by identity,
    /// and steps for any other selector.
    Switch {
        table: Sexp,
        constants: Sexp,
    },
    /// A closure call whose callee has compiled code, which the call enters directly on a
    /// frame of its own ([`bytecode::call_compiled`]) rather than through tier 0's dispatch.
    /// `own` when the callee is the body itself.
    Direct {
        own: bool,
    },
}

/// What a builtin call reads from its argument's header, so compiled code makes no call for it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Inspection {
    /// A type predicate such as `is.null(x)`: whether the argument's type is one of `kinds`, a
    /// bit set indexed by [`SexpType`]. The builtin answers for a ry record or `I64`, which it
    /// converts first, and where `unclassed` is set for an object, whose class decides.
    Kind { kinds: u32, unclassed: bool },
    /// `length(x)` of a vector that is neither an object nor ALTREP, or of `NULL`.
    Length,
    /// `!x` of a logical scalar without attributes, which keeps no names to carry over.
    Not,
    /// `is.na(x)` of a logical, integer or double scalar without attributes.
    IsNa,
    /// `names(x)` of a vector that is neither an object nor ALTREP: its `names` attribute
    /// itself, as tier 0's builtin returns it, or `NULL` when it has neither names nor `dim`.
    /// A one-dimensional array's names are its dimnames, which the builtin reads.
    Names,
}

impl Inspection {
    /// The type of the builtin's result.
    pub fn result(self) -> Ty {
        match self {
            Inspection::Kind { .. } | Inspection::Not | Inspection::IsNa => Ty::Lgl,
            Inspection::Length => Ty::Int,
            Inspection::Names => Ty::Boxed,
        }
    }

    /// Whether the inspection applies to an argument of type `ty`. Of an unboxed scalar, a
    /// type predicate or `length` is a constant, and the others leave it to an intrinsic, or
    /// would box it only to call the builtin. `!` or `is.na` of a known vector makes a vector,
    /// which the inspection's scalar result would fail to check on every call.
    pub fn takes(self, ty: Ty) -> bool {
        match self {
            Inspection::Kind { .. } | Inspection::Length => true,
            Inspection::Not | Inspection::IsNa => ty == Ty::Boxed,
            Inspection::Names => !ty.in_variables(),
        }
    }
}

/// Scalar arithmetic the JIT does inline.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Numeric {
    /// On `i32`s with R's `NA` and overflow rules.
    Int,
    /// On `f64`s, converting integer and logical operands.
    Dbl,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Intrinsic {
    /// `x[i]` or `x[[i]]` on a plain vector with a scalar index.
    Element,
    /// `x[i, j]` on an ordinary matrix with scalar subscripts, whose element type comes from
    /// what the site has read so far; compiled code checks the matrix's shape and type.
    MatrixElement,
    Length,
    Negate(Numeric),
    Not,
    IsNa,
    Sqrt,
    Exp,
    Log,
    Abs(Numeric),
    Floor,
    Ceiling,
    /// `%%`
    Modulo(Numeric),
    /// `%/%`
    IntegerDivide(Numeric),
    /// `max(a, b)` or `min(a, b)` (when not `max`) on two numeric scalars: integers when both
    /// are, doubles otherwise.
    Extreme {
        max: bool,
        numeric: Numeric,
    },
    /// `Dict.is_empty()` or `Set.is_empty()` (when `set`). Their `len` has no intrinsic because it
    /// returns a ry `I64`, which no register type holds.
    CollectionEmpty {
        set: bool,
    },
    /// `Dict.contains()` or `Set.contains()`.
    CollectionContains {
        set: bool,
    },
    /// `Dict.get()`.
    DictGet,
    /// `x$name` on a record of this layout, whose field is slot `index`, as the site's shape
    /// cache recorded it.
    Field {
        layout: u32,
        index: u32,
    },
    /// `a:b` on numeric scalars when it makes integers, which compiled code builds without the
    /// builtin call; any other result is tier 0's to make.
    Colon,
}

/// Where the argument of a native call or an inlined call comes from.
#[derive(Clone, Copy, Debug)]
pub enum Argument {
    Unboxed {
        register: usize,
        ty: Ty,
    },
    /// A loaded variable whose boxed value is in its slot cell.
    Slot(usize),
}

/// What an inlined call ([`Action::Frame`]) passes for one formal, which the callee's first
/// load of the formal reads.
#[derive(Clone, Copy, Debug)]
pub enum Passing {
    /// What the caller evaluated before the call.
    Value(Argument),
    /// The planning body's formal of this name, which compiled code has not loaded and which
    /// may hold a promise nothing has forced. The callee's load of its formal reads the
    /// binding in the outermost frame, through every inlined caller that passed it on, and
    /// forces a promise only when that runs no code. Any other promise leaves compiled code
    /// at the load.
    Variable(Sexp),
    /// Nothing: the callee has never read the formal, and a read hands the call to tier 0,
    /// which binds the formal to a promise.
    Promise,
    /// A literal: the argument itself (a string, `NULL`, a constant vector, or a number the
    /// callee reads boxed), or the formal's default where the call leaves the formal out.
    /// Nothing evaluates a literal, so the callee's load reads the object itself.
    Literal(Sexp),
    /// Nothing, because the call leaves the formal out and it has no default or one that is
    /// code. The callee has never read the formal, and a read hands the call to tier 0, which
    /// binds the default as a promise or reports the missing argument.
    Omitted,
    /// The callee's `...` formal, which holds the arguments the call passes after the
    /// formals' ([`Action::Frame`]).
    Dots,
    /// The argument at this position in the planning body's own `...`, passed on as tier 0
    /// passes it: the argument itself, a promise the callee's load forces only when that runs
    /// no code, as for [`Passing::Variable`].
    Dotted(usize),
}

/// A call that passes its caller's `...` on ([`Action::Frame`]): the position of `...` among
/// the call's arguments and the names of the arguments it holds, which a caller that is an
/// inlined call of its own knows. For the compiled body's own `...`, which differs between
/// calls, they are what tier 0's plan of the site last saw (`bytecode::spread_names`), and
/// the call checks at its start that `...` holds that many arguments with those names, none
/// of them empty, or gives the call to tier 0.
#[derive(Clone, Copy, Debug)]
pub struct Spread<'a> {
    pub at: usize,
    pub names: &'a [Sexp],
    pub guarded: bool,
}

/// Where an argument of a call with its `...` spread out comes from: the call's own argument
/// at an index, or the element at an index of the planning body's `...`.
#[derive(Clone, Copy)]
enum Origin {
    Call(usize),
    Dots(usize),
}

/// A callback-taking library function compiled code runs as a loop of its own.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Traversal {
    pub fold: Fold,
    pub source: Source,
    /// Visits the elements from the last to the first.
    pub backwards: bool,
    /// Also passes the callback each element's 1-based position, as its last argument.
    pub indexed: bool,
    /// Starts at the position the argument after the collection gives (`List.walk_from`).
    pub from: bool,
}

/// What a [`Traversal`] makes of the callback's answers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fold {
    /// The state after `f(state, ...)` for each element in turn. With `until`, `f` answers
    /// `:Continue(state)` or `:Break(state)`, and a break ends the walk.
    Walk { until: bool },
    /// `List.map`: a list of the answers.
    Map,
    /// `List.keep_if` and, when false, `List.drop_if`.
    Filter(bool),
    /// `List.any`: stops at the first element that passes.
    Any,
    /// `List.all`: stops at the first element that fails.
    All,
    /// `List.count_if`.
    CountIf,
    /// `List.find_first` and its kin: `:Ok` of the first element that passes, or of its
    /// position when `index`, and `:Err(:NotFound)` when none does.
    Find { index: bool },
}

/// What a [`Traversal`] walks over.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Source {
    /// A plain list, each element one argument.
    List,
    /// A dictionary, each entry two arguments: the key, then the value.
    Dict,
    /// A set, each key one argument.
    Set,
}

impl Traversal {
    fn of(name: &str) -> Option<Traversal> {
        let (source, function) = name.split_once('.')?;
        let source = match source {
            "List" => Source::List,
            "Dict" => Source::Dict,
            "Set" => Source::Set,
            _ => return None,
        };
        let plain = Traversal {
            fold: Fold::Walk { until: false },
            source,
            backwards: false,
            indexed: false,
            from: false,
        };
        let until = Fold::Walk { until: true };
        let traversal = match (source, function) {
            (_, "walk") => plain,
            (_, "walk_until") => Traversal {
                fold: until,
                ..plain
            },
            (Source::List, "walk_backwards") => Traversal {
                backwards: true,
                ..plain
            },
            (Source::List, "walk_backwards_until") => Traversal {
                fold: until,
                backwards: true,
                ..plain
            },
            (Source::List, "walk_with_index") => Traversal {
                indexed: true,
                ..plain
            },
            (Source::List, "walk_with_index_until") => Traversal {
                fold: until,
                indexed: true,
                ..plain
            },
            (Source::List, "walk_from") => Traversal {
                from: true,
                ..plain
            },
            (Source::List, "walk_from_until") => Traversal {
                fold: until,
                from: true,
                ..plain
            },
            (Source::List, "map") => Traversal {
                fold: Fold::Map,
                ..plain
            },
            (Source::List, "map_with_index") => Traversal {
                fold: Fold::Map,
                indexed: true,
                ..plain
            },
            (Source::List, "keep_if") => Traversal {
                fold: Fold::Filter(true),
                ..plain
            },
            (Source::List, "drop_if") => Traversal {
                fold: Fold::Filter(false),
                ..plain
            },
            (Source::List, "any") => Traversal {
                fold: Fold::Any,
                ..plain
            },
            (Source::List, "all") => Traversal {
                fold: Fold::All,
                ..plain
            },
            (Source::List, "count_if") => Traversal {
                fold: Fold::CountIf,
                ..plain
            },
            (Source::List, "find_first" | "find_last" | "find_first_index" | "find_last_index") => {
                Traversal {
                    fold: Fold::Find {
                        index: function.ends_with("_index"),
                    },
                    backwards: function.starts_with("find_last"),
                    ..plain
                }
            }
            _ => return None,
        };
        Some(traversal)
    }

    /// Whether the callback is a predicate, whose answer must be `TRUE` or `FALSE`.
    pub fn is_predicate(self) -> bool {
        !matches!(self.fold, Fold::Walk { .. } | Fold::Map)
    }

    /// How many arguments the callback takes for each element, before any position.
    fn items(self) -> usize {
        if self.source == Source::Dict { 2 } else { 1 }
    }
}

/// What compiled code does at one instruction.
#[derive(Clone, Copy, Debug)]
pub enum Action<'a> {
    /// Nothing: the instruction is unreachable or folds away.
    Skip,
    /// Stores `NULL` into registers whose values are dead, so the collector can reclaim them.
    /// `register` and the registers in `range`.
    Clear {
        register: usize,
        range: (usize, usize),
    },
    /// Makes `srcref` the current srcref, for a statement no debugger stops at.
    Srcref(Sexp),
    Constant {
        dst: usize,
        value: Sexp,
        ty: Ty,
    },
    /// Reads a slot; `load` when the slot may not be loaded, with the type to refine to.
    /// `forcing` marks a load that may evaluate a default argument, which runs in this frame.
    /// `volatile` marks a variable whose reads have called an active binding: the load leaves
    /// the slot unloaded, so the next read calls the binding again.
    GetVar {
        dst: usize,
        slot: usize,
        load: Option<Ty>,
        forcing: bool,
        volatile: bool,
    },
    SetVar {
        slot: usize,
        src: usize,
        /// Whether a compact sequence is copied on the way in: the body assigns into the
        /// variable, whose first assignment would expand the sequence, and a plain vector keeps
        /// its loads and element assignments native. A variable once found holding an ALTREP
        /// vector compiled code does not copy ([`feedback::UNCOPIED_ALTREP`]) is never expanded.
        expand: bool,
    },
    /// A function lookup resolved at compile time; the speculations check it still holds.
    GetFun {
        dst: usize,
        function: Sexp,
    },
    /// A function lookup that finds a closure in a slot, loading the slot first when `load`.
    GetFunSlot {
        dst: usize,
        slot: usize,
        load: Option<Ty>,
    },
    /// A call of a closure whose body was inlined: each step with the state before it, on
    /// registers past tier 0's own. The steps have no effect but loading slots, so every check
    /// that fails in them hands the call itself back to tier 0.
    Inline {
        steps: &'a [(Action<'a>, StateId)],
    },
    /// A library traversal whose callback was inlined: compiled code loops over the collection
    /// itself, unboxing each element's arguments into `items` and running `steps`, which leave
    /// the callback's value in `result`. `prelude` loads the variables the callback reads once,
    /// before the loop. Like an inlined call, none of the steps has an effect, so any check that
    /// fails hands the whole call back to tier 0, which runs it from the start.
    Traverse {
        traversal: Traversal,
        collection: usize,
        /// For [`Traversal::from`], the register of the position to start at and its type.
        start: Option<(usize, Ty)>,
        /// For a walk, the register of the initial state and the temporary the callback reads
        /// the state from.
        accumulator: Option<(usize, usize)>,
        /// For a callback named by a variable, its register and the closure the loop inlines,
        /// which the loop checks the register still holds.
        expected: Option<(usize, Sexp)>,
        /// The temporaries the callback reads each element's arguments from, unboxed to their
        /// types: the element, or a dictionary entry's key and value. `None` for an argument
        /// the callback never reads.
        items: [Option<(usize, Ty)>; 2],
        /// For a dictionary or set, the temporaries the loop keeps its keys and values in.
        parts: Option<(usize, usize)>,
        prelude: &'a [(Action<'a>, StateId)],
        steps: &'a [(Action<'a>, StateId)],
        result: (usize, Ty),
        /// For a `walk_until`, the logical register that is true when the callback breaks.
        broke: Option<usize>,
        dst: usize,
    },
    /// The unboxed `then` where the logical `condition` is true and `otherwise` where it is
    /// false. An `NA` condition hands the instruction to tier 0, which raises `if`'s error.
    Select {
        dst: usize,
        condition: usize,
        then: usize,
        otherwise: usize,
        ty: Ty,
    },
    /// Loads a slot without forcing a promise, handing the instruction to tier 0 when the
    /// variable is not a plain value. Only inlined calls use it.
    Peek {
        slot: usize,
        ty: Ty,
    },
    /// Builds the record, tuple or tag of `layout` from registers `base..base + count`, an
    /// unboxed number going into its slot without being boxed.
    Construct {
        dst: usize,
        layout: u32,
        base: usize,
        count: usize,
    },
    /// `list()` of registers `args`, named by the tags of `call`'s arguments when any has one.
    List {
        dst: usize,
        call: Sexp,
        args: &'a [usize],
    },
    /// Copies an unboxed scalar between registers.
    Move {
        dst: usize,
        src: usize,
        ty: Ty,
    },
    /// A call of a closure known at compile time whose body, planned as `callee`, runs here on
    /// registers of its own but without a call frame. `steps` evaluate the arguments that have
    /// no effect, and the callee reads each where it first loads the formal ([`Passing`]). Any
    /// point that could look at the missing frame hands the call to tier 0 through a frame
    /// state, which gives it its real frame first. `dst` gets the type every `Return` agrees on.
    /// The call's targets are the callee's formals, then the arguments its `...` collects.
    /// `args[i]` is what target `i` gets; `positions[i]` its argument's position as tier 0
    /// matches them (`interp::eval::direct_sources`), negative when the call leaves it out,
    /// where a `spread` call counts the arguments with its `...` spread out. `forces[i]` is a
    /// bitset of the planning body's own targets whose promises the callee's first read of
    /// target `i` forces. Only an inlined body records them, because its targets are bound to
    /// no promise that could record the force itself.
    Frame {
        steps: &'a [(Action<'a>, StateId)],
        callee: &'a Plan<'a>,
        function: Sexp,
        call: Sexp,
        args: &'a [Passing],
        positions: &'a [i32],
        forces: &'a [u64],
        spread: Option<Spread<'a>>,
        dst: (usize, Ty),
    },
    /// Calls a native function with the arguments `steps` leave in `args` (scalars unboxed,
    /// vectors as objects), and puts its unboxed value in `dst`. When the function fails, tier 0
    /// runs the call instead.
    NativeCall {
        steps: &'a [(Action<'a>, StateId)],
        native: &'static Native,
        args: &'a [Argument],
        dst: usize,
    },
    /// Runs a fast-path prologue in tier 0 as an opaque step, returning its value from compiled
    /// code when it finishes the call.
    Prologue {
        dst: usize,
    },
    /// Runs the instruction in tier 0, then refines its destination register.
    Step {
        effect: Effect,
        objects: &'a [usize],
        dst: Option<(usize, Ty)>,
        fast: Fast,
    },
    /// Runs an [`Op::Fused`] pass in tier 0, reading the call operands it evaluated ahead from
    /// `reads`. When the pass computes the expression, `dst` holds its value, checked to be of
    /// type `ty`, and control goes to the jump target; otherwise it falls through to the
    /// ordinary code.
    Fused {
        dst: usize,
        ty: Ty,
        reads: &'a [usize],
    },
    /// The instruction's check always passes, so control falls through.
    FallThrough,
    /// Control always goes to the jump target.
    Branch,
    BranchUnlessBuiltin {
        function: usize,
    },
    BranchUnlessSame {
        function: usize,
        expected: Sexp,
    },
    BranchIfObject {
        src: usize,
    },
    /// Discards the code unless `src` is not an object, for a [`Op::BranchIfObject`] whose
    /// target has never run.
    GuardNotObject {
        src: usize,
    },
    /// Branches unless `src` is a plain record, tuple or tag of `layout`.
    BranchUnlessShape {
        src: usize,
        layout: u32,
    },
    /// Branches unless `src` is a plain tag named `tag`.
    BranchUnlessTag {
        src: usize,
        tag: u32,
    },
    /// Branches unless `src` matches the literal pattern constant `pattern`.
    BranchUnlessLiteral {
        src: usize,
        pattern: Sexp,
    },
    Jump,
    JumpUnless {
        src: usize,
    },
    Arithmetic {
        arith: Arith,
        numeric: Numeric,
        dst: usize,
        left: usize,
        right: usize,
    },
    Comparison {
        arith: Arith,
        numeric: Numeric,
        dst: usize,
        left: usize,
        right: usize,
    },
    Intrinsic {
        intrinsic: Intrinsic,
        dst: usize,
        args: &'a [usize],
        result: Ty,
    },
    Return {
        src: usize,
    },
    ForInit {
        index: usize,
        src: usize,
        refine: Option<Ty>,
    },
    ForStep {
        index: usize,
        src: usize,
        slot: usize,
    },
    /// Releases the reference `ForInit` took on the sequence.
    ForEnd {
        src: usize,
    },
    Visible(bool),
    LogicLeft {
        dst: usize,
        src: usize,
        is_and: bool,
    },
    LogicRight {
        dst: usize,
        left: usize,
        right: usize,
        is_and: bool,
    },
    /// `x[i] <- value` in place on a plain vector, with a generic path that copies or grows.
    SubAssign {
        dst: usize,
        slot: usize,
        index: usize,
        value: usize,
        store: Store,
    },
    /// `x[i, j] <- value` in place on an ordinary matrix, with a generic path that copies or
    /// hands the assignment to tier 0.
    SubAssignMatrix {
        dst: usize,
        slot: usize,
        row: usize,
        column: usize,
        value: usize,
    },
}

pub struct Block {
    /// Index of the first instruction.
    pub start: usize,
    /// One past the last instruction.
    pub end: usize,
    pub entry: Option<StateId>,
}

/// No block starts at this pc.
const NO_BLOCK: u32 = u32::MAX;

pub struct Plan<'a> {
    pub insts: List<'a, Inst<'a>>,
    /// The number of the closure's formals, which hold the first positions of its slot frame.
    pub formals: usize,
    /// The position of each of `slots` in the code's slot table, `None` for a variable the
    /// table does not hold.
    pub positions: List<'a, Option<usize>>,
    /// Registers past tier 0's that hold the unboxed values of inlined calls. They never live
    /// across an instruction and never reach tier 0.
    pub temporaries: usize,
    pub blocks: List<'a, Block>,
    /// The block each pc starts, by pc, or [`NO_BLOCK`].
    block_at: List<'a, u32>,
    pub actions: List<'a, Action<'a>>,
    /// The state before each instruction, `None` when it is unreachable.
    before: List<'a, Option<StateId>>,
    pub live: Live<'a>,
    pub slots: List<'a, Sexp>,
    /// By slot, the pc of a variable load ([`marks`]) of the variable, where a `Peek` of the
    /// same body records what it finds.
    pub loads: List<'a, Option<usize>>,
    pub registers: usize,
    pub loops: usize,
    pub speculations: List<'a, Speculation>,
    /// The edges leaving instruction `position` are `edges[edge_ranges[position]..edge_ranges[position + 1]]`:
    /// the state along each, by target pc, the fallthrough edge included.
    edge_ranges: List<'a, u32>,
    edges: List<'a, (usize, StateId)>,
    /// The registers boxed before instruction `position` are
    /// `boxings[boxing_ranges[position]..boxing_ranges[position + 1]]`.
    boxing_ranges: List<'a, u32>,
    boxings: List<'a, usize>,
    pub states: States<'a>,
    /// Blocks a backward jump targets, where on-stack replacement may enter.
    pub loop_headers: List<'a, usize>,
    /// The blocks entered only by falling through from the block before them, by bit, so
    /// compiled code reaches their first instruction only from that block's last.
    continuations: List<'a, u64>,
    /// By slot, a bitset of the variables loaded at every read because a read called an
    /// active binding.
    pub volatile: List<'a, u64>,
}

impl fmt::Debug for Plan<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "Plan({} instructions)", self.insts.len())
    }
}

/// The refusal at entry for a body with a loop whose work outside the loops would save nothing
/// in compiled code: there it hands instructions back to tier 0, each of which costs a call
/// into tier 0 on top of the work, and runs too little natively to make up for them. The loops
/// still gain, so the body compiles once a loop is hot, and only the loop enters compiled code.
pub const MOSTLY_TIER0: &str = "compiled code would hand most instructions to tier 0";

/// The refusal for a body whose loops would hand so many instructions back to tier 0 that an
/// iteration in compiled code costs more than one in tier 0. It is final, and like [`SMALL`]
/// it leaves the recorded type feedback in place.
pub const STEPPING_LOOP: &str = "the loops would hand too many instructions to tier 0";

/// The refusal for a body whose hot loop has not taken enough backward jumps for what compiled
/// code saves on each to repay compiling the body. It is not final: the loop asks again once
/// it has.
pub const UNPAID_LOOP: &str = "the loop has not run long enough to repay compiling the body";

/// The refusal for a body whose hot `for` loop runs too few passes in the running activation
/// for what compiled code saves on a call to repay entering it. Like [`UNPAID_LOOP`] it is
/// not final: the loop asks again once the body has taken as many backward jumps again.
pub const SHORT_LOOP: &str = "the loop ends too soon to repay entering compiled code";

/// The refusal for compiling a fully typed closure at its first call when the call cannot run
/// long: the body has no loop and calls no closure or native function directly, so the
/// activation ends after a few instructions. Compiling costs about a millisecond, a thousand
/// times such a call, so the body waits until it is hot like any other.
pub const BRIEF: &str = "the first call would end before compiling paid for itself";

impl Plan<'_> {
    /// Whether block `block` is entered only by falling through from the block before it.
    pub fn continues(&self, block: usize) -> bool {
        bit(&self.continuations, block)
    }

    pub fn block_at(&self, pc: usize) -> Option<usize> {
        self.block_at
            .get(pc)
            .copied()
            .filter(|&block| block != NO_BLOCK)
            .map(|block| block as usize)
    }

    pub fn before(&self, position: usize) -> Option<StateRef<'_>> {
        self.before[position].map(|id| self.states.get(id))
    }

    /// The registers holding a [`Ty::Num`] that the instruction at `position` reads as objects,
    /// which code generation boxes before it.
    pub fn boxings(&self, position: usize) -> &[usize] {
        let (start, end) = (
            self.boxing_ranges[position] as usize,
            self.boxing_ranges[position + 1] as usize,
        );
        &self.boxings[start..end]
    }

    pub fn edges(&self, position: usize) -> &[(usize, StateId)] {
        let (start, end) = (
            self.edge_ranges[position] as usize,
            self.edge_ranges[position + 1] as usize,
        );
        &self.edges[start..end]
    }

    pub fn state(&self, id: StateId) -> StateRef<'_> {
        self.states.get(id)
    }
}

/// The formals whose default is an expression rather than a constant or nothing.
unsafe fn defaulted_formals(formals: Sexp, arena: Arena<'_>) -> Map<'_, Sexp, ()> {
    let mut defaulted = Map::with_hasher_in(FxBuildHasher, arena);
    let mut formal = formals;
    while formal.kind() == SexpType::Pairlist {
        let default = formal.car();
        if matches!(
            default.kind(),
            SexpType::Language | SexpType::Symbol | SexpType::Promise
        ) && default != values::missing_arg()
        {
            defaulted.insert(formal.tag(), ());
        }
        formal = formal.cdr();
    }
    defaulted
}

/// Registers past tier 0's for the values of inlined calls.
const TEMPORARIES: usize = 32;

/// How deeply an inlined call may itself inline calls.
const MAX_INLINE_DEPTH: usize = 3;

/// The longest body, in bytecode words, that is planned as an inlined frame. A longer one runs
/// long enough that the frame it saves is a small share of the call.
const MAX_FRAME_WORDS: usize = 512;

/// How many bytecode words of callees one compilation plans as inlined frames, refused ones
/// included. Planning a callee costs time and arena memory whether or not the call gets its
/// frame, and a body with many call sites would otherwise plan every callee three levels deep.
const FRAME_BUDGET: usize = 4096;

/// An inlined call being lowered.
struct Lowering<'a> {
    /// The state as of the next step.
    state: State<'a>,
    steps: List<'a, (Action<'a>, StateId)>,
    /// The next free temporary register.
    next: usize,
    /// The formals of the closure being inlined and the registers holding their arguments.
    scope: SmallVec<[(Sexp, usize); 4]>,
    /// The environment of the closure being inlined when it is not this activation's, in
    /// which case its body sees only its formals and the functions of that environment.
    closed: Option<Sexp>,
    /// Whether the code being lowered is the body of an inlined closure, whose assignments bind
    /// its own locals, rather than this activation's code (a call's arguments), whose
    /// assignments write this frame's variables.
    inlined: bool,
    /// Whether the expression being lowered is one R evaluates only on some paths (a branch
    /// of `if`, anything inside a closure call), although its steps run every time.
    conditional: bool,
    /// The planning body's formals the steps so far read on every path, by position.
    forces: u64,
}

impl Lowering<'_> {
    fn temporary(&mut self) -> Option<usize> {
        (self.next < self.state.registers.len()).then(|| {
            self.next += 1;
            self.next - 1
        })
    }
}

/// The register of a callback argument inlined code must not read.
const UNUSED: usize = usize::MAX;

/// Why a body is not compiled.
#[derive(Clone, Copy, Debug)]
pub struct Refusal(pub &'static str);

impl From<ssa::Error> for Refusal {
    fn from(error: ssa::Error) -> Self {
        Refusal(error.0)
    }
}

/// The refusal for a body that has not run far enough to have the type feedback it needs,
/// which a later attempt may well get past.
pub const COLD: &str = "the body has no type feedback yet";

/// The refusal for a body one of whose instructions kept leaving compiled code
/// ([`feedback::HANDED_OFF`]) and has no form that stays in it, such as the start of a `for`
/// loop over an empty sequence. It is final.
pub const LEAVING: &str = "an instruction keeps leaving compiled code";

/// The refusal for a body without a loop whose compiled code would hand every instruction that
/// does real work back to tier 0, such as a wrapper around one `.Internal` call. Such code saves
/// tier 0 only its dispatch, which repays the compilation after far more calls than most such
/// bodies ever get.
pub const NOTHING_NATIVE: &str = "compiled code would run nothing natively";

/// The refusal for a body without a loop none of whose instructions compiled code could ever
/// run natively, whatever types the profile records. Unlike [`NOTHING_NATIVE`] it is final, and
/// it is decided before the body records anything.
pub const NEVER_NATIVE: &str = "no instruction of the body could run natively";

/// The refusal for the loop-free body of a closure with a native entry, such as `isTRUE`, which
/// runs only for the calls the native code declines. Those are too few and too varied for
/// compiled code to repay its compilation, and in a process that has compiled nothing else the
/// first compile reads several megabytes of the code generator's own machine code into memory.
/// It is final.
pub const NATIVE_ENTRY: &str = "the closure's calls run natively";

/// The refusal for a loop-free body that turned hot but runs too rarely for compiled code to
/// repay its compilation. Like [`COLD`] it is not final: the body asks again after another
/// threshold of entries, with its call rate measured afresh.
pub const RARE: &str = "the body runs too rarely to repay compiling it";

/// The refusal for a loop-free body whose native work saves less per call than entering
/// compiled code from tier 0 and handing instructions back to it cost, such as
/// `function(x) x^2`. It is final: the body's instructions decide it, or what its plan had to
/// leave to tier 0. The body keeps the type feedback it recorded, so compiled callers can
/// still inline it.
pub const SMALL: &str = "the body does too little natively to repay entering compiled code";

/// What compiled code does itself and what it hands to tier 0, as instruction counts.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Work {
    /// The scalar arithmetic instructions compiled code runs itself.
    pub arithmetic: usize,
    /// The scalar comparisons and the `&&` and `||` operands compiled code runs itself.
    pub comparisons: usize,
    /// The other instructions compiled code runs itself, other than [`Work::calls`]: an
    /// intrinsic or an inspection in place of a builtin call, an element assignment, a
    /// backward jump.
    pub native: usize,
    /// The calls compiled code makes itself other than [`Work::frames`]: closure calls it
    /// inlines into the caller's frame, native calls, and calls of a builtin it runs as a loop
    /// over their argument.
    pub calls: usize,
    /// The closure calls compiled code inlines with a frame of their own in its register
    /// window, which save the call's setup and return but run the callee's instructions as
    /// the callee's plan has them.
    pub frames: usize,
    /// The assignments of a variable compiled code keeps in a register rather than tier 0's
    /// frame.
    pub assignments: usize,
    /// The `for` loops compiled code starts, setting up the sequence and the counter itself.
    pub loop_starts: usize,
    /// The instructions compiled code hands to tier 0 one at a time.
    pub steps: usize,
    /// The closure calls compiled code hands to tier 0, which make the call without tier 0's
    /// fast closure call.
    pub call_steps: usize,
    /// The closure calls compiled code makes directly into another callee's compiled code.
    pub direct_calls: usize,
    /// The closure calls compiled code makes directly into its own body's compiled code,
    /// whose entries thereby skip tier 0's.
    pub own_calls: usize,
    /// The reads of `[`, `[[` or `$` compiled code runs through tier 0's fast handler, which
    /// skip the step's write-back and reload.
    pub fast_reads: usize,
    /// The stores into a vector compiled code runs through tier 0's fast handler.
    pub fast_stores: usize,
    /// The builtin calls compiled code makes through the builtin's direct entry, which boxes
    /// the arguments again for the call.
    pub direct_entries: usize,
    /// The variables compiled code writes back to the frame before those instructions: one
    /// for each variable that may differ from the frame before each step that can read it.
    pub writes: usize,
    /// The write-backs compiled code stores itself, into the box the variable's slot holds
    /// from the pass before ([`IN_PLACE_SLOTS`]). They are not among [`Work::writes`].
    pub rewrites: usize,
    /// The variables compiled code reads from the frame outside the body's loops, where each
    /// call reads them once. A variable first read inside a loop is read from the frame on the
    /// first pass only, so it is not counted.
    pub loads: usize,
}

impl Work {
    /// This work and `weight` times `other`.
    pub fn plus(self, other: Work, weight: usize) -> Work {
        Work {
            arithmetic: self.arithmetic + weight * other.arithmetic,
            comparisons: self.comparisons + weight * other.comparisons,
            native: self.native + weight * other.native,
            calls: self.calls + weight * other.calls,
            frames: self.frames + weight * other.frames,
            assignments: self.assignments + weight * other.assignments,
            loop_starts: self.loop_starts + weight * other.loop_starts,
            steps: self.steps + weight * other.steps,
            call_steps: self.call_steps + weight * other.call_steps,
            direct_calls: self.direct_calls + weight * other.direct_calls,
            own_calls: self.own_calls + weight * other.own_calls,
            fast_reads: self.fast_reads + weight * other.fast_reads,
            fast_stores: self.fast_stores + weight * other.fast_stores,
            direct_entries: self.direct_entries + weight * other.direct_entries,
            writes: self.writes + weight * other.writes,
            rewrites: self.rewrites + weight * other.rewrites,
            loads: self.loads + weight * other.loads,
        }
    }

    /// The work of this that `part` does not do, where `part` is a part of it.
    pub fn without(self, part: Work) -> Work {
        Work {
            arithmetic: self.arithmetic.saturating_sub(part.arithmetic),
            comparisons: self.comparisons.saturating_sub(part.comparisons),
            native: self.native.saturating_sub(part.native),
            calls: self.calls.saturating_sub(part.calls),
            frames: self.frames.saturating_sub(part.frames),
            assignments: self.assignments.saturating_sub(part.assignments),
            loop_starts: self.loop_starts.saturating_sub(part.loop_starts),
            steps: self.steps.saturating_sub(part.steps),
            call_steps: self.call_steps.saturating_sub(part.call_steps),
            direct_calls: self.direct_calls.saturating_sub(part.direct_calls),
            own_calls: self.own_calls.saturating_sub(part.own_calls),
            fast_reads: self.fast_reads.saturating_sub(part.fast_reads),
            fast_stores: self.fast_stores.saturating_sub(part.fast_stores),
            direct_entries: self.direct_entries.saturating_sub(part.direct_entries),
            writes: self.writes.saturating_sub(part.writes),
            rewrites: self.rewrites.saturating_sub(part.rewrites),
            loads: self.loads.saturating_sub(part.loads),
        }
    }
}

/// The most variables a write-back site inside a loop stores in place itself, where each is
/// an unboxed scalar whose slot holds the box an earlier pass left. A site with more dirty
/// variables calls the helper for all of them: code per variable at every site grew the
/// compile time of large bodies with sites times variables.
pub const IN_PLACE_SLOTS: usize = 6;

/// What the instructions of a body allow compiled code to do, whatever its profile records.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Shape {
    /// The body loops, or holds bytecode the scan cannot read, which counts as a loop because
    /// nothing bounds what it runs.
    pub loops: bool,
    /// The instructions the plan may turn into native work, other than [`Shape::calls`]. A
    /// call of a builtin counts when it names one the plan has a native form for; a builtin
    /// reached through another name is missed, which costs only the compiled code, not
    /// correctness.
    pub native: usize,
    /// The calls of a builtin the plan may run as a loop over its argument.
    pub calls: usize,
    /// The closure calls, each of which the plan may inline with a frame of its own.
    pub frames: usize,
    /// The variable assignments, each of which the plan may keep in a register.
    pub assignments: usize,
}

impl Shape {
    /// Whether some profile could make [`Plan::runs_natively`] true.
    pub fn may_run_natively(self) -> bool {
        self.loops || self.native > 0 || self.calls > 0 || self.frames > 0
    }

    /// The most a plan of the body could run itself, with nothing handed to tier 0.
    pub fn work(self) -> Work {
        Work {
            native: self.native,
            calls: self.calls,
            frames: self.frames,
            assignments: self.assignments,
            ..Work::default()
        }
    }
}

pub unsafe fn shape(code: Sexp) -> Shape {
    let words = values::ints(code.car());
    let constants = code.cdr();
    let unbounded = Shape {
        loops: true,
        native: 0,
        calls: 0,
        frames: 0,
        assignments: 0,
    };
    if values::length(constants.element(bytecode::LOOPS)) > 0 {
        return unbounded;
    }
    let mut native = 0;
    let mut calls = 0;
    let mut frames = 0;
    let mut assignments = 0;
    let mut pc = 0;
    while pc < words.len() {
        let Some(op) = bytecode::op_of(words[pc] as u32) else {
            return unbounded;
        };
        let count = operand_count(op);
        let Some(operands) = words.get(pc + 1..pc + 1 + count) else {
            return unbounded;
        };
        let operand = |index: usize| operands[index] as usize;
        let counts = match op {
            Op::Arithmetic
            | Op::LogicLeft
            | Op::LogicRight
            | Op::SubAssign
            | Op::SubAssignMatrix
            | Op::CallBuiltinRebinding
            | Op::Field
            | Op::Item
            | Op::Slot
            | Op::ForInit
            | Op::ForStep
            | Op::ForEnd
            | Op::Internal => true,
            Op::CallGeneric | Op::CallRebinding => {
                frames += 1;
                false
            }
            Op::Jump if operand(0) <= pc => return unbounded,
            Op::Jump => false,
            Op::CallBuiltin => {
                let function = constants.element(operand(2)).car();
                function.kind() != SexpType::Symbol || {
                    let name = values::symbol_name(function);
                    if Traversal::of(&name).is_some() {
                        calls += 1;
                        false
                    } else {
                        name == "[" || has_intrinsic(&name) || inspection_for(&name).is_some()
                    }
                }
            }
            Op::SetVar => {
                assignments += 1;
                false
            }
            Op::Constant
            | Op::GetVar
            | Op::Argument
            | Op::Subscript
            | Op::GetFun
            | Op::BranchUnlessBuiltin
            | Op::BranchUnlessSame
            | Op::BranchIfObject
            | Op::Ast
            | Op::Guard
            | Op::JumpUnless
            | Op::Return
            | Op::Invisible
            | Op::Visible
            | Op::Closure
            | Op::DispatchSubject
            | Op::EndStatement
            | Op::CallTailUpdate
            | Op::MatchShape
            | Op::MatchTag
            | Op::MatchLiteral
            | Op::MatchFail
            | Op::Construct
            | Op::Move
            | Op::BoundEval
            | Op::MatchCondition
            | Op::SwitchArm
            | Op::Replace
            | Op::ComplexAssign
            | Op::Missing
            | Op::At
            | Op::Namespace
            | Op::SuperAssign
            | Op::SuperSubAssign
            | Op::SetSrcref
            | Op::Resume
            | Op::Fused
            | Op::Unfused
            | Op::Prologue => false,
        };
        native += usize::from(counts);
        pc += 1 + count;
    }
    Shape {
        loops: false,
        native,
        calls,
        frames,
        assignments,
    }
}

impl Plan<'_> {
    /// Whether compiled code would do some of the body's work itself: a loop, or arithmetic,
    /// a comparison, an intrinsic, an element assignment, `&&` or `||`, or a call it inlines or
    /// makes directly.
    pub fn runs_natively(&self) -> bool {
        !self.loop_headers.is_empty() || self.actions.iter().any(native)
    }

    /// Whether one activation of the body can run long: it has a loop, or it calls a closure
    /// or native function directly, which may be the body itself.
    pub fn may_run_long(&self) -> bool {
        !self.loop_headers.is_empty()
            || self
                .actions
                .iter()
                .any(|action| matches!(action, Action::NativeCall { .. }))
    }

    /// Whether a write-back site inside a loop stores variable `slot`, of type `ty`, in place:
    /// an unboxed scalar among the body's own locals. A formal is left to the helper, which
    /// clears its missing bit.
    pub fn in_place(&self, slot: usize, ty: Ty) -> bool {
        matches!(ty, Ty::Int | Ty::Lgl | Ty::Dbl)
            && self.positions[slot].is_some_and(|position| position >= self.formals)
    }

    /// The body's loops, each as the pc its backward jump targets and the jump's pc. A loop
    /// with a `next` jumps back from more than one place, so it has an entry per jump.
    pub fn loops(&self) -> SmallVec<[(usize, usize); 4]> {
        self.insts
            .iter()
            .filter(|inst| inst.op == Op::Jump && inst.operand(0) <= inst.pc)
            .map(|inst| (inst.operand(0), inst.pc))
            .collect()
    }

    /// The work of the whole body, split into the instructions outside its loops and those
    /// inside. An instruction is inside a loop when it lies between a backward jump and the
    /// jump's target, and it counts [`LOOP_WEIGHT`] times per loop around the innermost one,
    /// the usual static estimate of how much more often a nested loop's body runs: one
    /// instruction handed to tier 0 in an outer loop must not outweigh an inner loop that runs
    /// natively. A backward jump counts as native work, because a compiled loop's own control
    /// costs no dispatch. A call handed to tier 0 that has never returned a value (`feedback`)
    /// counts as no work: it is a path the body has not taken, such as `stop()` under a check,
    /// and costs nothing until it runs. So does every instruction on a path the body has not
    /// taken ([`Plan::ran`]): native code there saves nothing, and counting it compiled bodies
    /// that return early (`match.fun` for a function) for work they never do. A call inlined
    /// with a frame of its own counts as the frame and the callee's work, which has no loop.
    ///
    /// `hot` is the target of the backward jump that asked for the compile, if one did. The
    /// work of one pass through that loop is counted apart, without the loops nested inside
    /// it: the body counts every loop's backward jumps together, so a nested loop's passes
    /// are counted by its own jumps.
    pub unsafe fn work(&self, feedback: &[i32], hot: Option<usize>) -> BodyWork {
        let ran = self.ran(feedback);
        let backward = |inst: &Inst| inst.op == Op::Jump && inst.operand(0) <= inst.pc;
        let loops = self.loops();
        // A loop with a `next` jumps back to its target from more than one place.
        let hot = hot.and_then(|target| {
            let last = loops
                .iter()
                .filter(|&&(first, _)| first == target)
                .map(|&(_, last)| last)
                .max()?;
            Some((target, last))
        });
        let never_ran = |inst: &Inst| feedback.get(inst.pc).is_none_or(|&bits| bits == 0);
        let shares = if loops.is_empty() {
            self.shares(feedback)
        } else {
            SmallVec::new()
        };
        let mut block = 0;
        let mut work = BodyWork::default();
        for (position, (inst, action)) in self.insts.iter().zip(self.actions.iter()).enumerate() {
            while self
                .blocks
                .get(block)
                .is_some_and(|current| current.end <= position)
            {
                block += 1;
            }
            if !bit(&ran, position) {
                continue;
            }
            let depth = loops
                .iter()
                .filter(|&&(first, last)| first <= inst.pc && inst.pc <= last)
                .count();
            if depth == 0 && matches!(action, Action::GetVar { load: Some(_), .. }) {
                work.outside.loads += 1;
                work.whole.loads += 1;
                work.per_call.loads += shares.get(block).copied().unwrap_or(0);
            }
            let done = match action {
                Action::Inline { .. } | Action::Traverse { .. } | Action::NativeCall { .. } => {
                    Work {
                        calls: 1,
                        ..Work::default()
                    }
                }
                Action::Frame {
                    callee, function, ..
                } => {
                    // Only a closure that holds its compiled body is inlined.
                    let constants = function.cdr().cdr();
                    let inner = unsafe {
                        callee
                            .work(values::ints(constants.element(FEEDBACK)), None)
                            .whole
                    };
                    Work {
                        frames: inner.frames + 1,
                        // An inlined call's variables are written back by the helper alone.
                        writes: inner.writes + inner.rewrites,
                        rewrites: 0,
                        loads: 0,
                        ..inner
                    }
                }
                Action::Step { .. }
                    if matches!(inst.op, Op::CallGeneric | Op::CallBuiltin | Op::Internal)
                        && never_ran(inst) =>
                {
                    continue;
                }
                // The lookup of a function for a call that has never run is on the same
                // untaken path.
                Action::Step { .. }
                    if inst.op == Op::GetFun
                        && self.insts[position + 1..]
                            .iter()
                            .find(|later| {
                                later.op == Op::CallGeneric && later.operand(1) == inst.operand(0)
                            })
                            .is_some_and(never_ran) =>
                {
                    continue;
                }
                Action::Step {
                    fast: Fast::Inspect { .. } | Fast::Switch { .. } | Fast::Field { .. },
                    ..
                } => Work {
                    native: 1,
                    ..Work::default()
                },
                // A step that runs tier 0's fast handler, or a builtin's direct entry, makes
                // no round trip through the stepping helper and writes nothing back.
                Action::Step {
                    fast: Fast::Read, ..
                } => Work {
                    fast_reads: 1,
                    ..Work::default()
                },
                Action::Step {
                    fast: Fast::Store(_),
                    ..
                } => Work {
                    fast_stores: 1,
                    ..Work::default()
                },
                Action::Step {
                    effect: Effect::PureUnlessObserved,
                    ..
                } if inst.op == Op::CallBuiltin => Work {
                    direct_entries: 1,
                    ..Work::default()
                },
                // A step that may run R code writes back every variable that may be dirty.
                Action::Step {
                    effect: Effect::Opaque,
                    ..
                } => {
                    let (mut dirty, mut scalars) = (0, 0);
                    if let Some(state) = self.before(position) {
                        for (slot, held) in state.slots.iter().enumerate() {
                            if held.may_be(status::DIRTY) {
                                dirty += 1;
                                scalars += usize::from(self.in_place(slot, held.ty));
                            }
                        }
                    }
                    if depth == 0 || dirty > IN_PLACE_SLOTS {
                        scalars = 0;
                    }
                    let call = inst.op == Op::CallGeneric;
                    let direct = match action {
                        Action::Step {
                            fast: Fast::Direct { own },
                            ..
                        } => Some(*own),
                        _ => None,
                    };
                    Work {
                        steps: usize::from(!call),
                        call_steps: usize::from(call && direct.is_none()),
                        direct_calls: usize::from(direct == Some(false)),
                        own_calls: usize::from(direct == Some(true)),
                        writes: dirty - scalars,
                        rewrites: scalars,
                        ..Work::default()
                    }
                }
                Action::Step { .. } => Work {
                    steps: 1,
                    ..Work::default()
                },
                Action::Arithmetic { .. } => Work {
                    arithmetic: 1,
                    ..Work::default()
                },
                Action::SetVar { .. } => Work {
                    assignments: 1,
                    ..Work::default()
                },
                Action::ForInit { .. } => Work {
                    loop_starts: 1,
                    ..Work::default()
                },
                Action::Comparison { .. }
                | Action::LogicLeft { .. }
                | Action::LogicRight { .. } => Work {
                    comparisons: 1,
                    ..Work::default()
                },
                action if native(action) || backward(inst) => Work {
                    native: 1,
                    ..Work::default()
                },
                _ => continue,
            };
            let (part, weight) = match depth.checked_sub(1) {
                None => (&mut work.outside, 1),
                Some(around) => (
                    &mut work.looped,
                    LOOP_WEIGHT.pow(around.min(MAX_WEIGHTED_DEPTH) as u32),
                ),
            };
            let in_hot = hot.is_some_and(|(target, end)| {
                target <= inst.pc
                    && inst.pc <= end
                    && !loops
                        .iter()
                        .any(|&(first, last)| target < first && first <= inst.pc && inst.pc <= last)
            });
            for (part, weight) in [
                (part, weight),
                (&mut work.whole, 1),
                (&mut work.hot, usize::from(in_hot)),
                (&mut work.per_call, shares.get(block).copied().unwrap_or(0)),
            ] {
                *part = part.plus(done, weight);
            }
        }
        work
    }

    /// The instructions tier 0's feedback says the body has run, as a bitset by position:
    /// those of the blocks reached from the entry along branches it has taken. A `JumpUnless`
    /// records each direction it took, and one that recorded none ends the path, which covers
    /// a body tier 0 runs without recording: every call of it runs the stretch before its
    /// first such branch ([`certain_prefix`]). Any other branch counts as taken both ways.
    fn ran(&self, feedback: &[i32]) -> SmallVec<[u64; 4]> {
        let mut ran: SmallVec<[u64; 4]> = smallvec![0; self.insts.len().div_ceil(64).max(1)];
        let mut reached: SmallVec<[u64; 4]> = smallvec![0; self.blocks.len().div_ceil(64).max(1)];
        let mut pending: SmallVec<[usize; 8]> = SmallVec::new();
        if !self.blocks.is_empty() {
            set_bit(&mut reached, 0, true);
            pending.push(0);
        }
        while let Some(index) = pending.pop() {
            let block = &self.blocks[index];
            for position in block.start..block.end {
                set_bit(&mut ran, position, true);
            }
            for successor in self.taken_successors(index, feedback).into_iter().flatten() {
                if !bit(&reached, successor) {
                    set_bit(&mut reached, successor, true);
                    pending.push(successor);
                }
            }
        }
        ran
    }

    /// Each block's share of a mean call of a body without loops, in [`CALL_SHARES`]ths: the
    /// entry block has all of it, and a block passes its share on to the successors tier 0's
    /// feedback says it has taken ([`Plan::taken_successors`]). Without counts per branch, a
    /// branch that went both ways is taken as going each way half the time, and a `switch`
    /// as choosing each of its arms and its default alike: its arm tests, one after another,
    /// would otherwise give the last arms almost nothing.
    fn shares(&self, feedback: &[i32]) -> SmallVec<[usize; 16]> {
        let mut shares: SmallVec<[usize; 16]> = smallvec![0; self.blocks.len()];
        if let Some(entry) = shares.first_mut() {
            *entry = CALL_SHARES;
        }
        for index in 0..self.blocks.len() {
            let share = shares[index];
            match self.taken_successors(index, feedback) {
                [Some(arm), Some(rest)] if index < arm && arm < rest => {
                    let taken = share / self.arms_left(index);
                    shares[arm] += taken;
                    shares[rest] += share - taken;
                }
                successors => {
                    let forward = successors
                        .into_iter()
                        .flatten()
                        .filter(|&next| next > index);
                    let Some(each) = share.checked_div(forward.clone().count()) else {
                        continue;
                    };
                    for successor in forward {
                        shares[successor] += each;
                    }
                }
            }
        }
        shares
    }

    /// How many ways a branch at the end of block `index` can still go: for a `switch`'s arm
    /// test, the arms from this one on and the default, and two for any other branch.
    fn arms_left(&self, index: usize) -> usize {
        let test = |block: usize| {
            self.blocks
                .get(block)
                .and_then(|block| block.end.checked_sub(1))
                .and_then(|last| self.insts.get(last))
                .filter(|last| last.op == Op::BranchUnlessSame)
        };
        let Some(first) = test(index) else {
            return 2;
        };
        let mut tests = 0;
        let mut current = Some(first);
        while let Some(last) = current.filter(|last| last.operand(0) == first.operand(0)) {
            tests += 1;
            current = jump_target(last)
                .and_then(|pc| self.block_at.get(pc))
                .and_then(|&block| test(block as usize));
        }
        tests + 1
    }

    /// The blocks that follow block `index` along the branches compiled code can take: a
    /// `JumpUnless` each way tier 0's feedback recorded, a branch the plan decided the one way
    /// it decided, and any other branch both ways.
    fn taken_successors(&self, index: usize, feedback: &[i32]) -> [Option<usize>; 2] {
        let block = &self.blocks[index];
        let Some(position) = block.end.checked_sub(1) else {
            return [None, None];
        };
        let Some(last) = self.insts.get(position) else {
            return [None, None];
        };
        let (falls, jumps) = match self.actions.get(position) {
            Some(Action::FallThrough | Action::GuardNotObject { .. }) => (true, false),
            Some(Action::Branch) => (false, true),
            _ if last.op == Op::JumpUnless => {
                let bits = feedback.get(last.pc).map_or(0, |&bits| bits as u32);
                (
                    bits & feedback::BRANCH_NOT_TAKEN != 0,
                    bits & feedback::BRANCH_TAKEN != 0,
                )
            }
            _ => (falls_through(last.op), true),
        };
        let next = self
            .insts
            .get(block.end)
            .filter(|_| falls)
            .map(|inst| inst.pc);
        let target = jump_target(last).filter(|_| jumps);
        [next, target].map(|pc| {
            pc.and_then(|pc| self.block_at.get(pc))
                .map(|&block| block as usize)
                .filter(|&block| block < self.blocks.len())
        })
    }
}

/// [`Plan::work`]: the plain counts of the whole body, the counts outside its loops, the
/// nesting-weighted counts inside them, and the counts of one pass through the loop that asked
/// for the compile.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct BodyWork {
    pub whole: Work,
    pub outside: Work,
    pub looped: Work,
    pub hot: Work,
    /// For a body without loops, the counts of a mean call in [`CALL_SHARES`]ths, each
    /// instruction weighted by its block's share ([`Plan::shares`]).
    pub per_call: Work,
}

/// The parts of a call [`BodyWork::per_call`] counts in.
pub const CALL_SHARES: usize = 1 << 10;

const LOOP_WEIGHT: usize = 8;
const MAX_WEIGHTED_DEPTH: usize = 4;

fn native(action: &Action<'_>) -> bool {
    matches!(
        action,
        Action::Inline { .. }
            | Action::Traverse { .. }
            | Action::Frame { .. }
            | Action::NativeCall { .. }
            | Action::Arithmetic { .. }
            | Action::Comparison { .. }
            | Action::Intrinsic { .. }
            | Action::List { .. }
            | Action::SubAssign { .. }
            | Action::SubAssignMatrix { .. }
            | Action::LogicLeft { .. }
            | Action::LogicRight { .. }
    )
}

/// The frame a body runs in, which decides where the plan keeps its variables.
#[derive(Clone, Copy)]
pub enum Frame {
    /// A closure's frame, which binds `formals` and the symbols the body assigns, each in a
    /// slot. Names it does not bind are looked up from `enclosure`, the enclosure of the
    /// closure's environment.
    Closure { formals: Sexp, enclosure: Sexp },
    /// The global environment `env`, where a top-level loop runs. It has no locals, so the plan
    /// has no slots: every variable read and write is a tier-0 step on `env`'s bindings, which
    /// code the loop calls must see at once. Function lookups start at `env` itself, because any
    /// of its bindings may shadow the search path, and a later binding of a speculated symbol
    /// invalidates the code like any other redefinition.
    #[expect(
        dead_code,
        reason = "the tier's entry is not wired to top-level loops, which run with the tier off"
    )]
    Global { env: Sexp },
}

/// Builds the plan for `code`, a body that runs in `frame`, in `arena`. A `patient` plan
/// refuses as [`COLD`] when an instruction whose result type matters has never run, because
/// code compiled without that type runs the instruction in tier 0 for as long as it lives. A
/// `shared` plan speculates only on lookups that every enclosure resolves the same way (see
/// `runtime::SHARED`).
pub unsafe fn plan<'a>(
    arena: Arena<'a>,
    code: Sexp,
    frame: Frame,
    patient: bool,
    shared: bool,
) -> Result<Plan<'a>, Refusal> {
    let budget = arena.0.alloc(Cell::new(FRAME_BUDGET));
    plan_at(arena, code, frame, patient, shared, 0, budget, None)
}

/// [`plan`] for a body `depth` inlined calls inside the one being compiled, whose `...` holds
/// arguments with `dots` names when it is an inlined call's.
#[allow(clippy::too_many_arguments)]
unsafe fn plan_at<'a>(
    arena: Arena<'a>,
    code: Sexp,
    frame: Frame,
    patient: bool,
    shared: bool,
    depth: usize,
    budget: &'a Cell<usize>,
    dots: Option<&'a [Sexp]>,
) -> Result<Plan<'a>, Refusal> {
    let constants = code.cdr();
    let source = constants.element(bytecode::SOURCE);
    let (formals, enclosure, locals, global) = match frame {
        Frame::Closure { formals, enclosure } => {
            // A body that reflects on its frame can bind any symbol, which slots cannot model.
            let Some(locals) = bytecode::local_symbols(source, formals) else {
                return Err(Refusal("the body reflects on its frame"));
            };
            (formals, enclosure, locals, false)
        }
        Frame::Global { env } => (values::nil(), env, FxHashSet::default(), true),
    };
    let insts = decode(arena, code)?;
    let tier_state = values::ints(constants.element(PROFILE))[profile::TIER_STATE];
    let registers = values::ints(constants.element(bytecode::REGISTERS))[0] as usize;
    let loops = bytecode::loop_count(code);
    let mut builder = Builder {
        arena,
        code,
        enclosure,
        shared,
        feedback: values::ints(constants.element(FEEDBACK)),
        insts,
        slot_of: Map::with_hasher_in(FxBuildHasher, arena),
        slots: List::new_in(arena),
        loads: List::new_in(arena),
        speculated: Map::with_hasher_in(FxBuildHasher, arena),
        speculations: List::new_in(arena),
        registers,
        defaulted: defaulted_formals(formals, arena),
        volatile: List::new_in(arena),
        locals,
        hints: List::new_in(arena),
        modified: List::new_in(arena),
        uncopied: List::new_in(arena),
        declared: List::new_in(arena),
        callees: Map::with_hasher_in(FxBuildHasher, arena),
        formals: values::pairlist_items(formals)
            .iter()
            .map(|&(symbol, _)| symbol)
            .collect(),
        lazy_formals: depth == 0 && tier_state >= 0 && tier_state & UNFORCED_FORMALS != 0,
        no_frames: depth == 0 && tier_state >= 0 && tier_state & NO_FRAMES != 0,
        depth,
        budget,
        dots,
        closure_code: Map::with_hasher_in(FxBuildHasher, arena),
        states: States::new_in(arena, registers + TEMPORARIES, 0),
        edges: List::new_in(arena),
        patient,
        global,
    };
    builder.collect_slots(formals);
    builder.states = States::new_in(arena, registers + TEMPORARIES, builder.slots.len());
    let (mut blocks, block_at, successors, loop_headers) = builder.blocks();
    let live = builder.liveness(&blocks, &successors);
    let mut predecessors: List<'_, u32> = List::with_capacity_in(blocks.len(), arena);
    predecessors.resize(blocks.len(), 0);
    for &successor in successors.iter().flatten().flatten() {
        if let Some(count) = predecessors.get_mut(successor) {
            *count += 1;
        }
    }
    let mut continuations = List::new_in(arena);
    continuations.resize(blocks.len().div_ceil(64).max(1), 0u64);
    for block in 1..blocks.len() {
        let continues = predecessors[block] == 1
            && successors[block - 1][0] == Some(block)
            && loop_headers.binary_search(&block).is_err();
        set_bit(&mut continuations, block, continues);
    }
    builder.fixpoint(&mut blocks, &block_at, &live, &loop_headers)?;
    let count = builder.insts.len();
    let mut actions = List::with_capacity_in(count, arena);
    let mut before = List::with_capacity_in(count, arena);
    before.resize(count, None);
    let mut edge_ranges = List::with_capacity_in(count + 1, arena);
    let mut edges = List::new_in(arena);
    let mut boxing_ranges = List::with_capacity_in(count + 1, arena);
    let mut boxings = List::new_in(arena);
    let mut state = State::bottom(arena, registers + TEMPORARIES, builder.slots.len());
    // Each instruction adds the row before it and usually a fallthrough edge.
    builder.states.reserve(2 * count + blocks.len());
    for block in &blocks {
        let Some(entry) = block.entry else {
            for _ in block.start..block.end {
                actions.push(Action::Skip);
                edge_ranges.push(edges.len() as u32);
                boxing_ranges.push(boxings.len() as u32);
            }
            continue;
        };
        builder.states.load(entry, &mut state);
        for (slot, position) in before[block.start..block.end].iter_mut().zip(block.start..) {
            let start = boxings.len() as u32;
            boxings.extend(builder.box_operands(position, &mut state));
            boxing_ranges.push(start);
            *slot = Some(builder.states.push(&state));
            builder.edges.clear();
            actions.push(builder.transfer(position, &mut state)?);
            edge_ranges.push(edges.len() as u32);
            edges.extend_from_slice(&builder.edges);
        }
    }
    edge_ranges.push(edges.len() as u32);
    boxing_ranges.push(boxings.len() as u32);
    let table = constants.element(bytecode::SLOTS);
    let names = if table == values::nil() {
        values::nil()
    } else {
        table.element(1)
    };
    let mut positions = List::with_capacity_in(builder.slots.len(), arena);
    positions.extend(
        builder.slots.iter().map(|&symbol| {
            (0..values::length(names)).find(|&index| names.element(index) == symbol)
        }),
    );
    Ok(Plan {
        formals: values::length(formals),
        positions,
        boxing_ranges,
        boxings,
        temporaries: TEMPORARIES,
        insts: builder.insts,
        blocks,
        block_at,
        actions,
        before,
        live,
        slots: builder.slots,
        loads: builder.loads,
        registers,
        loops,
        speculations: builder.speculations,
        edge_ranges,
        edges,
        states: builder.states,
        loop_headers,
        continuations,
        volatile: builder.volatile,
    })
}

/// Decodes the instruction words.
pub unsafe fn decode(arena: Arena<'_>, code: Sexp) -> Result<List<'_, Inst<'_>>, Refusal> {
    let words = values::ints(code.car());
    let mut insts = List::new_in(arena);
    let mut pc = 0;
    while pc < words.len() {
        let op = bytecode::op_of(words[pc] as u32).ok_or(Refusal("an unknown opcode"))?;
        let count = operand_count(op);
        let operands = words
            .get(pc + 1..pc + 1 + count)
            .ok_or(Refusal("a truncated instruction"))?;
        insts.push(Inst { pc, op, operands });
        pc += 1 + count;
    }
    Ok(insts)
}

/// What each formal of a closure whose byte code is `code` has held: the type its signature
/// declares for a scalar, or else the join of what tier 0 saw at the body's reads of it.
unsafe fn formal_hints(arena: Arena<'_>, code: Sexp, formals: Sexp) -> Option<SmallVec<[Ty; 4]>> {
    let constants = code.cdr();
    let feedback = values::ints(constants.element(FEEDBACK));
    let symbols: SmallVec<[Sexp; 4]> = values::pairlist_items(formals)
        .iter()
        .map(|(symbol, _)| *symbol)
        .collect();
    let mut hints: SmallVec<[Ty; 4]> = smallvec![Ty::Bottom; symbols.len()];
    for inst in decode(arena, code).ok()? {
        if !matches!(inst.op, Op::GetVar | Op::Argument | Op::Subscript) {
            continue;
        }
        let symbol = constants.element(inst.operand(1));
        let bits = feedback.get(inst.pc).map_or(0, |&bits| bits as u32);
        if let Some(index) = symbols.iter().position(|&formal| formal == symbol)
            && bits != 0
        {
            hints[index] = hints[index].join(from_feedback(bits));
        }
    }
    let source = constants.element(bytecode::SOURCE);
    let (declared, _) = annotations::declared_formals(formals, source);
    for (hint, declared) in hints.iter_mut().zip(declared) {
        if let Some(declared) = declared {
            let ty = declared_ty(declared);
            if ty.is_unboxed() {
                *hint = ty;
            }
        }
    }
    Some(hints)
}

/// The base builtins that run no R code given plain arguments, so calling them leaves the
/// frame's variables alone. Internal generics among them dispatch on objects, which is why calls
/// check their boxed arguments first.
const PURE_BUILTINS: &[&str] = &[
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
    "asin",
    "acos",
    "atan",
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
    "rnorm",
    "runif",
    "rexp",
    "rbinom",
    "rpois",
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
    "paste",
    "paste0",
    "unlist",
    "names",
    "any",
    "all",
    "which",
    "rev",
    "as.integer",
    "as.numeric",
    "as.double",
    "as.character",
    "as.logical",
    "is.numeric",
    "is.character",
    "is.logical",
    "is.function",
    "identical",
    "range",
    "dim",
    "list",
    "abs",
    "mean",
    "var",
    "order",
    "sort",
    "max",
    "pmin",
    "pmax",
];

struct Builder<'a> {
    arena: Arena<'a>,
    code: Sexp,
    enclosure: Sexp,
    shared: bool,
    feedback: &'a [i32],
    insts: List<'a, Inst<'a>>,
    slot_of: Map<'a, Sexp, usize>,
    slots: List<'a, Sexp>,
    /// [`Plan::loads`].
    loads: List<'a, Option<usize>>,
    /// Speculation results by symbol, so each lookup resolves once.
    speculated: Map<'a, Sexp, Option<Sexp>>,
    speculations: List<'a, Speculation>,
    registers: usize,
    /// Formals whose default is an expression. Their first load may evaluate it in this frame,
    /// where it reads and may assign the body's variables.
    defaulted: Map<'a, Sexp, ()>,
    /// By slot, whether a read of the variable has called an active binding. Such a variable is
    /// loaded at every read, since each read must call the binding again, and the load runs R
    /// code that may read and assign the body's variables.
    volatile: List<'a, u64>,
    /// The formals and every symbol the body binds. A call through one of them may find a local
    /// function first, so its head cannot be speculated from the enclosure.
    locals: FxHashSet<Sexp>,
    /// Each slot's type as tier 0 saw it at its loads, for inlined code that reads a variable
    /// compiled code has not loaded.
    hints: List<'a, Ty>,
    /// By slot, a bitset of the variables the body assigns into (`x[i] <- v`, `names(x) <-
    /// v`), which turns a compact sequence the variable held into a plain vector.
    modified: List<'a, u64>,
    /// By slot, a bitset of the variables a compiled load found holding an ALTREP vector it does
    /// not copy ([`feedback::UNCOPIED_ALTREP`]), so that every load of the variable keeps it
    /// boxed.
    uncopied: List<'a, u64>,
    /// By slot, the type the closure's signature declares for a formal, `Boxed` for anything else.
    declared: List<'a, Ty>,
    /// The plan of each closure asked to be inlined with a frame of its own and the type of
    /// its value, or `None` for one that cannot be, so each body is planned once however many
    /// calls of it the body makes.
    callees: Map<'a, (Sexp, Option<&'a [Sexp]>), Result<(&'a Plan<'a>, Ty), &'static str>>,
    /// The closure's formals in order, the variables that may hold a promise nothing has
    /// forced.
    formals: SmallVec<[Sexp; 8]>,
    /// Whether inlined code must not read a formal compiled code has not loaded: the body's
    /// formals kept arriving unforced ([`UNFORCED_FORMALS`]), and each such read hands the
    /// instruction to tier 0.
    lazy_formals: bool,
    /// Whether no call of the body gets an inlined frame ([`NO_FRAMES`]).
    no_frames: bool,
    /// How many inlined calls surround the body being planned.
    depth: usize,
    /// The bytecode words of callees the compilation may still plan as inlined frames.
    budget: &'a Cell<usize>,
    /// The names of the arguments the body's `...` holds when the body is an inlined call's,
    /// whose arguments are known at compile time.
    dots: Option<&'a [Sexp]>,
    /// The byte code of each `function` expression of this body that has run, by source body.
    /// Its feedback says what the closure's arguments have been.
    closure_code: Map<'a, Sexp, Sexp>,
    patient: bool,
    /// Every state the plan keeps, and the scratch rows of the fixpoint.
    states: States<'a>,
    /// The edges leaving the instruction [`Builder::transfer`] last ran, by target pc.
    edges: List<'a, (usize, StateId)>,
    /// Whether the body runs in the global frame ([`Frame::Global`]), which has no slots.
    global: bool,
}

impl<'a> Builder<'a> {
    unsafe fn constant(&self, index: usize) -> Sexp {
        self.code.cdr().element(index)
    }

    unsafe fn collect_slots(&mut self, formals: Sexp) {
        if self.global {
            return;
        }
        for position in 0..self.insts.len() {
            let inst = &self.insts[position];
            let symbol_operand = match inst.op {
                Op::GetVar | Op::Argument | Op::Subscript => Some(inst.operand(1)),
                Op::SetVar => Some(inst.operand(0)),
                Op::ForStep => Some(inst.operand(2)),
                // `ComplexAssign` names its target only inside its call, but the compiler emits
                // it only as the cold branch of a `SubAssign`, `SubAssignMatrix` or `Replace` of
                // the same variable, which marks the slot modified.
                Op::SubAssign | Op::SubAssignMatrix | Op::Replace => Some(inst.operand(1)),
                _ => None,
            };
            if let Some(operand) = symbol_operand {
                let symbol = self.constant(operand);
                if !self.slot_of.contains_key(&symbol) {
                    self.slot_of.insert(symbol, self.slots.len());
                    self.slots.push(symbol);
                    self.loads.push(None);
                    self.hints.push(Ty::Bottom);
                    self.declared.push(Ty::Boxed);
                }
                let slot = self.slot_of[&symbol];
                if marks(inst.op) && self.loads[slot].is_none() {
                    self.loads[slot] = Some(inst.pc);
                }
                if matches!(inst.op, Op::SubAssign | Op::SubAssignMatrix | Op::Replace) {
                    mark_slot(&mut self.modified, slot);
                }
                let bits = self.feedback.get(inst.pc).map_or(0, |&bits| bits as u32);
                if matches!(inst.op, Op::GetVar | Op::Subscript)
                    && bits & feedback::ACTIVE_BINDING != 0
                {
                    mark_slot(&mut self.volatile, slot);
                }
                if bits & feedback::UNCOPIED_ALTREP != 0 {
                    mark_slot(&mut self.uncopied, slot);
                }
            }
        }
        // A second pass, because a load that comes before the body's first assignment into the
        // variable must already see it as modified.
        for position in 0..self.insts.len() {
            let inst = &self.insts[position];
            let bits = self.feedback.get(inst.pc).map_or(0, |&bits| bits as u32)
                & !(feedback::ACTIVE_BINDING | feedback::MISSING);
            if matches!(inst.op, Op::GetVar | Op::Argument | Op::Subscript) && bits != 0 {
                let slot = self.slot_of[&self.constant(inst.operand(1))];
                self.hints[slot] = self.hints[slot].join(self.variable_ty(slot, bits));
            }
        }
        let source = self.code.cdr().element(bytecode::SOURCE);
        let (declared, _) = annotations::declared_formals(formals, source);
        let mut formal = formals;
        for declared in declared {
            if formal.kind() != SexpType::Pairlist {
                break;
            }
            if let (Some(declared), Some(&slot)) = (declared, self.slot_of.get(&formal.tag())) {
                let ty = declared_ty(declared);
                self.declared[slot] = ty;
                if self.hints[slot] == Ty::Bottom {
                    self.hints[slot] = ty;
                }
            }
            formal = formal.cdr();
        }
    }

    /// The position of `symbol` among the closure's formals.
    fn formal(&self, symbol: Sexp) -> Option<usize> {
        self.formals.iter().position(|&formal| formal == symbol)
    }

    fn slot(&self, symbol: Sexp) -> usize {
        self.slot_of[&symbol]
    }

    /// The layout and slot a `$` site's shape cache holds, once tier 0 has seen a record there.
    /// Reads slot `index` of the record of `layout` in `src`. A boxed slot is loaded as it is,
    /// so only an unboxed scalar's type is something the read itself checks.
    fn slot_read(
        &mut self,
        state: &mut State<'a>,
        dst: usize,
        src: usize,
        layout: u32,
        index: u32,
        feedback: Ty,
    ) -> Action<'a> {
        let result = if feedback.is_unboxed() {
            feedback
        } else {
            Ty::Boxed
        };
        state.registers[dst] = result;
        Action::Intrinsic {
            intrinsic: Intrinsic::Field { layout, index },
            dst,
            args: self.slice([src]),
            result,
        }
    }

    fn cached_field(&self, shape: Sexp) -> Option<(u32, u32)> {
        // SAFETY: the shape constant is the two-element integer vector the compiler made.
        let &[layout, index] = (unsafe { values::ints(shape) }) else {
            return None;
        };
        Some((u32::try_from(layout).ok()?, u32::try_from(index).ok()?))
    }

    fn feedback_bits(&self, pc: usize) -> u32 {
        self.feedback.get(pc).map_or(0, |&bits| bits as u32)
    }

    fn feedback_at(&self, pc: usize) -> Ty {
        from_feedback(self.feedback.get(pc).map_or(0, |&bits| bits as u32))
    }

    /// Whether the instruction at `pc` has never recorded a value.
    fn never_ran(&self, pc: usize) -> bool {
        self.feedback_bits(pc) & !feedback::HANDED_OFF == 0
    }

    /// Whether compiled code kept handing the instruction at `pc` to tier 0
    /// ([`feedback::HANDED_OFF`]), so that a fast path for it would leave again.
    fn handed_off(&self, pc: usize) -> bool {
        self.feedback_bits(pc) & feedback::HANDED_OFF != 0
    }

    /// The type a load at `pc` of the variable in `slot` expects: what tier 0 has read there, or
    /// before it has read anything, the type the closure's signature declares for that formal.
    fn load_ty(&self, pc: usize, slot: usize) -> Ty {
        if self.never_ran(pc) && !bit(&self.uncopied, slot) {
            return self.declared[slot];
        }
        // A variable that has held both an integer and a double scalar, such as the argument
        // of a closure shared by `make_scaler(2)` and `make_scaler(0.5)`, loads as `Num`, which
        // its arithmetic reads unboxed, rather than as a boxed value every reader hands back to
        // tier 0.
        let bits = self.feedback_bits(pc) & !feedback::ACTIVE_BINDING;
        if bits == feedback::INTEGER_SCALAR | feedback::DOUBLE_SCALAR {
            return Ty::Num;
        }
        self.variable_ty(slot, bits)
    }

    /// The type a load of the variable in `slot` speculates on from its feedback `bits`. A
    /// variable the body assigns into, such as `count <- 0:(n - 1L)` updated by `count[[r]] <-
    /// r`, holds a compact sequence only until the first assignment, so it loads as the plain
    /// vector, which also covers feedback that has seen both: the load copies a sequence it
    /// still finds compact (see `sequence_contents` in codegen), where a guess of a sequence
    /// would fail on the next pass, deoptimize and recompile the body. A variable that has held
    /// an ALTREP vector compiled code does not copy ([`feedback::UNCOPIED_ALTREP`]) loads boxed,
    /// because R keeps it compact unless an assignment into it runs, which a static `modified`
    /// cannot tell.
    fn variable_ty(&self, slot: usize, bits: u32) -> Ty {
        if bit(&self.uncopied, slot) {
            return Ty::Boxed;
        }
        let modified = bit(&self.modified, slot);
        let bits = bits & !feedback::UNCOPIED_ALTREP;
        let within = |mask: u32| bits & !mask == 0;
        let integers =
            feedback::INTEGER_SCALAR | feedback::INTEGER_VECTOR | feedback::INTEGER_SEQUENCE;
        let doubles = feedback::DOUBLE_SCALAR | feedback::DOUBLE_VECTOR | feedback::DOUBLE_SEQUENCE;
        match from_feedback(bits) {
            Ty::IntSeq if modified => Ty::IntVec,
            Ty::DblSeq if modified => Ty::DblVec,
            Ty::Boxed if bits != 0 && within(integers) => Ty::IntVec,
            Ty::Boxed if bits != 0 && within(doubles) => Ty::DblVec,
            ty => ty,
        }
    }

    /// Splits the instructions into blocks and finds each block's successors and the loop
    /// headers (the blocks a backward jump targets).
    #[allow(clippy::type_complexity)]
    fn blocks(
        &self,
    ) -> (
        List<'a, Block>,
        List<'a, u32>,
        List<'a, [Option<usize>; 2]>,
        List<'a, usize>,
    ) {
        let words = self
            .insts
            .last()
            .map_or(0, |last| last.pc + 1 + last.operands.len());
        let mut leaders = List::new_in(self.arena);
        leaders.resize(words.div_ceil(64).max(1), 0u64);
        set_bit(&mut leaders, 0, true);
        for (position, inst) in self.insts.iter().enumerate() {
            if let Some(target) = jump_target(inst) {
                set_bit(&mut leaders, target, true);
            }
            if ends_block(inst.op)
                && let Some(next) = self.insts.get(position + 1)
            {
                set_bit(&mut leaders, next.pc, true);
            }
        }
        let mut blocks: List<'a, Block> = List::new_in(self.arena);
        let mut block_at = List::with_capacity_in(words, self.arena);
        block_at.resize(words, NO_BLOCK);
        for (position, inst) in self.insts.iter().enumerate() {
            if bit(&leaders, inst.pc) {
                if let Some(last) = blocks.last_mut() {
                    last.end = position;
                }
                block_at[inst.pc] = blocks.len() as u32;
                blocks.push(Block {
                    start: position,
                    end: position + 1,
                    entry: None,
                });
            }
        }
        if let Some(last) = blocks.last_mut() {
            last.end = self.insts.len();
        }
        let lookup = |pc: usize| {
            block_at
                .get(pc)
                .copied()
                .filter(|&block| block != NO_BLOCK)
                .map(|block| block as usize)
        };
        let mut successors = List::with_capacity_in(blocks.len(), self.arena);
        for block in &blocks {
            let last = &self.insts[block.end - 1];
            let fallthrough = if falls_through(last.op) && block.end < self.insts.len() {
                lookup(self.insts[block.end].pc)
            } else {
                None
            };
            successors.push([fallthrough, jump_target(last).and_then(lookup)]);
        }
        let mut loop_headers = List::new_in(self.arena);
        for inst in self
            .insts
            .iter()
            .filter(|inst| inst.op == Op::Jump && inst.operand(0) <= inst.pc)
        {
            if let Some(header) = lookup(inst.operand(0)) {
                loop_headers.push(header);
            }
        }
        loop_headers.sort_unstable();
        loop_headers.dedup();
        (blocks, block_at, successors, loop_headers)
    }

    /// Registers live before each instruction, as tier 0 sees them (every path, including the
    /// fallback paths compiled code never takes, since deoptimization can reach them).
    fn liveness(&self, blocks: &[Block], successors: &[[Option<usize>; 2]]) -> Live<'a> {
        let words = self.registers.div_ceil(64).max(1);
        let mut live_in = List::new_in(self.arena);
        live_in.resize(blocks.len() * words, 0u64);
        let mut live = List::new_in(self.arena);
        live.resize(words, 0u64);
        let live_out = |live: &mut [u64], live_in: &[u64], index: usize| {
            live.fill(0);
            for &successor in successors[index].iter().flatten() {
                for (word, incoming) in live
                    .iter_mut()
                    .zip(&live_in[successor * words..(successor + 1) * words])
                {
                    *word |= incoming;
                }
            }
        };
        let mut changed = true;
        while changed {
            changed = false;
            for index in (0..blocks.len()).rev() {
                live_out(&mut live, &live_in, index);
                for position in (blocks[index].start..blocks[index].end).rev() {
                    apply_liveness(&self.insts[position], &mut live);
                }
                let row = &mut live_in[index * words..(index + 1) * words];
                if *row != *live {
                    row.copy_from_slice(&live);
                    changed = true;
                }
            }
        }
        let mut bits = List::new_in(self.arena);
        bits.resize(self.insts.len() * words, 0u64);
        for (index, block) in blocks.iter().enumerate() {
            live_out(&mut live, &live_in, index);
            for position in (block.start..block.end).rev() {
                apply_liveness(&self.insts[position], &mut live);
                bits[position * words..(position + 1) * words].copy_from_slice(&live);
            }
        }
        Live { words, bits }
    }

    /// Computes every reachable block's entry state. A loop header is also where on-stack
    /// replacement enters with every variable still in the environment, so its entry state
    /// allows every slot to be unloaded.
    ///
    /// Each block's entry is a row reserved up front; the rows a block's transfer adds (its
    /// edges and inlined steps) are dropped once they are joined into the targets' entries.
    unsafe fn fixpoint(
        &mut self,
        blocks: &mut [Block],
        block_at: &[u32],
        live: &Live,
        loop_headers: &[usize],
    ) -> Result<(), Refusal> {
        let mut state = State::bottom(self.arena, self.registers + TEMPORARIES, self.slots.len());
        // One entry row per block, then the edge rows of whichever block is being visited.
        let longest = blocks
            .iter()
            .map(|block| block.end - block.start)
            .max()
            .unwrap_or(0);
        self.states.reserve(blocks.len() + 2 * longest);
        for _ in 0..blocks.len() {
            self.states.push(&state);
        }
        let reserved = self.states.rows();
        let mut reached = state.clone();
        blocks[0].entry = Some(0);
        let mut work = List::new_in(self.arena);
        work.push(0usize);
        let mut rounds = 0usize;
        while let Some(index) = work.pop() {
            rounds += 1;
            if rounds > 100_000 {
                return Err(Refusal("the type analysis did not converge"));
            }
            let Some(entry) = blocks[index].entry else {
                continue;
            };
            self.states.load(entry, &mut state);
            for position in blocks[index].start..blocks[index].end {
                self.edges.clear();
                self.transfer(position, &mut state)?;
            }
            for edge in 0..self.edges.len() {
                let (target_pc, out) = self.edges[edge];
                let Some(target) = block_at
                    .get(target_pc)
                    .copied()
                    .filter(|&block| block != NO_BLOCK)
                else {
                    continue;
                };
                let target = target as usize;
                self.states.adapt_edge(
                    out,
                    live.row(blocks[target].start),
                    loop_headers.contains(&target),
                );
                let changed = match blocks[target].entry {
                    Some(existing) => self.states.join_into(existing, out),
                    None => {
                        self.states.load(out, &mut reached);
                        self.states.store(target as StateId, &reached);
                        blocks[target].entry = Some(target as StateId);
                        true
                    }
                };
                if changed && !work.contains(&target) {
                    work.push(target);
                }
            }
            self.states.truncate(reserved);
        }
        Ok(())
    }

    /// The action for the instruction at `position` and its effect on `state`. It also adds
    /// the state along each outgoing edge to [`Builder::edges`].
    unsafe fn transfer(
        &mut self,
        position: usize,
        state: &mut State<'a>,
    ) -> Result<Action<'a>, Refusal> {
        self.box_operands(position, state);
        let inst = self.insts[position];
        let operand = |index: usize| inst.operand(index);
        let next_pc = self.insts.get(position + 1).map(|next| next.pc);
        if self.handed_off(inst.pc)
            && !matches!(
                inst.op,
                Op::CallBuiltin | Op::Arithmetic | Op::CallGeneric | Op::CallRebinding
            )
        {
            return Err(Refusal(LEAVING));
        }
        let action = match inst.op {
            // The global frame's variables are its environment's bindings, which an active
            // binding or code the loop calls may read or rebind.
            Op::GetVar | Op::Argument | Op::Subscript if self.global => self.opaque_step(
                state,
                Some((operand(0), self.feedback_at(inst.pc))),
                &[],
                Effect::Opaque,
            ),
            Op::SetVar | Op::SubAssign | Op::SubAssignMatrix if self.global => {
                let dst = (inst.op != Op::SetVar).then(|| (operand(0), Ty::Boxed));
                let action = self.opaque_step(state, dst, &[], Effect::Opaque);
                state.visible = Some(false);
                action
            }
            // Compiled `for` steps keep the loop variable in a slot.
            Op::ForStep if self.global => {
                return Err(Refusal("a loop variable in the global environment"));
            }
            Op::Constant => {
                let value = self.constant(operand(1));
                let ty = constant_type(value);
                state.registers[operand(0)] = ty;
                state.visible = Some(true);
                Action::Constant {
                    dst: operand(0),
                    value,
                    ty,
                }
            }
            // The formal has been missing here, and no compiled load yields the empty argument.
            Op::Argument if self.feedback_bits(inst.pc) & feedback::MISSING != 0 => {
                self.opaque_step(state, Some((operand(0), Ty::Boxed)), &[], Effect::Opaque)
            }
            Op::GetVar | Op::Argument | Op::Subscript => {
                let slot = self.slot(self.constant(operand(1)));
                let current = state.slots[slot];
                let volatile = bit(&self.volatile, slot);
                let load = if volatile && current.may_be(status::NOT_LOADED) {
                    Some(Ty::Boxed)
                } else if current.may_be(status::NOT_LOADED) {
                    let ty = if current.may_be(status::LOADED) {
                        // `inds <- 1:n` stores a sequence that a later `inds <- which(...)` on
                        // another path replaces with a plain vector, so where the feedback has
                        // seen more than the sequence, the load expects both.
                        if matches!(current.ty, Ty::IntSeq | Ty::DblSeq) && !self.never_ran(inst.pc)
                        {
                            current.ty.join(self.load_ty(inst.pc, slot))
                        } else {
                            current.ty
                        }
                    } else if self.never_ran(inst.pc) && current.ty != Ty::Bottom {
                        // A variable forgotten across an opaque call, read where tier 0 has not
                        // read it yet (a branch not taken so far): the type it had before the call
                        // is a better guess than a boxed unknown, which leaves its arithmetic to
                        // tier 0 for good.
                        current.ty
                    } else {
                        self.load_ty(inst.pc, slot)
                    };
                    Some(if ty == Ty::Bottom { Ty::Boxed } else { ty })
                } else {
                    None
                };
                let forcing =
                    load.is_some() && (volatile || self.defaulted.contains_key(&self.slots[slot]));
                if let Some(ty) = load {
                    let mut status_bits = current.status & status::LOADED;
                    status_bits |= status::LOCAL | status::ENCLOSING;
                    // A binding's value is not kept: the next read calls it again. Code
                    // generation leaves the runtime status unloaded to match.
                    let loaded = if volatile {
                        Slot {
                            status: (current.status & status::LOADED) | status::NOT_LOADED,
                            ty: current.ty.join(Ty::Boxed),
                        }
                    } else {
                        Slot {
                            status: status_bits,
                            ty,
                        }
                    };
                    // Code generation writes the variables back before the load, and forgets them
                    // after a `forcing` one, but only when the load reaches the runtime: a load
                    // the inline frame probe answers leaves the variables as they were.
                    state.slots[slot] = loaded;
                    if forcing {
                        let mut forced = state.clone();
                        forced.flushed();
                        forced.forget_slots();
                        forced.slots[slot] = loaded;
                        state.join(&forced);
                    } else {
                        state.exposed();
                    }
                }
                state.registers[operand(0)] = state.slots[slot].ty;
                // A load can force a promise to `invisible()`, which leaves the value invisible,
                // as `withCallingHandlers(expr)` relies on.
                state.visible = if load.is_some() { None } else { Some(true) };
                Action::GetVar {
                    dst: operand(0),
                    slot,
                    load,
                    forcing,
                    volatile,
                }
            }
            Op::SetVar => {
                let slot = self.slot(self.constant(operand(0)));
                let ty = match state.registers[operand(1)] {
                    Ty::Bottom => Ty::Boxed,
                    ty => ty,
                };
                let expand = bit(&self.modified, slot)
                    && !bit(&self.uncopied, slot)
                    && matches!(ty, Ty::IntSeq | Ty::DblSeq);
                let ty = match ty {
                    Ty::IntSeq if expand => Ty::IntVec,
                    Ty::DblSeq if expand => Ty::DblVec,
                    ty => ty,
                };
                state.slots[slot] = Slot {
                    status: status::DIRTY,
                    ty,
                };
                state.visible = Some(false);
                Action::SetVar {
                    slot,
                    src: operand(1),
                    expand,
                }
            }
            Op::GetFun => {
                let symbol = self.constant(operand(1));
                if let Some(&slot) = self.slot_of.get(&symbol)
                    && let Ty::Closure(..) = state.slots[slot].ty
                    && !self.defaulted.contains_key(&symbol)
                {
                    let current = state.slots[slot];
                    let load = current.may_be(status::NOT_LOADED).then_some(current.ty);
                    if load.is_some() {
                        state.exposed();
                        state.slots[slot] = Slot {
                            status: (current.status & status::LOADED)
                                | status::LOCAL
                                | status::ENCLOSING,
                            ty: current.ty,
                        };
                    }
                    state.registers[operand(0)] = current.ty;
                    return Ok(self.finish(
                        Action::GetFunSlot {
                            dst: operand(0),
                            slot,
                            load,
                        },
                        inst.op,
                        next_pc,
                        state,
                    ));
                }
                // A name the frame may bind is not speculated on: the speculation would fail
                // whenever the frame binds a function to it, and invalidate the code.
                let speculated = if self.bound_locally(symbol) {
                    None
                } else {
                    self.speculate(symbol)
                };
                match speculated {
                    Some(function) => {
                        state.registers[operand(0)] = Ty::Fun(function);
                        Action::GetFun {
                            dst: operand(0),
                            function,
                        }
                    }
                    _ => {
                        self.opaque_step(state, Some((operand(0), Ty::Boxed)), &[], Effect::Opaque)
                    }
                }
            }
            Op::BranchUnlessBuiltin => match state.registers[operand(0)] {
                Ty::Fun(function) if function.kind() == SexpType::Builtin => Action::FallThrough,
                Ty::Fun(_) | Ty::Closure(..) => {
                    self.push_edge(operand(1), state);
                    return Ok(Action::Branch);
                }
                _ => {
                    self.push_edge(operand(1), state);
                    Action::BranchUnlessBuiltin {
                        function: operand(0),
                    }
                }
            },
            Op::BranchUnlessSame => {
                let expected = self.constant(operand(1));
                match state.registers[operand(0)] {
                    Ty::Fun(function) if function == expected => Action::FallThrough,
                    Ty::Fun(_) | Ty::Closure(..) => {
                        self.push_edge(operand(2), state);
                        return Ok(Action::Branch);
                    }
                    _ => {
                        self.push_edge(operand(2), state);
                        Action::BranchUnlessSame {
                            function: operand(0),
                            expected,
                        }
                    }
                }
            }
            Op::BranchIfObject => {
                if state.registers[operand(0)].is_plain() {
                    Action::FallThrough
                } else if self.never_ran(operand(1)) {
                    // The dispatching path has never run, so compiled code speculates the
                    // subject is not an object. Its result would otherwise join the plain
                    // path's at type Boxed and make everything that reads it run in tier 0.
                    Action::GuardNotObject { src: operand(0) }
                } else {
                    self.push_edge(operand(1), state);
                    Action::BranchIfObject { src: operand(0) }
                }
            }
            Op::Field => {
                let feedback = self.feedback_at(inst.pc);
                match self.cached_field(self.constant(operand(4))) {
                    // Only a boxed subject can be a record, and an unboxed register's window
                    // slot may be stale, so the read could not even load its kind.
                    Some((layout, index))
                        if feedback != Ty::Bottom && state.registers[operand(1)] == Ty::Boxed =>
                    {
                        state.visible = Some(true);
                        self.slot_read(state, operand(0), operand(1), layout, index, feedback)
                    }
                    // `$` runs R code only through a method of an object or an environment's
                    // promise or active binding, which the observed check sends the opaque way.
                    _ => {
                        let subject = self.slice(
                            [operand(1)]
                                .into_iter()
                                .filter(|&register| !state.registers[register].is_plain()),
                        );
                        let name = self.constant(operand(2)).car();
                        // SAFETY: a code constant lives as long as its code.
                        let fast = if element_access::exact_field_name(unsafe { Gc::adopt(name) }) {
                            Fast::Field { name }
                        } else {
                            Fast::Read
                        };
                        self.fast_step(
                            state,
                            Some((operand(0), feedback)),
                            subject,
                            Effect::PureUnlessObserved,
                            fast,
                        )
                    }
                }
            }
            Op::Item => {
                let feedback = self.feedback_at(inst.pc);
                match self.cached_field(self.constant(operand(3))) {
                    // A subject of another layout hands the read to tier 0, which takes the
                    // jump when it is not a record or tuple with that item.
                    Some((layout, index))
                        if feedback != Ty::Bottom && state.registers[operand(1)] == Ty::Boxed =>
                    {
                        state.visible = Some(true);
                        self.slot_read(state, operand(0), operand(1), layout, index, feedback)
                    }
                    // A site that never read an item is a vector or list read, which `[[`'s
                    // path compiles.
                    _ => {
                        self.push_edge(operand(4), state);
                        return Ok(Action::Branch);
                    }
                }
            }
            Op::Slot => {
                let feedback = self.feedback_at(inst.pc);
                if feedback == Ty::Bottom || state.registers[operand(1)] != Ty::Boxed {
                    self.opaque_step(state, Some((operand(0), feedback)), &[], Effect::Pure)
                } else {
                    let index = operand(2) as u32;
                    self.slot_read(
                        state,
                        operand(0),
                        operand(1),
                        operand(3) as u32,
                        index,
                        feedback,
                    )
                }
            }
            Op::MatchShape | Op::MatchTag | Op::MatchLiteral => {
                let src = operand(0);
                self.push_edge(operand(2), state);
                let ty = state.registers[src];
                // A value the analysis knows is a vector, a scalar or a function is no record.
                if inst.op != Op::MatchLiteral && (ty.is_plain() || matches!(ty, Ty::Closure(..))) {
                    return Ok(Action::Branch);
                }
                match inst.op {
                    Op::MatchShape => Action::BranchUnlessShape {
                        src,
                        layout: operand(1) as u32,
                    },
                    Op::MatchTag => Action::BranchUnlessTag {
                        src,
                        tag: operand(1) as u32,
                    },
                    _ => Action::BranchUnlessLiteral {
                        src,
                        pattern: self.constant(operand(1)),
                    },
                }
            }
            // It always signals an error, so nothing runs after it, and the state it leaves
            // must not widen the join after the `match`: no register holds a value there, and
            // the frame's types stand.
            Op::MatchFail => {
                let action = self.opaque_step(state, None, &[], Effect::PureUnlessObserved);
                state.registers.fill(Ty::Bottom);
                action
            }
            Op::Construct => {
                state.registers[operand(0)] = Ty::Boxed;
                state.visible = Some(true);
                Action::Construct {
                    dst: operand(0),
                    layout: operand(1) as u32,
                    base: operand(2),
                    count: operand(3),
                }
            }
            Op::Move => {
                let ty = state.registers[operand(1)];
                state.registers[operand(0)] = ty;
                Action::Move {
                    dst: operand(0),
                    src: operand(1),
                    ty,
                }
            }
            // The expression runs R code in a scratch frame, which may read any variable.
            Op::BoundEval => self.opaque_step(
                state,
                Some((operand(0), self.feedback_at(inst.pc))),
                &[],
                Effect::Opaque,
            ),
            Op::MatchCondition => match state.registers[operand(1)] {
                Ty::Lgl => {
                    state.registers[operand(0)] = Ty::Lgl;
                    Action::Move {
                        dst: operand(0),
                        src: operand(1),
                        ty: Ty::Lgl,
                    }
                }
                // Reading a condition runs no R code, but `NA` or a record signals an error.
                _ => self.opaque_step(
                    state,
                    Some((operand(0), Ty::Lgl)),
                    &[],
                    Effect::PureUnlessObserved,
                ),
            },
            Op::CallTailUpdate => self.opaque_step(
                state,
                Some((operand(0), self.feedback_at(inst.pc))),
                &[],
                Effect::Opaque,
            ),
            Op::DispatchSubject => self.opaque_step(
                state,
                Some((operand(0), self.feedback_at(inst.pc))),
                &[],
                Effect::Opaque,
            ),
            Op::CallBuiltin => self.call_builtin(&inst, state)?,
            Op::Prologue => {
                self.opaque_step(state, Some((operand(0), Ty::Boxed)), &[], Effect::Opaque);
                Action::Prologue { dst: operand(0) }
            }
            // Only tier 0 decides whether the binding owns the value it updates in place.
            Op::CallBuiltinRebinding => self.opaque_step(
                state,
                Some((operand(0), self.feedback_at(inst.pc))),
                &[],
                Effect::Opaque,
            ),
            Op::CallGeneric | Op::CallRebinding => {
                let call = self.constant(operand(2));
                // `x <- f(x, ...)` may move a ry dictionary or set into the call to update it in
                // place, which only tier 0 does, so the call is inlined only when the variable
                // cannot hold one.
                // A call that kept needing its frame from the start is made by tier 0.
                let inlinable = !self.handed_off(inst.pc)
                    && (inst.op == Op::CallGeneric
                        || self
                            .slot_of
                            .get(&self.constant(operand(3)))
                            .is_some_and(|&slot| state.slots[slot].ty.is_plain()));
                let inlined = match state.registers[operand(1)] {
                    _ if !inlinable => None,
                    Ty::Closure(formals, body) => {
                        self.inline(state, call, formals, body, None, operand(0))
                    }
                    Ty::Fun(function) if function.kind() == SexpType::Closure => self
                        .inline(
                            state,
                            call,
                            function.car(),
                            bytecode::closure_body(function),
                            Some(function.tag()),
                            operand(0),
                        )
                        .or_else(
                            || match self.frame(state, call, function, operand(0), inst.pc) {
                                Ok(action) => Some(action),
                                Err(why) => {
                                    if crate::logging() {
                                        let call = interp::deparse::deparse_one_line(call);
                                        eprintln!("jit: no inlined frame for {call}: {why}");
                                    }
                                    None
                                }
                            },
                        )
                        .or_else(|| self.native_call(state, call, function, operand(0))),
                    _ => None,
                };
                // A callee with compiled code, or the body itself, is entered directly.
                let direct = match state.registers[operand(1)] {
                    Ty::Fun(function)
                        if inst.op == Op::CallGeneric && function.kind() == SexpType::Closure =>
                    {
                        let own = function.cdr() == self.code;
                        (own || (function.cdr().kind() == SexpType::Bytecode
                            && function.cdr().cdr().element(TIER1) != values::nil()))
                        .then_some(own)
                    }
                    _ => None,
                };
                match inlined {
                    Some(action) => action,
                    None => {
                        let mut action = self.opaque_step(
                            state,
                            Some((operand(0), self.feedback_at(inst.pc))),
                            &[],
                            Effect::Opaque,
                        );
                        if let Some(own) = direct
                            && let Action::Step { fast, .. } = &mut action
                        {
                            *fast = Fast::Direct { own };
                        }
                        action
                    }
                }
            }
            // An error it raises may run a calling handler; otherwise it only reads `src`.
            Op::SwitchArm => {
                let mut action = self.opaque_step(
                    state,
                    Some((operand(0), Ty::Boxed)),
                    &[],
                    Effect::PureUnlessObserved,
                );
                if let Action::Step { fast, .. } = &mut action {
                    *fast = Fast::Switch {
                        table: self.constant(operand(2)),
                        constants: self.code.cdr(),
                    };
                }
                action
            }
            // `missing` reads the frame's bindings, so the variables must be written back first,
            // and `::` may load a namespace, which runs arbitrary code.
            Op::Ast | Op::Missing | Op::Namespace => self.opaque_step(
                state,
                Some((operand(0), self.feedback_at(inst.pc))),
                &[],
                Effect::Opaque,
            ),
            // On an S3 object `@` dispatches a method, which runs arbitrary code.
            Op::At => self.opaque_step(
                state,
                Some((operand(0), self.feedback_at(inst.pc))),
                &[],
                Effect::Opaque,
            ),
            // An active binding or a frame on the search path may run arbitrary code.
            Op::SuperAssign => self.opaque_step(state, None, &[], Effect::Opaque),
            // An inlined internal may run R code, as `match` does through `mtfrm` on an object.
            Op::Internal => {
                let objects = self.slice(operand(3)..operand(3) + operand(4));
                self.opaque_step(
                    state,
                    Some((operand(0), self.feedback_at(inst.pc))),
                    objects,
                    Effect::Opaque,
                )
            }
            Op::Replace => {
                let value = match state.registers[operand(5) + operand(6) - 1] {
                    Ty::Bottom => Ty::Boxed,
                    ty => ty,
                };
                let action =
                    self.opaque_step(state, Some((operand(0), value)), &[], Effect::Opaque);
                state.registers[operand(5)] = Ty::Boxed;
                state.visible = Some(false);
                action
            }
            // The general assignment, where a replacement method or closure takes the target's
            // other arguments unevaluated.
            Op::ComplexAssign => {
                let value = match state.registers[operand(1)] {
                    Ty::Bottom => Ty::Boxed,
                    ty => ty,
                };
                let action =
                    self.opaque_step(state, Some((operand(0), value)), &[], Effect::Opaque);
                state.visible = Some(false);
                action
            }
            // An element assignment to an enclosing function's variable, which may run the
            // general assignment too.
            Op::SuperSubAssign => {
                let value = match state.registers[operand(3)] {
                    Ty::Bottom => Ty::Boxed,
                    ty => ty,
                };
                let action =
                    self.opaque_step(state, Some((operand(0), value)), &[], Effect::Opaque);
                state.visible = Some(false);
                action
            }
            Op::SubAssignMatrix => {
                let slot = self.slot(self.constant(operand(1)));
                let (row, column, value) = (
                    state.registers[operand(2)],
                    state.registers[operand(3)],
                    state.registers[operand(4)],
                );
                // The matrix's shape is not part of its type, so compiled code checks it on
                // every store, and anything but an ordinary matrix goes to tier 0.
                if matches!(value, Ty::Dbl | Ty::Int | Ty::Lgl)
                    && matches!(row, Ty::Int | Ty::Dbl)
                    && matches!(column, Ty::Int | Ty::Dbl)
                    && matches!(state.slots[slot].ty, Ty::Boxed | Ty::Bottom)
                    && state.slots[slot].may_be(status::LOADED)
                    && !(self.defaulted.contains_key(&self.slots[slot])
                        && state.slots[slot].may_be(status::NOT_LOADED))
                {
                    if state.slots[slot].may_be(status::NOT_LOADED) {
                        state.exposed();
                    }
                    let mut forgotten = state.slots[slot];
                    forgotten.status = status::NOT_LOADED;
                    let mut fast = state.slots[slot];
                    fast.status |= status::DIRTY;
                    fast.status &= !status::NOT_LOADED;
                    state.slots[slot] = fast.join(forgotten);
                    state.registers[operand(0)] = value;
                    state.visible = Some(false);
                    Action::SubAssignMatrix {
                        dst: operand(0),
                        slot,
                        row: operand(2),
                        column: operand(3),
                        value: operand(4),
                    }
                } else {
                    let value = match value {
                        Ty::Bottom => Ty::Boxed,
                        ty => ty,
                    };
                    let action =
                        self.opaque_step(state, Some((operand(0), value)), &[], Effect::Opaque);
                    state.visible = Some(false);
                    action
                }
            }
            Op::Guard => {
                let symbol = self.constant(operand(0));
                let expected = self.constant(operand(1));
                if operand(3) != 0 || self.bound_locally(symbol) {
                    return Err(Refusal("the frame may rebind a syntax function"));
                }
                if self.speculate(symbol) != Some(expected) {
                    return Err(Refusal("a syntax function is redefined"));
                }
                Action::FallThrough
            }
            // A site that gave up keeps only its ordinary code.
            Op::Unfused => Action::FallThrough,
            // A pass that has not computed its expression yet (its result instruction has never
            // run) has no type to speculate on, so the compiled code runs the ordinary code
            // alone. Falling through keeps the types the ordinary code knows, such as a typed
            // closure's declared formals at its first call.
            Op::Fused => 'fused: {
                let program = self.constant(operand(1));
                // The pass reads its variables from the frame, which an inlined call has none
                // of. The ordinary code computes the same value from the types the pass
                // recorded for it.
                if program == values::nil() || self.depth > 0 {
                    break 'fused Action::FallThrough;
                }
                // The fused pass records its result's type at the instruction whose value it
                // computes, so the jump to its target speculates on that type.
                let ty = match bytecode::fused_result_site(program) {
                    None => Ty::Boxed,
                    Some(site) if self.never_ran(site) => break 'fused Action::FallThrough,
                    Some(site) => self.feedback_at(site),
                };
                let reads = self.slice(bytecode::fused_operand_registers(program));
                // The pass reads variables from the frame and may force an argument's promise,
                // so the variables are written back before it and reloaded after it.
                state.flushed();
                state.forget_slots();
                state.visible = None;
                let dst = operand(0);
                let previous = state.registers[dst];
                state.registers[dst] = ty;
                self.push_edge(operand(2), state);
                state.registers[dst] = previous;
                Action::Fused { dst, ty, reads }
            }
            Op::Jump | Op::Resume => {
                self.push_edge(operand(0), state);
                return Ok(Action::Jump);
            }
            Op::JumpUnless => {
                self.push_edge(operand(2), state);
                Action::JumpUnless { src: operand(0) }
            }
            Op::Arithmetic => self.arithmetic(&inst, state)?,
            Op::Return => Action::Return { src: operand(0) },
            Op::ForInit => {
                let src = operand(1);
                let ty = state.registers[src];
                let refine = match ty {
                    // Code generation boxes an unboxed scalar sequence before the loop, and
                    // steps through a compact sequence without expanding it.
                    Ty::IntSeq
                    | Ty::DblSeq
                    | Ty::IntVec
                    | Ty::DblVec
                    | Ty::LglVec
                    | Ty::List
                    | Ty::Int
                    | Ty::Dbl
                    | Ty::Lgl => None,
                    _ => {
                        let speculated = if !self.never_ran(inst.pc) {
                            self.feedback_at(inst.pc)
                        } else if self.patient {
                            return Err(Refusal(COLD));
                        } else {
                            // A loop that has not run yet, in a body compiled for another hot
                            // loop or after waiting long enough: refusing would give up on the
                            // whole body, so the loop guesses the most common sequence, `1:n`,
                            // and a wrong guess deoptimizes and recompiles with real feedback.
                            Ty::IntVec
                        };
                        match speculated {
                            Ty::IntVec
                            | Ty::DblVec
                            | Ty::LglVec
                            | Ty::List
                            | Ty::Int
                            | Ty::Dbl
                            | Ty::Lgl => Some(speculated.vector()),
                            Ty::Bottom => {
                                return Err(Refusal("a for loop over a sequence of unknown type"));
                            }
                            // A character vector, a vector with attributes, a factor: the
                            // loop's start prepares the sequence as tier 0 does and its step
                            // reads each element through tier 0's reader.
                            _ => Some(Ty::Boxed),
                        }
                    }
                };
                // From here on the register is only the loop's sequence, which `ForStep` reads
                // through the first element and increment `ForInit` stored whenever it is
                // compact, so a compact sequence types as its plain vector. A loop header then
                // joins the guess from one pass with the refined type from the next, rather
                // than losing both to `Boxed` and refusing the loop.
                state.registers[src] = match refine.unwrap_or(ty.vector()) {
                    Ty::IntSeq => Ty::IntVec,
                    Ty::DblSeq => Ty::DblVec,
                    other => other,
                };
                Action::ForInit {
                    index: operand(0),
                    src,
                    refine,
                }
            }
            Op::ForStep => {
                let slot = self.slot(self.constant(operand(2)));
                self.push_edge(operand(3), state);
                let element = state.registers[operand(1)].element();
                state.slots[slot] = Slot {
                    status: status::DIRTY,
                    ty: element,
                };
                Action::ForStep {
                    index: operand(0),
                    src: operand(1),
                    slot,
                }
            }
            Op::ForEnd => Action::ForEnd { src: operand(0) },
            Op::Invisible => {
                state.visible = Some(false);
                Action::Visible(false)
            }
            Op::Visible => {
                state.visible = Some(true);
                Action::Visible(true)
            }
            Op::LogicLeft => {
                let mut decided = state.clone();
                decided.registers[operand(0)] = Ty::Lgl;
                decided.visible = Some(true);
                self.push_edge(operand(4), &decided);
                state.registers[operand(1)] = Ty::Lgl;
                Action::LogicLeft {
                    dst: operand(0),
                    src: operand(1),
                    is_and: operand(3) == 1,
                }
            }
            Op::LogicRight => {
                state.registers[operand(0)] = Ty::Lgl;
                state.visible = Some(true);
                Action::LogicRight {
                    dst: operand(0),
                    left: operand(1),
                    right: operand(2),
                    is_and: operand(4) == 1,
                }
            }
            Op::SetSrcref if operand(1) == 0 => Action::Srcref(self.constant(operand(0))),
            // A statement a debugger may stop at runs the interpreter's own step, which asks the
            // debugger; it touches no register.
            Op::SetSrcref => Action::Step {
                effect: Effect::Pure,
                objects: &[],
                dst: None,
                fast: Fast::No,
            },
            // Compiled code keeps boxed values in the same register window as tier 0, so it
            // clears the finished statement's registers too, or they would keep its temporaries
            // alive until the function returns.
            Op::EndStatement => {
                for register in std::iter::once(operand(0)).chain(operand(1)..operand(2)) {
                    if let Some(ty) = state.registers.get_mut(register) {
                        *ty = Ty::Boxed;
                    }
                }
                Action::Clear {
                    register: operand(0),
                    range: (operand(1), operand(2)),
                }
            }
            Op::Closure => {
                state.visible = Some(true);
                // The site's body constant becomes the shared compiled code once the site has run,
                // while a closure's type names its source body, which is what inlining reads and
                // what the runtime check compares.
                let body = self.constant(operand(2));
                let body = match body.kind() {
                    SexpType::Bytecode => {
                        let source = body.cdr().element(bytecode::SOURCE);
                        self.closure_code.insert(source, body);
                        source
                    }
                    _ => body,
                };
                let ty = Ty::Closure(self.constant(operand(1)), body);
                state.registers[operand(0)] = ty;
                Action::Step {
                    effect: Effect::Pure,
                    objects: &[],
                    dst: Some((operand(0), ty)),
                    fast: Fast::No,
                }
            }
            Op::SubAssign => {
                let slot = self.slot(self.constant(operand(1)));
                let (index, value) = (state.registers[operand(2)], state.registers[operand(3)]);
                let target = state.slots[slot].ty;
                let double = operand(5) == bytecode::ElementKind::Double as usize;
                let store = sub_assign_store(target, value, double);
                if let Some(store) = store
                    && matches!(index, Ty::Int | Ty::Dbl)
                    && state.slots[slot].may_be(status::LOADED)
                    && !(self.defaulted.contains_key(&self.slots[slot])
                        && state.slots[slot].may_be(status::NOT_LOADED))
                {
                    if state.slots[slot].may_be(status::NOT_LOADED) {
                        state.exposed();
                    }
                    // The generic path writes the variable back, runs the assignment in tier 0
                    // and forgets the variable; the fast path may make it dirty by copying it.
                    let mut forgotten = state.slots[slot];
                    forgotten.status = status::NOT_LOADED;
                    let mut fast = state.slots[slot];
                    fast.status &= !status::NOT_LOADED;
                    match store {
                        Store::Typed => fast.status |= status::DIRTY,
                        // A store that checks the vector's kind at run time finds whichever
                        // kind tier 0 left there, such as the integer vector a logical one
                        // became.
                        Store::Checked => {
                            fast.status |= status::DIRTY;
                            fast.ty = Ty::Boxed;
                        }
                        // A list is only ever changed in place, so the variable keeps naming
                        // the object its frame binds.
                        Store::List => {}
                    }
                    state.slots[slot] = fast.join(forgotten);
                    state.registers[operand(0)] = value;
                    state.visible = Some(false);
                    Action::SubAssign {
                        dst: operand(0),
                        slot,
                        index: operand(2),
                        value: operand(3),
                        store,
                    }
                } else {
                    let refine = match value {
                        Ty::Bottom => Ty::Boxed,
                        ty => ty,
                    };
                    let action = self.fast_step(
                        state,
                        Some((operand(0), refine)),
                        &[],
                        Effect::Opaque,
                        Fast::Store(slot),
                    );
                    state.visible = Some(false);
                    action
                }
            }
        };
        Ok(self.finish(action, inst.op, next_pc, state))
    }

    fn push_edge(&mut self, target: usize, state: &State) {
        let id = self.states.push(state);
        self.edges.push((target, id));
    }

    /// Adds the fallthrough edge. Every instruction reports it: the fixpoint reads the edges of a
    /// block's last instruction, and code generation reads the state after any instruction.
    fn finish(
        &mut self,
        action: Action<'a>,
        op: Op,
        next_pc: Option<usize>,
        state: &State,
    ) -> Action<'a> {
        if falls_through(op)
            && let Some(next) = next_pc
            && !matches!(action, Action::Branch)
        {
            self.push_edge(next, state);
        }
        action
    }

    /// Retypes as boxed every [`Ty::Num`] register the instruction at `position` cannot read
    /// unboxed, returning them so code generation boxes them first. Only a copy, an assignment
    /// and arithmetic whose result is a double whatever the flag says read one unboxed.
    fn box_operands(&self, position: usize, state: &mut State<'a>) -> SmallVec<[usize; 2]> {
        let inst = &self.insts[position];
        let operands = reads(inst);
        let mut boxed = SmallVec::new();
        if operands
            .iter()
            .all(|&register| state.registers[register] != Ty::Num)
        {
            return boxed;
        }
        let keeps = match inst.op {
            Op::Move | Op::SetVar => true,
            Op::Arithmetic => {
                let (a, b) = (
                    state.registers[inst.operand(2)],
                    state.registers[inst.operand(3)],
                );
                let scalar = |ty: Ty| ty.is_numeric_scalar() || ty == Ty::Num;
                // `%%` and `%/%` compile only through an intrinsic, which takes no `Num` operand;
                // otherwise they run the tier-0 handler, which reads boxed operands.
                let remainder = matches!(
                    ARITHS[inst.operand(0)].0,
                    Arith::Modulo | Arith::IntegerDivide
                );
                // An integer flag would make `+`, `-` and `*` integer arithmetic unless the other
                // operand is a double; every other operator converts to double anyway.
                scalar(a)
                    && scalar(b)
                    && !self.handed_off(inst.pc)
                    && !(remainder && (a == Ty::Num || b == Ty::Num))
                    && (!matches!(
                        ARITHS[inst.operand(0)].0,
                        Arith::Add
                            | Arith::Subtract
                            | Arith::Multiply
                            | Arith::Modulo
                            | Arith::IntegerDivide
                    ) || a == Ty::Dbl
                        || b == Ty::Dbl)
            }
            // A matrix subscript reads a `Num` as the double it holds.
            Op::CallBuiltin => unsafe { self.matrix_element(inst, state).is_some() },
            _ => false,
        };
        if keeps {
            return boxed;
        }
        for register in operands {
            if state.registers[register] == Ty::Num && !boxed.contains(&register) {
                state.registers[register] = Ty::Boxed;
                boxed.push(register);
            }
        }
        boxed
    }

    /// Adds a step to an inlined call, with the state before it.
    fn push_step(&mut self, lowering: &mut Lowering<'a>, action: Action<'a>) {
        let id = self.states.push(&lowering.state);
        lowering.steps.push((action, id));
    }

    /// Copies `items` into the arena.
    fn slice<T: Copy>(&self, items: impl IntoIterator<Item = T>) -> &'a [T] {
        let mut list = List::new_in(self.arena);
        list.extend(items);
        list.leak()
    }

    /// Inlines a call of the closure `formals`/`body` made in this activation, when the call and
    /// the body compute an unboxed scalar from scalars without any effect: arithmetic,
    /// comparisons, inline builtins and further such calls. The arguments are evaluated before
    /// the body, which R's lazy evaluation cannot observe because nothing in between has an
    /// effect, and an argument that would fail or is not a plain scalar hands the whole call
    /// back to tier 0, which then evaluates it lazily.
    unsafe fn inline(
        &mut self,
        state: &mut State<'a>,
        call: Sexp,
        formals: Sexp,
        body: Sexp,
        closed: Option<Sexp>,
        dst: usize,
    ) -> Option<Action<'a>> {
        let mut lowering = Lowering {
            state: state.clone(),
            steps: List::new_in(self.arena),
            next: self.registers,
            scope: SmallVec::new(),
            closed: None,
            inlined: false,
            conditional: false,
            forces: 0,
        };
        let result = self.lower_call(&mut lowering, call, formals, body, closed, 0)?;
        let ty = lowering.state.registers[result];
        self.push_step(
            &mut lowering,
            Action::Move {
                dst,
                src: result,
                ty,
            },
        );
        let mut after = lowering.state;
        for register in self.registers..after.registers.len() {
            after.registers[register] = Ty::Bottom;
        }
        after.registers[dst] = ty;
        after.visible = Some(true);
        *state = after;
        Some(Action::Inline {
            steps: lowering.steps.leak(),
        })
    }

    /// Compiles a call of a callback-taking library function into a loop when its callback is
    /// a closure whose body inlines, given each element as an unboxed scalar of the type the
    /// closure's own feedback (or its signature) says its arguments have been. The library
    /// function checks its arguments in the same order, so a collection that is not plain or an
    /// element of another type only hands the call back to tier 0.
    unsafe fn traverse(
        &mut self,
        state: &mut State<'a>,
        traversal: Traversal,
        call: Sexp,
        args: &[usize],
        dst: usize,
    ) -> Option<Action<'a>> {
        let walks = matches!(traversal.fold, Fold::Walk { .. });
        if args.len() != 2 + usize::from(walks) + usize::from(traversal.from) {
            return None;
        }
        let collection = args[0];
        let callback = args[args.len() - 1];
        let initial = walks.then(|| args[args.len() - 2]);
        let start = match traversal.from {
            true => {
                let ty = state.registers[args[1]];
                if !matches!(ty, Ty::Int | Ty::Dbl) {
                    return None;
                }
                Some((args[1], ty))
            }
            false => None,
        };
        let plain = match traversal.source {
            Source::List => matches!(state.registers[collection], Ty::List | Ty::Boxed),
            Source::Dict | Source::Set => state.registers[collection] == Ty::Boxed,
        };
        if !plain {
            return None;
        }
        let mut expected = None;
        let mut speculation = None;
        let named = match state.registers[callback] {
            Ty::Closure(formals, body) => Err((formals, body, *self.closure_code.get(&body)?)),
            Ty::Fun(function) => Ok(function),
            // A callback passed by name is a variable the analysis knows no more about than that
            // it is boxed, so the loop inlines what the name resolves to now and checks the
            // register still holds that closure each time the call runs.
            Ty::Boxed => {
                let symbol = values::pairlist_items(call.cdr()).last()?.1;
                if symbol.kind() != SexpType::Symbol || self.locals.contains(&symbol) {
                    return None;
                }
                let found = resolve_variable(symbol, self.enclosure)
                    .filter(|found| self.portable(found))?;
                let function = found.function;
                expected = Some((callback, function));
                speculation = Some(found);
                Ok(function)
            }
            _ => return None,
        };
        let (formals, body, closed, code) = match named {
            Err((formals, body, code)) => (formals, body, None, code),
            Ok(function) if function.kind() == SexpType::Closure => {
                let code = function.cdr();
                if code.kind() != SexpType::Bytecode {
                    return None;
                }
                let body = bytecode::closure_body(function);
                (function.car(), body, Some(function.tag()), code)
            }
            Ok(_) => return None,
        };
        let parameters = values::pairlist_items(formals);
        let arity = usize::from(walks) + traversal.items() + usize::from(traversal.indexed);
        if parameters.len() != arity
            || parameters
                .iter()
                .any(|(symbol, _)| *symbol == values::symbols().dots)
        {
            return None;
        }
        let hints = formal_hints(self.arena, code, formals)?;
        let mut lowering = Lowering {
            state: state.clone(),
            steps: List::new_in(self.arena),
            next: self.registers,
            scope: SmallVec::new(),
            closed,
            inlined: true,
            conditional: false,
            forces: 0,
        };
        let mut accumulator = None;
        if let Some(initial) = initial {
            let ty = state.registers[initial];
            if !ty.is_unboxed() || !matches!(hints[0], Ty::Bottom) && hints[0] != ty {
                return None;
            }
            let register = lowering.temporary()?;
            lowering.state.registers[register] = ty;
            lowering.scope.push((parameters[0].0, register));
            accumulator = Some((initial, register));
        }
        // An element argument the callback has never read an unboxed value from is one the
        // inlined body must not read at all: binding it to no register makes every read of it
        // refuse, rather than letting the name fall through to a variable of this frame.
        let mut items = [None; 2];
        for (item, at) in items.iter_mut().zip(usize::from(walks)..) {
            if at >= usize::from(walks) + traversal.items() {
                break;
            }
            let ty = hints[at];
            let register = match ty.is_unboxed() {
                true => {
                    let register = lowering.temporary()?;
                    lowering.state.registers[register] = ty;
                    *item = Some((register, ty));
                    register
                }
                false => UNUSED,
            };
            lowering.scope.push((parameters[at].0, register));
        }
        // A position is an `I64`, a length-1 I64 vector no register type holds, so the
        // position binds to no register and a body that reads it is not compiled.
        if traversal.indexed {
            lowering.scope.push((parameters[arity - 1].0, UNUSED));
        }
        let parts = match traversal.source {
            Source::List => None,
            Source::Dict | Source::Set => {
                let keys = lowering.temporary()?;
                let values = lowering.temporary()?;
                lowering.state.registers[keys] = Ty::Boxed;
                lowering.state.registers[values] = Ty::Boxed;
                Some((keys, values))
            }
        };
        let arguments: SmallVec<[Option<(SexpType, bool)>; 4]> = lowering
            .scope
            .iter()
            .map(|&(_, register)| {
                lowering
                    .state
                    .registers
                    .get(register)
                    .and_then(|ty| ty.storage())
                    .map(|kind| (kind, false))
            })
            .collect();
        let (result, broke) = match traversal.fold {
            Fold::Walk { until: true } => {
                let (broke, value) = self.lower_step(&mut lowering, body, 0)?;
                (value, Some(broke))
            }
            _ => (self.lower_expression(&mut lowering, body, 0)?, None),
        };
        let result_ty = lowering.state.registers[result];
        let returned = match broke {
            Some(_) => None,
            None => result_ty.storage().map(|kind| (kind, false)),
        };
        if !annotations::admits_inline(formals, body, &arguments, returned) {
            return None;
        }
        let fits = match traversal.fold {
            Fold::Walk { .. } => {
                accumulator.is_some_and(|(initial, _)| state.registers[initial] == result_ty)
            }
            Fold::Map => result_ty.is_unboxed(),
            _ => result_ty == Ty::Lgl,
        };
        if !fits {
            return None;
        }
        // The variables the callback reads load once, before the loop, so they are loaded on
        // every path out of it, including the one that never enters it.
        let mut prelude = List::new_in(self.arena);
        let mut steps = List::new_in(self.arena);
        for step in lowering.steps.iter().copied() {
            match step.0 {
                Action::Peek { .. } => prelude.push(step),
                _ => steps.push(step),
            }
        }
        let mut after = lowering.state;
        for register in self.registers..after.registers.len() {
            after.registers[register] = Ty::Bottom;
        }
        after.registers[dst] = match traversal.fold {
            Fold::Walk { .. } => result_ty,
            Fold::Map | Fold::Filter(_) => Ty::List,
            Fold::Any | Fold::All => Ty::Lgl,
            Fold::CountIf | Fold::Find { .. } => Ty::Boxed,
        };
        after.visible = Some(true);
        *state = after;
        // The speculation keeps the closure the loop inlines alive, and so keeps the identity
        // check honest, and recompiles the body once the binding changes.
        self.speculations.extend(speculation);
        Some(Action::Traverse {
            traversal,
            collection,
            start,
            accumulator,
            expected,
            items,
            parts,
            prelude: prelude.leak(),
            steps: steps.leak(),
            result: (result, result_ty),
            broke,
            dst,
        })
    }

    /// Lowers the body of a `walk_until` callback, whose answer is `:Continue(state)` or
    /// `:Break(state)`, into a logical register that is true for a break and the register of
    /// the state. A body is a tag, or an `if` whose branches are bodies.
    unsafe fn lower_step(
        &mut self,
        lowering: &mut Lowering<'a>,
        expression: Sexp,
        depth: usize,
    ) -> Option<(usize, usize)> {
        if expression.kind() != SexpType::Language || expression.car().kind() != SexpType::Symbol {
            return None;
        }
        let head = expression.car();
        if lowering.scope.iter().any(|(symbol, _)| *symbol == head) {
            return None;
        }
        let args: SmallVec<[(Sexp, Sexp); 4]> = values::pairlist_items(expression.cdr())
            .into_iter()
            .collect();
        if args.iter().any(|(tag, value)| {
            *tag != values::nil()
                || *value == values::missing_arg()
                || *value == values::symbols().dots
        }) {
            return None;
        }
        let function = self.resolve_head(lowering, head)?;
        let name = base_builtin(function, head)?;
        match (name, args.as_slice()) {
            ("(" | "{", [(_, inner)]) => self.lower_step(lowering, *inner, depth),
            ("if", [(_, condition), (_, then), (_, otherwise)]) => {
                let condition = self.lower_expression(lowering, *condition, depth)?;
                if lowering.state.registers[condition] != Ty::Lgl {
                    return None;
                }
                let (then_broke, then_value) = self.lower_step(lowering, *then, depth)?;
                let (else_broke, else_value) = self.lower_step(lowering, *otherwise, depth)?;
                let broke = self.select(lowering, condition, then_broke, else_broke)?;
                let value = self.select(lowering, condition, then_value, else_value)?;
                Some((broke, value))
            }
            (".ry_tag", [(_, tag), (_, payload)]) => {
                if tag.kind() != SexpType::String || values::length(*tag) != 1 {
                    return None;
                }
                let known = interp::heap().known();
                let flag = match &*values::char_str(values::string_elt(*tag, 0)) {
                    "Break" => known.true_value,
                    "Continue" => known.false_value,
                    _ => return None,
                };
                let broke = lowering.temporary()?;
                self.push_step(
                    lowering,
                    Action::Constant {
                        dst: broke,
                        value: flag,
                        ty: Ty::Lgl,
                    },
                );
                lowering.state.registers[broke] = Ty::Lgl;
                let value = self.lower_expression(lowering, *payload, depth)?;
                Some((broke, value))
            }
            _ => None,
        }
    }

    /// The value of `then` where the logical `condition` is true and of `otherwise` where it is
    /// false, both already computed; an `NA` condition hands the call back to tier 0.
    unsafe fn select(
        &mut self,
        lowering: &mut Lowering<'a>,
        condition: usize,
        then: usize,
        otherwise: usize,
    ) -> Option<usize> {
        let ty = lowering.state.registers[then];
        if !ty.is_unboxed() || lowering.state.registers[otherwise] != ty {
            return None;
        }
        let dst = lowering.temporary()?;
        self.push_step(
            lowering,
            Action::Select {
                dst,
                condition,
                then,
                otherwise,
                ty,
            },
        );
        lowering.state.registers[dst] = ty;
        Some(dst)
    }

    /// Calls the native function of `function` ([`Action::NativeCall`]) when it has one for the
    /// arguments' types and every argument is a scalar computed without effects or a variable.
    unsafe fn native_call(
        &mut self,
        state: &mut State<'a>,
        call: Sexp,
        function: Sexp,
        dst: usize,
    ) -> Option<Action<'a>> {
        let mut lowering = Lowering {
            state: state.clone(),
            steps: List::new_in(self.arena),
            next: self.registers,
            scope: SmallVec::new(),
            closed: None,
            inlined: false,
            conditional: false,
            forces: 0,
        };
        let mut args = List::new_in(self.arena);
        for (tag, expression) in values::pairlist_items(call.cdr()) {
            if tag != values::nil()
                || expression == values::missing_arg()
                || expression == values::symbols().dots
            {
                return None;
            }
            if expression.kind() == SexpType::Symbol
                && let Some(slot) = self.peek_slot(&mut lowering, expression, true)
                && !lowering.state.slots[slot].ty.is_unboxed()
            {
                args.push(Argument::Slot(slot));
                continue;
            }
            let register = self.lower_expression(&mut lowering, expression, 0)?;
            args.push(Argument::Unboxed {
                register,
                ty: lowering.state.registers[register],
            });
        }
        let mut after = lowering.state;
        for register in self.registers..after.registers.len() {
            after.registers[register] = Ty::Bottom;
        }
        // A native function takes scalars unboxed and plain vectors as their objects.
        let types: Option<SmallVec<[Ty; 4]>> = args
            .iter()
            .map(|argument| {
                let ty = match *argument {
                    Argument::Unboxed { ty, .. } => ty,
                    Argument::Slot(slot) => after.slots[slot].ty,
                };
                (ty.is_unboxed() || ty.is_vector()).then_some(ty)
            })
            .collect();
        let native = native::native_for(function, &types?)?;
        if !native.result.is_unboxed() {
            return None;
        }
        // The native function reads nothing of this frame, so the variables stay as they are.
        after.visible = Some(true);
        after.registers[dst] = native.result;
        *state = after;
        self.speculations
            .extend(native.speculations.iter().cloned());
        Some(Action::NativeCall {
            steps: lowering.steps.leak(),
            native,
            args: args.leak(),
            dst,
        })
    }

    /// Inlines a call of the closure `function` as a frame of its own ([`Action::Frame`]),
    /// when the callee's plan runs without a frame and each argument the callee reads
    /// evaluates without an effect. The call at `pc` may collect arguments in the callee's
    /// `...` and pass on the planning body's own ([`Spread`]).
    unsafe fn frame(
        &mut self,
        state: &mut State<'a>,
        call: Sexp,
        function: Sexp,
        dst: usize,
        pc: usize,
    ) -> Result<Action<'a>, &'static str> {
        if self.no_frames {
            return Err("the body's calls kept being unable to start without their frames");
        }
        let formals = values::pairlist_items(function.car());
        let arguments = values::pairlist_items(call.cdr());
        let dots = values::symbols().dots;
        let spread = match arguments.iter().position(|&(_, value)| value == dots) {
            Some(at) => Some(self.spread(function, pc, at)?),
            None => None,
        };
        // Tier 0's own plan for the call says which argument each target gets, so the frame
        // a deoptimization builds is bound exactly as tier 0 binds it.
        let planned = match spread {
            None => direct_sources(function, call),
            Some(spread) => {
                // Matching reads only the names and which arguments are empty, and an
                // argument in `...` is never empty: the call checks that or knows it.
                let mut args: SmallVec<[Arg; 8]> = SmallVec::new();
                for (index, &(tag, value)) in arguments.iter().enumerate() {
                    if index == spread.at {
                        args.extend(spread.names.iter().map(|&name| Arg {
                            tag: name,
                            value: values::nil(),
                        }));
                    } else {
                        args.push(Arg { tag, value });
                    }
                }
                eval::matched_sources(function, &args, call)
            }
        };
        let Ok(Some((_, positions))) = planned else {
            return Err("arguments tier 0 does not bind straight to the formals");
        };
        if positions.contains(&MATCH_PER_CALL) {
            return Err("a call that passes `...` twice or `..N`");
        }
        let Some(collected) = positions.get(formals.len()..) else {
            return Err("arguments tier 0 does not bind straight to the formals");
        };
        // Compiled code records which targets a call has forced in one word.
        if positions.len() > u64::BITS as usize {
            return Err("the call passes more than 64 arguments");
        }
        // Where each argument of the call, with `...` spread out, comes from.
        let source = |position: i32| -> Option<Origin> {
            let position = usize::try_from(position).ok()?;
            Some(match spread {
                Some(spread) if position >= spread.at + spread.names.len() => {
                    Origin::Call(position + 1 - spread.names.len())
                }
                Some(spread) if position >= spread.at => Origin::Dots(position - spread.at),
                _ => Origin::Call(position),
            })
        };
        let names: Option<SmallVec<[Sexp; 8]>> = collected
            .iter()
            .map(|&position| match source(position)? {
                Origin::Call(index) => arguments.get(index).map(|&(tag, _)| tag),
                Origin::Dots(index) => spread?.names.get(index).copied(),
            })
            .collect();
        let collects = formals.iter().any(|&(symbol, _)| symbol == dots);
        let names = match names {
            Some(names) if collects => Some(&*self.arena.0.alloc_slice_copy(&names)),
            Some(names) if names.is_empty() => None,
            _ => return Err("arguments tier 0 does not bind straight to the formals"),
        };
        let (callee, result) = self.callee(function, names)?;
        let mut lowering = Lowering {
            state: state.clone(),
            steps: List::new_in(self.arena),
            next: self.registers,
            scope: SmallVec::new(),
            closed: None,
            inlined: false,
            conditional: false,
            forces: 0,
        };
        let mut args = List::new_in(self.arena);
        let mut forces = List::new_in(self.arena);
        for (target, &position) in positions.iter().enumerate() {
            let (formal, default) = match formals.get(target) {
                Some(&(formal, default)) => (Some(formal), default),
                None => (None, values::missing_arg()),
            };
            // A collected argument is read where the callee passes its `...` on, which the
            // plan does not follow, so it counts as read.
            let read = formal.is_none_or(|formal| has_read(callee, function, formal));
            let expression = match source(position) {
                _ if position == DOTS_SOURCE => {
                    args.push(Passing::Dots);
                    forces.push(0);
                    continue;
                }
                Some(Origin::Dots(index)) => {
                    // A promise of the compiled body's `...` that kept arriving unforced is
                    // forced by tier 0 only.
                    if self.depth == 0 && self.lazy_formals {
                        if read {
                            return Err("an argument in `...` the callee reads unforced");
                        }
                        args.push(Passing::Promise);
                        forces.push(0);
                        continue;
                    }
                    args.push(Passing::Dotted(index));
                    // An inlined body's `...` holds its own targets after its formals.
                    forces.push(if self.depth > 0 {
                        1 << (self.formals.len() + index)
                    } else {
                        0
                    });
                    continue;
                }
                Some(Origin::Call(index)) => match arguments.get(index) {
                    Some(&(_, expression)) => expression,
                    None => return Err("arguments tier 0 does not bind straight to the formals"),
                },
                None if position == LITERAL_DEFAULT => {
                    args.push(Passing::Literal(default));
                    forces.push(0);
                    continue;
                }
                None => {
                    if read {
                        return Err("a formal the call leaves out whose default is code");
                    }
                    args.push(Passing::Omitted);
                    forces.push(0);
                    continue;
                }
            };
            // An argument that is one of this body's formals forces that formal's promise
            // where the callee first reads it. A body with a frame has a real promise there,
            // which records the force itself.
            let mut own = self
                .formal(expression)
                .filter(|_| self.depth > 0)
                .map_or(0, |position| 1 << position);
            // A formal the body has assigned is a local, and reading it forces nothing. The
            // forces of an argument are fixed with the code, so a formal assigned on some
            // paths only cannot be passed on.
            if own != 0
                && let Some(&slot) = self.slot_of.get(&expression)
            {
                match lowering.state.slots[slot].status {
                    status::DIRTY => own = 0,
                    assigned if assigned & status::DIRTY != 0 => {
                        return Err("an argument that is a formal assigned on some paths");
                    }
                    _ => {}
                }
            }
            // Reading the variable before the call would have to leave a promise unforced,
            // and a formal the caller passes on before it reads it is exactly that.
            if !self.lazy_formals
                && self.formal(expression).is_some()
                && !self.defaulted.contains_key(&expression)
                && self
                    .slot_of
                    .get(&expression)
                    .is_none_or(|&slot| lowering.state.slots[slot].status & status::LOADED == 0)
            {
                args.push(Passing::Variable(expression));
                forces.push(own);
                continue;
            }
            if expression.kind() == SexpType::Symbol
                && let Some(slot) = self.peek_slot(&mut lowering, expression, true)
                && !lowering.state.slots[slot].ty.is_unboxed()
            {
                // The callee reads the object from the slot's cell, which an unboxed number
                // that may be either kind does not keep current.
                if lowering.state.slots[slot].ty.in_variables() {
                    return Err("an argument that is a number of either kind");
                }
                args.push(Passing::Value(Argument::Slot(slot)));
                forces.push(own);
                continue;
            }
            let slot =
                formal.and_then(|formal| callee.slots.iter().position(|&symbol| symbol == formal));
            // A constant is its own value. A number the callee computes with is passed
            // unboxed below, and any other constant as the object the call holds.
            let unboxed = slot.is_some_and(|slot| {
                callee.actions.iter().any(|action| {
                    matches!(*action, Action::GetVar { slot: read, load: Some(load), .. }
                        if read == slot && (load.is_unboxed() || load == Ty::Num))
                })
            });
            if (expression.kind().is_atomic() || expression == values::nil())
                && !(unboxed && constant_type(expression).is_unboxed())
            {
                args.push(Passing::Literal(expression));
                forces.push(0);
                continue;
            }
            let (state, steps, next) =
                (lowering.state.clone(), lowering.steps.len(), lowering.next);
            lowering.forces = 0;
            let Some(register) = self.lower_expression(&mut lowering, expression, 0) else {
                // The argument stays a promise, which only tier 0 forces, so the call is
                // worth inlining only while the callee has not read the formal.
                if read {
                    return Err("an argument the callee reads that may have an effect");
                }
                lowering.state = state;
                lowering.steps.truncate(steps);
                lowering.next = next;
                args.push(Passing::Promise);
                forces.push(0);
                continue;
            };
            forces.push(lowering.forces);
            let ty = lowering.state.registers[register];
            // The callee's loads of the formal expect what its own calls have passed. An
            // unboxed argument is never checked against that, so it must be that type, or
            // one the load converts from.
            let admitted = callee.actions.iter().all(|action| match *action {
                Action::GetVar {
                    slot: read,
                    load: Some(load),
                    ..
                } if Some(read) == slot => {
                    load == ty || load == Ty::Boxed || (load == Ty::Num && ty != Ty::Lgl)
                }
                _ => true,
            });
            if !ty.is_unboxed() {
                return Err("an argument expression whose value is an object");
            }
            if !admitted {
                return Err("an argument of another type than the callee has seen");
            }
            args.push(Passing::Value(Argument::Unboxed { register, ty }));
        }
        let mut after = lowering.state;
        for register in self.registers..after.registers.len() {
            after.registers[register] = Ty::Bottom;
        }
        // The callee cannot reach this frame while it has none of its own, so the variables
        // stay as they are.
        after.visible = None;
        after.registers[dst] = result;
        *state = after;
        Ok(Action::Frame {
            steps: lowering.steps.leak(),
            callee,
            function,
            call,
            args: args.leak(),
            positions: self.arena.0.alloc_slice_copy(&positions),
            forces: forces.leak(),
            spread,
            dst: (dst, result),
        })
    }

    /// What the planning body's `...` holds where the call at `pc` of `function` passes it on
    /// as its argument at `at` ([`Spread`]).
    unsafe fn spread(
        &self,
        function: Sexp,
        pc: usize,
        at: usize,
    ) -> Result<Spread<'a>, &'static str> {
        if let Some(names) = self.dots {
            return Ok(Spread {
                at,
                names,
                guarded: false,
            });
        }
        if self.depth > 0 || self.formal(values::symbols().dots).is_none() {
            return Err("a call that passes an enclosing function's `...`");
        }
        let word = self.feedback.get(pc + 1).copied().unwrap_or(0);
        let Some(addresses) =
            bytecode::spread_names(word, self.code.cdr(), pc, function.car(), function.cdr())
        else {
            return Err("a call that passes `...` tier 0 has not planned");
        };
        let names: Option<SmallVec<[Sexp; 8]>> = addresses
            .iter()
            .map(|&address| Sexp::from_raw(address as *mut Header))
            .collect();
        let Some(names) = names else {
            return Err("a call that passes `...` tier 0 has not planned");
        };
        Ok(Spread {
            at,
            names: self.arena.0.alloc_slice_copy(&names),
            guarded: true,
        })
    }

    /// The plan of `function`'s body as an inlined frame and the type of its value, or why a
    /// call of it needs its frame.
    /// A callee that takes `...` is planned for each list of `dots` names a call collects in
    /// it, because what the body passes `...` on to depends on them.
    unsafe fn callee(
        &mut self,
        function: Sexp,
        dots: Option<&'a [Sexp]>,
    ) -> Result<(&'a Plan<'a>, Ty), &'static str> {
        if let Some(&found) = self.callees.get(&(function, dots)) {
            return found;
        }
        let found = self.plan_callee(function, dots);
        self.callees.insert((function, dots), found);
        found
    }

    unsafe fn plan_callee(
        &mut self,
        function: Sexp,
        dots: Option<&'a [Sexp]>,
    ) -> Result<(&'a Plan<'a>, Ty), &'static str> {
        let (formals, code, enclosure) = (function.car(), function.cdr(), function.tag());
        if self.depth >= MAX_INLINE_DEPTH {
            return Err("the call is nested too deep");
        }
        if code.kind() != SexpType::Bytecode {
            return Err("the callee has no tier 0 code");
        }
        // Entering a frame is where a typed closure's arguments are checked.
        if annotations::is_typed(function) {
            return Err("the callee is typed");
        }
        // Tier 0's call runs such a closure in native code, without its body and without a
        // frame, which costs less than any inlined frame of the body.
        if function.has_gp(gp::NATIVE_ENTRY) {
            return Err("the callee's calls run natively");
        }
        if code == self.code {
            return Err("the call is recursive");
        }
        // An environment that stands for a running slot frame holds some or none of the frame's
        // variables, and a real call of the closure reads the rest through the frame.
        if enclosure.has_gp(gp::SLOT_FRAME) || (self.shared && !crate::long_lived(enclosure)) {
            return Err("the callee's environment may not outlive the code");
        }
        let constants = code.cdr();
        if !elidable(values::ints(constants.element(PROFILE))[profile::TIER_STATE]) {
            return Err("calls of the callee have needed their frame");
        }
        let feedback = values::ints(constants.element(FEEDBACK));
        // Giving the call its frame later binds each formal in the slot the code numbers it
        // by, so the body must run in a slot frame.
        let table = constants.element(bytecode::SLOTS);
        if table == values::nil() {
            return Err("the callee runs in an environment");
        }
        let names = table.element(1);
        let parameters = values::pairlist_items(formals);
        let numbered = parameters.iter().enumerate().all(|(index, &(symbol, _))| {
            index < values::length(names) && names.element(index) == symbol
        });
        if !numbered {
            return Err("the callee's slots are not its formals");
        }
        // Compiled code records which formals a call has forced in one word.
        if parameters.len() > u64::BITS as usize {
            return Err("the callee has more than 64 formals");
        }
        if shape(code).loops {
            return Err("the callee loops");
        }
        let words = values::length(code.car());
        if words > MAX_FRAME_WORDS {
            return Err("the callee is too long");
        }
        // An instruction that needs the frame whatever its operands are refuses the callee once
        // it has run, so finding one first saves planning the body and the calls it makes.
        let insts = decode(self.arena, code).map_err(|Refusal(why)| why)?;
        let certain = certain_prefix(&insts, feedback);
        if insts.iter().any(|inst| {
            inst.op == Op::Prologue || (needs_frame(inst.op) && has_run(feedback, certain, inst.pc))
        }) {
            return Err("the callee runs an instruction only tier 0 has");
        }
        let Some(left) = self.budget.get().checked_sub(words) else {
            return Err("the compilation has planned enough callees");
        };
        self.budget.set(left);
        let plan = plan_at(
            self.arena,
            code,
            Frame::Closure { formals, enclosure },
            false,
            self.shared,
            self.depth + 1,
            self.budget,
            dots,
        )
        .map_err(|Refusal(why)| why)?;
        // The targets an inlined call keeps for its `...` follow its formals, and only a call
        // that passes `...` on whole reads them; `..1` and a `...` read as a value need the
        // frame's binding.
        let dots_symbol = values::symbols().dots;
        if plan
            .slots
            .iter()
            .any(|&symbol| symbol == dots_symbol || eval::dot_dot_index(symbol).is_some())
        {
            return Err("the callee reads `..N` or `...` as a value");
        }
        // A loop would need a counter and an entry of its own for a body that leaves compiled
        // code while it runs.
        if plan.loops != 0 || !plan.loop_headers.is_empty() {
            return Err("the callee loops");
        }
        let certain = certain_prefix(&plan.insts, feedback);
        let mut result = Ty::Bottom;
        for (position, action) in plan.actions.iter().enumerate() {
            let frameless = match *action {
                // The first load of a formal reads the argument, and where the call leaves the
                // formal out it reads a literal default or hands the call to tier 0, so it
                // never evaluates a default. A binding that runs code on a read needs the
                // frame. An assigned formal is a dirty slot like any local: the frame the call
                // may get later binds the formal to what the caller passed, and the write-back
                // of the dirty slots then replaces that binding.
                Action::GetVar { volatile, .. } => !volatile,
                Action::Step {
                    effect: Effect::Pure | Effect::PureUnlessObserved,
                    fast,
                    ..
                } if plan.insts[position].op != Op::Closure => !matches!(fast, Fast::Store(_)),
                // An instruction that may run R code leaves for tier 0 every time, and so does
                // one that creates a closure, which captures the environment only a frame has.
                // Leaving every time is only worth compiling where the instruction has never
                // run, and one with no destination records nothing that would say so.
                Action::Step { dst, fast, .. } => {
                    dst.is_some()
                        && fast == Fast::No
                        && !has_run(feedback, certain, plan.insts[position].pc)
                }
                Action::Return { src } => {
                    let returned = plan
                        .before(position)
                        .ok_or("an instruction without a state")?
                        .registers[src];
                    result = match (result, returned) {
                        (joined, Ty::Bottom) => joined,
                        (Ty::Bottom, ty) => ty,
                        (joined, ty) if joined == ty => ty,
                        _ => Ty::Boxed,
                    };
                    true
                }
                Action::Inline { .. }
                | Action::Traverse { .. }
                | Action::NativeCall { .. }
                | Action::GetFunSlot { .. }
                | Action::Peek { .. }
                | Action::Prologue { .. }
                | Action::Fused { .. }
                | Action::SubAssign { .. }
                | Action::SubAssignMatrix { .. }
                | Action::ForInit { .. }
                | Action::ForStep { .. }
                | Action::ForEnd { .. } => false,
                _ => true,
            };
            if !frameless {
                if crate::logging() {
                    let inst = &plan.insts[position];
                    eprintln!("jit: an inlined frame cannot run {:?}@{}", inst.op, inst.pc);
                }
                return Err(match *action {
                    Action::GetVar { .. } => "the callee reads a variable that may run code",
                    Action::Step { .. } if plan.insts[position].op == Op::Closure => {
                        "the callee creates a closure"
                    }
                    Action::Step {
                        effect: Effect::Opaque,
                        ..
                    } => "the callee runs an instruction only tier 0 has",
                    Action::Step { .. } => "the callee stores into an object",
                    Action::NativeCall { .. } | Action::GetFunSlot { .. } => {
                        "the callee calls a closure that needs a frame"
                    }
                    Action::ForInit { .. } | Action::ForStep { .. } | Action::ForEnd { .. } => {
                        "the callee loops"
                    }
                    _ => "the callee runs an instruction that needs its frame",
                });
            }
        }
        // A value that is a closure the plan knows is still an object to the caller.
        let result = match result {
            Ty::Bottom => return Err("the callee never returns"),
            Ty::Fun(_) | Ty::Closure(..) | Ty::Num => Ty::Boxed,
            ty => ty,
        };
        let plan: &'a Plan<'a> = self.arena.0.alloc(plan);
        Ok((plan, result))
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn lower_call(
        &mut self,
        lowering: &mut Lowering<'a>,
        call: Sexp,
        formals: Sexp,
        body: Sexp,
        closed: Option<Sexp>,
        depth: usize,
    ) -> Option<usize> {
        if depth > MAX_INLINE_DEPTH {
            return None;
        }
        let args = values::pairlist_items(call.cdr());
        let parameters = values::pairlist_items(formals);
        let positional = args.iter().all(|(tag, value)| {
            *tag == values::nil()
                && *value != values::missing_arg()
                && *value != values::symbols().dots
        });
        // Every formal needs its argument: a default is evaluated in the callee's frame, which
        // the inlined body does not have.
        if !positional
            || args.len() != parameters.len()
            || parameters
                .iter()
                .any(|(symbol, _)| *symbol == values::symbols().dots)
        {
            return None;
        }
        let outer = std::mem::take(&mut lowering.scope);
        // The closure forces an argument only where its body reads the formal, which may be on
        // some paths only.
        let outer_conditional = std::mem::replace(&mut lowering.conditional, true);
        let mut scope: SmallVec<[usize; 4]> = SmallVec::with_capacity(args.len());
        for (_, expression) in &args {
            let register = self.lower_expression(lowering, *expression, depth);
            match register {
                Some(register) => scope.push(register),
                None => {
                    lowering.scope = outer;
                    lowering.conditional = outer_conditional;
                    return None;
                }
            }
        }
        lowering.scope = parameters
            .iter()
            .map(|(symbol, _)| *symbol)
            .zip(scope)
            .collect();
        // The body may rebind a formal, so the argument types are read before it runs.
        let arguments: SmallVec<[Option<(SexpType, bool)>; 4]> = lowering
            .scope
            .iter()
            .map(|&(_, register)| {
                lowering.state.registers[register]
                    .storage()
                    .map(|kind| (kind, false))
            })
            .collect();
        let outer_closed = std::mem::replace(&mut lowering.closed, closed);
        let outer_inlined = std::mem::replace(&mut lowering.inlined, true);
        let result = self.lower_expression(lowering, body, depth);
        lowering.scope = outer;
        lowering.closed = outer_closed;
        lowering.inlined = outer_inlined;
        lowering.conditional = outer_conditional;
        let result = result?;
        // Inlined code has no frame to check annotations in, so a typed closure is inlined only
        // when its checks are known to pass; tier 0 runs any other call and reports the failure.
        let returned = lowering.state.registers[result]
            .storage()
            .map(|kind| (kind, false));
        annotations::admits_inline(formals, body, &arguments, returned).then_some(result)
    }

    /// Lowers an expression of an inlined call into steps, returning the register that holds
    /// its unboxed value. Symbols resolve in `lowering.scope` (the formals of the closure being
    /// inlined) and then in this activation's slots, which is where both the call's arguments
    /// and the free variables of a closure made in this activation are found.
    unsafe fn lower_expression(
        &mut self,
        lowering: &mut Lowering<'a>,
        expression: Sexp,
        depth: usize,
    ) -> Option<usize> {
        match expression.kind() {
            SexpType::Integer | SexpType::Real | SexpType::Logical => {
                let ty = constant_type(expression);
                if !ty.is_unboxed() {
                    return None;
                }
                let dst = lowering.temporary()?;
                self.push_step(
                    lowering,
                    Action::Constant {
                        dst,
                        value: expression,
                        ty,
                    },
                );
                lowering.state.registers[dst] = ty;
                Some(dst)
            }
            SexpType::Symbol => {
                if let Some(&(_, register)) = lowering
                    .scope
                    .iter()
                    .find(|(symbol, _)| *symbol == expression)
                {
                    return (register != UNUSED).then_some(register);
                }
                if lowering.closed.is_some() {
                    return None;
                }
                // The steps read the variable whether or not R would evaluate this expression,
                // which is right only while the read tells nobody. In an inlined body a read
                // of a formal is what forces its promise, so the formal must be one R reads on
                // every path too.
                // A formal the body has assigned is a local, which no read forces.
                let assigned = self
                    .slot_of
                    .get(&expression)
                    .map_or(0, |&slot| lowering.state.slots[slot].status);
                if self.depth > 0
                    && assigned != status::DIRTY
                    && let Some(position) = self.formal(expression)
                {
                    if lowering.conditional || assigned & status::DIRTY != 0 {
                        return None;
                    }
                    lowering.forces |= 1 << position;
                }
                let slot = self.peek_slot(lowering, expression, false)?;
                let ty = lowering.state.slots[slot].ty;
                if !ty.is_unboxed() {
                    return None;
                }
                let dst = lowering.temporary()?;
                self.push_step(
                    lowering,
                    Action::GetVar {
                        dst,
                        slot,
                        load: None,
                        forcing: false,
                        volatile: false,
                    },
                );
                lowering.state.registers[dst] = ty;
                Some(dst)
            }
            SexpType::Language => {
                let head = expression.car();
                if head.kind() != SexpType::Symbol {
                    return None;
                }
                let args: SmallVec<[Sexp; 4]> = values::pairlist_items(expression.cdr())
                    .iter()
                    .map(|(tag, value)| {
                        if *tag == values::nil() {
                            *value
                        } else {
                            values::missing_arg()
                        }
                    })
                    .collect();
                if args.contains(&values::missing_arg()) {
                    return None;
                }
                if lowering.scope.iter().any(|(symbol, _)| *symbol == head) {
                    return None;
                }
                if lowering.closed.is_none()
                    && let Some(&slot) = self.slot_of.get(&head)
                {
                    // Calling an inlined body's formal forces its promise.
                    if self.depth > 0 && self.formal(head).is_some() {
                        return None;
                    }
                    // A closure this activation made, called from inlined code: inline it too.
                    self.peek_slot(lowering, head, false)?;
                    let Ty::Closure(formals, body) = lowering.state.slots[slot].ty else {
                        return None;
                    };
                    return self.lower_call(lowering, expression, formals, body, None, depth + 1);
                }
                let function = self.resolve_head(lowering, head)?;
                if function.kind() == SexpType::Closure {
                    let body = bytecode::closure_body(function);
                    return self.lower_call(
                        lowering,
                        expression,
                        function.car(),
                        body,
                        Some(function.tag()),
                        depth + 1,
                    );
                }
                let name = base_builtin(function, head)?;
                if name == "{" {
                    return self.lower_block(lowering, &args, depth);
                }
                let outer_conditional = lowering.conditional;
                let registers = args
                    .iter()
                    .enumerate()
                    .map(|(index, &arg)| {
                        // Both branches of `if` are lowered, and R evaluates one.
                        lowering.conditional = outer_conditional || (name == "if" && index > 0);
                        self.lower_expression(lowering, arg, depth)
                    })
                    .collect::<Option<SmallVec<[usize; 4]>>>();
                lowering.conditional = outer_conditional;
                let registers = registers?;
                let types: SmallVec<[Ty; 4]> = registers
                    .iter()
                    .map(|&register| lowering.state.registers[register])
                    .collect();
                match (name, registers.as_slice()) {
                    ("(", [inner]) => Some(*inner),
                    ("if", [condition, then, otherwise]) if types[0] == Ty::Lgl => {
                        self.select(lowering, *condition, *then, *otherwise)
                    }
                    (operator, [left, right])
                        if let Some(&(arith, _)) =
                            ARITHS.iter().find(|(_, symbol)| *symbol == operator)
                            && !remainder_operator(arith) =>
                    {
                        let (a, b) = (types[0], types[1]);
                        let dst = lowering.temporary()?;
                        let integers = a != Ty::Dbl && b != Ty::Dbl;
                        let comparison = matches!(
                            arith,
                            Arith::Equal
                                | Arith::NotEqual
                                | Arith::Less
                                | Arith::Greater
                                | Arith::LessEqual
                                | Arith::GreaterEqual
                        );
                        let (action, ty) = if comparison {
                            let numeric = if integers { Numeric::Int } else { Numeric::Dbl };
                            (
                                Action::Comparison {
                                    arith,
                                    numeric,
                                    dst,
                                    left: *left,
                                    right: *right,
                                },
                                Ty::Lgl,
                            )
                        } else {
                            let numeric = match arith {
                                Arith::Add | Arith::Subtract | Arith::Multiply if integers => {
                                    Numeric::Int
                                }
                                _ => Numeric::Dbl,
                            };
                            let ty = if numeric == Numeric::Int {
                                Ty::Int
                            } else {
                                Ty::Dbl
                            };
                            (
                                Action::Arithmetic {
                                    arith,
                                    numeric,
                                    dst,
                                    left: *left,
                                    right: *right,
                                },
                                ty,
                            )
                        };
                        self.push_step(lowering, action);
                        lowering.state.registers[dst] = ty;
                        Some(dst)
                    }
                    (name, _) => {
                        let (intrinsic, result) = intrinsic_for(name, &types)?;
                        if !result.is_unboxed() {
                            return None;
                        }
                        let dst = lowering.temporary()?;
                        let args = self.slice(registers);
                        self.push_step(
                            lowering,
                            Action::Intrinsic {
                                intrinsic,
                                dst,
                                args,
                                result,
                            },
                        );
                        lowering.state.registers[dst] = result;
                        Some(dst)
                    }
                }
            }
            _ => None,
        }
    }

    /// Lowers the statements of a `{` block in an inlined call. An assignment to a name binds
    /// the name in the inlined scope, because the frame it would write is the callee's own,
    /// which no code outside the inlined body can see before the call returns; later statements
    /// read the binding. The block's value is its last statement's, which must not be an
    /// assignment (its value is invisible) and may be `return(value)`.
    unsafe fn lower_block(
        &mut self,
        lowering: &mut Lowering<'a>,
        statements: &[Sexp],
        depth: usize,
    ) -> Option<usize> {
        let symbols = values::symbols();
        let (last, init) = statements.split_last()?;
        // An assignment in this activation's own code writes one of its variables, which the
        // scope of an inlined body cannot stand for, so tier 0 runs it.
        if !lowering.inlined && !init.is_empty() {
            return None;
        }
        for &statement in init {
            let assignment = statement.kind() == SexpType::Language
                && (statement.car() == symbols.assign || statement.car() == symbols.assign_eq);
            if !assignment {
                // Any other statement before the last only matters for its effect, and an
                // inlined body has none.
                return None;
            }
            let [target, value] = values::pairlist_items(statement.cdr())[..] else {
                return None;
            };
            let (target, value) = (target.1, value.1);
            if target.kind() != SexpType::Symbol
                || !self.resolves_to_base(lowering, statement.car())
            {
                return None;
            }
            let register = self.lower_expression(lowering, value, depth)?;
            match lowering
                .scope
                .iter_mut()
                .find(|(symbol, _)| *symbol == target)
            {
                Some(entry) => entry.1 = register,
                None => lowering.scope.push((target, register)),
            }
        }
        let mut last = *last;
        if last.kind() == SexpType::Language
            && last.car() == symbols.return_
            && self.resolves_to_base(lowering, symbols.return_)
        {
            let [(tag, value)] = values::pairlist_items(last.cdr())[..] else {
                return None;
            };
            if tag != values::nil() {
                return None;
            }
            last = value;
        }
        if last.kind() == SexpType::Language
            && (last.car() == symbols.assign || last.car() == symbols.assign_eq)
        {
            return None;
        }
        self.lower_expression(lowering, last, depth)
    }

    /// Whether `symbol` in inlined code calls the base function of that name, as `<-` and
    /// `return` must for a block to mean what it says.
    unsafe fn resolves_to_base(&mut self, lowering: &Lowering<'a>, symbol: Sexp) -> bool {
        !lowering.scope.iter().any(|(name, _)| *name == symbol)
            && self
                .resolve_head(lowering, symbol)
                .is_some_and(|function| base_builtin(function, symbol).is_some())
    }

    /// Makes sure `symbol`'s slot is loaded in inlined code, peeking at it when it may not be,
    /// and returns the slot.
    /// A variable compiled code has not loaded is assumed to have the type tier 0 saw at its
    /// loads, which the peek checks. Only a `boxed` peek may find a boxed value, or load a
    /// variable tier 0 has not.
    unsafe fn peek_slot(
        &mut self,
        lowering: &mut Lowering<'a>,
        symbol: Sexp,
        boxed: bool,
    ) -> Option<usize> {
        let slot = *self.slot_of.get(&symbol)?;
        if self.defaulted.contains_key(&symbol) {
            return None;
        }
        let current = lowering.state.slots[slot];
        if current.may_be(status::NOT_LOADED) {
            if self.lazy_formals && self.formal(symbol).is_some() {
                return None;
            }
            let ty = if current.may_be(status::LOADED) {
                current.ty
            } else {
                self.hints[slot]
            };
            // A variable the body only passes on has no load that recorded a type, and an
            // argument that stays an object needs none.
            let ty = if ty == Ty::Bottom && boxed {
                Ty::Boxed
            } else {
                ty
            };
            if ty == Ty::Bottom || (ty == Ty::Boxed && !boxed) {
                return None;
            }
            self.push_step(lowering, Action::Peek { slot, ty });
            lowering.state.slots[slot] = Slot {
                status: (current.status & status::LOADED) | status::LOCAL | status::ENCLOSING,
                ty,
            };
        }
        Some(slot)
    }

    /// The function `symbol` calls from inlined code that is not a formal of the closure being
    /// inlined, found from that closure's environment and recorded as a speculation.
    unsafe fn resolve_head(&mut self, lowering: &Lowering<'a>, symbol: Sexp) -> Option<Sexp> {
        match lowering.closed {
            None if self.bound_locally(symbol) => None,
            None => self.speculate(symbol),
            Some(env) if env == self.enclosure => self.speculate(symbol),
            Some(env) => {
                let speculation =
                    resolve_function(symbol, env).filter(|found| self.portable(found))?;
                let function = speculation.function;
                self.speculations.push(speculation);
                Some(function)
            }
        }
    }

    /// A tier-0 step whose destination is refined to `dst`'s type afterwards.
    fn opaque_step(
        &mut self,
        state: &mut State<'a>,
        dst: Option<(usize, Ty)>,
        objects: &'a [usize],
        effect: Effect,
    ) -> Action<'a> {
        match effect {
            Effect::Pure => {}
            // Only a call that dispatches or warns into a handler writes the variables back and
            // forgets them.
            Effect::PureUnlessObserved => {
                for slot in &mut state.slots {
                    slot.status |= status::NOT_LOADED;
                }
            }
            Effect::Opaque => {
                state.flushed();
                state.forget_slots();
            }
        }
        state.visible = None;
        if let Some((register, ty)) = dst {
            state.registers[register] = ty;
        }
        Action::Step {
            effect,
            objects,
            dst,
            fast: Fast::No,
        }
    }

    /// [`Self::opaque_step`] for an instruction tier 0's fast handler may run instead. That path
    /// leaves every variable as it was, except that a store's own variable is reloaded, since the
    /// handler changed its vector in the frame; the state after is the join of both paths.
    fn fast_step(
        &mut self,
        state: &mut State<'a>,
        dst: Option<(usize, Ty)>,
        objects: &'a [usize],
        effect: Effect,
        fast: Fast,
    ) -> Action<'a> {
        let mut kept = List::new_in(self.arena);
        kept.extend(state.slots.iter().copied());
        // The handler stores into the frame's object in place, so only an unboxed copy of the
        // variable goes stale.
        if let Fast::Store(slot) = fast
            && let Some(kept) = kept.get_mut(slot)
            && kept.ty.in_variables()
        {
            kept.status |= status::NOT_LOADED;
        }
        let action = self.opaque_step(state, dst, objects, effect);
        for (slot, kept) in state.slots.iter_mut().zip(kept.iter()) {
            *slot = slot.join(*kept);
        }
        match action {
            Action::Step {
                effect,
                objects,
                dst,
                ..
            } => Action::Step {
                effect,
                objects,
                dst,
                fast,
            },
            action => action,
        }
    }

    unsafe fn arithmetic(
        &mut self,
        inst: &Inst<'a>,
        state: &mut State<'a>,
    ) -> Result<Action<'a>, Refusal> {
        let operand = |index: usize| inst.operand(index);
        let arith = ARITHS[operand(0)].0;
        let (dst, left, right) = (operand(1), operand(2), operand(3));
        let (a, b) = (state.registers[left], state.registers[right]);
        state.visible = Some(true);
        // Integer arithmetic that overflows leaves for tier 0 to warn, so a site that kept
        // overflowing takes tier 0's step.
        let handed_off = self.handed_off(inst.pc);
        if remainder_operator(arith)
            && !handed_off
            && let Some((intrinsic, result)) = intrinsic_for(ARITHS[operand(0)].1, &[a, b])
        {
            state.registers[dst] = result;
            state.visible = Some(true);
            return Ok(Action::Intrinsic {
                intrinsic,
                dst,
                args: self.slice([left, right]),
                result,
            });
        }
        let scalar = |ty: Ty| ty.is_numeric_scalar() || ty == Ty::Num;
        if scalar(a) && scalar(b) && !remainder_operator(arith) && !handed_off {
            let integers = !matches!(a, Ty::Dbl | Ty::Num) && !matches!(b, Ty::Dbl | Ty::Num);
            let comparison = matches!(
                arith,
                Arith::Equal
                    | Arith::NotEqual
                    | Arith::Less
                    | Arith::Greater
                    | Arith::LessEqual
                    | Arith::GreaterEqual
            );
            if comparison {
                state.registers[dst] = Ty::Lgl;
                let numeric = if integers { Numeric::Int } else { Numeric::Dbl };
                return Ok(Action::Comparison {
                    arith,
                    numeric,
                    dst,
                    left,
                    right,
                });
            }
            let numeric = match arith {
                Arith::Add | Arith::Subtract | Arith::Multiply if integers => Numeric::Int,
                _ => Numeric::Dbl,
            };
            state.registers[dst] = if numeric == Numeric::Int {
                Ty::Int
            } else {
                Ty::Dbl
            };
            return Ok(Action::Arithmetic {
                arith,
                numeric,
                dst,
                left,
                right,
            });
        }
        let ty = if !self.never_ran(inst.pc) {
            self.feedback_at(inst.pc)
        } else if let Some(ty) = vector_arithmetic(arith, a, b) {
            ty
        } else if self.patient && (a == Ty::Boxed || b == Ty::Boxed) {
            // An operand of unknown type is typically the result of a call that has not
            // returned yet, as in a recursive function compiled on its way down.
            return Err(Refusal(COLD));
        } else {
            Ty::Boxed
        };
        // An operand of unknown type dispatches only when it is an object, which the step
        // checks, so comparing strings or adding plain vectors needs no frame.
        let unknown = |ty: Ty| matches!(ty, Ty::Bottom | Ty::Closure(..));
        let (effect, objects) = if handed_off || unknown(a) || unknown(b) {
            (Effect::Opaque, &[][..])
        } else {
            let boxed = [(left, a), (right, b)]
                .into_iter()
                .filter(|&(_, ty)| ty == Ty::Boxed)
                .map(|(register, _)| register);
            (Effect::PureUnlessObserved, self.slice(boxed))
        };
        let action = self.opaque_step(state, Some((dst, ty)), objects, effect);
        state.visible = Some(true);
        Ok(action)
    }

    /// The element type when the `CallBuiltin` at `inst` reads `x[i, j]` or `x[[i, j]]` as an
    /// [`Intrinsic::MatrixElement`]. A matrix's shape is not part of its type, so the read is
    /// chosen from the site's feedback, and compiled code checks the shape on every read; a
    /// subscript out of range, `NA` or not positive hands the call to tier 0, which raises
    /// `[[`'s errors.
    unsafe fn matrix_element(&self, inst: &Inst<'a>, state: &State<'a>) -> Option<Ty> {
        let Ty::Fun(function) = state.registers[inst.operand(1)] else {
            return None;
        };
        let name = interp::eval::builtin_def(function).ok()?.name;
        let (first, count) = (inst.operand(3), inst.operand(4));
        let subscript = |ty: Ty| matches!(ty, Ty::Int | Ty::Dbl | Ty::Num);
        let feedback = self.feedback_at(inst.pc);
        let matches = matches!(name, "[" | "[[")
            && !self.handed_off(inst.pc)
            && count == 3
            && state.registers[first] == Ty::Boxed
            && subscript(state.registers[first + 1])
            && subscript(state.registers[first + 2])
            && matches!(feedback, Ty::Dbl | Ty::Int | Ty::Lgl)
            && values::pairlist_items(self.constant(inst.operand(2)).cdr())
                .iter()
                .all(|(tag, _)| *tag == values::nil());
        matches.then_some(feedback)
    }

    unsafe fn call_builtin(
        &mut self,
        inst: &Inst<'a>,
        state: &mut State<'a>,
    ) -> Result<Action<'a>, Refusal> {
        let operand = |index: usize| inst.operand(index);
        let dst = operand(0);
        let call = self.constant(operand(2));
        let (first, count) = (operand(3), operand(4));
        let args = self.slice(first..first + count);
        let Ty::Fun(function) = state.registers[operand(1)] else {
            let feedback = self.feedback_at(inst.pc);
            return Ok(self.opaque_step(state, Some((dst, feedback)), &[], Effect::Opaque));
        };
        // Every native form of the call and its deferred signals can leave compiled code, and
        // at this site one of them kept doing so, so the call takes the step that cannot.
        if self.handed_off(inst.pc) {
            let feedback = self.feedback_at(inst.pc);
            return Ok(self.opaque_step(state, Some((dst, feedback)), &[], Effect::Opaque));
        }
        let definition = interp::eval::builtin_def(function)
            .map_err(|_| Refusal("a builtin without a definition"))?;
        let name = definition.name;
        let items = values::pairlist_items(call.cdr());
        let untagged = items.iter().all(|(tag, _)| *tag == values::nil());
        // `list()` with its arguments written out, one register each, allocates the list in
        // compiled code and names it by the call's tags, as the builtin does.
        if name == "list"
            && items.len() == count
            && items
                .iter()
                .all(|(_, value)| *value != values::symbols().dots)
        {
            state.registers[dst] = if untagged { Ty::List } else { Ty::Boxed };
            state.visible = Some(true);
            return Ok(Action::List { dst, call, args });
        }
        let types: SmallVec<[Ty; 4]> = args
            .iter()
            .map(|&register| state.registers[register])
            .collect();
        if untagged
            && definition.accepts_native
            && let Some(traversal) = Traversal::of(name)
            && let Some(action) = self.traverse(state, traversal, call, args, dst)
        {
            return Ok(action);
        }
        if let Some(result) = self.matrix_element(inst, state) {
            state.registers[dst] = result;
            state.visible = Some(true);
            return Ok(Action::Intrinsic {
                intrinsic: Intrinsic::MatrixElement,
                dst,
                args,
                result,
            });
        }
        // A site that has made doubles, as `0.5:n` does, keeps the builtin call, since the
        // compiled `a:b` only makes integers and would hand every call to tier 0.
        let doubles = name == ":"
            && !self.never_ran(inst.pc)
            && !matches!(self.feedback_at(inst.pc), Ty::Int | Ty::IntSeq | Ty::IntVec);
        // A site that has made something other than one element, as `x[-1L]` does, keeps the
        // builtin call, since the compiled read only takes a positive index in range.
        let feedback = self.feedback_at(inst.pc);
        let selects = name == "["
            && !self.never_ran(inst.pc)
            && types.first().is_some_and(|ty| *ty != Ty::List)
            && !feedback.is_unboxed();
        if untagged
            && !doubles
            && !selects
            && let Some((intrinsic, mut result)) = intrinsic_for(name, &types)
        {
            // A list element is boxed, so its type comes from what the site has read so far,
            // which the compiled read checks before it unboxes the element.
            if intrinsic == Intrinsic::Element && types[0] == Ty::List && feedback.is_unboxed() {
                result = feedback;
            }
            state.registers[dst] = result;
            state.visible = Some(true);
            return Ok(Action::Intrinsic {
                intrinsic,
                dst,
                args,
                result,
            });
        }
        // A site whose builtin has answered with another type, as a class's `length` method
        // may, keeps the call, since the compiled check would fail on every such value. An
        // unboxed argument the intrinsics do not take would only be boxed for the inspection.
        if untagged
            && let [argument] = *args
            && let Some((inspection, effect)) = inspection_for(name)
            && inspection.takes(types[0])
            && (self.never_ran(inst.pc)
                || inspection.result() == Ty::Boxed
                || self.feedback_at(inst.pc) == inspection.result())
        {
            let fast = Fast::Inspect {
                argument,
                inspection,
            };
            let result = Some((dst, inspection.result()));
            let action = self.fast_step(state, result, &[], effect, fast);
            state.visible = Some(true);
            return Ok(action);
        }
        // Before the call has returned, its result type comes from what the builtin computes
        // for these argument types, so a first-call compile need not wait for feedback. The
        // refinement after the call checks the guess like any other.
        let feedback = if untagged && self.never_ran(inst.pc) {
            builtin_result(name, &types).unwrap_or(Ty::Boxed)
        } else {
            // `1:line` that has so far made only `1:1`, a plain scalar, makes a compact
            // sequence for a longer line, which the sequence's guard takes as well as the scalar.
            match (self.feedback_at(inst.pc), builtin_result(name, &types)) {
                (Ty::Int, Some(Ty::IntSeq)) if untagged => Ty::IntSeq,
                (Ty::Dbl, Some(Ty::DblSeq)) if untagged => Ty::DblSeq,
                (feedback, _) => feedback,
            }
        };
        // A library leaf never dispatches, but reading an ALTREP argument runs its class's
        // methods, which a package may write in R, so every boxed argument is observed.
        if definition.accepts_native && interp::standard_library::is_leaf(name) {
            return Ok(self.opaque_step(
                state,
                Some((dst, feedback)),
                &[],
                Effect::PureUnlessObserved,
            ));
        }
        // Tier 0's fast handler takes only a plain scalar index, which feedback types as a
        // scalar, so an index typed as a vector or a compact sequence has not been one at this
        // site and would only pay for the handler's decline.
        let fast = if count == 2
            && matches!(name, "[" | "[[")
            && !matches!(
                types[1],
                Ty::IntVec
                    | Ty::DblVec
                    | Ty::LglVec
                    | Ty::IntSeq
                    | Ty::DblSeq
                    | Ty::IntArr
                    | Ty::DblArr
                    | Ty::LglArr
                    | Ty::List
            ) {
            Fast::Read
        } else {
            Fast::No
        };
        if PURE_BUILTINS.contains(&name) {
            return Ok(self.fast_step(
                state,
                Some((dst, feedback)),
                &[],
                Effect::PureUnlessObserved,
                fast,
            ));
        }
        Ok(self.fast_step(state, Some((dst, feedback)), &[], Effect::Opaque, fast))
    }

    /// Whether a shared plan may keep `speculation`: the lookup starts from the enclosure or a
    /// long-lived environment and ends in a long-lived one, so it resolves the same way from
    /// every enclosure that shares the code. A plan that is not shared keeps every speculation.
    unsafe fn portable(&self, speculation: &Speculation) -> bool {
        !self.shared
            || ((speculation.env == self.enclosure || crate::long_lived(speculation.env))
                && crate::owner(speculation).is_some_and(|env| crate::long_lived(env)))
    }

    /// Whether the activation's own frame may bind `symbol`.
    fn bound_locally(&self, symbol: Sexp) -> bool {
        self.locals.contains(&symbol) || self.slot_of.contains_key(&symbol)
    }

    /// The function `symbol` resolves to from the enclosure, found without forcing promises,
    /// recorded as a speculation.
    unsafe fn speculate(&mut self, symbol: Sexp) -> Option<Sexp> {
        if let Some(found) = self.speculated.get(&symbol) {
            return *found;
        }
        let found = resolve_function(symbol, self.enclosure)
            .filter(|speculation| self.portable(speculation));
        let function = found.as_ref().map(|speculation| speculation.function);
        if let Some(speculation) = found {
            self.speculations.push(speculation);
        }
        self.speculated.insert(symbol, function);
        function
    }
}

/// The pc before which every instruction of a callee planned as `plan` is taken to have run
/// although it recorded nothing. Tier 0 records feedback only near a body's thresholds, and
/// never in a small closure it runs without an activation, so a body without any feedback says
/// nothing about its instructions. Every call of it runs the stretch before its first branch,
/// and whatever comes after is planned as never run: an instruction there that needs the
/// frame is an exit, and exits that turn out frequent stop the callee from being inlined
/// ([`crate::runtime::MAX_FRAME_HANDOFFS`]). The branch on a builtin's binding is not a
/// branch of the program.
fn certain_prefix(insts: &[Inst], feedback: &[i32]) -> usize {
    if feedback.iter().any(|&word| word != 0) {
        return 0;
    }
    insts
        .iter()
        .find(|inst| ends_block(inst.op) && inst.op != Op::BranchUnlessBuiltin)
        .map_or(usize::MAX, |inst| inst.pc)
}

/// Whether an instruction with `op` needs its frame whatever its operands are: the planner
/// makes it a step that may run R code.
fn needs_frame(op: Op) -> bool {
    matches!(
        op,
        Op::BoundEval
            | Op::CallTailUpdate
            | Op::DispatchSubject
            | Op::CallBuiltinRebinding
            | Op::At
            | Op::Internal
    )
}

/// Whether the callee's instruction at `pc` has run: it recorded a value, or it lies in the
/// body's [`certain_prefix`].
fn has_run(feedback: &[i32], certain: usize, pc: usize) -> bool {
    pc < certain || feedback.get(pc).copied().unwrap_or(0) != 0
}

/// Whether calls of `function`, planned as the inlined frame `plan`, have read `formal`: a load
/// of it has run, the body reads it for a call it inlines, or the body passes it on to an
/// inlined call that has read it.
unsafe fn has_read(plan: &Plan, function: Sexp, formal: Sexp) -> bool {
    unsafe {
        let feedback = values::ints(function.cdr().cdr().element(FEEDBACK));
        let certain = certain_prefix(&plan.insts, feedback);
        let slot = plan.slots.iter().position(|&symbol| symbol == formal);
        let peeks = |steps: &[(Action, StateId)]| {
            steps.iter().any(
                |&(step, _)| matches!(step, Action::Peek { slot: read, .. } if Some(read) == slot),
            )
        };
        plan.actions
            .iter()
            .zip(plan.insts.iter())
            .any(|(action, inst)| match *action {
                Action::GetVar { slot: read, .. } if Some(read) == slot => {
                    has_run(feedback, certain, inst.pc)
                }
                Action::Frame {
                    steps,
                    callee,
                    function,
                    args,
                    ..
                } => {
                    let formals = values::pairlist_items(function.car());
                    // A collected target is read where the callee passes its `...` on.
                    peeks(steps)
                        || args.iter().enumerate().any(|(target, passing)| {
                            matches!(*passing, Passing::Variable(symbol) if symbol == formal)
                                && formals
                                    .get(target)
                                    .is_none_or(|&(inner, _)| has_read(callee, function, inner))
                        })
                }
                Action::Inline { steps } | Action::NativeCall { steps, .. } => peeks(steps),
                Action::Traverse { prelude, steps, .. } => peeks(prelude) || peeks(steps),
                _ => false,
            })
    }
}

/// The closure a variable lookup of `symbol` finds from `start`, as tier 0 finds it but
/// without forcing a promise or calling an active binding.
unsafe fn resolve_variable(symbol: Sexp, start: Sexp) -> Option<Speculation> {
    let heap = interp::heap();
    let mut env = start;
    let empty = heap.known().empty_env;
    while env != empty && env != heap.known().nil {
        if let Some(cell) = heap.frame_cell(env, symbol) {
            if cell.has_gp(gp::ACTIVE_BINDING) {
                return None;
            }
            let mut value = cell.cdr();
            if value.kind() == SexpType::Promise {
                if value.car() == values::unbound() {
                    return None;
                }
                value = value.car();
            }
            return (value.kind() == SexpType::Closure).then_some(Speculation {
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

pub(crate) unsafe fn constant_type(value: Sexp) -> Ty {
    match bytecode::value_kind(value) {
        feedback::INTEGER_SCALAR => Ty::Int,
        feedback::DOUBLE_SCALAR => Ty::Dbl,
        feedback::LOGICAL_SCALAR => Ty::Lgl,
        feedback::INTEGER_VECTOR => Ty::IntVec,
        feedback::DOUBLE_VECTOR => Ty::DblVec,
        feedback::LOGICAL_VECTOR => Ty::LglVec,
        feedback::LIST => Ty::List,
        feedback::INTEGER_ARRAY => Ty::IntArr,
        feedback::DOUBLE_ARRAY => Ty::DblArr,
        feedback::LOGICAL_ARRAY => Ty::LglArr,
        feedback::INTEGER_SEQUENCE => Ty::IntSeq,
        feedback::DOUBLE_SEQUENCE => Ty::DblSeq,
        _ if values::is_function(value) => Ty::Fun(value),
        _ => Ty::Boxed,
    }
}

/// The intrinsic for a call of builtin `name` with arguments of these types, and its result.
fn intrinsic_for(name: &str, types: &[Ty]) -> Option<(Intrinsic, Ty)> {
    if !has_intrinsic(name) {
        return None;
    }
    let numeric = |ty: Ty| {
        if ty == Ty::Dbl {
            Numeric::Dbl
        } else {
            Numeric::Int
        }
    };
    // A dict or set is only ever an unknown boxed value to the analysis.
    let boxed = |ty: &Ty| *ty == Ty::Boxed;
    let key = |ty: &Ty| matches!(ty, Ty::Int | Ty::Dbl | Ty::Boxed);
    Some(match (name, types) {
        ("Dict.is_empty" | "Set.is_empty", [collection]) if boxed(collection) => (
            Intrinsic::CollectionEmpty {
                set: name == "Set.is_empty",
            },
            Ty::Lgl,
        ),
        ("Dict.contains" | "Set.contains", [collection, element])
            if boxed(collection) && key(element) =>
        {
            (
                Intrinsic::CollectionContains {
                    set: name == "Set.contains",
                },
                Ty::Lgl,
            )
        }
        ("Dict.get", [dict, element]) if boxed(dict) && key(element) => {
            (Intrinsic::DictGet, Ty::Boxed)
        }
        ("[" | "[[", [vector, index])
            if vector.is_vector() && matches!(index, Ty::Int | Ty::Dbl) =>
        {
            (Intrinsic::Element, vector.element())
        }
        // `[` on an Array makes an Array, so only `[[` reads an element.
        ("[[", [array, index]) if array.is_array() && matches!(index, Ty::Int | Ty::Dbl) => {
            (Intrinsic::Element, array.element())
        }
        ("[[", [Ty::List, Ty::Int | Ty::Dbl]) => (Intrinsic::Element, Ty::Boxed),
        ("[" | "[[", [Ty::IntSeq, Ty::Int | Ty::Dbl]) => (Intrinsic::Element, Ty::Int),
        ("[" | "[[", [Ty::DblSeq, Ty::Int | Ty::Dbl]) => (Intrinsic::Element, Ty::Dbl),
        ("length", [ty])
            if ty.is_vector()
                || ty.is_array()
                || ty.is_numeric_scalar()
                || matches!(ty, Ty::List | Ty::IntSeq | Ty::DblSeq) =>
        {
            (Intrinsic::Length, Ty::Int)
        }
        // An opaque call would make the compiled code forget every variable's type.
        ("List.len", [ty]) if ty.is_array() || *ty == Ty::List => (Intrinsic::Length, Ty::Int),
        ("-", [ty]) if ty.is_numeric_scalar() => (
            Intrinsic::Negate(numeric(*ty)),
            if *ty == Ty::Dbl { Ty::Dbl } else { Ty::Int },
        ),
        ("!", [ty]) if ty.is_numeric_scalar() => (Intrinsic::Not, Ty::Lgl),
        ("is.na", [ty]) if ty.is_numeric_scalar() => (Intrinsic::IsNa, Ty::Lgl),
        ("sqrt", [ty]) if ty.is_numeric_scalar() => (Intrinsic::Sqrt, Ty::Dbl),
        ("exp", [ty]) if ty.is_numeric_scalar() => (Intrinsic::Exp, Ty::Dbl),
        ("log", [ty]) if ty.is_numeric_scalar() => (Intrinsic::Log, Ty::Dbl),
        ("abs", [ty]) if ty.is_numeric_scalar() => (
            Intrinsic::Abs(numeric(*ty)),
            if *ty == Ty::Dbl { Ty::Dbl } else { Ty::Int },
        ),
        ("floor", [ty]) if ty.is_numeric_scalar() => (Intrinsic::Floor, Ty::Dbl),
        ("ceiling", [ty]) if ty.is_numeric_scalar() => (Intrinsic::Ceiling, Ty::Dbl),
        ("%%", [a, b]) if a.is_numeric_scalar() && b.is_numeric_scalar() => {
            let numeric = if *a == Ty::Dbl || *b == Ty::Dbl {
                Numeric::Dbl
            } else {
                Numeric::Int
            };
            (
                Intrinsic::Modulo(numeric),
                if numeric == Numeric::Int {
                    Ty::Int
                } else {
                    Ty::Dbl
                },
            )
        }
        (":", [from, to]) if from.is_numeric_scalar() && to.is_numeric_scalar() => {
            (Intrinsic::Colon, integer_sequence())
        }
        // A logical argument makes `max` an integer, which only tier 0 knows to do.
        ("max" | "min", [Ty::Int | Ty::Dbl, Ty::Int | Ty::Dbl]) => {
            let numeric = if types.contains(&Ty::Dbl) {
                Numeric::Dbl
            } else {
                Numeric::Int
            };
            (
                Intrinsic::Extreme {
                    max: name == "max",
                    numeric,
                },
                if numeric == Numeric::Int {
                    Ty::Int
                } else {
                    Ty::Dbl
                },
            )
        }
        ("%/%", [a, b]) if a.is_numeric_scalar() && b.is_numeric_scalar() => {
            let numeric = if *a == Ty::Dbl || *b == Ty::Dbl {
                Numeric::Dbl
            } else {
                Numeric::Int
            };
            (
                Intrinsic::IntegerDivide(numeric),
                if numeric == Numeric::Int {
                    Ty::Int
                } else {
                    Ty::Dbl
                },
            )
        }
        _ => return None,
    })
}

/// The type of an integer `a:b`, `seq_len()` or `seq_along()` result. These make compact
/// sequences from two elements on, the common case to guess, wherever the runtime has
/// registered the classes; an interpreter without them makes plain vectors.
fn integer_sequence() -> Ty {
    if interp::interp().compact_sequence_classes[0] != values::nil() {
        Ty::IntSeq
    } else {
        Ty::IntVec
    }
}

/// The inspection that answers a call of builtin `name` with one argument, and what the builtin
/// may do where the inspection leaves the call to it: a predicate that is no internal generic
/// runs no R code for any argument.
fn inspection_for(name: &str) -> Option<(Inspection, Effect)> {
    use SexpType::{
        Builtin, Closure, Complex, Environment, Expression, Integer, Language, List, Logical, Nil,
        Pairlist, Raw, Real, Special, String, Symbol,
    };
    let (kinds, unclassed, effect): (&[SexpType], bool, Effect) = match name {
        "length" => return Some((Inspection::Length, Effect::PureUnlessObserved)),
        "!" => return Some((Inspection::Not, Effect::PureUnlessObserved)),
        "is.na" => return Some((Inspection::IsNa, Effect::PureUnlessObserved)),
        "names" => return Some((Inspection::Names, Effect::PureUnlessObserved)),
        "is.null" => (&[Nil], false, Effect::Pure),
        "is.logical" => (&[Logical], false, Effect::Pure),
        "is.double" => (&[Real], false, Effect::Pure),
        "is.complex" => (&[Complex], false, Effect::Pure),
        "is.character" => (&[String], false, Effect::Pure),
        "is.raw" => (&[Raw], false, Effect::Pure),
        "is.symbol" | "is.name" => (&[Symbol], false, Effect::Pure),
        "is.environment" => (&[Environment], false, Effect::Pure),
        "is.list" => (&[List, Pairlist], false, Effect::Pure),
        "is.pairlist" => (&[Pairlist, Nil], false, Effect::Pure),
        "is.expression" => (&[Expression], false, Effect::Pure),
        "is.call" => (&[Language], false, Effect::Pure),
        "is.function" => (&[Closure, Builtin, Special], false, Effect::Pure),
        "is.primitive" => (&[Builtin, Special], false, Effect::Pure),
        // A factor is stored as integers and is no integer vector, which the builtin decides.
        "is.integer" => (&[Integer], true, Effect::Pure),
        "is.numeric" => (&[Integer, Real], true, Effect::PureUnlessObserved),
        _ => return None,
    };
    let kinds = kinds.iter().fold(0, |bits, &kind| bits | 1 << kind as u32);
    Some((Inspection::Kind { kinds, unclassed }, effect))
}

/// Whether [`intrinsic_for`] has an intrinsic for builtin `name` given some argument types. It
/// gates that function, so the two cannot disagree.
fn has_intrinsic(name: &str) -> bool {
    matches!(
        name,
        "Dict.is_empty"
            | "Set.is_empty"
            | "Dict.contains"
            | "Set.contains"
            | "Dict.get"
            | "["
            | "[["
            | "length"
            | "List.len"
            | "-"
            | "!"
            | "is.na"
            | "sqrt"
            | "exp"
            | "log"
            | "abs"
            | "floor"
            | "ceiling"
            | "%%"
            | "%/%"
            | ":"
            | "max"
            | "min"
    )
}

/// The type a base builtin returns for plain arguments of these types, for a call that has not
/// returned yet. A guess can be wrong (`max` of an empty integer vector is the double `-Inf`,
/// `1.5:3` makes doubles), which the check after the call catches.
fn builtin_result(name: &str, types: &[Ty]) -> Option<Ty> {
    let numeric = |ty: &Ty| ty.is_vector() || ty.is_numeric_scalar();
    let all = |test: &dyn Fn(&Ty) -> bool| !types.is_empty() && types.iter().all(test);
    let storage = |ty: &Ty| ty.element();
    let widest = || {
        if all(&|ty| storage(ty) == Ty::Lgl) {
            Ty::Lgl
        } else if all(&|ty| storage(ty) != Ty::Dbl) {
            Ty::Int
        } else {
            Ty::Dbl
        }
    };
    let sequence = integer_sequence();
    Some(match (name, types) {
        ("seq_len", [length]) if length.is_numeric_scalar() => sequence,
        ("seq_along", [along]) if along.is_plain() => sequence,
        // `1:n` makes integers even from double literals whenever the start is a whole number.
        (":", [from, to]) if from.is_numeric_scalar() && to.is_numeric_scalar() => sequence,
        ("sum", _) if all(&numeric) => match widest() {
            Ty::Dbl => Ty::Dbl,
            _ => Ty::Int,
        },
        ("prod", _) if all(&numeric) => Ty::Dbl,
        ("max" | "min", _) if all(&numeric) => match widest() {
            Ty::Lgl => Ty::Int,
            other => other,
        },
        ("c", _) if all(&numeric) => widest().vector(),
        ("sqrt" | "exp" | "log" | "floor" | "ceiling" | "cumprod", [vector])
            if vector.is_vector() =>
        {
            Ty::DblVec
        }
        ("abs" | "cumsum", [vector]) if vector.is_vector() => match vector.element() {
            Ty::Dbl => Ty::DblVec,
            _ => Ty::IntVec,
        },
        ("is.na", [vector]) if vector.is_vector() => Ty::LglVec,
        ("as.integer", [ty]) if numeric(ty) => {
            if ty.is_numeric_scalar() {
                Ty::Int
            } else {
                Ty::IntVec
            }
        }
        ("as.double" | "as.numeric", [ty]) if numeric(ty) => {
            if ty.is_numeric_scalar() {
                Ty::Dbl
            } else {
                Ty::DblVec
            }
        }
        ("as.logical", [ty]) if numeric(ty) => {
            if ty.is_numeric_scalar() {
                Ty::Lgl
            } else {
                Ty::LglVec
            }
        }
        ("[", [vector, index]) if vector.is_vector() && index.is_vector() => {
            vector.element().vector()
        }
        _ => return None,
    })
}

/// Whether `arith` is `%%` or `%/%`, which compiled code computes as the intrinsic their
/// builtin calls lower to, with GNU R's rounding and its loss-of-accuracy warning.
fn remainder_operator(arith: Arith) -> bool {
    matches!(arith, Arith::Modulo | Arith::IntegerDivide)
}

/// The type of an element-wise operation that has not run yet on plain operands, at least one of
/// them a vector: plain operands carry no attributes, so neither does the result.
fn vector_arithmetic(arith: Arith, a: Ty, b: Ty) -> Option<Ty> {
    let operand = |ty: Ty| ty.is_vector() || ty.is_numeric_scalar();
    if !(operand(a) && operand(b)) || !(a.is_vector() || b.is_vector()) {
        return None;
    }
    let doubles = a.element() == Ty::Dbl || b.element() == Ty::Dbl;
    Some(match arith {
        Arith::Equal
        | Arith::NotEqual
        | Arith::Less
        | Arith::Greater
        | Arith::LessEqual
        | Arith::GreaterEqual => Ty::LglVec,
        Arith::Add | Arith::Subtract | Arith::Multiply | Arith::Modulo | Arith::IntegerDivide
            if !doubles =>
        {
            Ty::IntVec
        }
        _ => Ty::DblVec,
    })
}

/// The registers an instruction reads.
pub fn reads(inst: &Inst) -> SmallVec<[usize; 4]> {
    let operand = |index: usize| inst.operand(index);
    match inst.op {
        Op::CallBuiltin | Op::CallBuiltinRebinding => std::iter::once(operand(1))
            .chain(operand(3)..operand(3) + operand(4))
            .collect(),
        Op::CallGeneric
        | Op::CallRebinding
        | Op::CallTailUpdate
        | Op::Field
        | Op::Item
        | Op::Slot
        | Op::At => smallvec![operand(1)],
        Op::MatchShape | Op::MatchTag | Op::MatchLiteral | Op::MatchFail => smallvec![operand(0)],
        Op::Construct => (operand(2)..operand(2) + operand(3)).collect(),
        Op::Move => smallvec![operand(1)],
        Op::BoundEval | Op::Internal => (operand(3)..operand(3) + operand(4)).collect(),
        Op::MatchCondition | Op::SwitchArm => smallvec![operand(1)],
        Op::BranchUnlessBuiltin | Op::BranchUnlessSame | Op::BranchIfObject => {
            smallvec![operand(0)]
        }
        Op::DispatchSubject => smallvec![operand(1), operand(3)],
        Op::Arithmetic => smallvec![operand(2), operand(3)],
        Op::SubAssign => smallvec![operand(2), operand(3)],
        Op::SuperSubAssign => smallvec![operand(3)],
        Op::SubAssignMatrix => smallvec![operand(2), operand(3), operand(4)],
        Op::Replace => (operand(5) + 1..operand(5) + operand(6)).collect(),
        Op::JumpUnless | Op::Return | Op::ForEnd => smallvec![operand(0)],
        Op::ForInit | Op::ForStep | Op::LogicLeft => smallvec![operand(1)],
        Op::LogicRight => smallvec![operand(1), operand(2)],
        Op::SetVar | Op::SuperAssign | Op::ComplexAssign => smallvec![operand(1)],
        _ => SmallVec::new(),
    }
}

pub fn jump_target(inst: &Inst) -> Option<usize> {
    match inst.op {
        Op::Jump | Op::Resume => Some(inst.operand(0)),
        Op::JumpUnless => Some(inst.operand(2)),
        Op::BranchUnlessBuiltin | Op::BranchIfObject => Some(inst.operand(1)),
        Op::MatchShape | Op::MatchTag | Op::MatchLiteral => Some(inst.operand(2)),
        Op::Item => Some(inst.operand(4)),
        Op::BranchUnlessSame => Some(inst.operand(2)),
        Op::ForStep => Some(inst.operand(3)),
        Op::LogicLeft => Some(inst.operand(4)),
        Op::Guard => Some(inst.operand(4)),
        Op::Fused => Some(inst.operand(2)),
        _ => None,
    }
}

fn ends_block(op: Op) -> bool {
    matches!(
        op,
        Op::Jump
            | Op::Resume
            | Op::JumpUnless
            | Op::BranchUnlessBuiltin
            | Op::BranchUnlessSame
            | Op::BranchIfObject
            | Op::MatchShape
            | Op::MatchTag
            | Op::MatchLiteral
            | Op::Item
            | Op::ForStep
            | Op::LogicLeft
            | Op::Guard
            | Op::Fused
            | Op::Return
    )
}

fn falls_through(op: Op) -> bool {
    !matches!(op, Op::Jump | Op::Resume | Op::Return)
}

/// Updates `live` from after `inst` to before it.
fn apply_liveness(inst: &Inst, live: &mut [u64]) {
    let operand = |index: usize| inst.operand(index);
    let kill = |register: usize, live: &mut [u64]| set_bit(live, register, false);
    let gen_ = |register: usize, live: &mut [u64]| set_bit(live, register, true);
    match inst.op {
        Op::Constant
        | Op::GetVar
        | Op::Argument
        | Op::Subscript
        | Op::GetFun
        | Op::Ast
        | Op::Closure
        | Op::Missing
        | Op::Namespace
        | Op::Prologue => kill(operand(0), live),
        Op::Internal => {
            kill(operand(0), live);
            for register in operand(3)..operand(3) + operand(4) {
                gen_(register, live);
            }
        }
        Op::SetVar | Op::SuperAssign => gen_(operand(1), live),
        Op::BranchUnlessBuiltin | Op::BranchUnlessSame | Op::BranchIfObject => {
            gen_(operand(0), live)
        }
        Op::DispatchSubject => {
            kill(operand(0), live);
            gen_(operand(1), live);
            gen_(operand(3), live);
        }
        Op::CallBuiltin | Op::CallBuiltinRebinding => {
            kill(operand(0), live);
            gen_(operand(1), live);
            for register in operand(3)..operand(3) + operand(4) {
                gen_(register, live);
            }
        }
        Op::CallGeneric
        | Op::CallRebinding
        | Op::CallTailUpdate
        | Op::Field
        | Op::Item
        | Op::Slot
        | Op::At => {
            kill(operand(0), live);
            gen_(operand(1), live);
        }
        Op::MatchShape | Op::MatchTag | Op::MatchLiteral | Op::MatchFail => gen_(operand(0), live),
        Op::Construct => {
            kill(operand(0), live);
            for register in operand(2)..operand(2) + operand(3) {
                gen_(register, live);
            }
        }
        Op::Move => {
            kill(operand(0), live);
            gen_(operand(1), live);
        }
        Op::BoundEval => {
            kill(operand(0), live);
            for register in operand(3)..operand(3) + operand(4) {
                gen_(register, live);
            }
        }
        Op::MatchCondition | Op::SwitchArm => {
            kill(operand(0), live);
            gen_(operand(1), live);
        }
        Op::Guard
        | Op::Fused
        | Op::Unfused
        | Op::Jump
        | Op::Resume
        | Op::Invisible
        | Op::Visible
        | Op::SetSrcref => {}
        Op::EndStatement => {
            kill(operand(0), live);
            for register in operand(1)..operand(2) {
                kill(register, live);
            }
        }
        Op::JumpUnless | Op::Return => gen_(operand(0), live),
        Op::Arithmetic => {
            kill(operand(1), live);
            gen_(operand(2), live);
            gen_(operand(3), live);
        }
        Op::ForInit | Op::ForStep => gen_(operand(1), live),
        Op::ForEnd => gen_(operand(0), live),
        Op::LogicLeft => gen_(operand(1), live),
        Op::LogicRight => {
            kill(operand(0), live);
            gen_(operand(1), live);
            gen_(operand(2), live);
        }
        Op::SubAssign => {
            kill(operand(0), live);
            gen_(operand(2), live);
            gen_(operand(3), live);
        }
        Op::SubAssignMatrix => {
            kill(operand(0), live);
            gen_(operand(2), live);
            gen_(operand(3), live);
            gen_(operand(4), live);
        }
        Op::ComplexAssign => {
            kill(operand(0), live);
            gen_(operand(1), live);
        }
        Op::SuperSubAssign => {
            kill(operand(0), live);
            gen_(operand(3), live);
        }
        Op::Replace => {
            kill(operand(0), live);
            kill(operand(5), live);
            for register in operand(5) + 1..operand(5) + operand(6) {
                gen_(register, live);
            }
        }
    }
}
