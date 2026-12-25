//! Numbers rows by their keys, in no particular order.
//!
//! A join and a grouping by row order only need equal keys to have equal numbers, so neither pays
//! for a sort. Each row's key is hashed, one task per thread takes the keys whose hashes fall in
//! its partition and numbers them in a hash table of its own, and the tables together are an index
//! that the other side of a join looks its rows up in. A match of two hashes is checked against the
//! keys, unless the hash maps the key one to one.

use {
    crate::{
        Result, factor,
        kernel::{Codes, PARALLEL_ROWS, Vector, chunks, fill, fill_rows, tasks, update_chunks},
        ops::{code_at, inline_mask},
    },
    foldhash::fast::FixedState,
    hashbrown::HashTable,
    polars::prelude::{Column, DataType},
    polars_arrow::{
        array::{Array, Utf8ViewArray, View},
        bitmap::Bitmap,
    },
    polars_buffer::Buffer,
    polars_core::runtime::THREAD_POOL,
    std::{
        hash::BuildHasher,
        sync::atomic::{AtomicU32, Ordering::Relaxed},
    },
};

/// The word of an `NA`. No value of a column has it: an integer or a date-time is never the least
/// 64-bit integer, whose bits are also those of `-0.0`, and a double's word reads that as `0.0`.
const NA_WORD: u64 = i64::MIN as u64;
/// How many rows are hashed at a time before they are looked up.
const BATCH: usize = 1024;
/// How many batches of rows are sampled to tell a column of few distinct keys.
const SAMPLE_BATCHES: usize = 16;
/// Up to this many distinct keys in the sample, the other rows are looked up among them.
const FEW_KEYS: u32 = 1 << 10;

/// A key column, sharing the column's buffers. Two rows of columns of one variant have equal keys
/// exactly when their words, or their texts, are equal.
pub(crate) enum KeyColumn {
    Logical(Bitmap, Option<Bitmap>),
    Integer(Buffer<i32>, Option<Bitmap>),
    Datetime(Buffer<i64>, Option<Bitmap>),
    Double(Buffer<f64>, Option<Bitmap>),
    Factor(Codes),
    /// Codes without an `NA` of their own.
    Codes(Vec<u32>),
    Text(Utf8ViewArray),
}

/// One distinct key in a partition's table.
struct Entry {
    hash: u64,
    /// The first row found with the key, which holds the key.
    row: u32,
    number: u32,
}

/// The distinct keys of some rows, each with its number.
pub(crate) struct Index<'a> {
    columns: &'a [KeyColumn],
    partitions: Vec<HashTable<Entry>>,
    /// The number of each partition's first key.
    firsts: Vec<u32>,
    /// How many distinct keys there are.
    pub(crate) distinct: u32,
}

/// The column as a key, or `None` for a type that cannot be one. Columns of the same type compare
/// with each other, except factors, whose codes belong to their own levels.
pub(crate) fn key_column(column: &Column) -> Result<Option<KeyColumn>> {
    if factor::is_factor(column.dtype()) {
        return Ok(Codes::of(column).map(KeyColumn::Factor));
    }
    let physical = column.to_physical_repr();
    Ok(match (Vector::of(&physical), physical.dtype()) {
        (Some(Vector::Logical { values, validity }), _) => {
            Some(KeyColumn::Logical(values, validity))
        }
        (Some(Vector::Integer { values, validity }), _) => {
            Some(KeyColumn::Integer(values, validity))
        }
        (Some(Vector::Double { values, validity }), _) => Some(KeyColumn::Double(values, validity)),
        (None, DataType::Int64) => {
            let times = physical.as_materialized_series().i64()?.rechunk();
            let array = times.downcast_iter().next();
            array
                .map(|array| KeyColumn::Datetime(array.values().clone(), array.validity().cloned()))
        }
        (None, DataType::String) => {
            let strings = physical.as_materialized_series().str()?.rechunk();
            strings.downcast_iter().next().cloned().map(KeyColumn::Text)
        }
        _ => None,
    })
}

