//! Small-object space: 64 KiB size-segregated pages inside one contiguous reservation, with
//! external per-page bitmaps (marks, tenured, allocated, finalizable, interned) and bump-pointer
//! cursors. Objects never move (C API constraint) and marks are sticky between collections.

use {
    crate::{
        env::Frame,
        image::{Fill, ImageError, Reader, Writer},
        object::{Sexp, SexpType, VectorObject, flag_bits, gc_bits},
    },
    std::{collections::VecDeque, ptr::NonNull},
};

pub(crate) const SLOT_SIZES: [usize; CLASS_COUNT] = [
    32, 40, 48, 64, 80, 96, 128, 160, 192, 256, 320, 384, 512, 768, 1024, 1536, 2048,
];
const CLASS_COUNT: usize = 17;

pub(crate) const SIZE_CLASS_BY_WORDS: [u8; 2048 / 8 + 1] = {
    let mut table = [0u8; 2048 / 8 + 1];
    let mut units = 0;
    let mut class = 0;
    while units < table.len() {
        while SLOT_SIZES[class] < units * 8 {
            class += 1;
        }
        table[units] = class as u8;
        units += 1;
    }
    table
};

pub(crate) const PAGE_SIZE: usize = 64 * 1024;
const PAGE_SHIFT: u32 = 16;
const BITMAP_WORDS: usize = PAGE_SIZE / SLOT_SIZES[0] / 64;
type Bitmap = [u64; BITMAP_WORDS];
const RESERVED_BYTES: usize = 64 << 30;
/// Fixed base address for start-up images; stays below 2^48 for packed intern-table addresses.
pub(crate) const IMAGE_BASE: usize = 0x2000_0000_0000;
pub(crate) const IMAGE_LARGE_BASE: usize = IMAGE_BASE + RESERVED_BYTES + HUGE_PAGE_SIZE;
const MINIMUM_RESERVED_BYTES: usize = 1 << 30;
const HUGE_PAGE_SIZE: usize = 2 << 20;
const COMMIT_PAGES: usize = HUGE_PAGE_SIZE / PAGE_SIZE;
const NO_PAGE: u32 = u32::MAX;
const EMPTY_PAGE: u8 = u8::MAX;

/// Fixed-point reciprocal so `(offset * SLOT_INDEX_MULTIPLIERS[class]) >> 32` gives the exact
/// slot index for any `offset < 2^16`. Covers all 256 `u8` values so `EMPTY_PAGE` needs no check.
const SLOT_INDEX_MULTIPLIERS: [u64; 256] = {
    let mut multipliers = [0u64; 256];
    let mut class = 0;
    while class < CLASS_COUNT {
        multipliers[class] = (1u64 << 32).div_ceil(SLOT_SIZES[class] as u64);
        class += 1;
    }
    multipliers
};

const POISON: u8 = 0xDB;
/// Debug builds poison with a non-`SexpType` byte so `Sexp::kind` panics on freed slots; release
/// skips that check and reads `Free`.
pub(crate) const POISONED_KIND: u8 = if cfg!(debug_assertions) {
    POISON
} else {
    SexpType::Free as u8
};
pub(crate) const FREED_BY_OFFSET: usize = 8;
const QUARANTINE_BYTES: usize = 16 * 1024 * 1024;

pub(crate) struct Space {
    reservation: *mut u8,
    reserved_bytes: usize,
    base: NonNull<u8>,
    committed_pages: usize,
    page_count: usize,
    page_class: Vec<u8>,
    live_slots: Vec<u16>,
    total_live_slots: usize,
    marks: Vec<Bitmap>,
    /// Always a subset of `marks`: intermediate and major sweeps clear dead bits here.
    tenured: Vec<Bitmap>,
    allocated: Vec<Bitmap>,
    finalizable: Vec<Bitmap>,
    /// Tracks interned strings per page so minor GC finds dead young strings without a per-string list.
    interned: Vec<Bitmap>,
    cursors: [Cursor; CLASS_COUNT],
    parked_cursors: [Cursor; CLASS_COUNT],
    pretenuring: bool,
    /// Hold old and pretenured objects only (never young), so `allocated & !marks` are the
    /// unflushed pretenured objects.
    pretenured_pages: Vec<u32>,
    available: [Vec<u32>; CLASS_COUNT],
    empty_pages: Vec<u32>,
    quarantine: Option<Quarantine>,
    touched: Vec<u32>,
    pub marked_vector_cells: u64,
    pub sweeping: u64,
    pub tenured_vector_cells: u64,
    pub promote_bits: u8,
    /// Slots allocated before start-up ([`Space::pin_allocated`]); image compaction leaves them put.
    pinned: Vec<Bitmap>,
}

#[derive(Clone, Copy)]
struct Cursor {
    next: *mut u8,
    end: *mut u8,
    page: u32,
    next_slot: u32,
}

const IDLE_CURSOR: Cursor = Cursor {
    next: std::ptr::null_mut(),
    end: std::ptr::null_mut(),
    page: NO_PAGE,
    next_slot: 0,
};

/// Holds freed poisoned slots out of reuse up to [`QUARANTINE_BYTES`] so stale references hit
/// poison under collection stress or verification.
struct Quarantine {
    slots: Vec<Bitmap>,
    queue: VecDeque<QuarantinedWord>,
    bytes: usize,
}

struct QuarantinedWord {
    page: u32,
    word: u32,
    bits: u64,
}

#[derive(Default)]
pub(crate) struct Swept {
    pub freed: u64,
    pub untenured_bytes: usize,
}

impl Space {
    pub fn new() -> Space {
        let mut reserved_bytes = RESERVED_BYTES;
        // First space takes `IMAGE_BASE`; later spaces or constrained address spaces reserve
        // anywhere and cannot load an image.
        let fixed = virtual_memory::reserve_at(IMAGE_BASE as *mut u8, RESERVED_BYTES);
        let base_mapping = loop {
            if let Some(mapping) = fixed.or_else(|| virtual_memory::reserve(reserved_bytes)) {
                break mapping;
            }
            if reserved_bytes == MINIMUM_RESERVED_BYTES {
                panic!(
                    "cannot reserve 1 GiB of address space for the R heap: {}",
                    std::io::Error::last_os_error()
                );
            }
            reserved_bytes /= 2;
        };
        // Align to a 2 MiB boundary so each commit covers whole transparent huge pages.
        let aligned = (base_mapping as usize).next_multiple_of(HUGE_PAGE_SIZE);
        let base = NonNull::new(aligned as *mut u8)
            .unwrap_or_else(|| panic!("mmap returned a null reservation"));
        Space {
            reservation: base_mapping,
            reserved_bytes,
            base,
            committed_pages: 0,
            page_count: 0,
            page_class: Vec::new(),
            live_slots: Vec::new(),
            total_live_slots: 0,
            marks: Vec::new(),
            tenured: Vec::new(),
            allocated: Vec::new(),
            finalizable: Vec::new(),
            interned: Vec::new(),
            cursors: [IDLE_CURSOR; CLASS_COUNT],
            parked_cursors: [IDLE_CURSOR; CLASS_COUNT],
            pretenuring: false,
            pretenured_pages: Vec::new(),
            available: Default::default(),
            empty_pages: Vec::new(),
            quarantine: None,
            touched: Vec::new(),
            marked_vector_cells: 0,
            sweeping: 0,
            tenured_vector_cells: 0,
            promote_bits: gc_bits::OLD,
            pinned: Vec::new(),
        }
    }

