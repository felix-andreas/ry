//! R object model: non-moving [`Sexp`] handles (C `SEXP`) starting with a 16-byte [`Header`]
//! followed by shape-specific payload (vectors, triples, environments, external pointers, weak
//! references, primitives, or ry records). Every accessor is `unsafe` because a handle is valid
//! only while its object is reachable from a root.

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

#[derive(Clone, Copy)]
pub struct AltrepElements {
    pub read: unsafe fn(Sexp, usize) -> Sexp,
    pub write: unsafe fn(Sexp, usize, Sexp),
}

static ALTREP_ELEMENTS: OnceLock<AltrepElements> = OnceLock::new();

pub fn install_altrep_elements(elements: AltrepElements) {
    ALTREP_ELEMENTS.get_or_init(|| elements);
}

pub(crate) fn altrep_elements() -> Option<&'static AltrepElements> {
    ALTREP_ELEMENTS.get()
}

macro_rules! define_sexp_types {
    ($(
        $variant:ident = $code:literal => ($name:literal, $constant:literal $(, $internal:ident)?)
    ),* $(,)?) => {
        /// R's `SEXPTYPE` codes, numbered to match GNU R's C ABI.
        #[repr(u8)]
        #[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
        pub enum SexpType {
            $($variant = $code,)*
        }

        impl SexpType {
            pub fn from_code(code: u32) -> Option<SexpType> {
                match code {
                    $(
                        $code => define_sexp_types!(@from_code $variant $(, $internal)?),
                    )*
                    _ => None,
                }
            }

            pub fn code(self) -> u32 {
                self as u32
            }

            pub fn name(self) -> &'static str {
                match self {
                    $(SexpType::$variant => $name,)*
                }
            }

            pub fn constant_name(self) -> &'static str {
                match self {
                    $(SexpType::$variant => $constant,)*
                }
            }
        }
    };
    (@from_code $variant:ident, internal) => {
        None
    };
    (@from_code $variant:ident) => {
        Some(SexpType::$variant)
    };
}

define_sexp_types! {
    Nil = 0 => ("NULL", "NILSXP"),
    Symbol = 1 => ("symbol", "SYMSXP"),
    Pairlist = 2 => ("pairlist", "LISTSXP"),
    Closure = 3 => ("closure", "CLOSXP"),
    Environment = 4 => ("environment", "ENVSXP"),
    Promise = 5 => ("promise", "PROMSXP"),
    Language = 6 => ("language", "LANGSXP"),
    Special = 7 => ("special", "SPECIALSXP"),
    Builtin = 8 => ("builtin", "BUILTINSXP"),
    Char = 9 => ("char", "CHARSXP"),
    Logical = 10 => ("logical", "LGLSXP"),
    Integer = 13 => ("integer", "INTSXP"),
    Real = 14 => ("double", "REALSXP"),
    Complex = 15 => ("complex", "CPLXSXP"),
    String = 16 => ("character", "STRSXP"),
    Dots = 17 => ("...", "DOTSXP"),
    Any = 18 => ("any", "ANYSXP"),
    List = 19 => ("list", "VECSXP"),
    Expression = 20 => ("expression", "EXPRSXP"),
    Bytecode = 21 => ("bytecode", "BCODESXP"),
    ExternalPtr = 22 => ("externalptr", "EXTPTRSXP"),
    WeakRef = 23 => ("weakref", "WEAKREFSXP"),
    Raw = 24 => ("raw", "RAWSXP"),
    Object = 25 => ("S4", "OBJSXP"),
    Binding = 26 => ("binding", "BINDINGSXP", internal),
    Record = 27 => ("record", "RECORDSXP"),
    I64 = 28 => ("I64", "I64SXP"),
    Free = 31 => ("FREESXP", "FREESXP", internal),
}

impl SexpType {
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

    #[inline]
    pub fn element_size(self) -> Option<usize> {
        match KIND_TRAITS[self as usize] & ELEMENT_BYTES {
            0 => None,
            bytes => Some(bytes as usize),
        }
    }

    #[inline]
    pub fn holds_no_references(self) -> bool {
        KIND_TRAITS[self as usize] & LEAF != 0
    }

