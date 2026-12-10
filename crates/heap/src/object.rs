//! The object model. Every R value is a heap object behind a [`Sexp`] handle, which is the raw,
//! non-moving pointer that native code receives as a C `SEXP`.
//!
//! Every object starts with a [`Header`]. What follows depends on the object's shape:
//!
//! - a vector (`CHARSXP`, the atomic vectors, `STRSXP`, `VECSXP`, `EXPRSXP`) stores its length,
//!   its capacity and then its elements inline, so `INTEGER(x)` is an interior pointer;
//! - a triple (pairlists, calls, closures, promises, symbols, binding cells, ALTREP instances)
//!   stores three handles, which are `CAR`, `CDR` and `TAG` for a pairlist;
//! - an environment stores its frame and its enclosure;
//! - an external pointer stores its address, tag and protected value;
//! - a weak reference stores its key, value and finalizer;
//! - a primitive stores its index in the primitive table;
//! - a ry record, tuple or tag stores its interned layout id, its slot count, a mask of the
//!   slots that hold raw numbers, and then its eight-byte slots.
//!
//! A ry `I64` is a vector of its own type ([`SexpType::I64`]) with `REALSXP`'s layout: eight bytes
//! per item, inline after the length and capacity. A single `I64` is a length-one vector, and a
//! `List<I64>` is the same object at any length with the Array flag set.
//!
//! The accessors are `unsafe` because a handle is only valid while its object is reachable from a
//! root. Holding one across an allocation without rooting it is a bug, and the GC stress tests
//! exist to catch it.

use {
    crate::env::Frame,
    std::{
        cell::{Cell, UnsafeCell},
        ffi::c_void,
        fmt,
        ops::ControlFlow,
        ptr::NonNull,
        sync::OnceLock,
    },
};

/// Reads and writes elements of ALTREP string and list vectors. Only the C API host knows the
/// classes' methods, so it installs these; the heap and the interpreter then treat every vector
/// alike.
#[derive(Clone, Copy)]
pub struct AltrepElements {
    pub read: unsafe fn(Sexp, usize) -> Sexp,
    pub write: unsafe fn(Sexp, usize, Sexp),
}

static ALTREP_ELEMENTS: OnceLock<AltrepElements> = OnceLock::new();

/// Installs the accessors behind [`Sexp::element`] and `Heap::set_element` for ALTREP
/// instances. Later calls keep the first.
pub fn install_altrep_elements(elements: AltrepElements) {
    ALTREP_ELEMENTS.get_or_init(|| elements);
}

/// The installed ALTREP accessors, for an object that has the ALTREP flag.
pub(crate) fn altrep_elements() -> Option<&'static AltrepElements> {
    ALTREP_ELEMENTS.get()
}

/// R's type codes, numbered exactly as GNU R numbers them because native code switches on them.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum SexpType {
    Nil = 0,
    Symbol = 1,
    Pairlist = 2,
    Closure = 3,
    Environment = 4,
    Promise = 5,
    Language = 6,
    Special = 7,
    Builtin = 8,
    Char = 9,
    Logical = 10,
    Integer = 13,
    Real = 14,
    Complex = 15,
    String = 16,
    Dots = 17,
    Any = 18,
    List = 19,
    Expression = 20,
    Bytecode = 21,
    ExternalPtr = 22,
    WeakRef = 23,
    Raw = 24,
    Object = 25,
    /// An environment binding cell. It is internal to ry and never reaches native code, so it
    /// takes a code GNU R leaves unused.
    Binding = 26,
    /// A ry record, tuple or tag. GNU R leaves the code unused; the layout says which of the
    /// three a value is (see [`crate::records`]).
    Record = 27,
    /// A ry `I64`: a dense vector of 64-bit signed integers with `REALSXP`'s layout. GNU R leaves
    /// the code unused, so C code and R builtins that switch on the type refuse it instead of
    /// reading its bits as doubles.
    I64 = 28,
    /// A free heap slot. Seeing it through a handle means the handle outlived its object.
    Free = 31,
}

impl SexpType {
    pub fn from_code(code: u32) -> Option<SexpType> {
        Some(match code {
            0 => SexpType::Nil,
            1 => SexpType::Symbol,
            2 => SexpType::Pairlist,
            3 => SexpType::Closure,
            4 => SexpType::Environment,
            5 => SexpType::Promise,
            6 => SexpType::Language,
            7 => SexpType::Special,
            8 => SexpType::Builtin,
            9 => SexpType::Char,
            10 => SexpType::Logical,
            13 => SexpType::Integer,
            14 => SexpType::Real,
            15 => SexpType::Complex,
            16 => SexpType::String,
            17 => SexpType::Dots,
            18 => SexpType::Any,
            19 => SexpType::List,
            20 => SexpType::Expression,
            21 => SexpType::Bytecode,
            22 => SexpType::ExternalPtr,
            23 => SexpType::WeakRef,
            24 => SexpType::Raw,
            25 => SexpType::Object,
            27 => SexpType::Record,
            28 => SexpType::I64,
            _ => return None,
        })
    }

    pub fn code(self) -> u32 {
        self as u32
    }

