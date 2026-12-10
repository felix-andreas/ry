//! Weak string intern table behind `Rf_mkCharLenCE`: open-addressed array of 8-byte slots packing
//! `(address >> 3)` in the low 45 bits and a 19-bit hash tag above.

use {
    crate::{
        object::{Header, Sexp, gp},
        space::Space,
    },
    std::ptr::NonNull,
};

/// R's `cetype_t`, numbered as in GNU R.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Encoding {
    Native = 0,
    Utf8 = 1,
    Latin1 = 2,
    Bytes = 3,
    Symbol = 5,
    Any = 99,
}

impl Encoding {
    pub fn from_code(code: u32) -> Option<Encoding> {
        Some(match code {
            0 => Encoding::Native,
            1 => Encoding::Utf8,
            2 => Encoding::Latin1,
            3 => Encoding::Bytes,
            5 => Encoding::Symbol,
            99 => Encoding::Any,
            _ => return None,
        })
    }

    pub(crate) fn gp_bits(self) -> u16 {
        match self {
            Encoding::Utf8 => gp::UTF8,
            Encoding::Latin1 => gp::LATIN1,
            Encoding::Bytes => gp::BYTES,
            Encoding::Native | Encoding::Symbol | Encoding::Any => 0,
        }
    }

    pub unsafe fn of(charsxp: Sexp) -> Encoding {
        let bits = charsxp.gp();
        if bits & gp::UTF8 != 0 {
            Encoding::Utf8
        } else if bits & gp::LATIN1 != 0 {
            Encoding::Latin1
        } else if bits & gp::BYTES != 0 {
            Encoding::Bytes
        } else {
            Encoding::Native
        }
    }
}

/// Open-addressed table packing each string's address and hash tag into one 8-byte slot so a miss
/// takes one cache-line read and a hit two dependent reads (a chained or control-byte table adds a
/// third read per `mk_char`).
pub(crate) struct StringTable {
    slots: Vec<u64>,
    len: usize,
    tombstones: usize,
    young_large: Vec<Sexp>,
    /// Incremented on inserts and rebuilds so a [`Vacancy`] found before an allocation can be
    /// validated afterwards; a collection only creates tombstones and leaves vacancies usable.
    generation: u32,
}

#[derive(Clone, Copy)]
pub(crate) struct Vacancy {
    index: usize,
    generation: u32,
}

/// 8-byte alignment and 48-bit user-space addresses leave 45 address bits and 19 tag bits;
/// 47 bits would fail on aarch64 Linux where `mmap` places mappings just below 2^48.
const ADDRESS_BITS: u32 = 45;
const ADDRESS_MASK: u64 = (1 << ADDRESS_BITS) - 1;
const TAG_BITS: u32 = 64 - ADDRESS_BITS;
const EMPTY: u64 = 0;
/// No string lives in the last eight bytes of the address space.
const TOMBSTONE: u64 = ADDRESS_MASK;
const INITIAL_SLOTS: usize = 1 << 12;

pub(crate) struct Scan {
    pub any_nul: bool,
    pub ascii: bool,
    state: u64,
}

const SEED_LOW: u64 = 0x243F_6A88_85A3_08D3;
const SEED_HIGH: u64 = 0x1319_8A2E_0370_7344;
const ONES: u64 = 0x0101_0101_0101_0101;
const HIGHS: u64 = 0x8080_8080_8080_8080;
const PREVENT_ZERO_COLLAPSE: u64 = 0xA409_3822_299F_31D0;

