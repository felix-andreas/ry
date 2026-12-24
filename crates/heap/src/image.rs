//! Start-up heap images: snapshots of a heap's small-object pages (at [`crate::space::IMAGE_BASE`])
//! and large objects (at [`IMAGE_LARGE_BASE`]) that another process of the same build loads in
//! place without pointer relocation.
//!
//! Two invariants make loading without relocation sound:
//! - **Same starting state:** [`Heap::image_precondition`] digests the allocation state before
//!   start-up so every object the loading heap already holds sits at the same address in the image.
//! - **No process-local addresses in pages:** spilled frames, external pointers, and native-address
//!   fixed objects (primitives, ALTREP class tables) are cleared in the written pages and restored
//!   by the loader for its own process.

use {
    crate::{
        Heap, HeapError, bump_symbol_epoch,
        env::{Frame, FrameImage, HashTable},
        object::{ExternalPtrObject, Header, Sexp, SexpType, Shape, flag_bits, gp, holds_handles},
        space::{IMAGE_LARGE_BASE, PAGE_SIZE, SlotIndex, virtual_memory},
        strings,
    },
    rustc_hash::FxHashSet,
    std::{borrow::Cow, ffi::c_void, fmt},
};

const MAGIC: &[u8; 8] = b"RYHEAP\x00\x03";

pub struct Fixed<'a> {
    pub primitives: &'a [Sexp],
    pub extra: &'a [Sexp],
}

#[derive(Default)]
pub struct Relocation {
    pub prefixes: Vec<(Vec<u8>, Vec<u8>)>,
}

impl Relocation {
    pub fn apply<'t>(&self, text: &'t [u8], bits: u16) -> (Cow<'t, [u8]>, u16) {
        for (from, to) in &self.prefixes {
            if !under(from, text) || from == to {
                continue;
            }
            let moved = [to.as_slice(), &text[from.len()..]].concat();
            // A path keeps its encoding marks unless the new prefix is non-ASCII, which makes it UTF-8.
            let bits = if to.is_ascii() {
                bits
            } else {
                (bits & !(gp::ASCII | gp::ENCODING | gp::CACHED)) | gp::UTF8
            };
            return (Cow::Owned(moved), bits);
        }
        (Cow::Borrowed(text), bits)
    }
}

fn under(prefix: &[u8], text: &[u8]) -> bool {
    text.strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.first() == Some(&b'/'))
}

#[derive(Debug)]
pub enum ImageError {
    Unsupported(String),
    Invalid(String),
    Mismatch(String),
    Heap(HeapError),
}

impl fmt::Display for ImageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ImageError::Unsupported(message) | ImageError::Mismatch(message) => {
                write!(formatter, "{message}")
            }
            ImageError::Invalid(message) => write!(formatter, "the image is invalid: {message}"),
            ImageError::Heap(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for ImageError {}

impl From<HeapError> for ImageError {
    fn from(error: HeapError) -> ImageError {
        ImageError::Heap(error)
    }
}

pub struct HeapImage {
    pub metadata: Vec<u8>,
    pages: Vec<u64>,
    large: Vec<u64>,
    ids: Vec<u64>,
    numbering: u64,
}

pub struct ImageOrder<'a> {
    pub numbering: u64,
    pub ids: &'a [u32],
}

impl HeapImage {
    pub fn ids(&self) -> &[u8] {
        words_as_bytes(&self.ids)
    }

    pub fn numbering(&self) -> u64 {
        self.numbering
    }

    pub fn pages(&self) -> &[u8] {
        words_as_bytes(&self.pages)
    }

    pub fn large(&self) -> &[u8] {
        words_as_bytes(&self.large)
    }
}

fn words_as_bytes(words: &[u64]) -> &[u8] {
    // SAFETY: any initialized `u64` is eight initialized bytes.
    unsafe { std::slice::from_raw_parts(words.as_ptr().cast(), words.len() * 8) }
}

pub type Fill<'a> = &'a mut dyn FnMut(&mut [u8], usize) -> Result<(), ImageError>;

pub(crate) struct Digest(u64);

impl Digest {
    const SEED: u64 = 0x9e37_79b9_7f4a_7c15;

    pub(crate) fn new() -> Digest {
        Digest(Digest::SEED)
    }

    pub(crate) fn word(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(26) ^ word).wrapping_mul(Digest::SEED);
    }

    pub(crate) fn finish(&self) -> u64 {
        self.0
    }
}

struct ListedFrame {
    env: Sexp,
    image: FrameImage,
}

impl Heap {
    pub unsafe fn image_precondition(&self, fixed: &Fixed<'_>) -> u64 {
        let mut digest = Digest::new();
        self.space.digest_allocation(&mut digest);
        let (layouts, tags) = self.layouts.counts();
        for count in [
            self.large.len(),
            self.strings.len(),
            self.symbols.len(),
            self.roots.precious.len(),
            self.roots.globals.entries.len(),
            self.weak_refs.len(),
            layouts,
            tags,
        ] {
            digest.word(count as u64);
        }
        for object in self.fixed_objects(fixed) {
            digest.word(object.as_ptr() as u64);
        }
        digest.finish()
    }