    /// The name `typeof()` reports, which is also what `Rf_type2char` returns.
    pub fn name(self) -> &'static str {
        match self {
            SexpType::Nil => "NULL",
            SexpType::Symbol => "symbol",
            SexpType::Pairlist => "pairlist",
            SexpType::Closure => "closure",
            SexpType::Environment => "environment",
            SexpType::Promise => "promise",
            SexpType::Language => "language",
            SexpType::Special => "special",
            SexpType::Builtin => "builtin",
            SexpType::Char => "char",
            SexpType::Logical => "logical",
            SexpType::Integer => "integer",
            SexpType::Real => "double",
            SexpType::Complex => "complex",
            SexpType::String => "character",
            SexpType::Dots => "...",
            SexpType::Any => "any",
            SexpType::List => "list",
            SexpType::Expression => "expression",
            SexpType::Bytecode => "bytecode",
            SexpType::ExternalPtr => "externalptr",
            SexpType::WeakRef => "weakref",
            SexpType::Raw => "raw",
            SexpType::Object => "S4",
            SexpType::Binding => "binding",
            SexpType::Record => "record",
            SexpType::I64 => "I64",
            SexpType::Free => "FREESXP",
        }
    }

    /// The name of the `SEXPTYPE` constant, which some R error messages print.
    pub fn constant_name(self) -> &'static str {
        match self {
            SexpType::Nil => "NILSXP",
            SexpType::Symbol => "SYMSXP",
            SexpType::Pairlist => "LISTSXP",
            SexpType::Closure => "CLOSXP",
            SexpType::Environment => "ENVSXP",
            SexpType::Promise => "PROMSXP",
            SexpType::Language => "LANGSXP",
            SexpType::Special => "SPECIALSXP",
            SexpType::Builtin => "BUILTINSXP",
            SexpType::Char => "CHARSXP",
            SexpType::Logical => "LGLSXP",
            SexpType::Integer => "INTSXP",
            SexpType::Real => "REALSXP",
            SexpType::Complex => "CPLXSXP",
            SexpType::String => "STRSXP",
            SexpType::Dots => "DOTSXP",
            SexpType::Any => "ANYSXP",
            SexpType::List => "VECSXP",
            SexpType::Expression => "EXPRSXP",
            SexpType::Bytecode => "BCODESXP",
            SexpType::ExternalPtr => "EXTPTRSXP",
            SexpType::WeakRef => "WEAKREFSXP",
            SexpType::Raw => "RAWSXP",
            SexpType::Object => "OBJSXP",
            SexpType::Binding => "BINDINGSXP",
            SexpType::Record => "RECORDSXP",
            SexpType::I64 => "I64SXP",
            SexpType::Free => "FREESXP",
        }
    }

    /// The types whose elements are stored inline after the header.
    pub fn is_vector(self) -> bool {
        self.element_size().is_some()
    }

    pub fn is_atomic(self) -> bool {
        matches!(
            self,
            SexpType::Logical
                | SexpType::Integer
                | SexpType::Real
                | SexpType::Complex
                | SexpType::String
                | SexpType::Raw
        )
    }

    /// Bytes per element, for the vector types only.
    #[inline]
    pub fn element_size(self) -> Option<usize> {
        match KIND_TRAITS[self as usize] & ELEMENT_BYTES {
            0 => None,
            bytes => Some(bytes as usize),
        }
    }

    /// Whether marking an object of this type, when it has no attributes and is not ALTREP,
    /// reaches nothing else: a CHARSXP or an atomic vector other than a character vector.
    #[inline]
    pub fn holds_no_references(self) -> bool {
        KIND_TRAITS[self as usize] & LEAF != 0
    }

    /// The shape of the payload after the header. An ALTREP instance reports a vector type but
    /// has the triple shape, so callers that walk objects check `is_altrep` first.
    #[inline]
    pub fn shape(self) -> Shape {
        SHAPES[self as usize]
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Shape {
    Vector,
    Triple,
    Environment,
    ExternalPtr,
    WeakRef,
    Primitive,
    Record,
}

/// Per-type facts the collector reads for every object it marks, packed so that one load of a
/// constant table answers them instead of a chain of comparisons: the element size in the low
/// bits ([`ELEMENT_BYTES`], zero for a non-vector) and the [`LEAF`] bit.
const KIND_TRAITS: [u8; 32] = {
    let mut traits = [0u8; 32];
    traits[SexpType::Char as usize] = 1 | LEAF;
    traits[SexpType::Raw as usize] = 1 | LEAF;
    traits[SexpType::Logical as usize] = 4 | LEAF;
    traits[SexpType::Integer as usize] = 4 | LEAF;
    traits[SexpType::Real as usize] = 8 | LEAF;
    traits[SexpType::I64 as usize] = 8 | LEAF;
    traits[SexpType::Complex as usize] = 16 | LEAF;
    traits[SexpType::String as usize] = size_of::<Sexp>() as u8;
    traits[SexpType::List as usize] = size_of::<Sexp>() as u8;
    traits[SexpType::Expression as usize] = size_of::<Sexp>() as u8;
    traits
};
const ELEMENT_BYTES: u8 = 0x1f;
const LEAF: u8 = 0x80;

const SHAPES: [Shape; 32] = {
    let mut shapes = [Shape::Triple; 32];
    let mut code = 0;
    while code < 32 {
        if KIND_TRAITS[code] & ELEMENT_BYTES != 0 {
            shapes[code] = Shape::Vector;
        }
        code += 1;
    }
    shapes[SexpType::Environment as usize] = Shape::Environment;
    shapes[SexpType::ExternalPtr as usize] = Shape::ExternalPtr;
    shapes[SexpType::WeakRef as usize] = Shape::WeakRef;
    shapes[SexpType::Builtin as usize] = Shape::Primitive;
    shapes[SexpType::Special as usize] = Shape::Primitive;
    shapes[SexpType::Record as usize] = Shape::Record;
    shapes
};

/// The header every object starts with. Sixteen bytes on a 64-bit target.
#[repr(C)]
pub struct Header {
    pub(crate) kind: Cell<u8>,
    gc: Cell<u8>,
    flags: Cell<u8>,
    size_class: Cell<u8>,
    gp: Cell<u16>,
    refcount: Cell<u16>,
    attrib: Cell<Sexp>,
}

/// A handle to a heap object: the pointer native code sees as a `SEXP`.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Sexp(NonNull<Header>);

impl fmt::Debug for Sexp {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "Sexp({:p})", self.0)
    }
}

/// R's complex number layout, which is part of the C API.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct Rcomplex {
    pub r: f64,
    pub i: f64,
}

pub const NA_INTEGER: i32 = i32::MIN;
pub const NA_LOGICAL: i32 = i32::MIN;
/// `NA_real_` is a NaN whose low word is 1954, the year Ross Ihaka was born.
pub const NA_REAL_BITS: u64 = 0x7FF0_0000_0000_07A2;
pub const NA_REAL: f64 = f64::from_bits(NA_REAL_BITS);

/// `R_IsNA`: the NaN that R reads as a missing value, as opposed to a computed NaN.
pub fn is_na_real(value: f64) -> bool {
    value.is_nan() && (value.to_bits() & 0xFFFF_FFFF) == 1954
}

/// The general-purpose bits, which GNU R calls `LEVELS`. Their positions are not API, but
/// packages test them through `LEVELS()` (data.table's `IS_UTF8` is `LEVELS(x) & 8`), so they
/// keep GNU R's positions.
pub mod gp {
    pub const BYTES: u16 = 1 << 1;
    pub const LATIN1: u16 = 1 << 2;
    pub const UTF8: u16 = 1 << 3;
    pub const S4_OBJECT: u16 = 1 << 4;
    pub const CACHED: u16 = 1 << 5;
    /// GNU R's `GROWABLE_MASK` on a vector, the same bit as `CACHED` on a string. ry keeps
    /// growability in the heap's resizable flag, and `LEVELS` reports it through this bit.
    pub const GROWABLE: u16 = 1 << 5;
    pub const ASCII: u16 = 1 << 6;
    /// The encoding bits that distinguish two interned strings with the same bytes.
    pub const ENCODING: u16 = BYTES | LATIN1 | UTF8;
    /// A binding cell for a formal bound to its default, which `missing()` reads.
    pub const BINDING_MISSING: u16 = 1 << 0;
    /// A binding cell for an S4 method's formal whose argument was missing from the generic's
    /// call (GNU R's `MISSING == 1`). Unlike a plain default it stays missing when the method
    /// passes it on, so `missing()` in a callee sees it.
    pub const BINDING_ABSENT: u16 = 1 << 1;
    pub const BINDING_LOCKED: u16 = 1 << 14;
    pub const ACTIVE_BINDING: u16 = 1 << 15;
    pub const FRAME_LOCKED: u16 = 1 << 14;
    /// An environment that is a closure call's frame. Bindings appear in such frames all the
    /// time, so they do not move the heap's binding epoch, and cached lookups never resolve
    /// through one.
    pub const FUNCTION_FRAME: u16 = 1 << 8;
    /// An environment that a closure or another environment names as its environment or enclosure,
    /// or that a cached lookup started from, so a cached lookup may have walked through it.
    /// Replacing the enclosure of one without the bit, as `parent.env(e) <- p` right after `e <-
    /// new.env()` does, cannot change what a cached lookup found (`Heap::set_enclosure`).
    pub const ENCLOSING: u16 = 1 << 0;
    /// An environment a compiled closure body is running on. The body keeps values in registers
    /// that do not count as references, which code running on the environment from elsewhere
    /// must respect before it updates a value in place.
    pub const COMPILED_FRAME: u16 = 1 << 9;
    /// The environment that stands for a live slot frame while every variable of the frame
    /// sits in its slot: it has no bindings, and forcing a promise over it runs on the slots
    /// instead. Reading a binding moves that one variable into a cell
    /// (`Heap::set_pending_resolver`) and makes the environment a [`PARTIAL_FRAME`].
    pub const PENDING_FRAME: u16 = 1 << 7;
    /// A live slot frame's environment that binds some of the frame's variables in cells while
    /// the rest still sit in slots. The frame's own code reads every variable by name from
    /// then on, and a name the environment has no cell for is moved out of its slot on first
    /// use. The frame clears the bit when it returns.
    pub const PARTIAL_FRAME: u16 = 1 << 6;
    /// Either state of an environment whose bindings a live slot frame still partly holds.
    pub const SLOT_FRAME: u16 = PENDING_FRAME | PARTIAL_FRAME;
    /// A binding cell, or a symbol, that a compiled function lookup depends on. Rebinding the
    /// cell, or binding the symbol in a function frame, moves the heap's binding epoch and the
    /// symbol's lookup stamp, so compiled code revalidates a lookup only when both moved.
    pub const WATCHED: u16 = 1 << 10;
    /// A symbol that the frame of some attached environment (one without [`DETACHED`]) binds or
    /// once bound, other than a base frame, or that the environment of a live slot frame keeps
    /// or once kept in a slot. Only frame code sets it ([`crate::env`]'s inserts, a detached
    /// frame as it is attached, and an environment as it starts to stand for a slot frame), and
    /// nothing clears it, so a symbol without it
    /// resolves from any attached environment to its base binding, which is what lets a compiled
    /// guard for a base function check one bit and the base value instead of walking the chain.
    pub const BOUND_ELSEWHERE: u16 = 1 << 11;
    /// A symbol that names a method's dispatch variable (`.Generic`, `.Class` and the rest),
    /// which the environment of a method's live slot frame binds when a lookup first asks for
    /// it ([`crate::Heap::expect_dispatch_variables`]).
    pub const DISPATCH_VARIABLE: u16 = 1 << 12;
    /// An environment whose chain of enclosures may reach the empty environment without passing
    /// a base frame, so a lookup from it need not end at a base binding. The empty environment
    /// carries it, and a new environment inherits it from its enclosure (see
    /// [`crate::Heap::set_enclosure`] for a replaced one).
    pub const DETACHED: u16 = 1 << 11;
    /// A base closure whose whole call runs natively when its arguments are already values
    /// (`interp::base_fast_paths::native_entry`). The bit only filters: the interpreter's
    /// registry, keyed by the closure's identity, decides.
    pub const NATIVE_ENTRY: u16 = 1 << 11;
    /// A function definition's formals pairlist (or its body, when it has no formals) for which
    /// the interpreter registered inline-annotation checks.
    pub const TYPED_DEFINITION: u16 = 1 << 12;
    /// A promise whose value an inline parameter annotation checks when it is forced.
    pub const CHECKED_PROMISE: u16 = 1 << 12;
    /// A promise that is an argument reference: it names a variable's slot in a live slot
    /// frame instead of an environment, and its attribute holds the frame's position, the slot
    /// and the frame's header register (`interp::eval::argument_reference`).
    pub const ARGUMENT_REFERENCE: u16 = 1 << 13;
    /// Byte code that binds base functions when it compiles, as GNU R's compiled code does,
    /// instead of guarding each name (`interp::bytecode`'s `Compiler::bound_base`).
    pub const BINDING_CODE: u16 = 1 << 0;
    /// A closure `debug()` flagged, GNU R's `RDEBUG`: every call stops at its first statement
    /// while a debugger is attached.
    pub const CLOSURE_DEBUG: u16 = 1 << 15;
    /// A closure `debugonce()` flagged, GNU R's `RSTEP`: its next call stops, and the flag clears.
    pub const CLOSURE_STEP: u16 = 1 << 14;
    /// A closure `trace()` flagged, GNU R's `RTRACE`.
    pub const CLOSURE_TRACE: u16 = 1 << 13;
    /// A closure whose body compiles at its next call, GNU R's `MAYBEJIT`: a function of the
    /// global environment with a small body, or any other function with a large one, waits one
    /// call (`R_CheckJIT`).
    pub const CLOSURE_MAYBE_JIT: u16 = 1 << 6;
    /// A closure GNU R's JIT never compiles, its `NOJIT`: a small body of a function that is not
    /// the global environment's.
    pub const CLOSURE_NO_JIT: u16 = 1 << 5;
    /// Every bit a closure can carry. Each means something different, so no two may share a
    /// position.
    pub const CLOSURE_BITS: [u16; 7] = [
        S4_OBJECT,
        CLOSURE_NO_JIT,
        CLOSURE_MAYBE_JIT,
        NATIVE_ENTRY,
        CLOSURE_TRACE,
        CLOSURE_STEP,
        CLOSURE_DEBUG,
    ];
}