    /// ALTREP instances report a vector type but have the triple shape, so callers walking objects
    /// must check `is_altrep` first.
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

const ELEMENT_BYTES: u8 = 0x1f;
const LEAF: u8 = 0x80;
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

#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Sexp(NonNull<Header>);

impl fmt::Debug for Sexp {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "Sexp({:p})", self.0)
    }
}

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct Rcomplex {
    pub r: f64,
    pub i: f64,
}

pub const NA_INTEGER: i32 = i32::MIN;
pub const NA_LOGICAL: i32 = i32::MIN;
/// `NA_real_` NaN payload (low word 1954).
pub const NA_REAL_BITS: u64 = 0x7FF0_0000_0000_07A2;
pub const NA_REAL: f64 = f64::from_bits(NA_REAL_BITS);

pub fn is_na_real(value: f64) -> bool {
    value.is_nan() && (value.to_bits() & 0xFFFF_FFFF) == 1954
}

/// General-purpose bits (`LEVELS`), keeping GNU R's bit positions for packages that test `LEVELS()`.
pub mod gp {
    pub const BYTES: u16 = 1 << 1;
    pub const LATIN1: u16 = 1 << 2;
    pub const UTF8: u16 = 1 << 3;
    pub const S4_OBJECT: u16 = 1 << 4;
    pub const CACHED: u16 = 1 << 5;
    /// GNU R's `GROWABLE_MASK` on a vector (shares bit 5 with `CACHED` on strings).
    pub const GROWABLE: u16 = 1 << 5;
    pub const ASCII: u16 = 1 << 6;
    pub const ENCODING: u16 = BYTES | LATIN1 | UTF8;
    pub const BINDING_MISSING: u16 = 1 << 0;
    /// S4 method formal missing from generic call (GNU R `MISSING == 1`); stays missing when forwarded.
    pub const BINDING_ABSENT: u16 = 1 << 1;
    pub const BINDING_LOCKED: u16 = 1 << 14;
    pub const ACTIVE_BINDING: u16 = 1 << 15;
    pub const FRAME_LOCKED: u16 = 1 << 14;
    /// Closure frame: bindings do not bump the binding epoch and cached lookups skip it.
    pub const FUNCTION_FRAME: u16 = 1 << 8;
    /// Referenced as an enclosure or lookup start; re-parenting an env without it cannot invalidate caches.
    pub const ENCLOSING: u16 = 1 << 0;
    /// Live compiled frame keeps uncounted values in registers; external writers must respect it.
    pub const COMPILED_FRAME: u16 = 1 << 9;
    /// Live slot frame with all variables still in slots (no cells allocated yet).
    pub const PENDING_FRAME: u16 = 1 << 7;
    /// Live slot frame with some variables moved into cells while others stay in slots.
    pub const PARTIAL_FRAME: u16 = 1 << 6;
    pub const SLOT_FRAME: u16 = PENDING_FRAME | PARTIAL_FRAME;
    /// Cell or symbol that compiled code or a proof looked up; rebinding bumps both epoch and symbol stamp.
    pub const WATCHED: u16 = 1 << 10;
    /// Set (never cleared) when bound in any attached non-base frame or slot frame; absence lets
    /// base-function guards skip walking the search path.
    pub const BOUND_ELSEWHERE: u16 = 1 << 11;
    pub const DISPATCH_VARIABLE: u16 = 1 << 12;
    /// Enclosure chain may reach emptyenv without passing base; inherited from enclosure.
    pub const DETACHED: u16 = 1 << 11;
    pub const TYPED_DEFINITION: u16 = 1 << 12;
    pub const CHECKED_PROMISE: u16 = 1 << 12;
    pub const ARGUMENT_REFERENCE: u16 = 1 << 13;
    pub const BINDING_CODE: u16 = 1 << 0;
    pub const CLOSURE_DEBUG: u16 = 1 << 15;
    pub const CLOSURE_STEP: u16 = 1 << 14;
    pub const CLOSURE_TRACE: u16 = 1 << 13;
    pub const CLOSURE_MAYBE_JIT: u16 = 1 << 6;
    pub const CLOSURE_NO_JIT: u16 = 1 << 5;
    /// Every bit a closure can carry; no two may share a position.
    pub const CLOSURE_BITS: [u16; 6] = [
        S4_OBJECT,
        CLOSURE_NO_JIT,
        CLOSURE_MAYBE_JIT,
        CLOSURE_TRACE,
        CLOSURE_STEP,
        CLOSURE_DEBUG,
    ];
}