    fn fixed_objects(&self, fixed: &Fixed<'_>) -> Vec<Sexp> {
        self.known
            .all()
            .into_iter()
            .chain(fixed.primitives.iter().copied())
            .chain(fixed.extra.iter().copied())
            .collect()
    }

    pub fn image_memory(&self) -> [std::ops::Range<usize>; 2] {
        let base = self.space.base();
        [
            base..base + self.space.page_count() * PAGE_SIZE,
            self.image_large.clone(),
        ]
    }

    pub fn pin_for_image(&mut self) {
        self.space.pin_allocated();
    }

    /// Writes a compacted heap image; leaves this heap fit only to be dropped or exited from.
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn write_image(
        &mut self,
        fixed: &Fixed<'_>,
        precondition: u64,
        roots: &[Sexp],
        order: Option<ImageOrder<'_>>,
        prefixes: &[Vec<u8>],
        replace: &dyn Fn(Sexp) -> Option<Sexp>,
        address: &mut dyn FnMut(Sexp) -> Option<u64>,
    ) -> Result<HeapImage, ImageError> {
        let unsupported = |message: &str| Err(ImageError::Unsupported(message.to_owned()));
        if !self.space.at_image_base() {
            return unsupported("the heap does not start at the image address");
        }
        if self.inhibit > 0 {
            return unsupported("collection is inhibited");
        }
        let fixed_objects = self.fixed_objects(fixed);
        let mut roots = roots.to_vec();
        let keep = |roots: &[Sexp]| [fixed_objects.as_slice(), roots].concat();

        self.collect_for_image(&keep(&roots));
        self.retire_escaped();
        let nil = self.known.nil;
        for object in self.live_objects() {
            object.for_each_handle_field(|field| {
                if let Some(replacement) = replace(*field) {
                    *field = replacement;
                }
            });
            // Weak-pair caches may hold dead entries, so clear them in the image.
            if object.kind().shape() == Shape::Vector
                && holds_handles(object.kind())
                && object.flags() & flag_bits::WEAK_PAIRS != 0
            {
                for index in 0..object.length() as usize {
                    object.set_element_unbarriered(index, nil);
                }
            }
        }
        self.forward_roots(&mut roots, replace);
        for symbol in self.symbols.values() {
            // Stamps saved in compiled code must not match after a load.
            bump_symbol_epoch(&mut self.enclosure_epoch, *symbol);
            symbol.reset_symbol_caches();
        }
        self.collect_for_image(&keep(&roots));
        if !self.ready_to_finalize.is_empty() {
            // Finalizers left pending by start-up are not run by the loading process either.
            self.ready_to_finalize.clear();
            self.collect_for_image(&keep(&roots));
        }
        self.promote_young();
        // Zero trailing capacity, cards, and slot padding so identical sessions produce equal bytes.
        for object in self.live_objects() {
            let kind = object.kind();
            if kind.shape() == Shape::Vector
                && !object.is_altrep()
                && let Some(element) = kind.element_size()
            {
                let elements = object.length() as usize + usize::from(kind == SexpType::Char);
                let used = object.data() as usize + elements * element;
                let end = object.as_ptr() as usize + self.size_of(object);
                if used < end {
                    std::ptr::write_bytes(used as *mut u8, 0, end - used);
                }
            }
        }

        let mut out = Writer::default();
        out.bytes.extend_from_slice(MAGIC);
        out.u64(precondition);
        // Numbered before anything moves so `index` names each object by its pre-compaction address.
        let index = self.space.slot_index(self.large.iter().copied());
        let mut ids = self.number_for_image(&index, &fixed_objects, &roots);
        let mut numbering = Digest::new();
        numbering.word(ids.len() as u64);
        for &object in &ids {
            numbering.word(self.size_of(object) as u64);
        }
        let numbering = numbering.finish();
        let order = match order {
            Some(order) if order.numbering != numbering => {
                return Err(ImageError::Mismatch(format!(
                    "the layout order was recorded for objects numbered {:016x}, and this heap's are numbered {numbering:016x}",
                    order.numbering
                )));
            }
            Some(order) => order.ids,
            None => &[],
        };
        let mut ranked: Vec<Sexp> = Vec::with_capacity(ids.len());
        let mut placed = vec![false; ids.len()];
        for id in order.iter().copied().chain(0..ids.len() as u32) {
            if let Some(seen) = placed.get_mut(id as usize)
                && !*seen
            {
                *seen = true;
                ranked.push(ids[id as usize]);
            }
        }
        self.compact_small_objects(&index, &ranked, &fixed_objects, &mut roots, &mut ids);
        let large = self.move_large_objects(&index, &ranked, &mut roots, &mut ids)?;
        out.u64(IMAGE_LARGE_BASE as u64);
        out.u64(large.len() as u64 * 8);
        let mut large_objects: Vec<u64> = self
            .large
            .iter()
            .map(|object| object.as_ptr() as u64)
            .collect();
        large_objects.sort_unstable();
        out.u64s(&large_objects);

        let live = self.live_objects();
        let mut frames: Vec<ListedFrame> = Vec::new();
        let mut external: Vec<(Sexp, u64)> = Vec::new();
        for &object in &live {
            if object.is_altrep() {
                continue;
            }
            match object.kind().shape() {
                Shape::Environment if (*object.frame_ptr()).owns_memory() => {
                    frames.push(ListedFrame {
                        env: object,
                        image: (*object.frame_ptr()).image(),
                    });
                }
                Shape::ExternalPtr if !object.external_address().is_null() => {
                    match address(object) {
                        Some(token) if token != 0 => external.push((object, token)),
                        _ => {
                            return unsupported(
                                "an external pointer holds an address that cannot be carried",
                            );
                        }
                    }
                }
                Shape::WeakRef if object.weak_c_finalizer() != 0 => {
                    return unsupported("a weak reference has a C finalizer");
                }
                _ => {}
            }
        }
        let relocatable = self.relocatable_strings(&live, prefixes);

        let base = self.space.base();
        let kept: Vec<(usize, usize)> = fixed_objects
            .iter()
            .copied()
            .filter(|&object| keeps_contents(object))
            .map(|object| (object.as_ptr() as usize - base, self.size_of(object)))
            .collect();
        let page_bytes = self.space.write_image(&mut out);
        let (source, page_length) = (page_bytes.as_ptr(), page_bytes.len());
        let mut pages = vec![0u64; page_length / 8];
        let copy = pages.as_mut_ptr().cast::<u8>();
        // Skip free slots rather than reading and zeroing them so ASan poisoned slots stay unread.
        let mut copied = 0;
        for (start, length) in self.space.free_ranges() {
            std::ptr::copy_nonoverlapping(source.add(copied), copy.add(copied), start - copied);
            copied = start + length;
        }
        std::ptr::copy_nonoverlapping(source.add(copied), copy.add(copied), page_length - copied);
        for frame in &frames {
            let offset = frame.env.frame_ptr() as usize - base;
            // An empty frame leaves inline storage uninitialized, which would keep the spilled pointer.
            std::ptr::write_bytes(copy.add(offset), 0, size_of::<Frame>());
            Frame::write_empty(copy.add(offset).cast(), 0);
        }
        let header = size_of::<Header>();
        // The loader keeps its own contents of these objects, so the image's are zeroed.
        for &(offset, size) in &kept {
            if offset + size <= pages.len() * 8 {
                std::ptr::write_bytes(copy.add(offset + header), 0, size - header);
            }
        }
        for &(object, _) in &external {
            let offset =
                object.as_ptr() as usize - base + std::mem::offset_of!(ExternalPtrObject, address);
            copy.add(offset)
                .cast::<*mut c_void>()
                .write_unaligned(std::ptr::null_mut());
        }
        // Empty pages are already zero in a loading process, so the image omits them.
        let page_words = PAGE_SIZE / 8;
        let mut stored = 0;
        for page in 0..pages.len() / page_words {
            if !self.space.is_empty_page(page) {
                pages.copy_within(page * page_words..(page + 1) * page_words, stored);
                stored += page_words;
            }
        }
        pages.truncate(stored);

        for value in [
            self.old_small_bytes as u64,
            self.old_large_bytes as u64,
            self.tenured_vector_cells,
            self.retired_bytes,
            self.binding_epoch,
            self.enclosure_epoch,
            u64::from(self.everything_bound_elsewhere),
        ] {
            out.u64(value);
        }
        self.strings.canonicalize();
        let (slots, len, tombstones) = self.strings.image();
        out.u64s(slots);
        out.u64(len as u64);
        out.u64(tombstones as u64);
        out.u64((self.symbols.len() * 2) as u64);
        for (&name, &symbol) in &self.symbols {
            out.u64(name.as_ptr() as u64);
            out.u64(symbol.as_ptr() as u64);
        }
        out.u32(self.roots.precious.len() as u32);
        let precious = &self.roots.precious;
        for (&object, &count) in precious.objects.iter().zip(&precious.counts) {
            out.u64(object.as_ptr() as u64);
            out.u32(count);
        }
        out.handles(&self.roots.globals.entries);
        out.handles(&self.weak_refs);
        out.handles(&self.untracked);
        out.u32(frames.len() as u32);
        for frame in &frames {
            out.u64(frame.env.as_ptr() as u64);
            out.u32(frame.image.formals);
            out.u32(frame.image.removed);
            out.u32(frame.image.slots.len() as u32);
            for slot in &frame.image.slots {
                let (symbol, cell) = slot.map_or((0, 0), |(symbol, cell)| {
                    (symbol.as_ptr() as u64, cell.as_ptr() as u64)
                });
                out.u64(symbol);
                out.u64(cell);
            }
            match &frame.image.table {
                Some(table) => {
                    out.u8(1);
                    out.u32s(&table.heads);
                    out.u32s(&table.next);
                    out.u32s(&table.hashes);
                    out.u32(table.count);
                }
                None => out.u8(0),
            }
        }
        out.u32(external.len() as u32);
        for &(object, token) in &external {
            out.u64(object.as_ptr() as u64);
            out.u64(token);
        }
        out.u32(relocatable.len() as u32);
        for (string, referrers) in &relocatable {
            out.u64(string.as_ptr() as u64);
            out.u32(referrers.len() as u32);
            for &(parent, field) in referrers {
                out.u64(parent.as_ptr() as u64);
                out.u64(field as u64);
            }
        }
        out.handles(&roots);
        let ids = ids
            .iter()
            .flat_map(|&object| [object.as_ptr() as u64, self.size_of(object) as u64])
            .collect();
        Ok(HeapImage {
            metadata: out.bytes,
            pages,
            large,
            ids,
            numbering,
        })
    }