pub(crate) mod gc_bits {
    /// The mark of a large object, which lives outside the small-object space and its mark
    /// bitmaps. Marks are sticky between collections, so a marked object outside a collection
    /// belongs to the old generation.
    pub const MARK: u8 = 1 << 0;
    /// In the remembered set: an old object that may point at young objects, or a tenured one
    /// that may point at objects of the younger old generation.
    pub const REMEMBERED: u8 = 1 << 1;
    /// Survived a collection: the object's mark, which is sticky, was set at least once. Outside
    /// a collection this agrees with the mark, which lives in a side bitmap for small objects;
    /// the copy in the header is what lets the write barrier decide from the parent's header
    /// alone, which a store has in cache, instead of locating its slot in the bitmaps. It is
    /// never cleared, because a freed slot's next object starts with fresh header bits.
    pub const OLD: u8 = 1 << 2;
    /// A writable pointer to its elements was handed out (`STRING_PTR`, `DATAPTR` on a list),
    /// so stores into it bypass the write barrier and it is scanned at every minor collection.
    pub const ESCAPED: u8 = 1 << 3;
    /// In the heap's zero-count table, so a count that drops to zero again adds no second entry.
    pub const ZERO_LISTED: u8 = 1 << 4;
    /// Held by a root while the zero-count table is reconciled; cleared before the reconcile
    /// returns.
    pub const HELD: u8 = 1 << 5;
    /// Released by a reconcile: a dead list or pairlist whose fields were given up and cleared,
    /// left for the collector to sweep.
    pub const RELEASED: u8 = 1 << 6;
    /// In the oldest generation: survived an intermediate or a major collection. Only a major
    /// collection frees such an object, and one that is neither remembered nor escaped points
    /// only to tenured objects, which is what lets an intermediate collection skip tracing it.
    /// Like `OLD`, it is never cleared while the object lives.
    pub const TENURED: u8 = 1 << 7;
}

pub(crate) mod flag_bits {
    pub const OBJECT: u8 = 1 << 0;
    pub const ALTREP: u8 = 1 << 1;
    /// The object was preallocated by the heap (`R_NilValue`, `NA_STRING`, the environments).
    /// Allocated by `R_allocResizableVector`, so its length may change within its capacity.
    pub const RESIZABLE: u8 = 1 << 2;
    /// The object's fields do not count as references (GNU R's `DISABLE_REFCNT`), as for the
    /// `*tmp*` value of a complex assignment, which must not make the target look shared.
    pub const UNTRACKED: u8 = 1 << 3;
    /// A ry Array: an attribute-free, NA-free vector built by `[...]` or `List.from_r`. The bit
    /// lives here, not in the general-purpose bits, so C code reading `LEVELS` never sees it.
    pub const ARRAY: u8 = 1 << 4;
    /// A list of `(key, value)` pairs that keeps neither alive: a collection that finds either
    /// dead sets both slots of its pair to `NULL`.
    pub const WEAK_PAIRS: u8 = 1 << 5;
    /// An interned `CHARSXP` whose bytes are valid UTF-8, checked once when it was interned.
    /// Interned bytes never change, and C code cannot reach this byte, so unlike the `ASCII`
    /// general-purpose bit it is a fact rather than a hint.
    pub const VALID_UTF8: u8 = 1 << 6;
    /// A list whose every element is inert (`crate::heap::inert_element`): giving up its
    /// references can free nothing and release no frame, so a dead list with the bit skips its
    /// elements, as GNU R's sweep skips every dead object's. A set bit leaves those counts
    /// overcounted, which is safe, since counts only overcount; a clear bit only costs a walk.
    pub const INERT_ELEMENTS: u8 = 1 << 6;
    /// Held by `R_PreserveObject` (the heap's precious set), so a frame release can tell from
    /// the header it already holds that the frame must stay.
    pub const PRECIOUS: u8 = 1 << 7;
}

/// The reference count saturates here, and a saturated count is sticky, as in GNU R.
pub const REFCOUNT_MAX: u16 = u16::MAX;

/// The count a package's ALTREP instance starts from ([`Sexp::mark_always_shared`]): far
/// above 1, so every write treats the instance as shared and copies it, yet below
/// [`REFCOUNT_MAX`], so the references above it are still counted.
pub const ALWAYS_SHARED: u16 = REFCOUNT_MAX - 256;