/// Single-pass word-at-a-time scan for NUL check, ASCII check, and base hash: re-interning an
/// existing string is dominated by this pass plus one probe, so separate passes would multiply it.
#[inline]
pub(crate) fn scan(bytes: &[u8]) -> Scan {
    let length = bytes.len();
    let (mut low, mut high) = (SEED_LOW, SEED_HIGH);
    let (mut zero_bits, mut high_bits) = (0u64, 0u64);
    let zero_test = |word: u64| word.wrapping_sub(ONES) & !word & HIGHS;
    if length >= 8 {
        let mut rest = bytes;
        while let Some((chunk, tail)) = rest.split_first_chunk::<16>() {
            if tail.is_empty() {
                break;
            }
            let (first, second) = (load(&chunk[..8]), load(&chunk[8..]));
            zero_bits |= zero_test(first) | zero_test(second);
            high_bits |= first | second;
            let mixed = fold(low ^ first, PREVENT_ZERO_COLLAPSE ^ second);
            low = high;
            high = mixed;
            rest = tail;
        }
        // Overlapping tail reads are tolerated by both the byte tests and the hash.
        let last = load(&bytes[length - 8..]);
        let before = load(&bytes[length.saturating_sub(16).min(length - 8)..][..8]);
        zero_bits |= zero_test(last) | zero_test(before);
        high_bits |= last | before;
        low ^= before;
        high ^= last;
    } else if length >= 4 {
        let first = u64::from(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
        let tail = &bytes[length - 4..];
        let last = u64::from(u32::from_le_bytes([tail[0], tail[1], tail[2], tail[3]]));
        // Upper halves are nonzero ASCII padding so they affect neither byte test.
        let pad = 0x0101_0101_0000_0000;
        zero_bits |= zero_test(first | pad) | zero_test(last | pad);
        high_bits |= first | last;
        low ^= first;
        high ^= last;
    } else if length > 0 {
        let (first, middle, last) = (bytes[0], bytes[length / 2], bytes[length - 1]);
        zero_bits = u64::from(first == 0 || middle == 0 || last == 0);
        high_bits = u64::from(first | middle | last);
        low ^= u64::from(first);
        high ^= (u64::from(last) << 8) | u64::from(middle);
    }
    Scan {
        any_nul: zero_bits != 0,
        ascii: high_bits & HIGHS == 0,
        state: fold(low, high) ^ length as u64,
    }
}

#[inline]
pub(crate) fn hash(scan: &Scan, encoding_bits: u16) -> u32 {
    (fold(scan.state, SEED_HIGH ^ u64::from(encoding_bits)) >> 32) as u32
}

#[inline]
fn fold(left: u64, right: u64) -> u64 {
    let product = u128::from(left) * u128::from(right);
    (product as u64) ^ ((product >> 64) as u64)
}

#[inline]
fn load(bytes: &[u8]) -> u64 {
    let mut word = [0u8; 8];
    word.copy_from_slice(&bytes[..8]);
    u64::from_le_bytes(word)
}

#[inline]
unsafe fn same_bytes(candidate: Sexp, bytes: &[u8]) -> bool {
    let length = bytes.len();
    if candidate.length() as usize != length {
        return false;
    }
    let stored = std::slice::from_raw_parts(candidate.data() as *const u8, length);
    // Two overlapping word loads avoid a `memcmp` call on common short strings.
    if (8..=16).contains(&length) {
        load(stored) == load(bytes) && load(&stored[length - 8..]) == load(&bytes[length - 8..])
    } else {
        stored == bytes
    }
}

impl Default for StringTable {
    fn default() -> StringTable {
        StringTable {
            slots: vec![EMPTY; INITIAL_SLOTS],
            len: 0,
            tombstones: 0,
            young_large: Vec::new(),
            generation: 0,
        }
    }
}

impl StringTable {
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline(always)]
    unsafe fn probe(&self, hash: u32, bytes: &[u8], encoding_bits: u16) -> Result<Sexp, usize> {
        let mask = self.slots.len() - 1;
        let tag = tag(hash);
        let mut index = home(hash, mask);
        loop {
            let slot = self.slots[index];
            if slot == EMPTY {
                return Err(index);
            }
            if slot & !ADDRESS_MASK == tag && slot != TOMBSTONE {
                let candidate = unpack(slot);
                if candidate.gp() & gp::ENCODING == encoding_bits && same_bytes(candidate, bytes) {
                    return Ok(candidate);
                }
            }
            index = (index + 1) & mask;
        }
    }

    #[inline]
    pub unsafe fn find(&self, hash: u32, bytes: &[u8], encoding_bits: u16) -> Option<Sexp> {
        self.probe(hash, bytes, encoding_bits).ok()
    }

    #[inline]
    pub unsafe fn find_or_vacancy(
        &self,
        hash: u32,
        bytes: &[u8],
        encoding_bits: u16,
    ) -> Result<Sexp, Vacancy> {
        self.probe(hash, bytes, encoding_bits).map_err(|mut index| {
            if self.tombstones != 0 {
                let mask = self.slots.len() - 1;
                let mut probe = home(hash, mask);
                while probe != index && self.slots[probe] != TOMBSTONE {
                    probe = (probe + 1) & mask;
                }
                index = probe;
            }
            Vacancy {
                index,
                generation: self.generation,
            }
        })
    }

    pub unsafe fn insert_at(
        &mut self,
        vacancy: Vacancy,
        hash: u32,
        string: Sexp,
        space: &mut Space,
    ) {
        if vacancy.generation != self.generation
            || (self.len + self.tombstones + 1) * 8 > self.slots.len() * 7
        {
            return self.insert(hash, string, space);
        }
        self.fill(vacancy.index, hash, string, space);
    }

    pub unsafe fn insert(&mut self, hash: u32, string: Sexp, space: &mut Space) {
        if (self.len + self.tombstones + 1) * 8 > self.slots.len() * 7 {
            self.rebuild();
        }
        let mask = self.slots.len() - 1;
        let mut index = home(hash, mask);
        while is_live(self.slots[index]) {
            index = (index + 1) & mask;
        }
        self.fill(index, hash, string, space);
    }

    unsafe fn fill(&mut self, index: usize, hash: u32, string: Sexp, space: &mut Space) {
        self.generation = self.generation.wrapping_add(1);
        if self.slots[index] == TOMBSTONE {
            self.tombstones -= 1;
        }
        self.slots[index] = pack(string, hash);
        self.len += 1;
        if !space.set_interned(string) {
            self.young_large.push(string);
        }
    }

    pub unsafe fn forward(&mut self, forward: &dyn Fn(Sexp) -> Option<Sexp>) {
        for slot in &mut self.slots {
            if is_live(*slot)
                && let Some(moved) = forward(unpack(*slot))
            {
                *slot = (*slot & !ADDRESS_MASK) | (moved.as_ptr() as u64 >> 3);
            }
        }
    }

    pub fn image(&self) -> (&[u64], usize, usize) {
        (&self.slots, self.len, self.tombstones)
    }

    pub fn load_image(&mut self, slots: Vec<u64>, len: usize, tombstones: usize) -> bool {
        if !slots.len().is_power_of_two() || len + tombstones > slots.len() {
            return false;
        }
        self.slots = slots;
        self.generation = self.generation.wrapping_add(1);
        self.len = len;
        self.tombstones = tombstones;
        self.young_large.clear();
        true
    }

    pub fn young_large(&self) -> &[Sexp] {
        &self.young_large
    }

    /// Must run before sweep while the space's interned bits still name the dead strings.
    pub unsafe fn remove_dead_young(&mut self, space: &Space) {
        for string in space.unmarked_young_interned() {
            self.remove(string);
        }
        for string in std::mem::take(&mut self.young_large) {
            if !space.is_marked(string) {
                self.remove(string);
            }
        }
    }

    pub unsafe fn remove_dead(&mut self, space: &Space) {
        let mut removed = 0;
        for slot in &mut self.slots {
            if is_live(*slot) && !space.is_marked(unpack(*slot)) {
                *slot = TOMBSTONE;
                removed += 1;
            }
        }
        self.len -= removed;
        self.tombstones += removed;
        self.young_large.clear();
        if self.tombstones * 8 > self.slots.len() {
            self.rebuild();
        }
    }

    unsafe fn remove(&mut self, string: Sexp) {
        let mask = self.slots.len() - 1;
        let hash = string.char_hash();
        let wanted = pack(string, hash);
        let mut index = home(hash, mask);
        loop {
            let slot = self.slots[index];
            if slot == wanted {
                self.slots[index] = TOMBSTONE;
                self.len -= 1;
                self.tombstones += 1;
                return;
            }
            if slot == EMPTY {
                return;
            }
            index = (index + 1) & mask;
        }
    }

    /// Re-places live entries to at most 5/8 full (growth at 7/8 keeps load in 5/16..7/8, close to
    /// GNU R's 0.85, avoiding doubling slot memory at millions of strings).
    unsafe fn rebuild(&mut self) {
        let old = std::mem::take(&mut self.slots);
        self.place(old.into_iter().filter(|&slot| is_live(slot)));
    }

    /// Rebuilds in address order so heap images have deterministic intern-table layout.
    pub unsafe fn canonicalize(&mut self) {
        let mut live: Vec<u64> = self
            .slots
            .iter()
            .copied()
            .filter(|&slot| is_live(slot))
            .collect();
        live.sort_unstable_by_key(|&slot| slot & ADDRESS_MASK);
        self.place(live);
    }

    unsafe fn place(&mut self, live: impl IntoIterator<Item = u64>) {
        let wanted = ((self.len + 1) * 8 / 5)
            .next_power_of_two()
            .max(INITIAL_SLOTS);
        self.slots = vec![EMPTY; wanted];
        self.generation = self.generation.wrapping_add(1);
        let mask = wanted - 1;
        for slot in live {
            let hash = unpack(slot).char_hash();
            let mut index = home(hash, mask);
            while self.slots[index] != EMPTY {
                index = (index + 1) & mask;
            }
            self.slots[index] = slot;
        }
        self.tombstones = 0;
    }
}

#[inline(always)]
fn is_live(slot: u64) -> bool {
    slot != EMPTY && slot != TOMBSTONE
}

/// Spreads all 32 hash bits into the upper half so the probe home is independent of the low tag bits.
#[inline]
fn home(hash: u32, mask: usize) -> usize {
    (u64::from(hash).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32) as usize & mask
}

#[inline]
fn tag(hash: u32) -> u64 {
    (u64::from(hash) & ((1 << TAG_BITS) - 1)) << ADDRESS_BITS
}

#[inline]
fn pack(string: Sexp, hash: u32) -> u64 {
    let address = string.as_ptr() as u64;
    assert!(
        address & 7 == 0 && address >> (ADDRESS_BITS + 3) == 0,
        "a string's address {address:#x} does not fit the intern table's slot"
    );
    (address >> 3) | tag(hash)
}

/// # Safety
/// `slot` must hold a live string (neither `EMPTY` nor `TOMBSTONE`).
#[inline]
unsafe fn unpack(slot: u64) -> Sexp {
    let pointer = ((slot & ADDRESS_MASK) << 3) as *mut Header;
    Sexp::from_non_null(NonNull::new_unchecked(pointer))
}