pub(crate) mod gc_bits {
    pub const MARK: u8 = 1 << 0;
    pub const REMEMBERED: u8 = 1 << 1;
    /// Header mirror of sticky mark so the write barrier avoids bitmap lookup; never cleared while alive.
    pub const OLD: u8 = 1 << 2;
    /// Raw element pointer handed out (`STRING_PTR`/`DATAPTR`), so stores bypass the write barrier.
    pub const ESCAPED: u8 = 1 << 3;
    pub const ZERO_LISTED: u8 = 1 << 4;
    pub const HELD: u8 = 1 << 5;
    pub const RELEASED: u8 = 1 << 6;
    /// Survived intermediate/major GC; unless remembered or escaped, points only to tenured objects.
    pub const TENURED: u8 = 1 << 7;
}

pub(crate) mod flag_bits {
    pub const OBJECT: u8 = 1 << 0;
    pub const ALTREP: u8 = 1 << 1;
    pub const RESIZABLE: u8 = 1 << 2;
    /// GNU R's `DISABLE_REFCNT`: fields do not count as references (e.g. `*tmp*` in complex assignment).
    pub const UNTRACKED: u8 = 1 << 3;
    /// Ry Array (attribute-free, NA-free); lives here rather than `gp` so C `LEVELS()` never sees it.
    pub const ARRAY: u8 = 1 << 4;
    /// Weak `(key, value)` cache list; GC zeroes dead pairs instead of marking through cards.
    pub const WEAK_PAIRS: u8 = 1 << 5;
    /// Valid-UTF-8 fact on interned `CHARSXP` (not reachable from C, unlike `gp::ASCII`); shares bit 6 with `INERT_ELEMENTS`.
    pub const VALID_UTF8: u8 = 1 << 6;
    /// Every list element is inert (`is_inert`), so dead-list release skips walking elements (safe to overcount).
    pub const INERT_ELEMENTS: u8 = 1 << 6;
    /// A primitive that is called with the values of its arguments rather than their expressions;
    /// shares bit 6. The kind of a primitive is the type GNU R reports, which says nothing about
    /// how ry calls it: `log` is a special there because it matches its arguments itself.
    pub const TAKES_VALUES: u8 = 1 << 6;
    /// Held in `R_PreserveObject` so frame release can skip it from the header alone.
    pub const PRECIOUS: u8 = 1 << 7;
}

pub const REFCOUNT_MAX: u16 = u16::MAX;
/// Starting refcount for package ALTREP instances: forces copy-on-modify while counting references above it.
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

/// Lookup caches are untraced: readers validate the stamp first, and a current stamp guarantees
/// the cached cell is still bound on the search path.
#[repr(C)]
pub(crate) struct SymbolObject {
    pub triple: TripleObject,
    /// 32-bit share of lookup stamp (packs with `method_row` to fit 64 bytes); wrap adds 2^32 to
    /// the heap epoch.
    pub epoch: Cell<u32>,
    /// 1-based row in the interpreter's S3 method table (0 for none); cleared in heap images.
    pub method_row: Cell<u32>,
    pub global_cell: Cell<Option<Sexp>>,
    pub global_stamp: Cell<u64>,
}

const _: () = assert!(size_of::<SymbolObject>() == 64);

#[repr(C)]
pub(crate) struct EnvironmentObject {
    pub header: Header,
    pub frame: UnsafeCell<Frame>,
    pub enclosure: Cell<Sexp>,
}

// Every closure call allocates an environment; exceeding 192 bytes pushes calls to a larger class.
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
    pub c_finalizer: Cell<usize>,
    pub finalize_on_exit: Cell<bool>,
    /// Its place in the order of registration, which decides the order finalizers run in.
    pub registration: Cell<u64>,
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
    /// Cached in the object (fills padding) so GC and sweep size and trace without the layout table.
    pub slot_count: Cell<u32>,
    pub unboxed: Cell<u64>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Slot {
    Handle(Sexp),
    Real(f64),
    Integer(i32),
    Logical(i32),
}

pub const UNBOXED_SLOTS: usize = 64;
/// Quiet-NaN upper words tagging unboxed 32-bit integer/logical record slots; doubles matching a
/// prefix stay boxed so NaN payloads (`NA_real_`) stay exact.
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