#[repr(C)]
pub(crate) struct VectorObject {
    pub header: Header,
    pub length: Cell<isize>,
    pub capacity: Cell<isize>,
}

#[repr(C)]
pub(crate) struct TripleObject {
    pub header: Header,
    pub first: Cell<Sexp>,
    pub second: Cell<Sexp>,
    pub third: Cell<Sexp>,
}

/// A symbol is a triple (print name, base binding, internal) followed by the state of its lookup
/// caches, which no collection traces: every reader checks the stamp first, and a cell whose
/// stamp is current is still bound in an environment on the search path.
#[repr(C)]
pub(crate) struct SymbolObject {
    pub triple: TripleObject,
    /// The symbol's share of its lookup stamp. It is 32 bits so that it and `method_row` share
    /// one word and a symbol fits a 64-byte slot; a wrap adds 2^32 to the heap's share instead,
    /// so every symbol's stamp only grows ([`crate::Heap::lookup_stamp`]).
    pub epoch: Cell<u32>,
    /// One plus the symbol's row in the interpreter's table of S3 method resolutions, or 0 for
    /// none. The table lives outside the heap, so a loaded image starts without rows.
    pub method_row: Cell<u32>,
    pub global_cell: Cell<Option<Sexp>>,
    pub global_stamp: Cell<u64>,
}

const _: () = assert!(size_of::<SymbolObject>() == 64);

#[repr(C)]
pub(crate) struct EnvironmentObject {
    pub header: Header,
    /// The frame lives inside the object, so a closure call's environment costs one heap
    /// allocation and no malloc while its bindings fit the frame's inline cells.
    pub frame: UnsafeCell<Frame>,
    pub enclosure: Cell<Sexp>,
}

// Every closure call allocates an environment, so growing the frame past this size class would
// cost each call a larger slot to zero.
const _: () = assert!(size_of::<EnvironmentObject>() <= 192);

#[repr(C)]
pub(crate) struct ExternalPtrObject {
    pub header: Header,
    pub address: Cell<*mut c_void>,
    pub tag: Cell<Sexp>,
    pub protected: Cell<Sexp>,
}

#[repr(C)]
pub(crate) struct WeakRefObject {
    pub header: Header,
    pub key: Cell<Sexp>,
    pub value: Cell<Sexp>,
    pub finalizer: Cell<Sexp>,
    /// A C finalizer, stored as an address so the heap stays free of C function types.
    pub c_finalizer: Cell<usize>,
    pub finalize_on_exit: Cell<bool>,
}

#[repr(C)]
pub(crate) struct PrimitiveObject {
    pub header: Header,
    pub index: Cell<u32>,
}

#[repr(C)]
pub(crate) struct RecordObject {
    pub header: Header,
    pub layout: Cell<u32>,
    /// The layout's slot count, kept in the object so the collector and the sweeper size and
    /// trace it without consulting the layout table. It fills what would otherwise be padding.
    pub slot_count: Cell<u32>,
    pub unboxed: Cell<u64>,
}

/// One slot of a record, tuple or tag, as stored.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Slot {
    Handle(Sexp),
    Real(f64),
    Integer(i32),
    Logical(i32),
}

/// Slots past this index are always handles, because the unboxed mask has one bit per slot.
pub const UNBOXED_SLOTS: usize = 64;

/// A raw slot is eight bytes. A double is stored as its bits, and an integer or logical as its
/// 32 bits under one of these quiet-NaN prefixes, so the one-bit mask is enough to tell a raw
/// slot from a handle. A double whose upper word happens to equal a prefix is stored boxed
/// instead, which keeps every NaN payload (`NA_real_` among them) exact.
pub const INTEGER_PREFIX: u32 = 0xFFF9_A11E;
pub const LOGICAL_PREFIX: u32 = 0xFFF9_A11F;

impl Slot {
    fn encode(self) -> u64 {
        match self {
            Slot::Handle(handle) => handle.as_ptr() as u64,
            Slot::Real(value) => value.to_bits(),
            Slot::Integer(value) => (u64::from(INTEGER_PREFIX) << 32) | u64::from(value as u32),
            Slot::Logical(value) => (u64::from(LOGICAL_PREFIX) << 32) | u64::from(value as u32),
        }
    }

    fn decode_raw(bits: u64) -> Slot {
        let low = bits as u32 as i32;
        match (bits >> 32) as u32 {
            INTEGER_PREFIX => Slot::Integer(low),
            LOGICAL_PREFIX => Slot::Logical(low),
            _ => Slot::Real(f64::from_bits(bits)),
        }
    }
}

/// How `value` is stored in slot `index`: raw when it is a length-one double, integer or logical
/// without attributes, and a handle otherwise. A resizable vector stays a handle, because it is
/// kept to grow in place, and so does a one-item ry list, whose list flag a raw slot would drop.
pub unsafe fn slot_for(value: Sexp, index: usize) -> Slot {
    unsafe {
        if index >= UNBOXED_SLOTS
            || value.is_altrep()
            || value.attrib().kind() != SexpType::Nil
            || !matches!(
                value.kind(),
                SexpType::Real | SexpType::Integer | SexpType::Logical
            )
            || value.length() != 1
            || value.flags() & flag_bits::RESIZABLE != 0
            || value.is_array()
        {
            return Slot::Handle(value);
        }
        match value.kind() {
            SexpType::Real => {
                let number = *(value.data() as *const f64);
                let upper = (number.to_bits() >> 32) as u32;
                if upper == INTEGER_PREFIX || upper == LOGICAL_PREFIX {
                    Slot::Handle(value)
                } else {
                    Slot::Real(number)
                }
            }
            SexpType::Integer => Slot::Integer(*(value.data() as *const i32)),
            _ => Slot::Logical(*(value.data() as *const i32)),
        }
    }
}

/// The bit of a record's layout word that marks the record lazy: it stands for a value of the
/// typed core and its slots are not filled yet. Slot 0 holds that value's address, and every
/// slot is marked raw, so the collector traces nothing in it. Compiled field reads compare the
/// whole layout word with the layout they expect, so a lazy record fails them and takes the
/// interpreter's path, which fills it first ([`crate::Heap::settle_record`]).
pub const LAZY_RECORD: u32 = 1 << 31;

/// Where a record's slots start.
pub const RECORD_DATA_OFFSET: usize = size_of::<RecordObject>();
/// Where a record's layout id and its unboxed-slot mask are, for compiled field reads.
pub const RECORD_LAYOUT_OFFSET: usize = std::mem::offset_of!(RecordObject, layout);
pub const RECORD_UNBOXED_OFFSET: usize = std::mem::offset_of!(RecordObject, unboxed);

/// Where a vector's elements start. Sixteen-byte aligned, so every element type is aligned.
pub const VECTOR_DATA_OFFSET: usize = size_of::<VectorObject>();

/// Header offsets tier 1's inline variable loads read directly (`crates/jit/src/codegen.rs`).
pub mod header_layout {
    use super::Header;
    pub const KIND: usize = std::mem::offset_of!(Header, kind);
    pub const GP: usize = std::mem::offset_of!(Header, gp);
    pub const FIRST: usize = 16;
    pub const SECOND: usize = 24;
}

/// Where an environment's frame starts in the object (`env::layout` has the frame's own fields).
pub const ENVIRONMENT_FRAME_OFFSET: usize = std::mem::offset_of!(EnvironmentObject, frame);
/// Where an environment's enclosure pointer sits in the object.
pub const ENVIRONMENT_ENCLOSURE_OFFSET: usize = std::mem::offset_of!(EnvironmentObject, enclosure);

const _: () = assert!(size_of::<Header>() == 16);
const _: () = assert!(VECTOR_DATA_OFFSET == 32);
// libR's `Rinternals.h` reads these offsets inline, so packages compiled against it depend on them.
const _: () = assert!(std::mem::offset_of!(Header, kind) == 0);
const _: () = assert!(std::mem::offset_of!(Header, flags) == 2);
const _: () = assert!(flag_bits::ALTREP == 2);
const _: () = assert!(std::mem::offset_of!(VectorObject, length) == 16);
const _: () = assert!(std::mem::offset_of!(TripleObject, first) == 16);
const _: () = assert!(std::mem::offset_of!(TripleObject, second) == 24);
const _: () = assert!(std::mem::offset_of!(TripleObject, third) == 32);
const _: () = assert!(RECORD_DATA_OFFSET == 32);