/// The hashes of the rows from `start` on.
fn hash_rows(columns: &[KeyColumn], start: usize, out: &mut [u64]) {
    fn append(out: &mut [u64], start: usize, word: impl Fn(usize) -> u64) {
        for (offset, hash) in out.iter_mut().enumerate() {
            *hash = mix(hash.rotate_left(32) ^ word(start + offset));
        }
    }
    out.fill(0);
    let state = FixedState::default();
    for column in columns {
        match column {
            KeyColumn::Logical(values, validity) => append(out, start, |row| {
                word(validity, row, || u64::from(values.get_bit(row)))
            }),
            KeyColumn::Integer(values, validity) => append(out, start, |row| {
                word(validity, row, || i64::from(values[row]) as u64)
            }),
            KeyColumn::Datetime(values, validity) => {
                append(out, start, |row| word(validity, row, || values[row] as u64));
            }
            KeyColumn::Double(values, validity) => append(out, start, |row| {
                word(validity, row, || double_word(values[row]))
            }),
            KeyColumn::Factor(codes) => append(out, start, |row| {
                word(&codes.validity, row, || code_at(&codes.values, row).into())
            }),
            KeyColumn::Codes(codes) => append(out, start, |row| codes[row].into()),
            KeyColumn::Text(array) => {
                let views = array.views();
                append(out, start, |row| {
                    let view = views[row];
                    if !array.is_valid(row) {
                        NA_WORD
                    } else if view.length <= View::MAX_INLINE_SIZE {
                        let bits = view.as_u128() & inline_mask(view.length);
                        mix(bits as u64) ^ (bits >> 64) as u64
                    } else {
                        state.hash_one(array.value(row))
                    }
                });
            }
        }
    }
}

/// The value's word, or [`NA_WORD`] where the row is missing.
fn word(validity: &Option<Bitmap>, row: usize, value: impl Fn() -> u64) -> u64 {
    if validity.as_ref().is_none_or(|bits| bits.get_bit(row)) {
        value()
    } else {
        NA_WORD
    }
}

/// Every `NaN` has one word, and adding zero turns `-0.0` into `0.0`.
fn double_word(value: f64) -> u64 {
    if value.is_nan() {
        f64::NAN.to_bits()
    } else {
        (value + 0.0).to_bits()
    }
}

/// Numbers the distinct keys of `height` rows, and gives each row's number with the index of the
/// keys.
pub(crate) fn number(columns: &[KeyColumn], height: usize) -> (Vec<u32>, Index<'_>) {
    if height >= PARALLEL_ROWS {
        // A few distinct keys fall in as few partitions and leave the other threads idle. They are
        // most likely all in a sample, and looking rows up takes any number of threads.
        let sample = number_sample(columns, height);
        if sample.distinct <= FEW_KEYS {
            let numbers = look_up(&sample, columns, height);
            let complete = chunks(height, |rows| {
                numbers[rows]
                    .iter()
                    .all(|number| *number != sample.distinct)
            });
            if complete.into_iter().all(|complete| complete) {
                return (numbers, sample);
            }
        }
    }
    let count = if height < PARALLEL_ROWS {
        1
    } else {
        THREAD_POOL.current_num_threads().max(1)
    };
    let mut hashes = vec![0u64; height];
    update_chunks(&mut hashes, |start, out| hash_rows(columns, start, out));
    // Each row's number within its partition. A row belongs to one partition, so one task writes it.
    let within: Vec<AtomicU32> = fill_rows(height, |_| AtomicU32::new(0));
    let partitions: Vec<HashTable<Entry>> = tasks(height, count, |partition| {
        let mut table = HashTable::new();
        for (row, hash) in hashes.iter().enumerate() {
            if partition_of(*hash, count) == partition {
                within[row].store(insert(&mut table, columns, row, *hash), Relaxed);
            }
        }
        table
    });
    let mut firsts = Vec::with_capacity(count);
    let mut distinct = 0u32;
    for table in &partitions {
        firsts.push(distinct);
        distinct += table.len() as u32;
    }
    let numbers = fill_rows(height, |row| {
        firsts[partition_of(hashes[row], count)] + within[row].load(Relaxed)
    });
    let index = Index {
        columns,
        partitions,
        firsts,
        distinct,
    };
    (numbers, index)
}