    unsafe fn number_for_image(
        &self,
        index: &SlotIndex,
        fixed_objects: &[Sexp],
        roots: &[Sexp],
    ) -> Vec<Sexp> {
        let mut symbols: Vec<(Sexp, Sexp)> = self
            .symbols
            .iter()
            .map(|(&name, &symbol)| (name, symbol))
            .collect();
        symbols.sort_unstable_by(|left, right| left.0.bytes().cmp(right.0.bytes()));
        let live = self.live_objects();
        let mut strings: Vec<Sexp> = live
            .iter()
            .copied()
            .filter(|&object| self.space.is_interned(object))
            .collect();
        strings.sort_unstable_by(|left, right| left.bytes().cmp(right.bytes()));
        let seeds = fixed_objects
            .iter()
            .chain(roots)
            .chain(&self.roots.precious.objects)
            .chain(&self.roots.globals.entries)
            .chain(&self.weak_refs)
            .chain(&self.untracked)
            .copied()
            .chain(symbols.iter().map(|&(_, symbol)| symbol))
            .chain(strings)
            .chain(live);
        let mut seen = index.set();
        let mut numbered: Vec<Sexp> = Vec::new();
        let mut stack: Vec<Sexp> = Vec::new();
        let mut children: Vec<Sexp> = Vec::new();
        for seed in seeds {
            stack.push(seed);
            while let Some(object) = stack.pop() {
                if !seen.insert(object)
                    || !self.space.is_marked(object)
                    || !(self.space.holds(object) || self.large.contains(&object))
                {
                    continue;
                }
                numbered.push(object);
                children.clear();
                object.for_each_handle_field(|field| children.push(*field));
                if object.kind().shape() == Shape::Environment && !object.is_altrep() {
                    children.extend((*object.frame_ptr()).symbols_and_cells());
                }
                stack.extend(children.iter().rev());
            }
        }
        numbered
    }