/// The size class of an object too large for the small-object pages, which gets an allocation
/// of its own.
pub(crate) const LARGE_CLASS: u8 = u8::MAX;

/// Whether an object of this kind, flags and size class is inert (`crate::heap::inert_element`):
/// `NULL`, a symbol or a string of either kind, or an atomic vector that is ALTREP or small.
#[inline(always)]
pub(crate) fn is_inert(kind: u8, flags: u8, size_class: u8) -> bool {
    const LEAF_KINDS: u64 = 1 << SexpType::Nil as u8
        | 1 << SexpType::Symbol as u8
        | 1 << SexpType::Char as u8
        | 1 << SexpType::String as u8;
    const ATOMIC_KINDS: u64 = 1 << SexpType::Logical as u8
        | 1 << SexpType::Integer as u8
        | 1 << SexpType::Real as u8
        | 1 << SexpType::Complex as u8
        | 1 << SexpType::Raw as u8;
    let bit = 1u64 << (kind & 63);
    (LEAF_KINDS & bit != 0)
        | ((ATOMIC_KINDS & bit != 0)
            & ((size_class != LARGE_CLASS) | (flags & flag_bits::ALTREP != 0)))
}
pub const LARGEST_SMALL_BYTES: usize = 2048;

/// The elements one card of a large handle vector covers. A large character vector, list or
/// expression vector keeps a card byte per this many elements after its data, and storing a younger
/// child into it while old dirties the child's card, so a minor collection rescans only dirty
/// cards: a list grown to a million elements, remembered on every store, otherwise cost each minor
/// collection time proportional to the whole list.
pub const CARD_ELEMENTS: usize = 128;
/// A card whose elements are no younger than its vector.
pub(crate) const CARD_CLEAN: u8 = 0;
/// A card of a tenured vector that may hold children of the younger old generation but no young
/// ones, as a minor collection leaves the cards it rescanned: only an intermediate collection,
/// which can free those children, needs to read it.
pub(crate) const CARD_UNTENURED: u8 = 1;
/// A card that may hold a young child, which every collection reads.
pub(crate) const CARD_YOUNG: u8 = 2;

pub(crate) fn holds_handles(kind: SexpType) -> bool {
    matches!(
        kind,
        SexpType::String | SexpType::List | SexpType::Expression
    )
}

/// The bytes an object of `kind` with `length` elements occupies, header included. `CHARSXP`
/// keeps a terminating NUL after its bytes, as `R_CHAR` promises, and a large handle vector its
/// card bytes ([`CARD_ELEMENTS`]).
#[inline]
pub fn object_size(kind: SexpType, length: usize) -> Option<usize> {
    match kind.shape() {
        Shape::Vector => {
            let element = kind.element_size()?;
            let elements = if kind == SexpType::Char {
                length.checked_add(1)?
            } else {
                length
            };
            let mut data = elements.checked_mul(element)?;
            if holds_handles(kind) && VECTOR_DATA_OFFSET + data > LARGEST_SMALL_BYTES {
                data = data.checked_add(length.div_ceil(CARD_ELEMENTS))?;
            }
            // A string's bytes need no alignment, so a string of up to seven bytes fits the
            // 40-byte slot class, a sixth smaller than the 48 bytes 16-byte rounding gives it.
            let align = if kind == SexpType::Char { 7 } else { 15 };
            VECTOR_DATA_OFFSET
                .checked_add(data)?
                .checked_add(align)
                .map(|size| size & !align)
        }
        Shape::Triple if kind == SexpType::Symbol => Some(size_of::<SymbolObject>()),
        Shape::Triple => Some(size_of::<TripleObject>()),
        Shape::Environment => Some(size_of::<EnvironmentObject>()),
        Shape::ExternalPtr => Some(size_of::<ExternalPtrObject>()),
        Shape::WeakRef => Some(size_of::<WeakRefObject>()),
        Shape::Primitive => Some(size_of::<PrimitiveObject>()),
        Shape::Record => length.checked_mul(8)?.checked_add(RECORD_DATA_OFFSET),
    }
}

impl Sexp {
    /// # Safety
    /// `pointer` must be null or point at a live heap object.
    pub unsafe fn from_raw(pointer: *mut Header) -> Option<Sexp> {
        NonNull::new(pointer).map(Sexp)
    }

    /// A placeholder for a handle slot that is filled before first use, such as an exported
    /// data symbol before the runtime starts. It must never be dereferenced.
    pub const fn dangling() -> Sexp {
        Sexp(NonNull::dangling())
    }

    pub fn as_ptr(self) -> *mut Header {
        self.0.as_ptr()
    }

    pub(crate) fn from_non_null(pointer: NonNull<Header>) -> Sexp {
        Sexp(pointer)
    }

    pub(crate) unsafe fn header<'a>(self) -> &'a Header {
        unsafe { self.0.as_ref() }
    }

    unsafe fn payload<'a, T>(self) -> &'a T {
        unsafe { &*(self.0.as_ptr() as *const T) }
    }

    pub unsafe fn kind(self) -> SexpType {
        let kind = unsafe { self.header().kind.get() };
        // A live object's kind byte holds a `SexpType` discriminant, and a freed one's holds
        // `POISONED_KIND`. Debug builds poison with a byte that is no discriminant and check
        // for it here; release builds poison with `FREESXP` instead, because the check costs
        // instructions on every call of the hottest accessor in the runtime.
        if cfg!(debug_assertions) && kind > SexpType::Free as u8 {
            freed_object(self);
        }
        unsafe { std::mem::transmute::<u8, SexpType>(kind) }
    }

    /// Whether the collector freed this object and poisoned its memory, which it does in
    /// debug builds and under collection stress or verification. Reading the kind byte of
    /// freed memory is only sound while that memory belongs to the heap, so this is for tests
    /// and diagnostics.
    pub unsafe fn is_poisoned(self) -> bool {
        unsafe { self.header().kind.get() == crate::space::POISONED_KIND }
    }

    /// The number of the collection that freed this poisoned object.
    pub unsafe fn freed_by(self) -> u64 {
        unsafe {
            let stamp = self
                .as_ptr()
                .cast::<u8>()
                .add(crate::space::FREED_BY_OFFSET);
            crate::space::sanitizer::allow(stamp, size_of::<u64>());
            stamp.cast::<u64>().read()
        }
    }

    pub unsafe fn attrib(self) -> Sexp {
        unsafe { self.header().attrib.get() }
    }

    /// Writes the attribute pairlist without the write barrier or reference counts; the heap's
    /// `set_attrib` is the barriered form.
    pub(crate) unsafe fn set_attrib_unbarriered(self, value: Sexp) {
        unsafe { self.header().attrib.set(value) }
    }

    pub unsafe fn gp(self) -> u16 {
        unsafe { self.header().gp.get() }
    }

    pub unsafe fn set_gp(self, value: u16) {
        unsafe { self.header().gp.set(value) }
    }

    pub unsafe fn has_gp(self, bits: u16) -> bool {
        unsafe { self.gp() & bits != 0 }
    }

    pub unsafe fn set_gp_bits(self, bits: u16, on: bool) {
        unsafe {
            let gp = self.gp();
            self.set_gp(if on { gp | bits } else { gp & !bits });
        }
    }

    pub unsafe fn is_object(self) -> bool {
        unsafe { self.header().flags.get() & flag_bits::OBJECT != 0 }
    }

    pub unsafe fn set_object(self, on: bool) {
        unsafe { self.set_flag(flag_bits::OBJECT, on) }
    }

    /// Whether the object's fields count as references to what they hold (see
    /// `flag_bits::UNTRACKED`).
    pub unsafe fn tracks_references(self) -> bool {
        unsafe { self.header().flags.get() & flag_bits::UNTRACKED == 0 }
    }

