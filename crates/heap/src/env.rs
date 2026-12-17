//! Environment frames: contiguous `(symbol, cell)` arrays kept inline up to [`INLINE_BINDINGS`]
//! slots and spilled to the heap above that, with a 64-bit symbol bloom filter, an open-addressed
//! [`SlotIndex`] past [`INDEX_THRESHOLD`], and an optional GNU R chained [`HashTable`] that
//! reproduces GNU R's listing order (`ls(sorted = FALSE)`, `as.list`, `eapply`).

use {
    crate::{
        Probe,
        object::{Sexp, gp},
    },
    rustc_hash::FxHashSet,
    std::{
        alloc::{Layout, alloc, dealloc, handle_alloc_error},
        mem::{ManuallyDrop, MaybeUninit},
        ops::{Deref, DerefMut},
    },
};

/// Frames up to this size are scanned (guarded by the filter and slot hints), avoiding index
/// allocation on calls with many formals and locals such as `seq.default`.
const INDEX_THRESHOLD: usize = 32;
/// Keeps `EnvironmentObject` (with its symbol filter) inside the 192-byte size class.
const INLINE_BINDINGS: usize = 8;

#[derive(Clone, Copy)]
#[repr(C)]
struct Binding {
    symbol: Sexp,
    cell: Sexp,
}

/// Tombstone symbol for O(1) removal without shifting slots; no real symbol lives at this address.
const REMOVED: Sexp = Sexp::dangling();
/// High bit of `Frame::formals`: set when a symbol is bound twice (duplicate formals), disabling hints.
const SHADOWED: u32 = 1 << 31;
/// High bit of `Frame::removed`: marks `removed` as holding a live slot-frame stack position.
const SLOT_OWNER: u32 = 1 << 31;
const HASH_MINIMUM_SIZE: u32 = 29;
const EMPTY_CHAIN: u32 = u32::MAX;

#[derive(Default)]
pub struct Frame {
    bindings: Bindings,
    /// Boxed because only hashed frames carry GNU R's listing-order table; widening `Frame` would
    /// push every environment out of the 192-byte size class.
    table: Option<Box<HashTable>>,
    /// Leading formal slots (listed last in GNU R). Shares top bit [`SHADOWED`] for size class.
    formals: u32,
    /// Removed slot count, or live slot-frame stack index under [`SLOT_OWNER`] (slot-frame
    /// environments lift all variables before any binding is removed).
    removed: u32,
    /// Bloom bit per symbol ever bound or expected here; never cleared on removal so missed probes
    /// skip scanning.
    filter: u64,
    /// Slot-frame variable names kept alive by the frame's function; distinguishes real slot names
    /// from filter false positives.
    expected: Option<Sexp>,
}