/// Keeps resizable vectors and Arrays boxed so grow-in-place and the Array flag are preserved.
pub unsafe fn slot_for(value: Sexp, index: usize) -> Slot {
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

/// High bit of `RecordObject::layout`: slot 0 holds a typed-core value address, all slots are
/// marked raw (GC skips), and compiled layout checks fail and settle the record first.
pub const LAZY_RECORD: u32 = 1 << 31;
pub const RECORD_DATA_OFFSET: usize = size_of::<RecordObject>();
pub const RECORD_LAYOUT_OFFSET: usize = std::mem::offset_of!(RecordObject, layout);
pub const RECORD_UNBOXED_OFFSET: usize = std::mem::offset_of!(RecordObject, unboxed);
pub const VECTOR_DATA_OFFSET: usize = size_of::<VectorObject>();

/// Header offsets read inline by tier-1 JIT variable loads (`crates/jit/src/codegen.rs`).
pub mod header_layout {
    use super::Header;
    pub const KIND: usize = std::mem::offset_of!(Header, kind);
    pub const GP: usize = std::mem::offset_of!(Header, gp);
    /// A triple's first field (`CAR`, a promise's value) and second (`CDR`, a binding's value).
    pub const FIRST: usize = 16;
    pub const SECOND: usize = 24;
}

pub const ENVIRONMENT_FRAME_OFFSET: usize = std::mem::offset_of!(EnvironmentObject, frame);
pub const ENVIRONMENT_ENCLOSURE_OFFSET: usize = std::mem::offset_of!(EnvironmentObject, enclosure);

const _: () = assert!(size_of::<Header>() == 16);
const _: () = assert!(VECTOR_DATA_OFFSET == 32);
// ABI offsets read inline by libR's `Rinternals.h`.
const _: () = assert!(std::mem::offset_of!(Header, kind) == 0);
const _: () = assert!(std::mem::offset_of!(Header, flags) == 2);
const _: () = assert!(flag_bits::ALTREP == 2);
const _: () = assert!(std::mem::offset_of!(VectorObject, length) == 16);
const _: () = assert!(std::mem::offset_of!(TripleObject, first) == 16);
const _: () = assert!(std::mem::offset_of!(TripleObject, second) == 24);
const _: () = assert!(std::mem::offset_of!(TripleObject, third) == 32);
const _: () = assert!(RECORD_DATA_OFFSET == 32);

pub(crate) const LARGE_CLASS: u8 = u8::MAX;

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
/// Large handle vectors append one card byte per 128 elements so minor GC rescans only dirty cards.
pub const CARD_ELEMENTS: usize = 128;
pub(crate) const CARD_CLEAN: u8 = 0;
/// Tenured card with younger-old children only: skipped by minor GC, scanned by intermediate GC.
pub(crate) const CARD_UNTENURED: u8 = 1;
pub(crate) const CARD_YOUNG: u8 = 2;

pub(crate) fn holds_handles(kind: SexpType) -> bool {
    matches!(
        kind,
        SexpType::String | SexpType::List | SexpType::Expression
    )
}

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
            // CHARSXP needs only 8-byte alignment so up to 7 bytes fits the 40-byte slot class.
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

macro_rules! cell_accessors {
    ($(
        $payload:ty => {
            $(get $gvis:vis $getter:ident: $gfield:ident -> $gty:ty;)*
            $(set $svis:vis $setter:ident: $sfield:ident = $sty:ty;)*
        }
    )*) => {
        $($(
            $gvis unsafe fn $getter(self) -> $gty {
                self.payload::<$payload>().$gfield.get()
            }
        )*
        $(
            $svis unsafe fn $setter(self, value: $sty) {
                self.payload::<$payload>().$sfield.set(value)
            }
        )*)*
    };
}

macro_rules! flag_accessors {
    ($(
        $gvis:vis $getter:ident => $bit:expr $(, set $svis:vis $setter:ident)?;
    )*) => {
        $(
            $gvis unsafe fn $getter(self) -> bool {
                self.header().flags.get() & $bit != 0
            }
            $(
                $svis unsafe fn $setter(self, on: bool) {
                    self.set_flag($bit, on)
                }
            )?
        )*
    };
}

impl Sexp {
    /// # Safety
    /// `pointer` must be null or point at a live heap object.
    pub unsafe fn from_raw(pointer: *mut Header) -> Option<Sexp> {
        NonNull::new(pointer).map(Sexp)
    }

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
        self.0.as_ref()
    }

    unsafe fn payload<'a, T>(self) -> &'a T {
        &*(self.0.as_ptr() as *const T)
    }

    pub unsafe fn kind(self) -> SexpType {
        let kind = self.header().kind.get();
        // Debug poisons with a non-`SexpType` byte and checks here; release poisons with `Free` to
        // keep this hottest accessor branchless.
        if cfg!(debug_assertions) && kind > SexpType::Free as u8 {
            freed_object(self);
        }
        std::mem::transmute::<u8, SexpType>(kind)
    }

    pub unsafe fn is_poisoned(self) -> bool {
        self.header().kind.get() == crate::space::POISONED_KIND
    }

    pub unsafe fn freed_by(self) -> u64 {
        let stamp = self
            .as_ptr()
            .cast::<u8>()
            .add(crate::space::FREED_BY_OFFSET);
        crate::space::sanitizer::allow(stamp, size_of::<u64>());
        stamp.cast::<u64>().read()
    }

    cell_accessors! {
        Header => {
            get pub attrib: attrib -> Sexp;
            get pub gp: gp -> u16;
            get pub(crate) flags: flags -> u8;
            get pub(crate) gc_bits: gc -> u8;
            get pub(crate) size_class: size_class -> u8;
            get pub refcount: refcount -> u16;
            set pub(crate) set_attrib_unbarriered: attrib = Sexp;
            set pub set_gp: gp = u16;
            set pub(crate) set_refcount: refcount = u16;
        }
        VectorObject => {
            get pub length: length -> isize;
            get pub capacity: capacity -> isize;
            set pub set_length: length = isize;
            set pub(crate) set_capacity: capacity = isize;
        }
        TripleObject => {
            get pub car: first -> Sexp;
            get pub cdr: second -> Sexp;
            get pub tag: third -> Sexp;
            set pub(crate) set_car_unbarriered: first = Sexp;
            set pub(crate) set_cdr_unbarriered: second = Sexp;
            set pub(crate) set_tag_unbarriered: third = Sexp;
        }
        EnvironmentObject => {
            get pub enclosure: enclosure -> Sexp;
            set pub(crate) set_enclosure_unbarriered: enclosure = Sexp;
        }
        ExternalPtrObject => {
            get pub external_address: address -> *mut c_void;
            get pub external_tag: tag -> Sexp;
            get pub external_protected: protected -> Sexp;
            set pub set_external_address: address = *mut c_void;
            set pub(crate) set_external_tag_unbarriered: tag = Sexp;
            set pub(crate) set_external_protected_unbarriered: protected = Sexp;
        }
        WeakRefObject => {
            get pub weak_key: key -> Sexp;
            get pub weak_value: value -> Sexp;
            get pub weak_finalizer: finalizer -> Sexp;
            get pub weak_c_finalizer: c_finalizer -> usize;
            get pub weak_finalize_on_exit: finalize_on_exit -> bool;
            get pub(crate) weak_registration: registration -> u64;
        }
        PrimitiveObject => {
            get pub primitive_index: index -> u32;
            set pub(crate) set_primitive_index: index = u32;
        }
        RecordObject => {
            get pub(crate) record_unboxed: unboxed -> u64;
        }
    }

    flag_accessors! {
        pub is_object => flag_bits::OBJECT, set pub set_object;
        pub is_valid_utf8 => flag_bits::VALID_UTF8;
        pub(crate) has_inert_elements => flag_bits::INERT_ELEMENTS;
        pub is_array => flag_bits::ARRAY, set pub set_array;
        pub is_altrep => flag_bits::ALTREP;
    }

    pub unsafe fn is_primitive(self) -> bool {
        matches!(self.kind(), SexpType::Builtin | SexpType::Special)
    }

    /// Whether this is a primitive called with the values of its arguments
    /// ([`flag_bits::TAKES_VALUES`]).
    pub unsafe fn takes_values(self) -> bool {
        self.is_primitive() && self.flags() & flag_bits::TAKES_VALUES != 0
    }

    /// Whether this is a primitive called with the expressions of its arguments.
    pub unsafe fn takes_expressions(self) -> bool {
        self.is_primitive() && self.flags() & flag_bits::TAKES_VALUES == 0
    }

    pub unsafe fn has_gp(self, bits: u16) -> bool {
        self.gp() & bits != 0
    }

    pub unsafe fn set_gp_bits(self, bits: u16, on: bool) {
        let gp = self.gp();
        self.set_gp(if on { gp | bits } else { gp & !bits });
    }

    pub unsafe fn tracks_references(self) -> bool {
        self.flags() & flag_bits::UNTRACKED == 0
    }

    /// Tests the kind, the flags and the S4 bit in one masked load of the header's first word.
    #[inline(always)]
    pub unsafe fn is_plain_scalar(self, kind: SexpType, nil: Sexp) -> bool {
        let [s4_low, s4_high] = gp::S4_OBJECT.to_ne_bytes();
        let mask = u64::from_ne_bytes([
            0xFF,
            0,
            flag_bits::OBJECT | flag_bits::ALTREP | flag_bits::ARRAY,
            0,
            s4_low,
            s4_high,
            0,
            0,
        ]);
        let word = self.0.as_ptr().cast::<u64>().read();
        word & mask == u64::from_ne_bytes([kind as u8, 0, 0, 0, 0, 0, 0, 0])
            && self.header().attrib.get() == nil
            && self.payload::<VectorObject>().length.get() == 1
    }

    pub(crate) unsafe fn set_flag(self, bit: u8, on: bool) {
        let flags = &self.header().flags;
        flags.set(if on {
            flags.get() | bit
        } else {
            flags.get() & !bit
        });
    }

    pub(crate) unsafe fn set_gc_bit(self, bit: u8, on: bool) {
        let gc = &self.header().gc;
        gc.set(if on { gc.get() | bit } else { gc.get() & !bit });
    }

    pub unsafe fn increment_refcount(self) {
        let count = &self.header().refcount;
        if count.get() != REFCOUNT_MAX {
            count.set(count.get() + 1);
        }
    }

    /// Increments refcount and checks `is_inert` from one header read so list copies stay branchless.
    #[inline(always)]
    pub(crate) unsafe fn increment_refcount_inert(self) -> bool {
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

    pub(crate) unsafe fn release_reference(self) -> bool {
        let count = &self.header().refcount;
        match count.get() {
            REFCOUNT_MAX | 0 => false,
            current => {
                count.set(current - 1);
                current == 1
            }
        }
    }

    pub unsafe fn decrement_refcount(self) {
        let count = &self.header().refcount;
        if count.get() != REFCOUNT_MAX && count.get() > 0 {
            count.set(count.get() - 1);
        }
    }

    pub unsafe fn mark_not_mutable(self) {
        self.set_refcount(REFCOUNT_MAX);
    }

    pub unsafe fn mark_always_shared(self) {
        self.set_refcount(ALWAYS_SHARED);
    }

    pub unsafe fn references(self) -> Option<u16> {
        match self.refcount() {
            REFCOUNT_MAX => None,
            count if count >= ALWAYS_SHARED => Some(count - ALWAYS_SHARED),
            count => Some(count),
        }
    }

    pub unsafe fn char_hash(self) -> u32 {
        (self.capacity() as u64 >> 32) as u32
    }

    /// Low half of `CHARSXP`'s capacity field (high half is the intern hash), matching GNU R so
    /// string kernels read it in one load.
    pub unsafe fn char_truelength(self) -> i32 {
        self.capacity() as u64 as u32 as i32
    }

    pub unsafe fn set_char_truelength(self, value: i32) {
        let hash = self.capacity() as u64 & !0xFFFF_FFFF;
        self.set_capacity((hash | u64::from(value as u32)) as isize);
    }

    pub unsafe fn data(self) -> *mut u8 {
        (self.0.as_ptr() as *mut u8).add(VECTOR_DATA_OFFSET)
    }

    pub unsafe fn slice<'a, T>(self) -> &'a [T] {
        std::slice::from_raw_parts(self.data() as *const T, self.length() as usize)
    }

    #[allow(clippy::mut_from_ref)]
    pub unsafe fn slice_mut<'a, T>(self) -> &'a mut [T] {
        debug_assert!(
            !self.is_altrep(),
            "an element write into an ALTREP {:?}",
            self.kind()
        );
        std::slice::from_raw_parts_mut(self.data() as *mut T, self.length() as usize)
    }

    pub unsafe fn bytes<'a>(self) -> &'a [u8] {
        self.slice::<u8>()
    }

    #[inline]
    pub unsafe fn element(self, index: usize) -> Sexp {
        if self.is_altrep() {
            return self.altrep_element(index);
        }
        *(self.data() as *const Sexp).add(index)
    }

    // Out of line so `element` stays small enough to inline into interpreter loops.
    #[cold]
    #[inline(never)]
    unsafe fn altrep_element(self, index: usize) -> Sexp {
        match ALTREP_ELEMENTS.get() {
            Some(elements) => (elements.read)(self, index),
            None => *(self.data() as *const Sexp).add(index),
        }
    }

    /// Excludes `WEAK_PAIRS` lists so card scanning never marks weak pairs (GC clears dead pairs).
    #[inline]
    pub(crate) unsafe fn is_carded(self) -> bool {
        self.size_class() == LARGE_CLASS
            && holds_handles(self.kind())
            && self.flags() & (flag_bits::ALTREP | flag_bits::WEAK_PAIRS) == 0
    }

    #[inline]
    pub(crate) unsafe fn cards(self) -> *mut u8 {
        self.data()
            .cast::<u8>()
            .add(self.capacity() as usize * size_of::<Sexp>())
    }

    pub(crate) unsafe fn card_count(self) -> usize {
        (self.capacity() as usize).div_ceil(CARD_ELEMENTS)
    }

    pub(crate) unsafe fn clear_cards(self) {
        std::ptr::write_bytes(self.cards(), 0, self.card_count());
    }

    #[inline]
    pub(crate) unsafe fn stored_element(self, index: usize) -> Sexp {
        *(self.data() as *const Sexp).add(index)
    }

    #[inline]
    pub(crate) unsafe fn set_element_unbarriered(self, index: usize, value: Sexp) {
        *(self.data() as *mut Sexp).add(index) = value;
    }

    pub(crate) unsafe fn frame_ptr(self) -> *mut Frame {
        self.payload::<EnvironmentObject>().frame.get()
    }

    pub(crate) unsafe fn symbol_payload(self) -> &'static SymbolObject {
        &*self.0.as_ptr().cast::<SymbolObject>()
    }

    pub(crate) unsafe fn weak_payload<'a>(self) -> &'a WeakRefObject {
        self.payload::<WeakRefObject>()
    }

    pub unsafe fn record_layout(self) -> u32 {
        self.payload::<RecordObject>().layout.get() & !LAZY_RECORD
    }

    pub unsafe fn is_lazy_record(self) -> bool {
        self.payload::<RecordObject>().layout.get() & LAZY_RECORD != 0
    }

    pub unsafe fn lazy_record_value(self) -> u64 {
        *(self.record_slots() as *const u64)
    }

    pub unsafe fn record_slot_count(self) -> usize {
        self.payload::<RecordObject>().slot_count.get() as usize
    }

    pub unsafe fn record_slot(self, index: usize) -> Slot {
        debug_assert!(!self.is_lazy_record(), "a lazy record's slot was read");
        let (bits, raw) = self.record_slot_bits(index);
        if raw {
            Slot::decode_raw(bits)
        } else {
            Slot::Handle(Sexp(NonNull::new_unchecked(bits as *mut Header)))
        }
    }

    pub unsafe fn record_handle(self, index: usize) -> Option<Sexp> {
        match self.record_slot(index) {
            Slot::Handle(handle) => Some(handle),
            _ => None,
        }
    }

    /// Unlike [`Sexp::record_handle`], accepts lazy records (all slots marked raw, returning `None`).
    pub(crate) unsafe fn record_child(self, index: usize) -> Option<Sexp> {
        let (bits, raw) = self.record_slot_bits(index);
        (!raw).then(|| Sexp(NonNull::new_unchecked(bits as *mut Header)))
    }

    unsafe fn record_slots(self) -> *mut u8 {
        (self.0.as_ptr() as *mut u8).add(RECORD_DATA_OFFSET)
    }

    pub(crate) unsafe fn set_record_slot_unbarriered(self, index: usize, slot: Slot) {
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

    pub(crate) unsafe fn init_record(self, layout: u32, slots: &[Slot]) {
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

    pub(crate) unsafe fn init_lazy_record(self, layout: u32, slot_count: usize, value: u64) {
        let payload = self.payload::<RecordObject>();
        payload.layout.set(layout | LAZY_RECORD);
        payload.slot_count.set(slot_count as u32);
        payload
            .unboxed
            .set(u64::MAX >> (UNBOXED_SLOTS - slot_count));
        *(self.record_slots() as *mut u64) = value;
    }

    pub(crate) unsafe fn init_header(self, kind: SexpType, size_class: u8, gc: u8, nil: Sexp) {
        std::ptr::write(
            self.0.as_ptr(),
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

    pub(crate) unsafe fn record_slot_bits(self, index: usize) -> (u64, bool) {
        let bits = *(self.record_slots() as *const u64).add(index);
        let raw = index < UNBOXED_SLOTS && self.record_unboxed() & (1 << index) != 0;
        (bits, raw)
    }

    pub(crate) unsafe fn for_each_handle_field(self, mut visit: impl FnMut(*mut Sexp)) {
        let flow = self.visit_fields::<true>(|field| {
            visit(field);
            ControlFlow::Continue(())
        });
        debug_assert!(flow.is_continue());
    }

    pub(crate) unsafe fn for_each_child(self, mut visit: impl FnMut(Sexp)) {
        let flow = self.try_for_each_child(|child| {
            visit(child);
            ControlFlow::Continue(())
        });
        debug_assert!(flow.is_continue());
    }

    /// Visits every traced child of `self` until `visit` returns [`ControlFlow::Break`].
    #[inline(always)]
    pub(crate) unsafe fn try_for_each_child(
        self,
        mut visit: impl FnMut(Sexp) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        self.visit_fields::<false>(|field| visit(*field))?;
        if !self.is_altrep() && self.kind() == SexpType::Environment {
            let frame = self.frame_ptr();
            if !frame.is_null() {
                for cell in (*frame).cells() {
                    visit(cell)?;
                }
            }
        }
        ControlFlow::Continue(())
    }

    #[inline(always)]
    unsafe fn visit_fields<const INCLUDE_WEAK: bool>(
        self,
        mut visit: impl FnMut(*mut Sexp) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        visit(self.header().attrib.as_ptr())?;
        if self.is_altrep() {
            let triple = self.payload::<TripleObject>();
            visit(triple.first.as_ptr())?;
            visit(triple.second.as_ptr())?;
            visit(triple.third.as_ptr())?;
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
                visit(triple.first.as_ptr())?;
                visit(triple.second.as_ptr())?;
                visit(triple.third.as_ptr())?;
            }
            Shape::Environment => {
                visit(self.payload::<EnvironmentObject>().enclosure.as_ptr())?;
            }
            Shape::ExternalPtr => {
                let pointer = self.payload::<ExternalPtrObject>();
                visit(pointer.tag.as_ptr())?;
                visit(pointer.protected.as_ptr())?;
            }
            Shape::WeakRef if INCLUDE_WEAK => {
                let weak = self.payload::<WeakRefObject>();
                visit(weak.key.as_ptr())?;
                visit(weak.value.as_ptr())?;
                visit(weak.finalizer.as_ptr())?;
            }
            Shape::Record => {
                let slots = self.record_slots() as *mut Sexp;
                let unboxed = self.record_unboxed();
                for index in 0..self.record_slot_count() {
                    if index >= UNBOXED_SLOTS || unboxed & (1 << index) == 0 {
                        visit(slots.add(index))?;
                    }
                }
            }
            Shape::Vector | Shape::WeakRef | Shape::Primitive => {}
        }
        ControlFlow::Continue(())
    }

    pub(crate) unsafe fn reset_symbol_caches(self) {
        let symbol = self.symbol_payload();
        symbol.global_cell.set(None);
        symbol.global_stamp.set(u64::MAX);
        symbol.method_row.set(0);
    }

    pub(crate) unsafe fn set_altrep_flag(self) {
        self.set_flag(flag_bits::ALTREP, true);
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
        // SAFETY: a poisoned object is at least two words long.
        unsafe { object.freed_by() },
    )
}