    /// Whether this is an interned string whose bytes are known to be valid UTF-8
    /// (`flag_bits::VALID_UTF8`).
    pub unsafe fn is_valid_utf8(self) -> bool {
        unsafe { self.header().flags.get() & flag_bits::VALID_UTF8 != 0 }
    }

    /// Whether this list holds only leaves (`flag_bits::INERT_ELEMENTS`).
    pub(crate) unsafe fn has_inert_elements(self) -> bool {
        unsafe { self.header().flags.get() & flag_bits::INERT_ELEMENTS != 0 }
    }

    pub unsafe fn is_array(self) -> bool {
        unsafe { self.header().flags.get() & flag_bits::ARRAY != 0 }
    }

    pub unsafe fn set_array(self, on: bool) {
        unsafe { self.set_flag(flag_bits::ARRAY, on) }
    }

    /// Whether this is a length-one vector of `kind` that is neither ALTREP nor an Array and
    /// has no attributes when `nil` is the heap's `NULL`: the shape an interpreter fast path
    /// reads through [`Sexp::data`] directly. The kind and flag tests are one masked load of
    /// the header's first word.
    #[inline(always)]
    pub unsafe fn is_plain_scalar(self, kind: SexpType, nil: Sexp) -> bool {
        const MASK: u32 = u32::from_ne_bytes([
            0xFF,
            0,
            flag_bits::OBJECT | flag_bits::ALTREP | flag_bits::ARRAY,
            0,
        ]);
        unsafe {
            let word = self.0.as_ptr().cast::<u32>().read();
            word & MASK == u32::from_ne_bytes([kind as u8, 0, 0, 0])
                && self.header().attrib.get() == nil
                && self.payload::<VectorObject>().length.get() == 1
        }
    }

    pub unsafe fn is_altrep(self) -> bool {
        unsafe { self.header().flags.get() & flag_bits::ALTREP != 0 }
    }

    pub(crate) unsafe fn set_flag(self, bit: u8, on: bool) {
        unsafe {
            let flags = &self.header().flags;
            flags.set(if on {
                flags.get() | bit
            } else {
                flags.get() & !bit
            });
        }
    }

    pub(crate) unsafe fn flags(self) -> u8 {
        unsafe { self.header().flags.get() }
    }

    pub(crate) unsafe fn gc_bits(self) -> u8 {
        unsafe { self.header().gc.get() }
    }

    pub(crate) unsafe fn set_gc_bit(self, bit: u8, on: bool) {
        unsafe {
            let gc = &self.header().gc;
            gc.set(if on { gc.get() | bit } else { gc.get() & !bit });
        }
    }

    pub(crate) unsafe fn size_class(self) -> u8 {
        unsafe { self.header().size_class.get() }
    }

    /// The number of references from other objects, which drives copy-on-modify:
    /// `MAYBE_SHARED` is a count above one.
    pub unsafe fn refcount(self) -> u16 {
        unsafe { self.header().refcount.get() }
    }

    pub unsafe fn increment_refcount(self) {
        unsafe {
            let count = &self.header().refcount;
            if count.get() != REFCOUNT_MAX {
                count.set(count.get() + 1);
            }
        }
    }

    /// Counts one more reference, as [`Sexp::increment_refcount`] does, and says whether the
    /// object is inert (`crate::heap::inert_element`), from one read of the header: copying a
    /// list counts every element, and branches here cost more than the copy itself.
    #[inline(always)]
    pub(crate) unsafe fn increment_refcount_inert(self) -> bool {
        unsafe {
            let header = self.header();
            let count = header.refcount.get();
            header
                .refcount
                .set(count + u16::from(count != REFCOUNT_MAX));
            is_inert(
                header.kind.get(),
                header.flags.get(),
                header.size_class.get(),
            )
        }
    }

    /// Drops one reference and says whether that was the last counted one.
    pub(crate) unsafe fn release_reference(self) -> bool {
        unsafe {
            let count = &self.header().refcount;
            match count.get() {
                REFCOUNT_MAX | 0 => false,
                current => {
                    count.set(current - 1);
                    current == 1
                }
            }
        }
    }

    pub unsafe fn decrement_refcount(self) {
        unsafe {
            let count = &self.header().refcount;
            if count.get() != REFCOUNT_MAX && count.get() > 0 {
                count.set(count.get() - 1);
            }
        }
    }

    /// `MARK_NOT_MUTABLE`: saturate the count, so the object is shared from now on.
    pub unsafe fn mark_not_mutable(self) {
        unsafe { self.header().refcount.set(REFCOUNT_MAX) }
    }

    /// Start a new object's count at [`ALWAYS_SHARED`]: every write copies it, as for
    /// [`Sexp::mark_not_mutable`], while [`Sexp::references`] still tells one reference from two.
    pub unsafe fn mark_always_shared(self) {
        unsafe { self.header().refcount.set(ALWAYS_SHARED) }
    }

    /// The references GNU R would count: the count itself, or, for an object marked
    /// [`Sexp::mark_always_shared`], the count above [`ALWAYS_SHARED`]. `None` for a saturated
    /// count.
    pub unsafe fn references(self) -> Option<u16> {
        match unsafe { self.refcount() } {
            REFCOUNT_MAX => None,
            count if count >= ALWAYS_SHARED => Some(count - ALWAYS_SHARED),
            count => Some(count),
        }
    }

    // Vectors. The caller guarantees the object has the vector shape and is not ALTREP.

    pub unsafe fn length(self) -> isize {
        unsafe { self.payload::<VectorObject>().length.get() }
    }

    /// The elements the allocation has room for, which exceeds the length only for a
    /// resizable vector (`R_allocResizableVector`). For a `CHARSXP` the field holds its hash.
    pub unsafe fn capacity(self) -> isize {
        unsafe { self.payload::<VectorObject>().capacity.get() }
    }

    /// A `CHARSXP`'s intern hash, the high half of its capacity field.
    pub unsafe fn char_hash(self) -> u32 {
        unsafe { (self.capacity() as u64 >> 32) as u32 }
    }

    /// A `CHARSXP`'s `TRUELENGTH`, the low half of its capacity field. data.table's string
    /// kernels set and read the truelength of every string they meet, so it lives in the string
    /// itself and costs a load, as in GNU R.
    pub unsafe fn char_truelength(self) -> i32 {
        unsafe { self.capacity() as u64 as u32 as i32 }
    }

    pub unsafe fn set_char_truelength(self, value: i32) {
        unsafe {
            let hash = self.capacity() as u64 & !0xFFFF_FFFF;
            self.set_capacity((hash | u64::from(value as u32)) as isize);
        }
    }

    pub(crate) unsafe fn set_capacity(self, capacity: isize) {
        unsafe { self.payload::<VectorObject>().capacity.set(capacity) }
    }

    /// Shrinks or regrows a vector within its capacity. Elements past the old length must have
    /// been initialized by the caller.
    pub unsafe fn set_length(self, length: isize) {
        unsafe { self.payload::<VectorObject>().length.set(length) }
    }

    /// The first element, as the interior pointer `DATAPTR` returns.
    pub unsafe fn data(self) -> *mut u8 {
        unsafe { (self.0.as_ptr() as *mut u8).add(VECTOR_DATA_OFFSET) }
    }

    pub unsafe fn slice<'a, T>(self) -> &'a [T] {
        unsafe { std::slice::from_raw_parts(self.data() as *const T, self.length() as usize) }
    }

    /// The elements to write. An ALTREP instance has no element storage: its data would land
    /// on its fields and the next slots.
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn slice_mut<'a, T>(self) -> &'a mut [T] {
        debug_assert!(
            !unsafe { self.is_altrep() },
            "an element write into an ALTREP {:?}",
            unsafe { self.kind() }
        );
        unsafe { std::slice::from_raw_parts_mut(self.data() as *mut T, self.length() as usize) }
    }