#[inline(always)]
fn filter_bit(symbol: Sexp) -> u64 {
    1 << ((symbol.as_ptr() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 58)
}

/// Every attached-frame binding and slot-frame name passes here so [`gp::BOUND_ELSEWHERE`] stays
/// sound; detached frames skip it until attached so tables under the empty env do not taint every
/// primitive. Tests before storing to keep symbol headers clean.
#[inline(always)]
fn mark_bound_elsewhere(symbol: Sexp) {
    // SAFETY: frames hold only interned symbols, which live as long as the heap.
    unsafe {
        if !symbol.has_gp(gp::BOUND_ELSEWHERE) {
            symbol.set_gp_bits(gp::BOUND_ELSEWHERE, true);
        }
    }
}

/// Field offsets read inline by tier-1 JIT code (`crates/jit/src/codegen.rs`).
pub mod layout {
    use super::{Binding, Bindings, Frame};
    pub const FILTER: usize = std::mem::offset_of!(Frame, filter);
    pub const FORMALS: usize = std::mem::offset_of!(Frame, formals);
    pub const LENGTH: usize =
        std::mem::offset_of!(Frame, bindings) + std::mem::offset_of!(Bindings, length);
    pub const CAPACITY: usize =
        std::mem::offset_of!(Frame, bindings) + std::mem::offset_of!(Bindings, capacity);
    pub const STORAGE: usize =
        std::mem::offset_of!(Frame, bindings) + std::mem::offset_of!(Bindings, storage);
    pub const INLINE: u32 = super::INLINE_BINDINGS as u32;
    pub const SLOT: usize = size_of::<Binding>();
    pub const SLOT_SYMBOL: usize = std::mem::offset_of!(Binding, symbol);
    pub const SLOT_CELL: usize = std::mem::offset_of!(Binding, cell);

    pub fn filter_bit(symbol: crate::object::Sexp) -> u64 {
        super::filter_bit(symbol)
    }
}

/// Custom inline-or-spilled buffer (not `SmallVec`) so JIT code reads it at fixed [`layout`] offsets.
struct Bindings {
    length: u32,
    capacity: u32,
    storage: Storage,
}

union Storage {
    inline: [MaybeUninit<Binding>; INLINE_BINDINGS],
    heap: ManuallyDrop<Spilled>,
}

#[repr(C)]
struct Spilled {
    /// First so machine code loads it from `layout::STORAGE`.
    slots: *mut Binding,
    /// Leading slots already known old at the last minor GC; slots append so minor GC rescans only
    /// the tail (compaction resets to 0).
    scanned: u32,
    /// Built past [`INDEX_THRESHOLD`] once spilled; spilled frames never move back inline.
    index: Option<SlotIndex>,
}

impl Bindings {
    const fn new() -> Bindings {
        Bindings {
            length: 0,
            capacity: INLINE_BINDINGS as u32,
            storage: Storage {
                inline: [MaybeUninit::uninit(); INLINE_BINDINGS],
            },
        }
    }

    fn spilled(&self) -> bool {
        self.capacity as usize > INLINE_BINDINGS
    }

    fn data(&self) -> *const Binding {
        // SAFETY: `capacity` determines which union field is active.
        unsafe {
            if self.spilled() {
                self.storage.heap.slots
            } else {
                self.storage.inline.as_ptr().cast()
            }
        }
    }

    fn data_mut(&mut self) -> *mut Binding {
        // SAFETY: as in `data`.
        unsafe {
            if self.spilled() {
                self.storage.heap.slots
            } else {
                self.storage.inline.as_mut_ptr().cast()
            }
        }
    }

    fn push(&mut self, binding: Binding) {
        if self.length == self.capacity {
            self.grow(self.capacity as usize * 2);
        }
        // SAFETY: `length < capacity`.
        unsafe { self.data_mut().add(self.length as usize).write(binding) };
        self.length += 1;
    }

    fn reserve_exact(&mut self, additional: usize) {
        let needed = self.length as usize + additional;
        if needed > self.capacity as usize {
            self.grow(needed);
        }
    }

    fn grow(&mut self, capacity: usize) {
        let capacity = u32::try_from(capacity).expect("a frame has fewer than 2^32 bindings");
        let layout = Layout::array::<Binding>(capacity as usize).expect("a frame fits in memory");
        // SAFETY: `capacity > INLINE_BINDINGS > 0`, so `layout` is non-zero.
        unsafe {
            let data = alloc(layout).cast::<Binding>();
            if data.is_null() {
                handle_alloc_error(layout);
            }
            std::ptr::copy_nonoverlapping(self.data(), data, self.length as usize);
            let scanned = self.scanned() as u32;
            let index = self.index_mut().and_then(Option::take);
            self.release();
            self.storage.heap = ManuallyDrop::new(Spilled {
                slots: data,
                scanned,
                index,
            });
        }
        self.capacity = capacity;
    }

    fn release(&mut self) {
        if self.spilled() {
            let layout = Layout::array::<Binding>(self.capacity as usize)
                .expect("a frame's layout was valid when it grew");
            // SAFETY: `slots` was allocated with `layout` in `grow`, and `heap` is active.
            unsafe {
                dealloc(self.storage.heap.slots.cast(), layout);
                ManuallyDrop::drop(&mut self.storage.heap);
            }
        }
    }

    #[inline(always)]
    fn index(&self) -> Option<&SlotIndex> {
        // SAFETY: `spilled()` checks that `storage.heap` is active.
        unsafe { self.spilled().then(|| self.storage.heap.index.as_ref())? }
    }

    fn index_mut(&mut self) -> Option<&mut Option<SlotIndex>> {
        // SAFETY: as in `index`.
        unsafe { self.spilled().then(|| &mut (*self.storage.heap).index) }
    }

    fn with_index<T>(&mut self, update: impl FnOnce(&mut SlotIndex, &[Binding]) -> T) -> Option<T> {
        let mut index = self.index_mut()?.take()?;
        let result = update(&mut index, self);
        *self.index_mut()? = Some(index);
        Some(result)
    }

    fn reindex(&mut self) {
        if self.index().is_some() {
            let index = SlotIndex::of(self);
            *self.index_mut().expect("an indexed frame has spilled") = Some(index);
        }
    }

    fn scanned(&self) -> usize {
        // SAFETY: `spilled()` checks that `storage.heap` is active.
        unsafe {
            if self.spilled() {
                self.storage.heap.scanned as usize
            } else {
                0
            }
        }
    }

    fn set_scanned(&mut self, scanned: u32) {
        if self.spilled() {
            // SAFETY: `spilled()` checks that `storage.heap` is active.
            unsafe { (*self.storage.heap).scanned = scanned };
        }
    }

    fn retain(&mut self, keep: impl Fn(&Binding) -> bool) {
        let data = self.data_mut();
        let mut kept = 0;
        for position in 0..self.length as usize {
            // SAFETY: `kept <= position < self.length`.
            unsafe {
                let binding = *data.add(position);
                if keep(&binding) {
                    *data.add(kept) = binding;
                    kept += 1;
                }
            }
        }
        self.length = kept as u32;
        self.set_scanned(0);
    }
}

impl Default for Bindings {
    fn default() -> Bindings {
        Bindings::new()
    }
}

impl Drop for Bindings {
    fn drop(&mut self) {
        self.release();
    }
}

impl Deref for Bindings {
    type Target = [Binding];

    fn deref(&self) -> &[Binding] {
        // SAFETY: the first `length` slots are initialized.
        unsafe { std::slice::from_raw_parts(self.data(), self.length as usize) }
    }
}

impl DerefMut for Bindings {
    fn deref_mut(&mut self) -> &mut [Binding] {
        // SAFETY: as in `deref`.
        unsafe { std::slice::from_raw_parts_mut(self.data_mut(), self.length as usize) }
    }
}

impl Frame {
    /// Initializes an empty frame in place so closure calls avoid copying the inline buffer.
    ///
    /// # Safety
    /// `frame` must be valid for writes and must not hold a live frame.
    #[inline(always)]
    pub unsafe fn write_empty(frame: *mut Frame, bindings: usize) {
        use std::ptr::{addr_of_mut, write};
        write(addr_of_mut!((*frame).bindings), Bindings::new());
        write(addr_of_mut!((*frame).table), None);
        write(addr_of_mut!((*frame).formals), 0);
        write(addr_of_mut!((*frame).removed), 0);
        write(addr_of_mut!((*frame).filter), 0);
        write(addr_of_mut!((*frame).expected), None);
        if bindings > INLINE_BINDINGS {
            (*frame).bindings.reserve_exact(bindings);
        }
    }

    pub fn cells(&self) -> impl Iterator<Item = Sexp> + '_ {
        self.live().map(|binding| binding.cell)
    }

    pub(crate) fn symbols_and_cells(&self) -> impl Iterator<Item = Sexp> + '_ {
        self.live()
            .flat_map(|binding| [binding.symbol, binding.cell])
    }

    pub(crate) fn forward_cells(&mut self, forward: &dyn Fn(Sexp) -> Option<Sexp>) {
        for binding in self.bindings.iter_mut() {
            if binding.symbol != REMOVED
                && let Some(moved) = forward(binding.cell)
            {
                binding.cell = moved;
            }
        }
    }

    pub(crate) fn unscanned_cells(&self) -> impl Iterator<Item = Sexp> + '_ {
        live_cells(&self.bindings[self.bindings.scanned()..])
    }

    pub(crate) fn scanned_cells(&self) -> impl Iterator<Item = Sexp> + '_ {
        live_cells(&self.bindings[..self.bindings.scanned()])
    }

    pub(crate) fn mark_scanned(&mut self) {
        let length = self.bindings.length;
        self.bindings.set_scanned(length);
    }

    pub fn symbols(&self) -> impl Iterator<Item = Sexp> + '_ {
        self.live().map(|binding| binding.symbol)
    }

    pub fn len(&self) -> usize {
        self.bindings.len() - self.removed() as usize
    }

    fn removed(&self) -> u32 {
        if self.removed & SLOT_OWNER == 0 {
            self.removed
        } else {
            0
        }
    }

    #[inline(always)]
    pub fn slot_owner(&self) -> Option<usize> {
        (self.removed & SLOT_OWNER != 0).then_some((self.removed & !SLOT_OWNER) as usize)
    }

    pub fn set_slot_owner(&mut self, owner: Option<(usize, Sexp)>) {
        debug_assert_eq!(self.removed(), 0);
        match owner {
            Some((owner, names)) => {
                assert!(owner < SLOT_OWNER as usize, "the frame stack is too deep");
                self.removed = owner as u32 | SLOT_OWNER;
                self.expected = Some(names);
                // SAFETY: caller hands over a live list of interned symbols.
                for &name in unsafe { names.slice::<Sexp>() } {
                    self.expect(name);
                    mark_bound_elsewhere(name);
                }
            }
            None => {
                self.removed = 0;
                self.expected = None;
            }
        }
    }

    #[inline]
    pub(crate) fn expects(&self, symbol: Sexp) -> bool {
        // SAFETY: symbols are interned and `expected` lives as long as the slot frame.
        self.may_bind(symbol)
            && unsafe {
                symbol.has_gp(gp::DISPATCH_VARIABLE)
                    || self
                        .expected
                        .is_some_and(|names| names.slice::<Sexp>().contains(&symbol))
            }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn live(&self) -> impl DoubleEndedIterator<Item = &Binding> + '_ {
        self.bindings
            .iter()
            .filter(|binding| binding.symbol != REMOVED)
    }

    #[inline]
    pub fn find(&self, symbol: Sexp) -> Option<Sexp> {
        let position = self.find_position(symbol)?;
        self.bindings.get(position).map(|binding| binding.cell)
    }

    #[inline(always)]
    pub fn find_hinted(&self, symbol: Sexp, hint: &mut u32) -> Option<Sexp> {
        // Most probes miss, so the bloom filter runs before the slot hint.
        if self.filter & filter_bit(symbol) == 0 {
            return None;
        }
        if let Some(cell) = self.at_hint(symbol, *hint) {
            return Some(cell);
        }
        let position = self.find_position(symbol)?;
        *hint = position as u32;
        self.bindings.get(position).map(|binding| binding.cell)
    }

    #[inline(always)]
    pub fn at_hint(&self, symbol: Sexp, hint: u32) -> Option<Sexp> {
        let binding = self.bindings.get(hint as usize)?;
        (binding.symbol == symbol && self.formals & SHADOWED == 0).then_some(binding.cell)
    }

    pub fn probe(&self, symbol: Sexp) -> Probe {
        if self.filter & filter_bit(symbol) == 0 {
            return Probe::Absent;
        }
        match self.find_position(symbol) {
            Some(position) if self.formals & SHADOWED == 0 => Probe::Slot(position as u32),
            _ => Probe::Unknown,
        }
    }

    #[inline]
    fn find_position(&self, symbol: Sexp) -> Option<usize> {
        if self.filter & filter_bit(symbol) == 0 {
            return None;
        }
        match self.bindings.index() {
            Some(index) => index.find(symbol, &self.bindings),
            None => self
                .bindings
                .iter()
                .position(|binding| binding.symbol == symbol),
        }
    }

    pub fn set_hashed(&mut self, size: i32) {
        let size = if size > 0 {
            size as u32
        } else {
            HASH_MINIMUM_SIZE
        };
        let mut table = HashTable::new(size);
        for (position, binding) in self.bindings.iter().enumerate() {
            table.push(binding.symbol);
            if binding.symbol != REMOVED {
                table.insert(position);
            }
        }
        self.table = Some(Box::new(table));
    }

    pub fn mark_formals(&mut self) {
        self.formals = self.formals & SHADOWED | self.bindings.len() as u32;
    }

    #[inline(always)]
    pub(crate) fn may_bind(&self, symbol: Sexp) -> bool {
        self.filter & filter_bit(symbol) != 0
    }

    pub(crate) fn expect(&mut self, symbol: Sexp) {
        self.filter |= filter_bit(symbol);
    }

    pub(crate) fn order_by(&mut self, rank: impl Fn(Sexp) -> Option<u32>, formals: u32) {
        if self.table.is_some() {
            return;
        }
        if self.removed() > 0 {
            self.compact();
        }
        let position = |binding: &Binding| rank(binding.symbol).unwrap_or(u32::MAX);
        let mut leading = 0;
        let mut last = 0;
        let mut ordered = true;
        for binding in self.bindings.iter() {
            let next = position(binding);
            ordered &= next >= last;
            last = next;
            leading += u32::from(next < formals);
        }
        self.formals = self.formals & SHADOWED | leading;
        if ordered {
            return;
        }
        self.bindings.sort_by_cached_key(position);
        self.bindings.set_scanned(0);
        self.bindings.reindex();
    }

    /// # Safety
    /// Every cell in the frame must be live, which holds while the environment is reachable.
    pub unsafe fn listed_cells(&self) -> Vec<Sexp> {
        let Some(table) = &self.table else {
            let formals = ((self.formals & !SHADOWED) as usize).min(self.bindings.len());
            let (formals, locals) = self.bindings.split_at(formals);
            return locals
                .iter()
                .rev()
                .chain(formals)
                .filter(|binding| binding.symbol != REMOVED)
                .map(|binding| binding.cell)
                .collect();
        };
        let mut listed = Vec::with_capacity(self.len());
        for &head in &table.heads {
            let mut position = head;
            while position != EMPTY_CHAIN {
                listed.push(self.bindings[position as usize].cell);
                position = table.next[position as usize];
            }
        }
        listed
    }

    /// Returns `(bucket_lengths, nchains)` for `env.profile`; `nchains` is GNU R's `HASHPRI` and
    /// can exceed the number of non-empty buckets.
    ///
    /// # Safety
    /// Every cell in the frame must be live, which holds while the environment is reachable.
    pub unsafe fn hash_profile(&self) -> Option<(Vec<usize>, usize)> {
        let table = self.table.as_ref()?;
        let lengths = table
            .heads
            .iter()
            .map(|&head| {
                let mut length = 0;
                let mut position = head;
                while position != EMPTY_CHAIN {
                    length += 1;
                    position = table.next[position as usize];
                }
                length
            })
            .collect();
        Some((lengths, table.count as usize))
    }

    /// Only duplicate formals (`formals<-`) repeat a symbol; the first cell keeps answering
    /// lookups, matching GNU R's frame list.
    pub(crate) fn insert(&mut self, symbol: Sexp, cell: Sexp, attached: bool) {
        if attached {
            mark_bound_elsewhere(symbol);
        }
        if self.filter & filter_bit(symbol) != 0 && self.find_position(symbol).is_some() {
            self.formals |= SHADOWED;
        }
        let position = self.bindings.len() as u32;
        self.bindings.push(Binding { symbol, cell });
        self.filter |= filter_bit(symbol);
        if let Some(table) = &mut self.table {
            table.push(symbol);
            table.insert(position as usize);
        }
        if self
            .bindings
            .with_index(|index, bindings| index.insert(symbol, position, bindings))
            .is_none()
            && self.bindings.len() > INDEX_THRESHOLD
        {
            let index = SlotIndex::of(&self.bindings);
            *self
                .bindings
                .index_mut()
                .expect("a frame past the index threshold has spilled") = Some(index);
        }
    }

    pub(crate) fn insert_formals(
        &mut self,
        cells: &[Sexp],
        symbols: impl Iterator<Item = Sexp>,
        attached: bool,
    ) {
        if self.bindings.index().is_some()
            || self.table.is_some()
            || self.bindings.len() + cells.len() > INDEX_THRESHOLD
        {
            for (symbol, &cell) in symbols.zip(cells) {
                self.insert(symbol, cell, attached);
            }
            return;
        }
        for (symbol, &cell) in symbols.zip(cells) {
            if attached {
                mark_bound_elsewhere(symbol);
            }
            let bit = filter_bit(symbol);
            if self.filter & bit != 0
                && self.bindings.iter().any(|binding| binding.symbol == symbol)
            {
                self.formals |= SHADOWED;
            }
            self.filter |= bit;
            self.bindings.push(Binding { symbol, cell });
        }
    }

    pub(crate) fn mark_bound_elsewhere(&self) {
        for binding in self.live() {
            mark_bound_elsewhere(binding.symbol);
        }
    }

    pub(crate) fn count_transient(&mut self, symbol: Sexp) {
        if let Some(table) = &mut self.table {
            // SAFETY: bound symbols are interned and live for the heap's lifetime.
            table.count_transient(unsafe { pjw_hash(symbol.car().bytes()) });
        }
    }

    pub(crate) fn remove(&mut self, symbol: Sexp) -> Option<Sexp> {
        if self.filter & filter_bit(symbol) == 0 {
            return None;
        }
        let position = match self
            .bindings
            .with_index(|index, bindings| index.remove(symbol, bindings))
        {
            Some(position) => position?,
            None => self
                .bindings
                .iter()
                .position(|binding| binding.symbol == symbol)?,
        };
        assert!(
            self.removed & SLOT_OWNER == 0,
            "a live slot frame's environment removed a binding"
        );
        let binding = self.bindings.get_mut(position)?;
        let cell = binding.cell;
        binding.symbol = REMOVED;
        self.removed += 1;
        if let Some(table) = &mut self.table {
            table.remove(position);
        }
        // Duplicate formals can shadow behind the removed slot; expose the next one.
        if self.bindings.index().is_some()
            && let Some(duplicate) = (position + 1..(self.formals & !SHADOWED) as usize)
                .find(|&later| self.bindings[later].symbol == symbol)
        {
            self.bindings
                .with_index(|index, bindings| index.insert(symbol, duplicate as u32, bindings));
        }
        if self.removed as usize * 2 > self.bindings.len() {
            self.compact();
        }
        Some(cell)
    }

    fn compact(&mut self) {
        let formals = self.bindings
            [..((self.formals & !SHADOWED) as usize).min(self.bindings.len())]
            .iter()
            .filter(|binding| binding.symbol != REMOVED)
            .count();
        if let Some(table) = &mut self.table {
            table.compact(&self.bindings);
        }
        self.bindings.retain(|binding| binding.symbol != REMOVED);
        self.formals = self.formals & SHADOWED | formals as u32;
        self.removed = 0;
        self.bindings.reindex();
    }

    /// Only frames owning external memory are marked finalizable (so sweep skips inline call
    /// frames) and serialized separately in heap images.
    pub(crate) fn owns_memory(&self) -> bool {
        self.bindings.spilled() || self.table.is_some()
    }

    pub(crate) fn image(&self) -> FrameImage {
        FrameImage {
            slots: self
                .bindings
                .iter()
                .map(|binding| {
                    (binding.symbol != REMOVED).then_some((binding.symbol, binding.cell))
                })
                .collect(),
            formals: self.formals & !SHADOWED,
            removed: self.removed(),
            table: self.table.as_deref().cloned(),
        }
    }

    pub(crate) fn from_image(image: FrameImage, nil: Sexp, attached: bool) -> Frame {
        let mut bindings = Bindings::new();
        bindings.reserve_exact(image.slots.len());
        for slot in &image.slots {
            bindings.push(match *slot {
                Some((symbol, cell)) => Binding { symbol, cell },
                None => Binding {
                    symbol: REMOVED,
                    cell: nil,
                },
            });
        }
        let mut filter = 0;
        let mut seen = FxHashSet::default();
        let mut shadowed = false;
        for binding in bindings.iter().filter(|binding| binding.symbol != REMOVED) {
            if attached {
                mark_bound_elsewhere(binding.symbol);
            }
            filter |= filter_bit(binding.symbol);
            shadowed |= !seen.insert(binding.symbol);
        }
        if bindings.len() > INDEX_THRESHOLD {
            let index = SlotIndex::of(&bindings);
            *bindings
                .index_mut()
                .expect("a frame past the index threshold has spilled") = Some(index);
        }
        Frame {
            bindings,
            table: image.table.map(Box::new),
            formals: if shadowed {
                image.formals | SHADOWED
            } else {
                image.formals
            },
            removed: image.removed,
            filter,
            expected: None,
        }
    }
}