    unsafe fn compact_small_objects(
        &mut self,
        index: &SlotIndex,
        ranked: &[Sexp],
        fixed_objects: &[Sexp],
        roots: &mut [Sexp],
        ids: &mut [Sexp],
    ) {
        let mut fixed = index.set();
        for &object in fixed_objects {
            fixed.insert(object);
        }
        // Symbols and environments stay (frames and record layouts hash their addresses), as do
        // fixed objects (held by the loading process) and ALTREP instances (classes may keep them).
        let movable: Vec<Sexp> = ranked
            .iter()
            .copied()
            .filter(|&object| {
                self.space.holds(object)
                    && !fixed.contains(object)
                    && !object.is_altrep()
                    && object.kind() != SexpType::Symbol
                    && object.kind().shape() != Shape::Environment
            })
            .collect();
        let mut moves: Vec<Option<Sexp>> = vec![None; index.len()];
        for (from, to) in self.space.compact_for_image(&movable) {
            if let Some(number) = index.of(from) {
                moves[number] = Some(to);
            }
        }
        self.forward_moves(index, &moves, roots, ids);
    }

    unsafe fn forward_moves(
        &mut self,
        index: &SlotIndex,
        moves: &[Option<Sexp>],
        roots: &mut [Sexp],
        ids: &mut [Sexp],
    ) {
        let forward = |object| index.of(object).and_then(|number| moves[number]);
        for object in self.live_objects() {
            object.for_each_handle_field(|field| {
                if let Some(moved) = forward(*field) {
                    *field = moved;
                }
            });
            if object.kind().shape() == Shape::Environment && !object.is_altrep() {
                (*object.frame_ptr()).forward_cells(&forward);
            }
        }
        self.strings.forward(&forward);
        self.symbols = std::mem::take(&mut self.symbols)
            .into_iter()
            .map(|(name, symbol)| {
                (
                    forward(name).unwrap_or(name),
                    forward(symbol).unwrap_or(symbol),
                )
            })
            .collect();
        self.forward_roots(roots, &forward);
        for id in ids {
            *id = forward(*id).unwrap_or(*id);
        }
    }