    #[inline(always)]
    pub fn allocate(&mut self, class: usize) -> Option<NonNull<u8>> {
        self.allocate_from_run(class).or_else(|| self.refill(class))
    }

    /// Allocates without calling out so interpreter fast paths stay frameless and leave refills to
    /// the slow path.
    #[inline(always)]
    pub fn allocate_from_run(&mut self, class: usize) -> Option<NonNull<u8>> {
        let cursor = &mut self.cursors[class];
        let slot = cursor.next;
        if slot == cursor.end {
            return None;
        }
        // SAFETY: `slot` lies inside a committed page's claimed run, never null.
        unsafe {
            cursor.next = slot.add(SLOT_SIZES[class]);
            Some(NonNull::new_unchecked(slot))
        }
    }

    #[cold]
    #[inline(never)]
    fn refill(&mut self, class: usize) -> Option<NonNull<u8>> {
        // Branch once per refill so the unquarantined claim loop stays free of quarantine checks.
        if self.quarantine.is_some() {
            self.refill_quarantined(class)
        } else {
            self.refill_from::<false>(class)
        }
    }

    #[cold]
    #[inline(never)]
    fn refill_quarantined(&mut self, class: usize) -> Option<NonNull<u8>> {
        self.refill_from::<true>(class)
    }

    #[inline(always)]
    fn refill_from<const QUARANTINE: bool>(&mut self, class: usize) -> Option<NonNull<u8>> {
        let slot_size = SLOT_SIZES[class];
        let slots = PAGE_SIZE / slot_size;
        loop {
            let cursor = self.cursors[class];
            if cursor.page != NO_PAGE {
                let page = cursor.page as usize;
                let held = if QUARANTINE {
                    self.quarantine
                        .as_ref()
                        .and_then(|quarantine| quarantine.slots.get(page))
                } else {
                    None
                };
                if let Some((start, end)) = claim_run(
                    &mut self.allocated[page],
                    held,
                    slots,
                    cursor.next_slot as usize,
                ) {
                    // SAFETY: claimed slots lie inside a committed page, with `start < end`.
                    unsafe {
                        let page_base = self.base.as_ptr().add(page * PAGE_SIZE);
                        let next = page_base.add(start * slot_size);
                        sanitizer::allow(next, (end - start) * slot_size);
                        self.cursors[class] = Cursor {
                            next: next.add(slot_size),
                            end: page_base.add(end * slot_size),
                            page: cursor.page,
                            next_slot: end as u32,
                        };
                        return NonNull::new(next);
                    }
                }
            }
            let page = match self.available[class].pop() {
                Some(page) => page,
                None => {
                    let page = match self.empty_pages.pop() {
                        Some(page) => page,
                        None => self.new_page()?,
                    };
                    self.page_class[page as usize] = class as u8;
                    page
                }
            };
            if self.pretenuring {
                self.pretenured_pages.push(page);
            } else {
                self.touched.push(page);
            }
            self.cursors[class] = Cursor {
                page,
                ..IDLE_CURSOR
            };
        }
    }

    fn commit_pages(&mut self, target_pages: usize) -> bool {
        if target_pages <= self.committed_pages {
            return true;
        }
        let max_pages = (self.reserved_bytes - HUGE_PAGE_SIZE) / PAGE_SIZE;
        if target_pages > max_pages {
            return false;
        }
        let delta = target_pages - self.committed_pages;
        // SAFETY: the range lies inside the reservation past every committed page.
        let committed = unsafe {
            virtual_memory::commit(
                self.base.as_ptr().add(self.committed_pages * PAGE_SIZE),
                delta * PAGE_SIZE,
            )
        };
        if committed {
            self.committed_pages = target_pages;
        }
        committed
    }

    fn new_page(&mut self) -> Option<u32> {
        if self.page_count == self.committed_pages {
            let max_pages = (self.reserved_bytes - HUGE_PAGE_SIZE) / PAGE_SIZE;
            let target = (self.committed_pages + COMMIT_PAGES).min(max_pages);
            if target == self.committed_pages || !self.commit_pages(target) {
                return None;
            }
        }
        let page = self.page_count;
        self.page_count += 1;
        self.page_class.push(EMPTY_PAGE);
        self.live_slots.push(0);
        for bitmaps in self.all_bitmaps_mut() {
            bitmaps.push([0; BITMAP_WORDS]);
        }
        if let Some(quarantine) = &mut self.quarantine {
            quarantine.slots.push([0; BITMAP_WORDS]);
        }
        Some(page as u32)
    }

    fn all_bitmaps_mut(&mut self) -> [&mut Vec<Bitmap>; 5] {
        [
            &mut self.marks,
            &mut self.tenured,
            &mut self.allocated,
            &mut self.finalizable,
            &mut self.interned,
        ]
    }

    #[inline]
    fn locate(&self, object: Sexp) -> Option<(usize, usize, u64)> {
        let offset = (object.as_ptr() as usize).wrapping_sub(self.base.as_ptr() as usize);
        let page = offset >> PAGE_SHIFT;
        let class = *self.page_class.get(page)?;
        let in_page = (offset & (PAGE_SIZE - 1)) as u64;
        let slot = (in_page * SLOT_INDEX_MULTIPLIERS[class as usize]) >> 32;
        Some((page, (slot >> 6) as usize, 1 << (slot & 63)))
    }

    #[inline(always)]
    unsafe fn slot_object(&self, page: usize, slot_size: usize, word: usize, bit: usize) -> Sexp {
        let offset = page * PAGE_SIZE + (word * 64 + bit) * slot_size;
        Sexp::from_non_null(self.base.add(offset).cast())
    }

    #[inline]
    pub unsafe fn is_marked(&self, object: Sexp) -> bool {
        match self.locate(object) {
            Some((page, word, bit)) => self.marks[page][word] & bit != 0,
            None => object.gc_bits() & gc_bits::MARK != 0,
        }
    }

    #[inline(always)]
    pub unsafe fn mark(&mut self, object: Sexp) -> bool {
        self.mark_slot::<false>(object).0
    }

    #[inline(always)]
    pub unsafe fn mark_beside_tenured(&mut self, object: Sexp) -> (bool, bool) {
        self.mark_slot::<true>(object)
    }