    /// A `CHARSXP`'s or `RAWSXP`'s bytes, without the terminating NUL.
    pub unsafe fn bytes<'a>(self) -> &'a [u8] {
        unsafe { self.slice::<u8>() }
    }

    /// An element of a `STRSXP`, `VECSXP` or `EXPRSXP`. An ALTREP instance has no element
    /// storage, so its class's `Elt` method answers through the accessor the host installed.
    #[inline]
    pub unsafe fn element(self, index: usize) -> Sexp {
        unsafe {
            if self.is_altrep() {
                return self.altrep_element(index);
            }
            *(self.data() as *const Sexp).add(index)
        }
    }

    // Out of line, so that `element` is small enough to inline into the interpreter's loop.
    #[cold]
    #[inline(never)]
    unsafe fn altrep_element(self, index: usize) -> Sexp {
        unsafe {
            match ALTREP_ELEMENTS.get() {
                Some(elements) => (elements.read)(self, index),
                None => *(self.data() as *const Sexp).add(index),
            }
        }
    }

    /// Whether the vector keeps card bytes after its data ([`CARD_ELEMENTS`]). A list of weak
    /// pairs has them but does not use them, because its elements must not be marked through
    /// a card: the collector clears its dead pairs instead.
    #[inline]
    pub(crate) unsafe fn is_carded(self) -> bool {
        unsafe {
            self.size_class() == LARGE_CLASS
                && holds_handles(self.kind())
                && self.flags() & (flag_bits::ALTREP | flag_bits::WEAK_PAIRS) == 0
        }
    }

    /// The card bytes of a carded vector, one per [`CARD_ELEMENTS`] elements of its capacity.
    #[inline]
    pub(crate) unsafe fn cards(self) -> *mut u8 {
        unsafe {
            self.data()
                .cast::<u8>()
                .add(self.capacity() as usize * size_of::<Sexp>())
        }
    }

    pub(crate) unsafe fn card_count(self) -> usize {
        unsafe { (self.capacity() as usize).div_ceil(CARD_ELEMENTS) }
    }

    pub(crate) unsafe fn clear_cards(self) {
        unsafe { std::ptr::write_bytes(self.cards(), 0, self.card_count()) }
    }

    /// An element of a vector the caller knows is not ALTREP.
    #[inline]
    pub(crate) unsafe fn stored_element(self, index: usize) -> Sexp {
        unsafe { *(self.data() as *const Sexp).add(index) }
    }

    #[inline]
    pub(crate) unsafe fn set_element_unbarriered(self, index: usize, value: Sexp) {
        unsafe { *(self.data() as *mut Sexp).add(index) = value }
    }

    // Triples: pairlists, calls, closures, promises, symbols, binding cells, ALTREP instances.

    pub unsafe fn car(self) -> Sexp {
        unsafe { self.payload::<TripleObject>().first.get() }
    }

    pub unsafe fn cdr(self) -> Sexp {
        unsafe { self.payload::<TripleObject>().second.get() }
    }

    pub unsafe fn tag(self) -> Sexp {
        unsafe { self.payload::<TripleObject>().third.get() }
    }

    pub(crate) unsafe fn set_car_unbarriered(self, value: Sexp) {
        unsafe { self.payload::<TripleObject>().first.set(value) }
    }

    pub(crate) unsafe fn set_cdr_unbarriered(self, value: Sexp) {
        unsafe { self.payload::<TripleObject>().second.set(value) }
    }

    pub(crate) unsafe fn set_tag_unbarriered(self, value: Sexp) {
        unsafe { self.payload::<TripleObject>().third.set(value) }
    }

    pub(crate) unsafe fn frame_ptr(self) -> *mut Frame {
        unsafe { self.payload::<EnvironmentObject>().frame.get() }
    }

