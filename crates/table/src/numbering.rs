//! Numbers rows by their keys, in no particular order.
//!
//! A join and a grouping by row order only need equal keys to have equal numbers, so neither pays
//! for a sort. Each row's key is hashed, one task per thread takes the keys whose hashes fall in
//! its partition and numbers them in a hash table of its own, and the tables together are an index
//! that the other side of a join looks its rows up in. A match of two hashes is checked against the
//! keys, unless the hash maps the key one to one.

use {
    crate::{
        Result, factor, join,
        kernel::{CodeValues, Codes, PARALLEL_ROWS, Shared, fill_rows, tasks, update_chunks},
        ops::inline_mask,
    },
    foldhash::fast::FixedState,
    hashbrown::HashTable,
    polars::prelude::{Column, DataType},
    polars_arrow::array::{Array, Utf8ViewArray, View},
    polars_core::runtime::THREAD_POOL,
    std::hash::BuildHasher,
};

/// The word of an `NA` in a column of integers or date-times, which hold no such value.
const NA_WORD: u64 = i64::MIN as u64;

/// A key column. Two rows have equal keys exactly when their values here are equal.
pub(crate) enum KeyColumn {
    Words(Vec<u64>),
    Text(Utf8ViewArray),
}

/// The rows of one frame by their key columns.
pub(crate) struct RowKeys {
    columns: Vec<KeyColumn>,
    hashes: Vec<u64>,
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
    keys: &'a RowKeys,
    partitions: Vec<HashTable<Entry>>,
    /// The number of each partition's first key.
    firsts: Vec<u32>,
    /// How many distinct keys there are.
    pub(crate) distinct: u32,
}

/// The column's values as key values, or `None` for a type that cannot be a key. Columns of the
/// same type compare with each other, except factors, whose codes belong to their own levels.
pub(crate) fn key_column(column: &Column) -> Result<Option<KeyColumn>> {
    if let DataType::String = column.dtype() {
        let strings = column.as_materialized_series().str()?.rechunk();
        let array = strings.downcast_iter().next().cloned();
        return Ok(Some(match array {
            Some(array) => KeyColumn::Text(array),
            None => KeyColumn::Words(Vec::new()),
        }));
    }
    if factor::is_factor(column.dtype()) {
        let Some(codes) = Codes::of(column) else {
            return Ok(None);
        };
        return Ok(Some(KeyColumn::Words(fill_rows(column.len(), |row| {
            let valid = codes.validity.as_ref().is_none_or(|bits| bits.get_bit(row));
            match &codes.values {
                _ if !valid => NA_WORD,
                CodeValues::U8(values) => u64::from(values[row]),
                CodeValues::U16(values) => u64::from(values[row]),
                CodeValues::U32(values) => u64::from(values[row]),
            }
        }))));
    }
    let words = match column.dtype() {
        DataType::Float64 => join::order_keys(column)?,
        DataType::Boolean | DataType::Int32 | DataType::Date | DataType::Datetime(..) => {
            let numbers = column.to_physical_repr().cast(&DataType::Int64)?;
            let numbers = numbers.as_materialized_series().i64()?.rechunk();
            match numbers.downcast_iter().next() {
                Some(array) => {
                    let (values, validity) = (array.values().as_slice(), array.validity());
                    fill_rows(values.len(), |row| {
                        if validity.is_none_or(|bits| bits.get_bit(row)) {
                            values[row] as u64
                        } else {
                            NA_WORD
                        }
                    })
                }
                None => Vec::new(),
            }
        }
        _ => return Ok(None),
    };
    Ok(Some(KeyColumn::Words(words)))
}

