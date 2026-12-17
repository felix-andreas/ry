//! Append-only tag-name and layout interners for ry records, tuples, tags, dicts, and sets.
//!
//! Dictionaries and sets are records with fixed layouts so every ry value shares one boundary
//! check, one tracer, and one value-semantics rule. Tag and field names are interned symbols
//! rooted for the heap's life, so the tables hold them without tracing.

use {
    crate::object::{LAZY_RECORD, Sexp},
    rustc_hash::FxHashMap,
};

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct Layout {
    pub tag: Option<u32>,
    pub fields: Fields,
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum Fields {
    Positional(u32),
    /// Field-name symbols, sorted by the bytes of their names.
    Named(Box<[Sexp]>),
    /// Slots: keys (atomic vector or `NULL` when empty), values (list), hash index (integer vector).
    Dict,
    /// Slots: elements (atomic vector or `NULL` when empty), hash index.
    Set,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NativeKind {
    Record,
    Tuple,
    Tag,
    Dict,
    Set,
}

impl NativeKind {
    pub fn type_name(self) -> &'static str {
        match self {
            NativeKind::Record => "record",
            NativeKind::Tuple => "tuple",
            NativeKind::Tag => "tag",
            NativeKind::Dict => "dict",
            NativeKind::Set => "set",
        }
    }

    pub fn class_name(self) -> &'static str {
        match self {
            NativeKind::Record => "ry_record",
            NativeKind::Tuple => "ry_tuple",
            NativeKind::Tag => "ry_tag",
            NativeKind::Dict => "ry_dict",
            NativeKind::Set => "ry_set",
        }
    }
}

impl Layout {
    pub fn kind(&self) -> NativeKind {
        match (&self.tag, &self.fields) {
            (_, Fields::Dict) => NativeKind::Dict,
            (_, Fields::Set) => NativeKind::Set,
            (Some(_), _) => NativeKind::Tag,
            (None, Fields::Named(_)) => NativeKind::Record,
            (None, Fields::Positional(_)) => NativeKind::Tuple,
        }
    }

    pub fn slot_count(&self) -> usize {
        match &self.fields {
            Fields::Positional(count) => *count as usize,
            Fields::Named(names) => names.len(),
            Fields::Dict => 3,
            Fields::Set => 2,
        }
    }

    pub fn names(&self) -> &[Sexp] {
        match &self.fields {
            Fields::Named(names) => names,
            Fields::Positional(_) | Fields::Dict | Fields::Set => &[],
        }
    }
}

#[derive(Default)]
pub struct Layouts {
    tags: Vec<Sexp>,
    tag_ids: FxHashMap<Sexp, u32>,
    layouts: Vec<Layout>,
    layout_ids: FxHashMap<Layout, u32>,
    /// Observed [`slot_kind`] bits per slot; native code speculates field types from them and guards.
    slot_kinds: Vec<u8>,
    kinds_start: Vec<u32>,
}

pub mod slot_kind {
    pub const DOUBLE: u8 = 1 << 0;
    pub const INTEGER: u8 = 1 << 1;
    pub const LOGICAL: u8 = 1 << 2;
    /// A handle to a plain (unclassed, attribute-free) record, tuple or tag.
    pub const RECORD: u8 = 1 << 3;
    pub const OTHER: u8 = 1 << 4;
}

impl Layouts {
    pub fn intern_tag(&mut self, symbol: Sexp) -> u32 {
        if let Some(&id) = self.tag_ids.get(&symbol) {
            return id;
        }
        let id = self.tags.len() as u32;
        self.tags.push(symbol);
        self.tag_ids.insert(symbol, id);
        id
    }

    pub fn tag_name(&self, id: u32) -> Option<Sexp> {
        self.tags.get(id as usize).copied()
    }

    /// Named fields must already be sorted by byte order.
    pub fn intern(&mut self, layout: Layout) -> u32 {
        if let Some(&id) = self.layout_ids.get(&layout) {
            return id;
        }
        let id = self.layouts.len() as u32;
        // A record's layout word keeps its top bit for the lazy mark.
        assert!(id < LAZY_RECORD, "too many record layouts");
        self.kinds_start.push(self.slot_kinds.len() as u32);
        self.slot_kinds
            .extend(std::iter::repeat_n(0, layout.slot_count()));
        self.layouts.push(layout.clone());
        self.layout_ids.insert(layout, id);
        id
    }

    pub fn counts(&self) -> (usize, usize) {
        (self.layouts.len(), self.tags.len())
    }

    pub fn get(&self, id: u32) -> Option<&Layout> {
        self.layouts.get(id as usize)
    }

    pub fn slot_kinds(&self, id: u32, index: usize) -> u8 {
        self.kinds_start
            .get(id as usize)
            .and_then(|&start| self.slot_kinds.get(start as usize + index))
            .copied()
            .unwrap_or(0)
    }

    pub fn observe(&mut self, id: u32, index: usize, kind: u8) {
        if let Some(&start) = self.kinds_start.get(id as usize)
            && let Some(bits) = self.slot_kinds.get_mut(start as usize + index)
        {
            *bits |= kind;
        }
    }
}