    /// Marks `object`, aging it when newly marked, and when `READ_TENURED` is true also returns
    /// whether it is tenured so callers avoid locating the slot twice.
    #[inline(always)]
    unsafe fn mark_slot<const READ_TENURED: bool>(&mut self, object: Sexp) -> (bool, bool) {
        let Some((page, word, bit)) = self.locate(object) else {
            let newly = self.mark_large(object);
            let tenured = READ_TENURED && object.gc_bits() & gc_bits::TENURED != 0;
            return (newly, tenured);
        };
        // `locate` checked `page` against `page_class`, which every bitmap matches in length.
        let marks = self.marks.get_unchecked_mut(page).get_unchecked_mut(word);
        let newly = *marks & bit == 0;
        if newly {
            *marks |= bit;
            if self.age(object) {
                *self.tenured.get_unchecked_mut(page).get_unchecked_mut(word) |= bit;
            }
        }
        let tenured =
            READ_TENURED && *self.tenured.get_unchecked(page).get_unchecked(word) & bit != 0;
        (newly, tenured)
    }

    #[inline(never)]
    unsafe fn mark_large(&mut self, object: Sexp) -> bool {
        if object.gc_bits() & gc_bits::MARK != 0 {
            return false;
        }
        object.set_gc_bit(gc_bits::MARK, true);
        self.age(object);
        true
    }

    #[inline(always)]
    unsafe fn age(&mut self, object: Sexp) -> bool {
        let bits = object.gc_bits();
        let promote = if bits & gc_bits::OLD == 0 {
            gc_bits::OLD
        } else {
            self.promote_bits
        };
        let tenured = promote & gc_bits::TENURED != 0;
        // Avoid dirtying the cache line when already promoted (common during major GC).
        if bits & promote != promote {
            object.set_gc_bit(promote, true);
        } else if !tenured && bits & gc_bits::TENURED != 0 {
            object.set_gc_bit(gc_bits::TENURED, false);
        }
        let cells = vector_cells(object);
        self.marked_vector_cells += cells;
        if tenured {
            self.tenured_vector_cells += cells;
        }
        tenured
    }

    pub fn set_finalizable(&mut self, object: Sexp) {
        if let Some((page, word, bit)) = self.locate(object) {
            self.finalizable[page][word] |= bit;
        }
    }

    pub fn set_interned(&mut self, object: Sexp) -> bool {
        match self.locate(object) {
            Some((page, word, bit)) => {
                self.interned[page][word] |= bit;
                true
            }
            None => false,
        }
    }