    unsafe fn collect_for_image(&mut self, keep: &[Sexp]) {
        let sources = std::mem::take(&mut self.sources);
        let protect = std::mem::take(&mut self.roots.protect.stack);
        let handles = std::mem::take(&mut self.roots.handles);
        let handouts = std::mem::take(&mut self.roots.handouts);
        self.collect_keeping(crate::Collection::Major, keep, 0);
        self.sources = sources;
        self.roots.protect.stack = protect;
        self.roots.handles = handles;
        self.roots.handouts = handouts;
    }

    pub(crate) unsafe fn live_objects(&self) -> Vec<Sexp> {
        let mut live: Vec<Sexp> = self.space.marked_objects().collect();
        let mut large: Vec<Sexp> = self.large.iter().copied().collect();
        large.sort_unstable_by_key(|object| object.as_ptr() as usize);
        live.extend(large);
        live
    }

    unsafe fn forward_roots(&mut self, roots: &mut [Sexp], forward: &dyn Fn(Sexp) -> Option<Sexp>) {
        for list in [
            roots,
            &mut self.roots.precious.objects,
            &mut self.roots.globals.entries,
            &mut self.weak_refs,
            &mut self.untracked,
        ] {
            for entry in list.iter_mut() {
                if let Some(moved) = forward(*entry) {
                    *entry = moved;
                }
            }
        }
    }

    unsafe fn move_large_objects(
        &mut self,
        index: &SlotIndex,
        ranked: &[Sexp],
        roots: &mut [Sexp],
        ids: &mut [Sexp],
    ) -> Result<Vec<u64>, ImageError> {
        let old: Vec<Sexp> = ranked
            .iter()
            .copied()
            .filter(|object| self.large.contains(object))
            .collect();
        if old.len() != self.large.len() {
            return Err(ImageError::Unsupported(
                "a large object is missing from the image's numbering".to_owned(),
            ));
        }
        let mut offsets = Vec::with_capacity(old.len());
        let mut length = 0;
        for &object in &old {
            offsets.push(length);
            length += self.size_of(object).next_multiple_of(16);
        }
        let section_length = length.next_multiple_of(PAGE_SIZE);
        if section_length == 0 {
            return Ok(Vec::new());
        }
        let start = IMAGE_LARGE_BASE as *mut u8;
        if virtual_memory::reserve_at(start, section_length).is_none()
            || !virtual_memory::commit(start, section_length)
        {
            return Err(ImageError::Unsupported(
                "the large objects' image address is taken".to_owned(),
            ));
        }
        self.image_large = IMAGE_LARGE_BASE..IMAGE_LARGE_BASE + section_length;
        let mut moves: Vec<Option<Sexp>> = vec![None; index.len()];
        let mut moved_objects = FxHashSet::default();
        for (&object, &offset) in old.iter().zip(&offsets) {
            let target = start.add(offset);
            std::ptr::copy_nonoverlapping(
                object.as_ptr().cast::<u8>(),
                target,
                self.size_of(object),
            );
            let moved = Sexp::from_raw(target.cast())
                .ok_or_else(|| ImageError::Unsupported("a large object is null".to_owned()))?;
            let number = index.of(object).ok_or_else(|| {
                ImageError::Unsupported("a large object is missing from the slot index".to_owned())
            })?;
            moves[number] = Some(moved);
            moved_objects.insert(moved);
        }
        for &object in &old {
            self.free_large(object);
        }
        self.large = moved_objects;
        self.forward_moves(index, &moves, roots, ids);
        let mut section = vec![0u64; section_length / 8];
        std::ptr::copy_nonoverlapping(start, section.as_mut_ptr().cast::<u8>(), section_length);
        Ok(section)
    }

    /// Omits symbol print names, because relocating one would rename the symbol.
    unsafe fn relocatable_strings(
        &self,
        live: &[Sexp],
        prefixes: &[Vec<u8>],
    ) -> Vec<(Sexp, Vec<(Sexp, *mut Sexp)>)> {
        let mut strings: Vec<(Sexp, Vec<(Sexp, *mut Sexp)>)> = live
            .iter()
            .copied()
            .filter(|&object| {
                object.kind() == SexpType::Char
                    && !object.is_altrep()
                    && !self.symbols.contains_key(&object)
                    && prefixes.iter().any(|prefix| under(prefix, object.bytes()))
            })
            .map(|object| (object, Vec::new()))
            .collect();
        if strings.is_empty() {
            return Vec::new();
        }
        strings.sort_unstable_by_key(|(string, _)| string.as_ptr() as usize);
        let index = self.space.slot_index(self.large.iter().copied());
        let mut positions = vec![0u32; index.len()];
        for (position, (string, _)) in strings.iter().enumerate() {
            if let Some(number) = index.of(*string) {
                positions[number] = position as u32 + 1;
            }
        }
        for &object in live {
            object.for_each_handle_field(|field| {
                if let Some(number) = index.of(*field)
                    && let Some(position) = positions[number].checked_sub(1)
                {
                    strings[position as usize].1.push((object, field));
                }
            });
        }
        strings
    }