    pub(crate) unsafe fn symbol_payload(self) -> &'static SymbolObject {
        unsafe { &*self.0.as_ptr().cast::<SymbolObject>() }
    }

    pub unsafe fn enclosure(self) -> Sexp {
        unsafe { self.payload::<EnvironmentObject>().enclosure.get() }
    }

    pub(crate) unsafe fn set_enclosure_unbarriered(self, value: Sexp) {
        unsafe { self.payload::<EnvironmentObject>().enclosure.set(value) }
    }

    pub unsafe fn external_address(self) -> *mut c_void {
        unsafe { self.payload::<ExternalPtrObject>().address.get() }
    }

    pub unsafe fn set_external_address(self, address: *mut c_void) {
        unsafe { self.payload::<ExternalPtrObject>().address.set(address) }
    }

    pub unsafe fn external_tag(self) -> Sexp {
        unsafe { self.payload::<ExternalPtrObject>().tag.get() }
    }

    pub unsafe fn external_protected(self) -> Sexp {
        unsafe { self.payload::<ExternalPtrObject>().protected.get() }
    }

    pub(crate) unsafe fn set_external_tag_unbarriered(self, value: Sexp) {
        unsafe { self.payload::<ExternalPtrObject>().tag.set(value) }
    }

    pub(crate) unsafe fn set_external_protected_unbarriered(self, value: Sexp) {
        unsafe { self.payload::<ExternalPtrObject>().protected.set(value) }
    }

    pub unsafe fn weak_key(self) -> Sexp {
        unsafe { self.payload::<WeakRefObject>().key.get() }
    }

    pub unsafe fn weak_value(self) -> Sexp {
        unsafe { self.payload::<WeakRefObject>().value.get() }
    }

    pub unsafe fn weak_finalizer(self) -> Sexp {
        unsafe { self.payload::<WeakRefObject>().finalizer.get() }
    }

    pub unsafe fn weak_c_finalizer(self) -> usize {
        unsafe { self.payload::<WeakRefObject>().c_finalizer.get() }
    }

    pub unsafe fn weak_finalize_on_exit(self) -> bool {
        unsafe { self.payload::<WeakRefObject>().finalize_on_exit.get() }
    }

    pub(crate) unsafe fn weak_payload<'a>(self) -> &'a WeakRefObject {
        unsafe { self.payload::<WeakRefObject>() }
    }

    pub unsafe fn primitive_index(self) -> u32 {
        unsafe { self.payload::<PrimitiveObject>().index.get() }
    }

    pub(crate) unsafe fn set_primitive_index(self, index: u32) {
        unsafe { self.payload::<PrimitiveObject>().index.set(index) }
    }

    // Records, tuples and tags. The caller guarantees the object has the record shape.

    pub unsafe fn record_layout(self) -> u32 {
        unsafe { self.payload::<RecordObject>().layout.get() & !LAZY_RECORD }
    }

    /// Whether the record is lazy ([`LAZY_RECORD`]), so its slots must not be read yet.
    pub unsafe fn is_lazy_record(self) -> bool {
        unsafe { self.payload::<RecordObject>().layout.get() & LAZY_RECORD != 0 }
    }

    /// The address of the typed-core value a lazy record stands for.
    pub unsafe fn lazy_record_value(self) -> u64 {
        unsafe { *(self.record_slots() as *const u64) }
    }

    pub unsafe fn record_slot_count(self) -> usize {
        unsafe { self.payload::<RecordObject>().slot_count.get() as usize }
    }

    pub(crate) unsafe fn record_unboxed(self) -> u64 {
        unsafe { self.payload::<RecordObject>().unboxed.get() }
    }

    /// Slot `index`, which must be below the slot count, of a record that is not lazy.
    pub unsafe fn record_slot(self, index: usize) -> Slot {
        unsafe {
            debug_assert!(!self.is_lazy_record(), "a lazy record's slot was read");
            let bits = *(self.record_slots() as *const u64).add(index);
            if index < UNBOXED_SLOTS && self.record_unboxed() & (1 << index) != 0 {
                Slot::decode_raw(bits)
            } else {
                Slot::Handle(Sexp(NonNull::new_unchecked(bits as *mut Header)))
            }
        }
    }

    /// The handle in slot `index`, if the slot holds one.
    pub unsafe fn record_handle(self, index: usize) -> Option<Sexp> {
        match unsafe { self.record_slot(index) } {
            Slot::Handle(handle) => Some(handle),
            _ => None,
        }
    }

    /// The handle in slot `index` as the collector sees it. Unlike [`Sexp::record_handle`] it
    /// takes a lazy record too, whose slots are all raw, so it finds none there.
    pub(crate) unsafe fn record_child(self, index: usize) -> Option<Sexp> {
        unsafe {
            let (bits, raw) = self.record_slot_bits(index);
            (!raw).then(|| Sexp(NonNull::new_unchecked(bits as *mut Header)))
        }
    }

    unsafe fn record_slots(self) -> *mut u8 {
        unsafe { (self.0.as_ptr() as *mut u8).add(RECORD_DATA_OFFSET) }
    }

    pub(crate) unsafe fn set_record_slot_unbarriered(self, index: usize, slot: Slot) {
        unsafe {
            let payload = self.payload::<RecordObject>();
            if index < UNBOXED_SLOTS {
                let bit = 1u64 << index;
                let unboxed = payload.unboxed.get();
                payload.unboxed.set(if matches!(slot, Slot::Handle(_)) {
                    unboxed & !bit
                } else {
                    unboxed | bit
                });
            }
            *(self.record_slots() as *mut u64).add(index) = slot.encode();
        }
    }

    /// Fills a fresh record's header fields and slots. Nothing may read the record before.
    pub(crate) unsafe fn init_record(self, layout: u32, slots: &[Slot]) {
        unsafe {
            let payload = self.payload::<RecordObject>();
            payload.layout.set(layout);
            payload.slot_count.set(slots.len() as u32);
            let mut unboxed = 0u64;
            for (index, slot) in slots.iter().enumerate() {
                if !matches!(slot, Slot::Handle(_)) {
                    unboxed |= 1 << index;
                }
                *(self.record_slots() as *mut u64).add(index) = slot.encode();
            }
            payload.unboxed.set(unboxed);
        }
    }

    /// Makes a fresh, zeroed record lazy: of `layout`, with `slot_count` slots, standing for the
    /// typed-core value at `value`.
    pub(crate) unsafe fn init_lazy_record(self, layout: u32, slot_count: usize, value: u64) {
        unsafe {
            let payload = self.payload::<RecordObject>();
            payload.layout.set(layout | LAZY_RECORD);
            payload.slot_count.set(slot_count as u32);
            payload
                .unboxed
                .set(u64::MAX >> (UNBOXED_SLOTS - slot_count));
            *(self.record_slots() as *mut u64) = value;
        }
    }

    /// Initializes a fresh slot's header. The caller fills the payload before anything reads it.
    pub(crate) unsafe fn init_header(self, kind: SexpType, size_class: u8, gc: u8, nil: Sexp) {
        unsafe {
            let header = self.0.as_ptr();
            std::ptr::write(
                header,
                Header {
                    kind: Cell::new(kind as u8),
                    gc: Cell::new(gc),
                    flags: Cell::new(0),
                    size_class: Cell::new(size_class),
                    gp: Cell::new(0),
                    refcount: Cell::new(0),
                    attrib: Cell::new(nil),
                },
            );
        }
    }

    pub(crate) unsafe fn set_refcount(self, count: u16) {
        unsafe { self.header().refcount.set(count) }
    }

    /// Slot `index` as its stored eight bytes, with whether they are a raw number.
    pub(crate) unsafe fn record_slot_bits(self, index: usize) -> (u64, bool) {
        unsafe {
            let bits = *(self.record_slots() as *const u64).add(index);
            let raw = index < UNBOXED_SLOTS && self.record_unboxed() & (1 << index) != 0;
            (bits, raw)
        }
    }

    /// Visits the address of every handle field inside `self` (excluding `Frame` cells),
    /// including weak-ref fields.
    pub(crate) unsafe fn for_each_handle_field(self, visit: &mut dyn FnMut(*mut Sexp)) {
        unsafe {
            let flow = self.visit_fields(true, &mut |field| {
                visit(field);
                ControlFlow::Continue(())
            });
            debug_assert!(flow.is_continue());
        }
    }

    /// Visits every traced child of `self` (attributes, shape fields, and `Frame` cells; skips
    /// weak-ref fields, which the collector traces separately).
    pub(crate) unsafe fn for_each_child(self, mut visit: impl FnMut(Sexp)) {
        unsafe {
            let flow = self.try_for_each_child(|child| {
                visit(child);
                ControlFlow::Continue(())
            });
            debug_assert!(flow.is_continue());
        }
    }

    /// Visits every traced child of `self` until `visit` returns [`ControlFlow::Break`].
    pub(crate) unsafe fn try_for_each_child(
        self,
        mut visit: impl FnMut(Sexp) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        unsafe {
            self.visit_fields(false, &mut |field| visit(*field))?;
            if !self.is_altrep() && self.kind().shape() == Shape::Environment {
                let frame = self.frame_ptr();
                if !frame.is_null() {
                    for cell in (*frame).cells() {
                        visit(cell)?;
                    }
                }
            }
            ControlFlow::Continue(())
        }
    }

    unsafe fn visit_fields(
        self,
        include_weak: bool,
        visit: &mut dyn FnMut(*mut Sexp) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        unsafe {
            visit(self.header().attrib.as_ptr())?;
            if self.is_altrep() {
                let triple = self.payload::<TripleObject>();
                for field in [&triple.first, &triple.second, &triple.third] {
                    visit(field.as_ptr())?;
                }
                return ControlFlow::Continue(());
            }
            match self.kind().shape() {
                Shape::Vector if holds_handles(self.kind()) => {
                    let data = self.data() as *mut Sexp;
                    for index in 0..self.length() as usize {
                        visit(data.add(index))?;
                    }
                }
                Shape::Triple => {
                    let triple = self.payload::<TripleObject>();
                    for field in [&triple.first, &triple.second, &triple.third] {
                        visit(field.as_ptr())?;
                    }
                }
                Shape::Environment => {
                    visit(self.payload::<EnvironmentObject>().enclosure.as_ptr())?;
                }
                Shape::ExternalPtr => {
                    let pointer = self.payload::<ExternalPtrObject>();
                    visit(pointer.tag.as_ptr())?;
                    visit(pointer.protected.as_ptr())?;
                }
                Shape::WeakRef if include_weak => {
                    let weak = self.payload::<WeakRefObject>();
                    for field in [&weak.key, &weak.value, &weak.finalizer] {
                        visit(field.as_ptr())?;
                    }
                }
                Shape::Record => {
                    let slots = self.record_slots() as *mut Sexp;
                    for index in 0..self.record_slot_count() {
                        if !self.record_slot_bits(index).1 {
                            visit(slots.add(index))?;
                        }
                    }
                }
                Shape::Vector | Shape::WeakRef | Shape::Primitive => {}
            }
            ControlFlow::Continue(())
        }
    }

    /// Clears a symbol's lookup caches, so the next lookup resolves again.
    pub(crate) unsafe fn reset_symbol_caches(self) {
        unsafe {
            let symbol = self.symbol_payload();
            symbol.global_cell.set(None);
            symbol.global_stamp.set(u64::MAX);
            symbol.method_row.set(0);
        }
    }

    pub(crate) unsafe fn set_altrep_flag(self) {
        unsafe { self.set_flag(flag_bits::ALTREP, true) }
    }
}

#[cold]
#[inline(never)]
fn freed_object(object: Sexp) -> ! {
    // SAFETY: `Sexp::kind` read the header already.
    if unsafe { !object.is_poisoned() } {
        panic!(
            "read the kind of {:p}, which is no object: its kind byte is {:#x}",
            object.as_ptr(),
            // SAFETY: as above.
            unsafe { object.header().kind.get() },
        )
    }
    panic!(
        "read the kind of a freed object at {:p}: something used a reference after collection \
         {} freed it",
        object.as_ptr(),
        // SAFETY: the collector poisoned the object, and a poisoned object is longer than
        // the two words read here.
        unsafe { object.freed_by() },
    )
}