    pub fn unmarked_young_interned(&self) -> impl Iterator<Item = Sexp> + '_ {
        self.touched.iter().flat_map(move |&page| {
            let page = page as usize;
            let slot_size = SLOT_SIZES[self.page_class[page] as usize];
            (0..BITMAP_WORDS).flat_map(move |word| {
                set_bits(self.interned[page][word] & !self.marks[page][word]).map(move |bit| {
                    // SAFETY: an interned slot holds a string on a committed page.
                    unsafe { self.slot_object(page, slot_size, word, bit) }
                })
            })
        })
    }

    pub unsafe fn mark_young_interned(&mut self) {
        for index in 0..self.touched.len() {
            let page = self.touched[index] as usize;
            let slot_size = SLOT_SIZES[self.page_class[page] as usize];
            for word in 0..BITMAP_WORDS {
                let unmarked = self.interned[page][word] & !self.marks[page][word];
                for bit in set_bits(unmarked) {
                    let object = self.slot_object(page, slot_size, word, bit);
                    self.mark(object);
                }
            }
        }
    }

    pub unsafe fn tenure_all(&mut self) -> u64 {
        // Unused cursor tails count as allocated until released.
        self.release_cursors();
        let mut cells = 0;
        let promoted = gc_bits::OLD | gc_bits::TENURED;
        for page in 0..self.allocated.len() {
            let Some(&slot_size) = SLOT_SIZES.get(self.page_class[page] as usize) else {
                continue;
            };
            for word in 0..BITMAP_WORDS {
                let live = self.allocated[page][word];
                for bit in set_bits(live) {
                    let object = self.slot_object(page, slot_size, word, bit);
                    if object.gc_bits() & promoted != promoted {
                        object.set_gc_bit(promoted, true);
                    }
                    cells += vector_cells(object);
                }
                self.marks[page][word] |= live;
                self.tenured[page][word] |= live;
            }
        }
        cells
    }

    pub fn clear_marks(&mut self) {
        self.marks.fill([0; BITMAP_WORDS]);
    }

    pub fn forget_tenured(&mut self) {
        self.tenured.fill([0; BITMAP_WORDS]);
    }

    pub fn unmark_untenured(&mut self) {
        intersect_bitmaps(&mut self.marks, &self.tenured);
    }

    pub fn forget_dead_tenured(&mut self) {
        intersect_bitmaps(&mut self.tenured, &self.marks);
    }

    pub fn younger_old_bytes(&self) -> usize {
        (0..self.page_count)
            .filter_map(|page| {
                let &slot_size = SLOT_SIZES.get(self.page_class[page] as usize)?;
                let slots: u32 = self.marks[page]
                    .iter()
                    .zip(&self.tenured[page])
                    .map(|(marks, tenured)| (marks & !tenured).count_ones())
                    .sum();
                Some(slots as usize * slot_size)
            })
            .sum()
    }

    pub fn is_tenured_slot(&self, object: Sexp) -> Option<bool> {
        self.locate(object)
            .map(|(page, word, bit)| self.tenured[page][word] & bit != 0)
    }

    pub fn marked_objects(&self) -> impl Iterator<Item = Sexp> + '_ {
        (0..self.page_count).flat_map(move |page| {
            // Empty pages have no marks, so a zero fallback slot size is never used.
            let slot_size = SLOT_SIZES
                .get(self.page_class[page] as usize)
                .copied()
                .unwrap_or(0);
            self.marks[page]
                .iter()
                .enumerate()
                .flat_map(move |(word, &bits)| {
                    set_bits(bits).map(move |bit| {
                        // SAFETY: a marked slot holds an object on a committed page.
                        unsafe { self.slot_object(page, slot_size, word, bit) }
                    })
                })
        })
    }

    pub unsafe fn sweep_young(&mut self, swept: &mut Swept) -> isize {
        self.release_cursors();
        self.release_quarantine(QUARANTINE_BYTES);
        let touched = std::mem::take(&mut self.touched);
        let mut live_bytes = 0;
        for &page in &touched {
            live_bytes += self.sweep_page(page as usize, swept);
        }
        for &page in &touched {
            self.file_page(page);
        }
        self.touched = touched;
        self.touched.clear();
        self.reset_cursors();
        live_bytes
    }

    pub unsafe fn sweep_all(&mut self, swept: &mut Swept) -> usize {
        self.release_cursors();
        self.touched.clear();
        self.release_quarantine(QUARANTINE_BYTES);
        let mut live_bytes = 0;
        for page in 0..self.page_count {
            if self.page_class[page] != EMPTY_PAGE {
                self.sweep_page(page, swept);
                live_bytes +=
                    self.live_slots[page] as usize * SLOT_SIZES[self.page_class[page] as usize];
            }
        }
        self.refile_all_pages();
        self.reset_cursors();
        live_bytes
    }

    unsafe fn sweep_page(&mut self, page: usize, swept: &mut Swept) -> isize {
        // Two monomorphizations keep the release sweep loop free of poisoning stores through `self`.
        if cfg!(debug_assertions) || cfg!(sanitize = "address") || self.quarantine.is_some() {
            self.sweep_page_words::<true>(page, swept)
        } else {
            self.sweep_page_words::<false>(page, swept)
        }
    }

    #[inline(always)]
    unsafe fn sweep_page_words<const POISON: bool>(
        &mut self,
        page: usize,
        swept: &mut Swept,
    ) -> isize {
        let slot_size = SLOT_SIZES[self.page_class[page] as usize];
        let page_base = self.base.as_ptr().add(page * PAGE_SIZE);
        let mut live = 0;
        for word in 0..BITMAP_WORDS {
            let marks = self.marks[page][word];
            let dead = self.allocated[page][word] & !marks;
            if dead != 0 {
                for bit in set_bits(self.finalizable[page][word] & dead) {
                    drop_frame(self.slot_object(page, slot_size, word, bit));
                }
                self.finalizable[page][word] &= !dead;
                if POISON {
                    for bit in set_bits(dead) {
                        poison(
                            page_base.add((word * 64 + bit) * slot_size),
                            slot_size,
                            self.sweeping,
                        );
                    }
                    if let Some(quarantine) = &mut self.quarantine {
                        quarantine.slots[page][word] |= dead;
                        quarantine.queue.push_back(QuarantinedWord {
                            page: page as u32,
                            word: word as u32,
                            bits: dead,
                        });
                        quarantine.bytes += dead.count_ones() as usize * slot_size;
                    }
                }
                swept.freed += u64::from(dead.count_ones());
                swept.untenured_bytes +=
                    (dead & !self.tenured[page][word]).count_ones() as usize * slot_size;
            }
            self.allocated[page][word] = marks;
            self.interned[page][word] &= marks;
            live += marks.count_ones();
        }
        let before = self.live_slots[page] as isize;
        self.live_slots[page] = live as u16;
        self.total_live_slots = (self.total_live_slots as isize + live as isize - before) as usize;
        (live as isize - before) * slot_size as isize
    }

    fn file_page(&mut self, page: u32) {
        let index = page as usize;
        let class = self.page_class[index] as usize;
        if self.cursors[class].page == page {
            return;
        }
        let live = self.live_slots[index] as usize;
        if live == 0 && !self.holds_quarantined(index) {
            self.page_class[index] = EMPTY_PAGE;
            self.empty_pages.push(page);
        } else if live < PAGE_SIZE / SLOT_SIZES[class] {
            self.available[class].push(page);
        }
    }

    fn refile_all_pages(&mut self) {
        self.empty_pages.clear();
        for available in &mut self.available {
            available.clear();
        }
        for page in 0..self.page_count {
            if self.page_class[page] == EMPTY_PAGE {
                self.empty_pages.push(page as u32);
            } else {
                self.file_page(page as u32);
            }
        }
    }

    pub fn set_quarantine(&mut self, on: bool) {
        if on && self.quarantine.is_none() {
            self.quarantine = Some(Quarantine {
                slots: vec![[0; BITMAP_WORDS]; self.page_count],
                queue: VecDeque::new(),
                bytes: 0,
            });
        } else if !on {
            self.quarantine = None;
        }
    }

    pub fn quarantining(&self) -> bool {
        self.quarantine.is_some()
    }

    fn holds_quarantined(&self, page: usize) -> bool {
        self.quarantine
            .as_ref()
            .and_then(|quarantine| quarantine.slots.get(page))
            .is_some_and(|slots| slots.iter().any(|&word| word != 0))
    }

    /// Runs before each sweep so the quarantine keeps the previous sweep's dead slots in full.
    fn release_quarantine(&mut self, limit: usize) {
        let Some(quarantine) = &mut self.quarantine else {
            return;
        };
        while quarantine.bytes > limit {
            let Some(entry) = quarantine.queue.pop_front() else {
                break;
            };
            let page = entry.page as usize;
            if let Some(word) = quarantine
                .slots
                .get_mut(page)
                .and_then(|slots| slots.get_mut(entry.word as usize))
            {
                *word &= !entry.bits;
            }
            let slot_size = SLOT_SIZES[self.page_class[page] as usize];
            quarantine.bytes -= entry.bits.count_ones() as usize * slot_size;
        }
    }

    fn release_cursors(&mut self) {
        release_runs(&mut self.cursors, &mut self.allocated, self.base);
    }

    fn reset_cursors(&mut self) {
        for cursor in &mut self.cursors {
            if cursor.page != NO_PAGE {
                self.touched.push(cursor.page);
                *cursor = Cursor {
                    page: cursor.page,
                    ..IDLE_CURSOR
                };
            }
        }
    }

    /// Reads every dead object's header (one cache miss each), so only the profile summary calls it.
    pub fn count_dead_by_kind(&self, all: bool, by_kind: &mut [u64; 32]) {
        let mut count_page = |page: usize| {
            let slot_size = SLOT_SIZES[self.page_class[page] as usize];
            let page_base = self.base.as_ptr().wrapping_add(page * PAGE_SIZE);
            for word in 0..BITMAP_WORDS {
                for bit in set_bits(self.allocated[page][word] & !self.marks[page][word]) {
                    // SAFETY: an allocated slot on a committed page starts with its kind byte.
                    let kind = unsafe { *page_base.add((word * 64 + bit) * slot_size) };
                    if let Some(count) = by_kind.get_mut(usize::from(kind & 31)) {
                        *count += 1;
                    }
                }
            }
        };
        if all {
            (0..self.page_count)
                .filter(|&page| self.page_class[page] != EMPTY_PAGE)
                .for_each(&mut count_page);
        } else {
            self.touched
                .iter()
                .for_each(|&page| count_page(page as usize));
        }
    }

    pub fn live_slots(&self) -> usize {
        self.total_live_slots
    }

    pub fn base(&self) -> usize {
        self.base.as_ptr() as usize
    }

    /// Swaps to separate cursors so the inline allocation path is unchanged and pretenured objects
    /// never share a page with young ones.
    pub fn set_pretenuring(&mut self, on: bool) {
        if self.pretenuring != on {
            std::mem::swap(&mut self.cursors, &mut self.parked_cursors);
            self.pretenuring = on;
        }
    }

    pub fn has_pretenured(&self) -> bool {
        !self.pretenured_pages.is_empty()
    }

    /// Sets `OLD` without marking so [`Space::for_each_pretenured`] still visits these objects
    /// until [`Space::flush_pretenured`].
    pub unsafe fn age_pretenured(&mut self) -> u64 {
        debug_assert!(!self.pretenuring);
        release_runs(&mut self.parked_cursors, &mut self.allocated, self.base);
        self.parked_cursors = [IDLE_CURSOR; CLASS_COUNT];
        let mut cells = 0;
        self.for_each_pretenured(|object| {
            object.set_gc_bit(gc_bits::OLD, true);
            cells += vector_cells(object);
        });
        cells
    }

    pub fn for_each_pretenured(&self, mut visit: impl FnMut(Sexp)) {
        for &page in &self.pretenured_pages {
            let page = page as usize;
            let slot_size = SLOT_SIZES[self.page_class[page] as usize];
            for word in 0..BITMAP_WORDS {
                for bit in set_bits(self.allocated[page][word] & !self.marks[page][word]) {
                    // SAFETY: an allocated slot on a committed page holds an object.
                    visit(unsafe { self.slot_object(page, slot_size, word, bit) });
                }
            }
        }
    }

    pub fn flush_pretenured(&mut self) -> usize {
        let pages = std::mem::take(&mut self.pretenured_pages);
        let mut bytes = 0;
        for &page in &pages {
            let index = page as usize;
            let mut live = 0;
            for word in 0..BITMAP_WORDS {
                self.marks[index][word] |= self.allocated[index][word];
                live += self.marks[index][word].count_ones();
            }
            let added = live as usize - self.live_slots[index] as usize;
            self.live_slots[index] = live as u16;
            self.total_live_slots += added;
            bytes += added * SLOT_SIZES[self.page_class[index] as usize];
        }
        for &page in &pages {
            self.file_page(page);
        }
        self.pretenured_pages = pages;
        self.pretenured_pages.clear();
        bytes
    }

    pub fn at_image_base(&self) -> bool {
        self.base.as_ptr() as usize == IMAGE_BASE
    }

    pub fn digest_allocation(&self, digest: &mut crate::image::Digest) {
        digest.word(self.page_count as u64);
        for page in 0..self.page_count {
            digest.word(u64::from(self.page_class[page]));
            for &word in &self.allocated[page] {
                digest.word(word);
            }
        }
        for cursor in &self.cursors {
            for word in [
                cursor.next as u64,
                cursor.end as u64,
                u64::from(cursor.page),
                u64::from(cursor.next_slot),
            ] {
                digest.word(word);
            }
        }
    }

    pub fn write_image(&mut self, out: &mut Writer) -> &[u8] {
        self.release_cursors();
        self.cursors = [IDLE_CURSOR; CLASS_COUNT];
        out.u32(self.page_count as u32);
        out.bytes
            .extend_from_slice(&self.page_class[..self.page_count]);
        for &live in &self.live_slots[..self.page_count] {
            out.u16(live);
        }
        for bitmaps in [
            &self.marks,
            &self.tenured,
            &self.allocated,
            &self.finalizable,
            &self.interned,
        ] {
            for bitmap in &bitmaps[..self.page_count] {
                for &word in bitmap {
                    out.u64(word);
                }
            }
        }
        // SAFETY: the first `page_count` pages are committed.
        unsafe { std::slice::from_raw_parts(self.base.as_ptr(), self.page_count * PAGE_SIZE) }
    }

    pub fn free_ranges(&self) -> Vec<(usize, usize)> {
        let mut ranges = Vec::new();
        for page in 0..self.page_count {
            let Some(&slot_size) = SLOT_SIZES.get(self.page_class[page] as usize) else {
                ranges.push((page * PAGE_SIZE, PAGE_SIZE));
                continue;
            };
            let slots = PAGE_SIZE / slot_size;
            for slot in 0..slots {
                if self.allocated[page][slot / 64] & (1 << (slot % 64)) == 0 {
                    ranges.push((page * PAGE_SIZE + slot * slot_size, slot_size));
                }
            }
            let tail = slots * slot_size;
            if tail < PAGE_SIZE {
                ranges.push((page * PAGE_SIZE + tail, PAGE_SIZE - tail));
            }
        }
        ranges
    }

    pub fn is_empty_page(&self, page: usize) -> bool {
        self.page_class.get(page) == Some(&EMPTY_PAGE)
    }

    pub fn pin_allocated(&mut self) {
        // Unused cursor tails count as allocated, but nothing holds those slots yet.
        let mut pinned = self.allocated[..self.page_count].to_vec();
        for mut cursors in [self.cursors, self.parked_cursors] {
            release_runs(&mut cursors, &mut pinned, self.base);
        }
        self.pinned = pinned;
    }

    pub fn is_pinned(&self, object: Sexp) -> bool {
        self.locate(object).is_some_and(|(page, word, bit)| {
            self.pinned
                .get(page)
                .is_some_and(|bitmap| bitmap[word] & bit != 0)
        })
    }

    pub fn is_interned(&self, object: Sexp) -> bool {
        self.locate(object)
            .is_some_and(|(page, word, bit)| self.interned[page][word] & bit != 0)
    }

    pub fn is_allocated_object(&self, object: Sexp) -> Option<bool> {
        self.slot_at(object)
            .map(|(start, _, allocated)| start == object.as_ptr() as usize && allocated)
    }

    pub fn slot_at(&self, object: Sexp) -> Option<(usize, usize, bool)> {
        let (page, word, bit) = self.locate(object)?;
        let address = object.as_ptr() as usize;
        let offset = address.wrapping_sub(self.base.as_ptr() as usize);
        let slot_size = SLOT_SIZES[self.page_class[page] as usize];
        let start = address - (offset & (PAGE_SIZE - 1)) % slot_size;
        Some((start, slot_size, self.allocated[page][word] & bit != 0))
    }

    pub fn holds(&self, object: Sexp) -> bool {
        self.locate(object).is_some()
    }

    /// Moves small, marked, unpinned objects of `order` into slots laid out in that order,
    /// returning each `(from, to)` pair while preserving all per-slot GC bitmaps.
    pub unsafe fn compact_for_image(&mut self, order: &[Sexp]) -> Vec<(Sexp, Sexp)> {
        self.release_cursors();
        release_runs(&mut self.parked_cursors, &mut self.allocated, self.base);
        self.cursors = [IDLE_CURSOR; CLASS_COUNT];
        self.parked_cursors = [IDLE_CURSOR; CLASS_COUNT];
        self.pretenuring = false;
        self.pretenured_pages.clear();
        self.touched.clear();
        struct Moved {
            from: Sexp,
            class: usize,
            start: usize,
            tenured: bool,
            interned: bool,
            finalizable: bool,
        }
        let mut saved: Vec<u8> = Vec::new();
        let mut moving: Vec<Moved> = Vec::with_capacity(order.len());
        for &object in order {
            let Some((page, word, bit)) = self.locate(object) else {
                continue;
            };
            if self.marks[page][word] & bit == 0 || self.is_pinned(object) {
                continue;
            }
            let class = self.page_class[page] as usize;
            let start = saved.len();
            saved.extend_from_slice(std::slice::from_raw_parts(
                object.as_ptr().cast::<u8>(),
                SLOT_SIZES[class],
            ));
            moving.push(Moved {
                from: object,
                class,
                start,
                tenured: self.tenured[page][word] & bit != 0,
                interned: self.interned[page][word] & bit != 0,
                finalizable: self.finalizable[page][word] & bit != 0,
            });
            for bitmap in self.all_bitmaps_mut() {
                bitmap[page][word] &= !bit;
            }
            self.live_slots[page] -= 1;
        }
        // Pages that keep an object keep their class; emptied pages are free for any class.
        let mut holes: [Vec<u32>; CLASS_COUNT] = Default::default();
        let mut free_pages = VecDeque::new();
        for page in 0..self.page_count {
            if self.live_slots[page] == 0 {
                self.page_class[page] = EMPTY_PAGE;
                free_pages.push_back(page as u32);
            } else {
                holes[self.page_class[page] as usize].push(page as u32);
            }
        }
        for pages in &mut holes {
            pages.reverse();
        }
        let mut current: [Option<(u32, usize)>; CLASS_COUNT] = [None; CLASS_COUNT];
        let mut moves = Vec::with_capacity(moving.len());
        for moved in &moving {
            let class = moved.class;
            let slots = PAGE_SIZE / SLOT_SIZES[class];
            let (page, slot) = loop {
                if let Some((page, from)) = current[class] {
                    let bitmap = &self.allocated[page as usize];
                    if let Some(slot) =
                        (from..slots).find(|&slot| bitmap[slot / 64] & (1 << (slot % 64)) == 0)
                    {
                        break (page, slot);
                    }
                }
                let page = match holes[class].pop() {
                    Some(page) => page,
                    None => {
                        let page = free_pages
                            .pop_front()
                            .or_else(|| self.new_page())
                            .unwrap_or_else(|| panic!("no page is left to compact the image into"));
                        self.page_class[page as usize] = class as u8;
                        page
                    }
                };
                current[class] = Some((page, 0));
            };
            current[class] = Some((page, slot + 1));
            let (index, word, bit) = (page as usize, slot / 64, 1u64 << (slot % 64));
            let to = self
                .base
                .as_ptr()
                .add(index * PAGE_SIZE + slot * SLOT_SIZES[class]);
            sanitizer::allow(to, SLOT_SIZES[class]);
            std::ptr::copy_nonoverlapping(saved.as_ptr().add(moved.start), to, SLOT_SIZES[class]);
            self.allocated[index][word] |= bit;
            self.marks[index][word] |= bit;
            if moved.tenured {
                self.tenured[index][word] |= bit;
            }
            if moved.interned {
                self.interned[index][word] |= bit;
            }
            if moved.finalizable {
                self.finalizable[index][word] |= bit;
            }
            self.live_slots[index] += 1;
            moves.push((
                moved.from,
                Sexp::from_non_null(NonNull::new_unchecked(to).cast()),
            ));
        }
        // Drop trailing empty pages down to what a loading process already holds.
        let mut page_count = self.page_count;
        while page_count > self.pinned.len() && self.page_class[page_count - 1] == EMPTY_PAGE {
            page_count -= 1;
        }
        self.page_count = page_count;
        self.page_class.truncate(page_count);
        self.live_slots.truncate(page_count);
        for bitmaps in self.all_bitmaps_mut() {
            bitmaps.truncate(page_count);
        }
        self.total_live_slots = self.live_slots.iter().map(|&live| live as usize).sum();
        self.refile_all_pages();
        moves
    }

    pub unsafe fn load_image(
        &mut self,
        input: &mut Reader<'_>,
        held: &[Sexp],
        fill: Fill<'_>,
    ) -> Result<(), ImageError> {
        let page_count = input.u32()? as usize;
        if page_count < self.page_count
            || page_count * PAGE_SIZE > self.reserved_bytes - HUGE_PAGE_SIZE
        {
            return Err(ImageError::Invalid(
                "its pages do not fit the heap".to_owned(),
            ));
        }
        let page_class = input.take(page_count)?.to_vec();
        if page_class
            .iter()
            .any(|&class| class != EMPTY_PAGE && class as usize >= CLASS_COUNT)
        {
            return Err(ImageError::Invalid(
                "a page has an unknown size class".to_owned(),
            ));
        }
        let mut live_slots = Vec::with_capacity(page_count);
        for _ in 0..page_count {
            live_slots.push(input.u16()?);
        }
        let mut bitmaps: [Vec<Bitmap>; 5] = Default::default();
        for bitmap in &mut bitmaps {
            let bytes = input.take(page_count * size_of::<Bitmap>())?;
            bitmap.reserve_exact(page_count);
            for page in bytes.as_chunks::<{ size_of::<Bitmap>() }>().0 {
                let mut words = [0u64; BITMAP_WORDS];
                for (word, bytes) in words.iter_mut().zip(page.as_chunks::<8>().0) {
                    *word = u64::from_le_bytes(*bytes);
                }
                bitmap.push(words);
            }
        }
        for &object in held {
            let offset = (object.as_ptr() as usize).wrapping_sub(self.base.as_ptr() as usize);
            let page = offset / PAGE_SIZE;
            let allocated = page < page_count
                && SLOT_SIZES
                    .get(page_class[page] as usize)
                    .is_some_and(|&slot_size| {
                        let slot = offset % PAGE_SIZE / slot_size;
                        bitmaps[2][page][slot / 64] & (1 << (slot % 64)) != 0
                    });
            if !allocated {
                return Err(ImageError::Mismatch(
                    "the process holds an object the image does not".to_owned(),
                ));
            }
        }
        let needed = page_count.next_multiple_of(COMMIT_PAGES);
        if !self.commit_pages(needed) {
            return Err(ImageError::Heap(crate::HeapError::CannotAllocate {
                bytes: needed * PAGE_SIZE,
            }));
        }
        // Image pages replace every frame currently held in these pages.
        self.drop_frames();
        // Fill non-empty runs back-to-back; clear only empty pages already touched by this heap.
        let used = self.page_count;
        let mut stored = 0;
        let mut page = 0;
        while page < page_count {
            let empty = page_class[page] == EMPTY_PAGE;
            let end = (page..page_count)
                .find(|&next| (page_class[next] == EMPTY_PAGE) != empty)
                .unwrap_or(page_count);
            let memory = std::slice::from_raw_parts_mut(
                self.base.as_ptr().add(page * PAGE_SIZE),
                (end - page) * PAGE_SIZE,
            );
            if !empty {
                fill(memory, stored)?;
                stored += memory.len();
            } else if page < used {
                memory[..(end.min(used) - page) * PAGE_SIZE].fill(0);
            }
            page = end;
        }
        let [marks, tenured, allocated, finalizable, interned] = bitmaps;
        self.page_count = page_count;
        self.page_class = page_class;
        self.total_live_slots = live_slots.iter().map(|&live| live as usize).sum();
        self.live_slots = live_slots;
        self.marks = marks;
        self.tenured = tenured;
        self.allocated = allocated;
        self.finalizable = finalizable;
        self.interned = interned;
        self.cursors = [IDLE_CURSOR; CLASS_COUNT];
        if self.quarantine.is_some() {
            self.set_quarantine(false);
            self.set_quarantine(true);
        }
        self.touched.clear();
        self.refile_all_pages();
        self.marked_vector_cells = 0;
        self.tenured_vector_cells = 0;
        self.promote_bits = gc_bits::OLD;
        Ok(())
    }

    pub fn page_count(&self) -> usize {
        self.page_count
    }

    pub fn slot_index(&self, large: impl Iterator<Item = Sexp>) -> SlotIndex {
        let mut first_slot = Vec::with_capacity(self.page_count);
        let mut slots = 0;
        for &class in &self.page_class[..self.page_count] {
            first_slot.push(slots as u32);
            if let Some(size) = SLOT_SIZES.get(class as usize) {
                slots += PAGE_SIZE / size;
            }
        }
        let mut large: Vec<usize> = large.map(|object| object.as_ptr() as usize).collect();
        large.sort_unstable();
        SlotIndex {
            base: self.base.as_ptr() as usize,
            page_class: self.page_class[..self.page_count].to_vec(),
            first_slot,
            slots,
            large,
        }
    }

    fn drop_frames(&mut self) {
        for page in 0..self.page_count {
            let Some(&slot_size) = SLOT_SIZES.get(self.page_class[page] as usize) else {
                continue;
            };
            for word in 0..BITMAP_WORDS {
                for bit in set_bits(self.finalizable[page][word]) {
                    // SAFETY: every set finalizable bit names a live environment whose frame is owned.
                    unsafe { drop_frame(self.slot_object(page, slot_size, word, bit)) };
                }
            }
            self.finalizable[page] = [0; BITMAP_WORDS];
        }
    }
}