    /// An [`ImageError::Mismatch`] leaves the heap unchanged; any other error leaves it unusable.
    pub unsafe fn load_image(
        &mut self,
        metadata: &[u8],
        fixed: &Fixed<'_>,
        relocation: &Relocation,
        address: &mut dyn FnMut(u64) -> Option<*mut c_void>,
        pages: Fill<'_>,
        large: Fill<'_>,
    ) -> Result<Vec<Sexp>, ImageError> {
        self.inhibit_collection();
        let result = self.load_image_inhibited(metadata, fixed, relocation, address, pages, large);
        self.allow_collection();
        result
    }

    unsafe fn load_image_inhibited(
        &mut self,
        metadata: &[u8],
        fixed: &Fixed<'_>,
        relocation: &Relocation,
        address: &mut dyn FnMut(u64) -> Option<*mut c_void>,
        pages: Fill<'_>,
        large: Fill<'_>,
    ) -> Result<Vec<Sexp>, ImageError> {
        let mismatch = |message: &str| Err(ImageError::Mismatch(message.to_owned()));
        let mut input = Reader { bytes: metadata };
        if input.take(MAGIC.len())? != MAGIC {
            return Err(invalid("it does not start with the heap image signature"));
        }
        if input.u64()? != self.image_precondition(fixed) {
            return mismatch(
                "the heap before start-up differs from the one the image was written from",
            );
        }
        if !self.space.at_image_base() {
            return mismatch("the heap does not start at the image address");
        }
        if !self.large.is_empty() || !self.image_large.is_empty() {
            return mismatch("the heap holds large objects");
        }
        let large_base = input.u64()? as usize;
        let large_length = input.u64()? as usize;
        let large_objects = input.handles()?;
        if large_base != IMAGE_LARGE_BASE || !large_length.is_multiple_of(PAGE_SIZE) {
            return Err(invalid("its large objects are not at the image address"));
        }
        let section = IMAGE_LARGE_BASE as *mut u8;
        if large_length > 0 {
            if virtual_memory::reserve_at(section, large_length).is_none() {
                return mismatch("the large objects' image address is taken");
            }
            self.image_large = IMAGE_LARGE_BASE..IMAGE_LARGE_BASE + large_length;
        }

        let held: Vec<Sexp> = [
            &self.roots.protect.stack.entries,
            &self.roots.handles.entries,
            &self.roots.handouts.entries,
        ]
        .into_iter()
        .flatten()
        .copied()
        .collect();
        // Preserve this process's native-address payloads (primitives, ALTREP class tables).
        let kept: Vec<(Sexp, usize)> = self
            .fixed_objects(fixed)
            .into_iter()
            .filter(|&object| keeps_contents(object))
            .map(|object| (object, self.size_of(object)))
            .collect();
        let header = size_of::<Header>();
        let saved: Vec<Vec<u8>> = kept
            .iter()
            .map(|&(object, size)| {
                std::slice::from_raw_parts(object.as_ptr().cast::<u8>().add(header), size - header)
                    .to_vec()
            })
            .collect();
        let loaded = self.space.load_image(&mut input, &held, pages);
        for (&(object, _), contents) in kept.iter().zip(&saved) {
            std::ptr::copy_nonoverlapping(
                contents.as_ptr(),
                object.as_ptr().cast::<u8>().add(header),
                contents.len(),
            );
        }
        loaded?;
        if large_length > 0 {
            if !virtual_memory::commit(section, large_length) {
                return Err(ImageError::Heap(HeapError::CannotAllocate {
                    bytes: large_length,
                }));
            }
            large(std::slice::from_raw_parts_mut(section, large_length), 0)?;
        }

        self.remembered.clear();
        self.escaped.clear();
        self.escaped_collected = false;
        self.escaped_lists.clear();
        self.zero_count.clear();
        self.returned.clear();
        self.expect_dead.clear();
        self.new_roots.clear();
        self.young_large.clear();
        self.weak_pairs.clear();
        self.ready_to_finalize.clear();
        self.finalizing = None;
        self.mark_stack.clear();
        self.zero_bytes = 0;
        self.reconcile_at = crate::RECONCILE_ENTRIES;
        self.young_bytes = 0;
        self.young_large_bytes = 0;
        self.large_allocated_since_major = 0;
        self.roots.protect.stack.scanned = 0;
        self.roots.handles.scanned = 0;
        self.roots.handouts.scanned = 0;
        self.large = large_objects.into_iter().collect();

        self.old_small_bytes = input.u64()? as usize;
        self.old_large_bytes = input.u64()? as usize;
        self.tenured_vector_cells = input.u64()?;
        self.retired_bytes = input.u64()?;
        self.binding_epoch = self.binding_epoch.max(input.u64()?) + 1;
        self.enclosure_epoch = self.enclosure_epoch.max(input.u64()?) + 1;
        self.everything_bound_elsewhere |= input.u64()? != 0;
        let slots = input.u64s()?;
        let len = input.u64()? as usize;
        let tombstones = input.u64()? as usize;
        if !self.strings.load_image(slots, len, tombstones) {
            return Err(invalid("its string table is malformed"));
        }
        let symbols = input.u64s()?;
        self.symbols.clear();
        for &[key, value] in symbols.as_chunks::<2>().0 {
            self.symbols.insert(handle(key)?, handle(value)?);
        }
        self.roots.precious.clear();
        for _ in 0..input.u32()? {
            let object = input.handle()?;
            let count = input.u32()?;
            self.roots.precious.add(object, count);
        }
        self.roots.globals.entries = input.handles()?;
        self.roots.globals.scanned = 0;
        self.weak_refs = input.handles()?;
        self.registrations = self
            .weak_refs
            .iter()
            .map(|weak| weak.weak_registration())
            .fold(self.registrations, u64::max);
        self.untracked = input.handles()?;

        let nil = self.known.nil;
        for _ in 0..input.u32()? {
            let env = input.handle()?;
            let formals = input.u32()?;
            let removed = input.u32()?;
            let slot_count = input.u32()? as usize;
            let mut slots = Vec::with_capacity(slot_count);
            for _ in 0..slot_count {
                let symbol = input.u64()?;
                let cell = input.u64()?;
                slots.push(if symbol == 0 {
                    None
                } else {
                    Some((handle(symbol)?, handle(cell)?))
                });
            }
            let table = (input.u8()? != 0)
                .then(|| -> Result<HashTable, ImageError> {
                    Ok(HashTable {
                        heads: input.u32s()?,
                        next: input.u32s()?,
                        hashes: input.u32s()?,
                        count: input.u32()?,
                    })
                })
                .transpose()?;
            if env.kind() != SexpType::Environment {
                return Err(invalid("a listed frame is not an environment's"));
            }
            let image = FrameImage {
                slots,
                formals,
                removed,
                table,
            };
            // The page holds an empty frame that owns nothing, so it is overwritten unread.
            std::ptr::write(
                env.frame_ptr(),
                Frame::from_image(image, nil, !env.has_gp(gp::DETACHED)),
            );
        }
        for _ in 0..input.u32()? {
            let object = input.handle()?;
            let token = input.u64()?;
            let pointer = address(token)
                .ok_or_else(|| invalid("an external pointer's address does not resolve"))?;
            object.set_external_address(pointer);
        }

        // The writer lists strings in address order, so `moved` stays sorted for binary search
        // (the loader builds no slot index).
        let mut moved: Vec<(Sexp, Sexp)> = Vec::new();
        let mut previous = 0usize;
        for _ in 0..input.u32()? {
            let string = input.handle()?;
            if (string.as_ptr() as usize) <= previous {
                return Err(invalid("its relocated strings are not in address order"));
            }
            previous = string.as_ptr() as usize;
            let referrers = input.u32()? as usize;
            let mut fields = Vec::with_capacity(referrers);
            for _ in 0..referrers {
                fields.push((input.handle()?, input.u64()? as usize as *mut Sexp));
            }
            let (text, bits) = relocation.apply(string.bytes(), string.gp());
            let Cow::Owned(text) = text else {
                continue;
            };
            let replacement = if string.has_gp(gp::CACHED) {
                let scan = strings::scan(&text);
                let hash = strings::hash(&scan, bits & gp::ENCODING);
                match self.strings.find(hash, &text, bits & gp::ENCODING) {
                    Some(found) => found,
                    None => self.intern_new(&text, bits & !gp::CACHED, hash, None)?,
                }
            } else {
                let replacement = self.new_char(&text, 0)?;
                replacement.set_gp(bits);
                replacement
            };
            replacement.set_refcount(replacement.refcount().max(string.refcount()));
            for (parent, field) in fields {
                *field = replacement;
                if parent.is_carded() {
                    let index = (field as usize - parent.data() as usize) / size_of::<Sexp>();
                    self.element_barrier(parent, index, replacement);
                } else {
                    self.write_barrier(parent, replacement);
                }
            }
            moved.push((string, replacement));
        }
        let mut roots = input.handles()?;
        if !input.bytes.is_empty() {
            return Err(invalid("it has bytes past its end"));
        }
        if !moved.is_empty() {
            self.forward_roots(&mut roots, &|object| {
                moved
                    .binary_search_by_key(&(object.as_ptr() as usize), |(string, _)| {
                        string.as_ptr() as usize
                    })
                    .ok()
                    .map(|position| moved[position].1)
            });
        }
        self.refresh_small_trigger();
        self.stats.live_vector_cells = self.tenured_vector_cells;
        self.refresh_live_stats();
        Ok(roots)
    }