fn live_cells(bindings: &[Binding]) -> impl Iterator<Item = Sexp> + '_ {
    bindings
        .iter()
        .filter(|binding| binding.symbol != REMOVED)
        .map(|binding| binding.cell)
}

pub(crate) struct FrameImage {
    pub slots: Vec<Option<(Sexp, Sexp)>>,
    pub formals: u32,
    pub removed: u32,
    pub table: Option<HashTable>,
}

/// Linear-probing lookup index for large frames; each entry packs `(hash << 32) | (position + 1)`.
struct SlotIndex {
    entries: Box<[u64]>,
    count: u32,
}

const INDEX_MINIMUM_CAPACITY: usize = 64;

#[inline(always)]
fn index_hash(symbol: Sexp) -> u32 {
    ((symbol.as_ptr() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 32) as u32
}

impl SlotIndex {
    fn of(bindings: &[Binding]) -> SlotIndex {
        let live = bindings
            .iter()
            .filter(|binding| binding.symbol != REMOVED)
            .count();
        let mut index = SlotIndex::with_capacity((live * 2).next_power_of_two());
        for (position, binding) in bindings.iter().enumerate() {
            if binding.symbol != REMOVED {
                index.insert(binding.symbol, position as u32, bindings);
            }
        }
        index
    }

    fn with_capacity(capacity: usize) -> SlotIndex {
        SlotIndex {
            entries: vec![0; capacity.max(INDEX_MINIMUM_CAPACITY)].into_boxed_slice(),
            count: 0,
        }
    }

    #[inline(always)]
    fn home(hash: u32, capacity: usize) -> usize {
        ((hash as u64 * capacity as u64) >> 32) as usize
    }

    #[inline]
    fn find_bucket(&self, symbol: Sexp, bindings: &[Binding]) -> Option<(usize, usize)> {
        let hash = index_hash(symbol);
        let mask = self.entries.len() - 1;
        let mut bucket = SlotIndex::home(hash, self.entries.len());
        loop {
            let entry = *self.entries.get(bucket)?;
            if entry == 0 {
                return None;
            }
            if (entry >> 32) as u32 == hash {
                let position = (entry as u32 - 1) as usize;
                if bindings.get(position)?.symbol == symbol {
                    return Some((bucket, position));
                }
            }
            bucket = (bucket + 1) & mask;
        }
    }

    #[inline]
    fn find(&self, symbol: Sexp, bindings: &[Binding]) -> Option<usize> {
        self.find_bucket(symbol, bindings)
            .map(|(_, position)| position)
    }

    fn insert(&mut self, symbol: Sexp, position: u32, bindings: &[Binding]) {
        if self.find(symbol, bindings).is_some() {
            return;
        }
        if (self.count as usize + 1) * 2 > self.entries.len() {
            let mut grown = SlotIndex::with_capacity(self.entries.len() * 2);
            for &entry in &self.entries {
                if entry != 0 {
                    grown.place(entry);
                }
            }
            grown.count = self.count;
            *self = grown;
        }
        let hash = index_hash(symbol);
        self.place((hash as u64) << 32 | (position as u64 + 1));
        self.count += 1;
    }

    fn place(&mut self, entry: u64) {
        let mask = self.entries.len() - 1;
        let mut bucket = SlotIndex::home((entry >> 32) as u32, self.entries.len());
        while self.entries[bucket] != 0 {
            bucket = (bucket + 1) & mask;
        }
        self.entries[bucket] = entry;
    }

    fn remove(&mut self, symbol: Sexp, bindings: &[Binding]) -> Option<usize> {
        let (bucket, position) = self.find_bucket(symbol, bindings)?;
        let capacity = self.entries.len();
        let mask = capacity - 1;
        let mut hole = bucket;
        let mut next = bucket;
        loop {
            next = (next + 1) & mask;
            let entry = self.entries[next];
            if entry == 0 {
                break;
            }
            let home = SlotIndex::home((entry >> 32) as u32, capacity);
            // Backward-shift deletion: fill `hole` when it lies between `home` and `next` so
            // lookups need no tombstones.
            if (next.wrapping_sub(home) & mask) >= (next.wrapping_sub(hole) & mask) {
                self.entries[hole] = entry;
                hole = next;
            }
        }
        self.entries[hole] = 0;
        self.count -= 1;
        Some(position)
    }
}

/// GNU R's chained hash table, kept in step with inserts and removals to match listing order
/// (never shrinks; `count` is GNU R's `HASHPRI` and falls only when a bucket empties).
#[derive(Clone)]
pub(crate) struct HashTable {
    pub heads: Vec<u32>,
    pub next: Vec<u32>,
    pub hashes: Vec<u32>,
    pub count: u32,
}

impl HashTable {
    fn new(size: u32) -> HashTable {
        HashTable {
            heads: vec![EMPTY_CHAIN; size.max(1) as usize],
            next: Vec::new(),
            hashes: Vec::new(),
            count: 0,
        }
    }

    fn push(&mut self, symbol: Sexp) {
        let hash = if symbol == REMOVED {
            0
        } else {
            // SAFETY: bound symbols are interned and live for the heap's lifetime.
            unsafe { pjw_hash(symbol.car().bytes()) }
        };
        self.hashes.push(hash);
        self.next.push(EMPTY_CHAIN);
    }

    /// Matches GNU R's `R_HashSet`: prepends to bucket, increments `count` unconditionally, and
    /// grows at >85% to `size * 1.2 + 1`.
    fn insert(&mut self, position: usize) {
        let bucket = self.hashes[position] as usize % self.heads.len();
        self.next[position] = self.heads[bucket];
        self.heads[bucket] = position as u32;
        self.count += 1;
        if self.count as f64 > self.heads.len() as f64 * 0.85 {
            self.grow();
        }
    }

    /// Models a transient binding added and removed within one op (such as `*tmp*` in complex
    /// assignment): it can trigger growth, and removal lowers `count` only if its bucket was empty.
    fn count_transient(&mut self, hash: u32) {
        self.count += 1;
        if self.count as f64 > self.heads.len() as f64 * 0.85 {
            // The regrown count omits the transient, matching its removal.
            self.grow();
        } else if self.heads[hash as usize % self.heads.len()] == EMPTY_CHAIN {
            self.count -= 1;
        }
    }

    fn grow(&mut self) {
        let size = (self.heads.len() as f64 * 1.2) as usize + 1;
        let mut grown = vec![EMPTY_CHAIN; size];
        for &head in &self.heads {
            let mut moved = head;
            while moved != EMPTY_CHAIN {
                let following = self.next[moved as usize];
                let bucket = self.hashes[moved as usize] as usize % size;
                self.next[moved as usize] = grown[bucket];
                grown[bucket] = moved;
                moved = following;
            }
        }
        self.count = grown.iter().filter(|head| **head != EMPTY_CHAIN).count() as u32;
        self.heads = grown;
    }

    fn remove(&mut self, position: usize) {
        let bucket = self.hashes[position] as usize % self.heads.len();
        let target = position as u32;
        let following = self.next[position];
        if self.heads[bucket] == target {
            self.heads[bucket] = following;
            if following == EMPTY_CHAIN {
                self.count -= 1;
            }
        } else {
            let mut previous = self.heads[bucket];
            while previous != EMPTY_CHAIN {
                if self.next[previous as usize] == target {
                    self.next[previous as usize] = following;
                    break;
                }
                previous = self.next[previous as usize];
            }
        }
        self.next[position] = EMPTY_CHAIN;
    }

    fn compact(&mut self, bindings: &[Binding]) {
        let mut renumbered = vec![EMPTY_CHAIN; bindings.len()];
        let mut live = 0;
        for (position, binding) in bindings.iter().enumerate() {
            if binding.symbol != REMOVED {
                renumbered[position] = live;
                self.hashes[live as usize] = self.hashes[position];
                self.next[live as usize] = self.next[position];
                live += 1;
            }
        }
        self.hashes.truncate(live as usize);
        self.next.truncate(live as usize);
        for slot in self.heads.iter_mut().chain(&mut self.next) {
            if *slot != EMPTY_CHAIN {
                *slot = renumbered[*slot as usize];
            }
        }
    }
}

/// GNU R's `R_Newhashpjw`, adding each byte as a signed `char`.
fn pjw_hash(bytes: &[u8]) -> u32 {
    let mut hash: u32 = 0;
    for &byte in bytes {
        hash = (hash << 4).wrapping_add(byte as i8 as i32 as u32);
        let high = hash & 0xf000_0000;
        if high != 0 {
            hash ^= high >> 24;
            hash ^= high;
        }
    }
    hash
}