impl Drop for Space {
    fn drop(&mut self) {
        self.drop_frames();
        // SAFETY: unmapped once after every frame is dropped.
        if !unsafe { virtual_memory::release(self.reservation, self.reserved_bytes) } {
            panic!(
                "cannot release the R heap's address space: {}",
                std::io::Error::last_os_error()
            );
        }
    }
}

/// Dense numbering of every space slot and large object at a snapshot in time, for the image writer.
pub(crate) struct SlotIndex {
    base: usize,
    page_class: Vec<u8>,
    first_slot: Vec<u32>,
    slots: usize,
    large: Vec<usize>,
}

impl SlotIndex {
    pub fn len(&self) -> usize {
        self.slots + self.large.len()
    }

    #[inline]
    pub fn of(&self, object: Sexp) -> Option<usize> {
        let address = object.as_ptr() as usize;
        let offset = address.wrapping_sub(self.base);
        let page = offset >> PAGE_SHIFT;
        if let Some(&class) = self.page_class.get(page) {
            let multiplier = *SLOT_INDEX_MULTIPLIERS.get(class as usize)?;
            let slot = ((offset & (PAGE_SIZE - 1)) as u64 * multiplier) >> 32;
            return Some(self.first_slot[page] as usize + slot as usize);
        }
        let position = self.large.binary_search(&address).ok()?;
        Some(self.slots + position)
    }