    pub(crate) unsafe fn find_interned(&self, text: &[u8], bits: u16) -> Option<Sexp> {
        let scan = strings::scan(text);
        let hash = strings::hash(&scan, bits & gp::ENCODING);
        self.strings.find(hash, text, bits & gp::ENCODING)
    }
}

/// Fixed objects whose contents stay the loader's (primitives and plain vectors such as ALTREP
/// class method tables that hold native addresses).
unsafe fn keeps_contents(object: Sexp) -> bool {
    match object.kind().shape() {
        Shape::Primitive => true,
        Shape::Vector => !object.is_altrep() && !holds_handles(object.kind()),
        _ => false,
    }
}

unsafe fn handle(address: u64) -> Result<Sexp, ImageError> {
    Sexp::from_raw(address as usize as *mut Header).ok_or_else(|| invalid("a handle is null"))
}

#[cold]
fn invalid(message: &str) -> ImageError {
    ImageError::Invalid(message.to_owned())
}

#[derive(Default)]
pub struct Writer {
    pub bytes: Vec<u8>,
}

impl Writer {
    pub fn u8(&mut self, value: u8) {
        self.bytes.push(value);
    }

    pub fn u16(&mut self, value: u16) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    pub fn u32(&mut self, value: u32) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    pub fn u64(&mut self, value: u64) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    pub fn blob(&mut self, bytes: &[u8]) {
        self.u64(bytes.len() as u64);
        self.bytes.extend_from_slice(bytes);
    }