/// Hashes the keys of `height` rows.
pub(crate) fn row_keys(columns: Vec<KeyColumn>, height: usize) -> RowKeys {
    let mut hashes = vec![0u64; height];
    let state = FixedState::default();
    for column in &columns {
        update_chunks(&mut hashes, |start, out| match column {
            KeyColumn::Words(words) => {
                for (hash, word) in out.iter_mut().zip(&words[start..]) {
                    *hash = mix(hash.rotate_left(32) ^ word);
                }
            }
            KeyColumn::Text(array) => {
                for (offset, hash) in out.iter_mut().enumerate() {
                    let row = start + offset;
                    let word = if !array.is_valid(row) {
                        NA_WORD
                    } else {
                        let view = array.views()[row];
                        if view.length <= View::MAX_INLINE_SIZE {
                            let bits = view.as_u128() & inline_mask(view.length);
                            mix(bits as u64) ^ (bits >> 64) as u64
                        } else {
                            state.hash_one(array.value(row))
                        }
                    };
                    *hash = mix(hash.rotate_left(32) ^ word);
                }
            }
        });
    }
    RowKeys { columns, hashes }
}

/// Numbers the distinct keys, and gives each row's number with the index of the keys.
pub(crate) fn number(keys: &RowKeys) -> (Vec<u32>, Index<'_>) {
    let height = keys.hashes.len();
    let count = if height < PARALLEL_ROWS {
        1
    } else {
        THREAD_POOL.current_num_threads().max(1)
    };
    let mut numbers = vec![0u32; height];
    let out = Shared(numbers.as_mut_ptr());
    let partitions: Vec<HashTable<Entry>> = tasks(height, count, |partition| {
        let mut table: HashTable<Entry> = HashTable::new();
        for (row, hash) in keys.hashes.iter().enumerate() {
            if partition_of(*hash, count) != partition {
                continue;
            }
            let distinct = table.len() as u32;
            let entry = table.entry(
                *hash,
                |entry| entry.hash == *hash && keys.equal(entry.row as usize, keys, row),
                |entry| entry.hash,
            );
            let number = entry
                .or_insert(Entry {
                    hash: *hash,
                    row: row as u32,
                    number: distinct,
                })
                .get()
                .number;
            // SAFETY: a row belongs to one partition, so one task writes it.
            unsafe { out.write(row, number) };
        }
        table
    });
    let mut firsts = Vec::with_capacity(count);
    let mut distinct = 0u32;
    for table in &partitions {
        firsts.push(distinct);
        distinct += table.len() as u32;
    }
    if count > 1 {
        update_chunks(&mut numbers, |start, numbers| {
            for (number, hash) in numbers.iter_mut().zip(&keys.hashes[start..]) {
                *number += firsts[partition_of(*hash, count)];
            }
        });
    }
    let index = Index {
        keys,
        partitions,
        firsts,
        distinct,
    };
    (numbers, index)
}

/// Each row's number in `index`, or [`Index::distinct`] for a key the index lacks.
pub(crate) fn look_up(index: &Index, keys: &RowKeys) -> Vec<u32> {
    let count = index.partitions.len();
    fill_rows(keys.hashes.len(), |row| {
        let hash = keys.hashes[row];
        let partition = partition_of(hash, count);
        index.partitions[partition]
            .find(hash, |entry| {
                entry.hash == hash && index.keys.equal(entry.row as usize, keys, row)
            })
            .map_or(index.distinct, |entry| {
                index.firsts[partition] + entry.number
            })
    })
}

impl RowKeys {
    /// Whether two rows whose hashes are equal have equal keys.
    fn equal(&self, row: usize, other: &RowKeys, other_row: usize) -> bool {
        if let [KeyColumn::Words(_)] = self.columns.as_slice() {
            // `mix` maps one word to one hash.
            return true;
        }
        self.columns
            .iter()
            .zip(&other.columns)
            .all(|(left, right)| match (left, right) {
                (KeyColumn::Words(left), KeyColumn::Words(right)) => left[row] == right[other_row],
                (KeyColumn::Text(left), KeyColumn::Text(right)) => {
                    match (left.is_valid(row), right.is_valid(other_row)) {
                        (true, true) => left.value(row) == right.value(other_row),
                        (left_valid, right_valid) => left_valid == right_valid,
                    }
                }
                _ => false,
            })
    }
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