    pub fn set(&self) -> SlotSet<'_> {
        SlotSet {
            index: self,
            words: vec![0; self.len().div_ceil(64)],
        }
    }
}

pub(crate) struct SlotSet<'a> {
    index: &'a SlotIndex,
    words: Vec<u64>,
}

impl SlotSet<'_> {
    pub fn insert(&mut self, object: Sexp) -> bool {
        let Some(number) = self.index.of(object) else {
            return false;
        };
        let (word, bit) = (number / 64, 1u64 << (number % 64));
        let absent = self.words[word] & bit == 0;
        self.words[word] |= bit;
        absent
    }

    pub fn contains(&self, object: Sexp) -> bool {
        self.index
            .of(object)
            .is_some_and(|number| self.words[number / 64] & (1 << (number % 64)) != 0)
    }
}

fn intersect_bitmaps(target: &mut [Bitmap], mask: &[Bitmap]) {
    for (target_page, mask_page) in target.iter_mut().zip(mask) {
        for (target_word, mask_word) in target_page.iter_mut().zip(mask_page) {
            *target_word &= mask_word;
        }
    }
}

unsafe fn drop_frame(object: Sexp) {
    if object.kind() == SexpType::Environment && object.flags() & flag_bits::ALTREP == 0 {
        std::ptr::drop_in_place::<Frame>(object.frame_ptr());
    }
}