    pub(crate) fn u64s(&mut self, values: &[u64]) {
        self.u64(values.len() as u64);
        for &value in values {
            self.u64(value);
        }
    }

    pub(crate) fn u32s(&mut self, values: &[u32]) {
        self.u32(values.len() as u32);
        for &value in values {
            self.u32(value);
        }
    }

    fn handles(&mut self, objects: &[Sexp]) {
        self.u64(objects.len() as u64);
        for &object in objects {
            self.u64(object.as_ptr() as u64);
        }
    }
}

pub struct Reader<'a> {
    pub bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    #[inline(always)]
    pub fn take(&mut self, count: usize) -> Result<&'a [u8], ImageError> {
        let Some((taken, rest)) = self.bytes.split_at_checked(count) else {
            return Err(invalid("it ends early"));
        };
        self.bytes = rest;
        Ok(taken)
    }

    #[inline(always)]
    fn array<const N: usize>(&mut self) -> Result<[u8; N], ImageError> {
        let mut array = [0; N];
        array.copy_from_slice(self.take(N)?);
        Ok(array)
    }

    #[inline(always)]
    pub fn u8(&mut self) -> Result<u8, ImageError> {
        Ok(self.array::<1>()?[0])
    }

    #[inline(always)]
    pub fn u16(&mut self) -> Result<u16, ImageError> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    #[inline(always)]
    pub fn u32(&mut self) -> Result<u32, ImageError> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    #[inline(always)]
    pub fn u64(&mut self) -> Result<u64, ImageError> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    #[inline(always)]
    pub fn blob(&mut self) -> Result<&'a [u8], ImageError> {
        let length = usize::try_from(self.u64()?).map_err(|_| invalid("a length is too large"))?;
        self.take(length)
    }

    fn read_words<const N: usize, T>(
        &mut self,
        count: usize,
        decode: fn([u8; N]) -> T,
    ) -> Result<Vec<T>, ImageError> {
        let bytes = self.take(
            count
                .checked_mul(N)
                .ok_or_else(|| invalid("a length is too large"))?,
        )?;
        Ok(bytes
            .as_chunks::<N>()
            .0
            .iter()
            .map(|&word| decode(word))
            .collect())
    }

    pub(crate) fn u32s(&mut self) -> Result<Vec<u32>, ImageError> {
        let count = self.u32()? as usize;
        self.read_words(count, u32::from_le_bytes)
    }

    pub(crate) fn u64s(&mut self) -> Result<Vec<u64>, ImageError> {
        let count = usize::try_from(self.u64()?).map_err(|_| invalid("a length is too large"))?;
        self.read_words(count, u64::from_le_bytes)
    }

    unsafe fn handle(&mut self) -> Result<Sexp, ImageError> {
        handle(self.u64()?)
    }

    unsafe fn handles(&mut self) -> Result<Vec<Sexp>, ImageError> {
        self.u64s()?
            .into_iter()
            .map(|address| handle(address))
            .collect()
    }
}