/// The index of a sample of the rows, in batches spread over the table, because a sorted table's
/// first rows hold few of its keys.
fn number_sample(columns: &[KeyColumn], height: usize) -> Index<'_> {
    let mut table = HashTable::new();
    let mut hashes = [0u64; BATCH];
    for batch in 0..SAMPLE_BATCHES {
        let start = (height - BATCH) / (SAMPLE_BATCHES - 1) * batch;
        hash_rows(columns, start, &mut hashes);
        for (offset, hash) in hashes.iter().enumerate() {
            insert(&mut table, columns, start + offset, *hash);
        }
    }
    Index {
        columns,
        distinct: table.len() as u32,
        partitions: vec![table],
        firsts: vec![0],
    }
}

/// The number of the row's key in the table, which gets the key when it lacks it.
fn insert(table: &mut HashTable<Entry>, columns: &[KeyColumn], row: usize, hash: u64) -> u32 {
    let number = table.len() as u32;
    let entry = table.entry(
        hash,
        |entry| entry.hash == hash && equal(columns, entry.row as usize, columns, row),
        |entry| entry.hash,
    );
    let entry = entry.or_insert(Entry {
        hash,
        row: row as u32,
        number,
    });
    entry.get().number
}

/// The number in `index` of each of `height` rows, or [`Index::distinct`] for a key the index
/// lacks.
pub(crate) fn look_up(index: &Index, columns: &[KeyColumn], height: usize) -> Vec<u32> {
    let count = index.partitions.len();
    fill(height, |start, out| {
        let mut hashes = [0u64; BATCH];
        for (batch, out) in out.chunks_mut(BATCH).enumerate() {
            let start = start + batch * BATCH;
            let hashes = &mut hashes[..out.len()];
            hash_rows(columns, start, hashes);
            for (offset, (slot, hash)) in out.iter_mut().zip(hashes).enumerate() {
                let (hash, row) = (*hash, start + offset);
                let partition = partition_of(hash, count);
                let found = index.partitions[partition].find(hash, |entry| {
                    entry.hash == hash && equal(index.columns, entry.row as usize, columns, row)
                });
                slot.write(found.map_or(index.distinct, |entry| {
                    index.firsts[partition] + entry.number
                }));
            }
        }
    })
}

/// Whether two rows whose hashes are equal have equal keys.
fn equal(left: &[KeyColumn], left_row: usize, right: &[KeyColumn], right_row: usize) -> bool {
    match left {
        [KeyColumn::Text(_)] => {}
        // `mix` maps one word to one hash.
        [_] => return true,
        _ => {}
    }
    left.iter()
        .zip(right)
        .all(|(left, right)| match (left, right) {
            (KeyColumn::Text(left), KeyColumn::Text(right)) => {
                match (left.is_valid(left_row), right.is_valid(right_row)) {
                    (true, true) => {
                        let (left_view, right_view) =
                            (left.views()[left_row], right.views()[right_row]);
                        if left_view.length != right_view.length {
                            false
                        } else if left_view.length <= View::MAX_INLINE_SIZE {
                            (left_view.as_u128() ^ right_view.as_u128())
                                & inline_mask(left_view.length)
                                == 0
                        } else {
                            left.value(left_row) == right.value(right_row)
                        }
                    }
                    (left_valid, right_valid) => left_valid == right_valid,
                }
            }
            (left, right) => word_hash(left, left_row) == word_hash(right, right_row),
        })
}

/// The hash of one value of a column that is not text, which only that value has.
fn word_hash(column: &KeyColumn, row: usize) -> u64 {
    let mut hash = [0];
    hash_rows(std::slice::from_ref(column), row, &mut hash);
    hash[0]
}

/// The partition of a hash, by its high bits scaled to `count`. A table picks its slot by the low
/// bits and tells entries apart by the topmost seven.
fn partition_of(hash: u64, count: usize) -> usize {
    ((u128::from(hash.rotate_left(32)) * count as u128) >> 64) as usize
}

/// splitmix64's finalizer, a bijection in which every input bit affects every output bit.
pub(crate) fn mix(word: u64) -> u64 {
    let mut value = word.wrapping_add(0x9e37_79b9_7f4a_7c15);
    value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}