/// Overwrites a freed slot with [`POISON`] under [`POISONED_KIND`], clears GC bits so a stale
/// reference never looks marked, stamps `collection` at [`FREED_BY_OFFSET`], and ASan-poisons past
/// the first word (keeping the kind byte readable for diagnostics).
pub(crate) unsafe fn poison(object: *mut u8, bytes: usize, collection: u64) {
    std::ptr::write_bytes(object, POISON, bytes);
    *object = POISONED_KIND;
    *object.add(1) = 0;
    object.add(FREED_BY_OFFSET).cast::<u64>().write(collection);
    sanitizer::forbid(object.add(FREED_BY_OFFSET), bytes - FREED_BY_OFFSET);
}

/// Tells ASan when mmap'd heap slots are freed or reused, since ASan otherwise considers the
/// entire reservation addressable.
#[cfg(sanitize = "address")]
pub(crate) mod sanitizer {
    unsafe extern "C" {
        fn __asan_poison_memory_region(address: *const u8, bytes: usize);
        fn __asan_unpoison_memory_region(address: *const u8, bytes: usize);
    }

    pub unsafe fn forbid(address: *const u8, bytes: usize) {
        __asan_poison_memory_region(address, bytes);
    }

    pub unsafe fn allow(address: *const u8, bytes: usize) {
        __asan_unpoison_memory_region(address, bytes);
    }
}

#[cfg(not(sanitize = "address"))]
pub(crate) mod sanitizer {
    #[inline(always)]
    pub unsafe fn forbid(_address: *const u8, _bytes: usize) {}

    #[inline(always)]
    pub unsafe fn allow(_address: *const u8, _bytes: usize) {}
}

#[inline(always)]
fn claim_run(
    allocated: &mut Bitmap,
    held: Option<&Bitmap>,
    slots: usize,
    from: usize,
) -> Option<(usize, usize)> {
    let words = slots.div_ceil(64);
    let free_in = |allocated: &Bitmap, word: usize| {
        !(allocated[word] | held.map_or(0, |held| held[word])) & valid_slots(slots, word)
    };
    let mut word = from / 64;
    let (start, mut free) = loop {
        if word >= words {
            return None;
        }
        let mut free = free_in(allocated, word);
        if word == from / 64 {
            free &= u64::MAX << (from % 64);
        }
        if free != 0 {
            break (word * 64 + free.trailing_zeros() as usize, free);
        }
        word += 1;
    };
    let mut end = start;
    loop {
        let bit = end % 64;
        let run = (free >> bit).trailing_ones() as usize;
        allocated[end / 64] |= run_mask(bit, run);
        end += run;
        if bit + run < 64 || end / 64 >= words {
            break;
        }
        free = free_in(allocated, end / 64);
        if free & 1 == 0 {
            break;
        }
    }
    Some((start, end))
}

fn release_runs(cursors: &mut [Cursor; CLASS_COUNT], allocated: &mut [Bitmap], base: NonNull<u8>) {
    for (class, cursor) in cursors.iter_mut().enumerate() {
        if cursor.page != NO_PAGE && cursor.next != cursor.end {
            let page = cursor.page as usize;
            let page_base = base.as_ptr() as usize + page * PAGE_SIZE;
            let slot_size = SLOT_SIZES[class];
            let mut slot = (cursor.next as usize - page_base) / slot_size;
            let end = (cursor.end as usize - page_base) / slot_size;
            if let Some(bitmap) = allocated.get_mut(page) {
                while slot < end {
                    let bit = slot % 64;
                    let run = (64 - bit).min(end - slot);
                    if let Some(word) = bitmap.get_mut(slot / 64) {
                        *word &= !run_mask(bit, run);
                    }
                    slot += run;
                }
            }
            cursor.end = cursor.next;
        }
    }
}

fn run_mask(bit: usize, run: usize) -> u64 {
    if run == 64 {
        u64::MAX
    } else {
        ((1u64 << run) - 1) << bit
    }
}

/// 8-byte vector cells for GNU R's `Vcells`: small vectors count their whole slot past the header
/// (matching GNU R and avoiding length arithmetic on mark); ALTREP data lives in children.
#[inline]
pub(crate) unsafe fn vector_cells(object: Sexp) -> u64 {
    let kind = object.kind();
    let Some(element) = kind.element_size() else {
        return 0;
    };
    if object.is_altrep() {
        return 0;
    }
    if let Some(&cells) = SLOT_VECTOR_CELLS.get(object.size_class() as usize) {
        return cells;
    }
    let elements = object.length() as usize + usize::from(kind == SexpType::Char);
    (elements * element).div_ceil(8) as u64
}

const SLOT_VECTOR_CELLS: [u64; CLASS_COUNT] = {
    let mut cells = [0u64; CLASS_COUNT];
    let mut class = 0;
    while class < CLASS_COUNT {
        cells[class] = ((SLOT_SIZES[class] - size_of::<VectorObject>()) / 8) as u64;
        class += 1;
    }
    cells
};

fn valid_slots(slots: usize, word: usize) -> u64 {
    match slots.saturating_sub(word * 64) {
        0 => 0,
        remaining if remaining >= 64 => u64::MAX,
        remaining => (1u64 << remaining) - 1,
    }
}

fn set_bits(mut bits: u64) -> impl Iterator<Item = usize> {
    std::iter::from_fn(move || {
        if bits == 0 {
            return None;
        }
        let bit = bits.trailing_zeros() as usize;
        bits &= bits - 1;
        Some(bit)
    })
}

/// LeakSanitizer does not scan mmap'd heap pages, so frame buffers owned by live environments
/// would read as leaked during fuzzing.
#[cfg(fuzzing)]
#[unsafe(no_mangle)]
pub extern "C" fn __lsan_default_options() -> *const std::ffi::c_char {
    c"detect_leaks=0".as_ptr()
}

#[cfg(unix)]
pub(crate) mod virtual_memory {
    pub fn reserve(bytes: usize) -> Option<*mut u8> {
        reserve_raw(std::ptr::null_mut(), bytes, false)
    }

    pub fn reserve_at(start: *mut u8, bytes: usize) -> Option<*mut u8> {
        reserve_raw(start, bytes, true)
    }

    fn reserve_raw(start: *mut u8, bytes: usize, fixed: bool) -> Option<*mut u8> {
        let mut flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if fixed {
            flags |= libc::MAP_FIXED_NOREPLACE;
        }
        // SAFETY: anonymous `PROT_NONE` mapping reserves address space only.
        let mapping = unsafe { libc::mmap(start.cast(), bytes, libc::PROT_NONE, flags, -1, 0) };
        if mapping == libc::MAP_FAILED {
            return None;
        }
        if fixed && mapping.cast() != start {
            // SAFETY: fresh mapping placed at the wrong address is unmapped immediately.
            unsafe { libc::munmap(mapping, bytes) };
            return None;
        }
        // SAFETY: advisory hint on the fresh mapping.
        #[cfg(target_os = "linux")]
        unsafe {
            libc::madvise(mapping, bytes, libc::MADV_HUGEPAGE);
        }
        Some(mapping.cast())
    }

    pub unsafe fn commit(start: *mut u8, bytes: usize) -> bool {
        libc::mprotect(start.cast(), bytes, libc::PROT_READ | libc::PROT_WRITE) == 0
    }

    pub unsafe fn release(start: *mut u8, bytes: usize) -> bool {
        libc::munmap(start.cast(), bytes) == 0
    }
}

#[cfg(windows)]
pub(crate) mod virtual_memory {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc,
        VirtualFree,
    };

    pub fn reserve(bytes: usize) -> Option<*mut u8> {
        // SAFETY: reserving without committing maps nothing.
        let start = unsafe { VirtualAlloc(std::ptr::null(), bytes, MEM_RESERVE, PAGE_NOACCESS) };
        (!start.is_null()).then_some(start.cast())
    }

    pub fn reserve_at(start: *mut u8, bytes: usize) -> Option<*mut u8> {
        // SAFETY: reserving without committing maps nothing.
        let mapping = unsafe { VirtualAlloc(start.cast(), bytes, MEM_RESERVE, PAGE_NOACCESS) };
        (mapping.cast() == start).then_some(start)
    }

    pub unsafe fn commit(start: *mut u8, bytes: usize) -> bool {
        !VirtualAlloc(start.cast(), bytes, MEM_COMMIT, PAGE_READWRITE).is_null()
    }

    /// `MEM_RELEASE` takes size 0 to free the whole reservation.
    pub unsafe fn release(start: *mut u8, _bytes: usize) -> bool {
        VirtualFree(start.cast(), 0, MEM_RELEASE) != 0
    }
}
