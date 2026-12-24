//! ry's `Array<T>` at runtime: the `[1, 2, 3]` constructor, the conversions to and from R
//! vectors, and the rules that make an Array strict where an R vector is lenient.
//!
//! An Array is an ordinary R vector with the heap's Array bit set (`Sexp::is_array`), so it
//! keeps R's unboxed storage, `.Call` code reads it as the vector it is, and converting it to an
//! R vector only clears the bit. The bit promises three invariants that R vectors lack: the
//! vector has no attributes, holds no NA, and is homogeneous. An Array of logical, integer,
//! double or character items is that atomic vector, an Array of `I64`s is the dense `I64` vector
//! (see `numbers`), and an Array of records, tuples, tags, dictionaries, sets or Arrays is a
//! list. Setting any attribute clears the bit (see
//! `Heap::set_attrib`), so no code path can produce an Array with names or a class.

use {
    crate::{
        builtins::{BuiltinDef, Call, builtin},
        coerce, numbers,
        unwind::{R, error_in},
        values::{self, alloc, length, missing_arg, nil, symbol_name},
    },
    heap::object::{NA_INTEGER, NA_LOGICAL, Sexp, SexpType, Slot},
};

pub const BUILTINS: &[BuiltinDef] = &[
    builtin(".ry_array", -1, do_array).written_in_ry(),
    builtin(".ry_is_list", 1, do_is_list),
    builtin(".ry_items", 2, do_items)
        .accepting_native()
        .written_in_ry(),
];

/// What an Array holds, which is also what an operator or an assignment must match.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Items {
    Logical,
    Integer,
    Double,
    Character,
    I64,
    /// Records, tuples, tags, dictionaries, sets or Arrays, stored in a list.
    RyValues,
}

impl Items {
    fn name(self) -> &'static str {
        match self {
            Items::Logical => "logical",
            Items::Integer => "integer",
            Items::Double => "double",
            Items::Character => "character",
            Items::I64 => "I64",
            Items::RyValues => "ry value",
        }
    }

    /// The ry type of one item, as a diagnostic names it.
    fn item_type(self) -> &'static str {
        match self {
            Items::Logical => "Bool",
            Items::Integer | Items::I64 => "I64",
            Items::Double => "F64",
            Items::Character => "Str",
            Items::RyValues => "list",
        }
    }

    fn storage(self) -> SexpType {
        match self {
            Items::Logical => SexpType::Logical,
            Items::Integer => SexpType::Integer,
            Items::Double => SexpType::Real,
            Items::Character => SexpType::String,
            Items::I64 => SexpType::I64,
            Items::RyValues => SexpType::List,
        }
    }
}

/// The item kind of an Array.
pub unsafe fn items(array: Sexp) -> Items {
    match array.kind() {
        SexpType::Logical => Items::Logical,
        SexpType::Integer => Items::Integer,
        SexpType::Real => Items::Double,
        SexpType::String => Items::Character,
        SexpType::I64 => Items::I64,
        _ => Items::RyValues,
    }
}

/// Whether `value` is a ry value an Array may hold as an item.
pub unsafe fn is_ry_value(value: Sexp) -> bool {
    value.kind() == SexpType::Record || value.is_array()
}

/// Marks `vector`, which the caller just allocated and nobody else references, as an Array.
pub unsafe fn finish(vector: Sexp) -> Sexp {
    vector.set_array(true);
    vector
}

/// An empty Array in `storage`.
pub unsafe fn empty_of(storage: SexpType) -> R<Sexp> {
    Ok(finish(alloc(storage, 0)?))
}

/// The positions of the first `limit` missing values in an atomic vector, in increasing order.
pub unsafe fn missing_positions(vector: Sexp, limit: usize) -> Vec<usize> {
    fn found(missing: impl Iterator<Item = bool>, limit: usize) -> Vec<usize> {
        missing
            .enumerate()
            .filter_map(|(position, missing)| missing.then_some(position))
            .take(limit)
            .collect()
    }
    match vector.kind() {
        SexpType::Logical | SexpType::Integer => {
            let missing = if vector.kind() == SexpType::Logical {
                NA_LOGICAL
            } else {
                NA_INTEGER
            };
            found(
                values::ints(vector).iter().map(|&item| item == missing),
                limit,
            )
        }
        SexpType::Real => found(
            values::reals(vector).iter().map(|item| item.is_nan()),
            limit,
        ),
        SexpType::String => found(
            (0..length(vector))
                .map(|index| values::string_elt(vector, index) == values::na_string()),
            limit,
        ),
        _ => Vec::new(),
    }
}

/// `items` with each plain R number converted to an `I64`, the type of the other items, as an
/// unsuffixed literal converts where it meets an `I64`; or why one does not fit.
unsafe fn literals_as_numbers(items: &[Sexp]) -> R<Result<Vec<Sexp>, String>> {
    let mut converted = Vec::with_capacity(items.len());
    for &item in items {
        let plain = matches!(item.kind(), SexpType::Integer | SexpType::Real)
            && !item.is_array()
            && !item.is_object();
        if !plain {
            converted.push(item);
            continue;
        }
        let Ok(source) = numbers::r_source(item) else {
            converted.push(item);
            continue;
        };
        match numbers::convert(source) {
            Some(number) => converted.push(numbers::alloc(number)?),
            None => {
                return Ok(Err(format!(
                    "{} does not fit I64, the type of the list's other items",
                    numbers::source_text(source)
                )));
            }
        }
    }
    Ok(Ok(converted))
}

/// The item kind a single value contributes to an Array literal, or why it cannot be an item.
unsafe fn item_kind(value: Sexp) -> Result<Items, String> {
    if numbers::is_number(value) {
        return Ok(Items::I64);
    }
    if is_ry_value(value) {
        return Ok(Items::RyValues);
    }
    let kind = match value.kind() {
        SexpType::Logical => Items::Logical,
        SexpType::Integer => Items::Integer,
        SexpType::Real => Items::Double,
        SexpType::String => Items::Character,
        _ => {
            return Err(format!(
                "a list item must be a single logical, integer, double or character value or a ry value, not {}",
                describe(value)
            ));
        }
    };
    if value.is_object() || length(value) != 1 {
        return Err(format!(
            "a list item must be a single value, not {}; convert a vector with `List.from_r()`",
            describe(value)
        ));
    }
    if !missing_positions(value, 1).is_empty() {
        if kind == Items::Double && !values::is_na(values::reals(value)[0]) {
            return Err("a list cannot hold NaN, which only an undefined computation such as `0 / 0` produces; mark an item that has no value with a tag instead, as in `[:Some(1.5), :None]`".to_owned());
        }
        return Err("a list cannot hold NA; mark an item that may be missing with a tag instead, as in `[:Some(1), :None]`".to_owned());
    }
    Ok(kind)
}

/// `value` for an error message, such as "a double vector of length 3".
pub unsafe fn describe(value: Sexp) -> String {
    if value.is_array() {
        return format!("a list of {} items", length(value));
    }
    if value == nil() {
        return "NULL".to_owned();
    }
    if numbers::is_number(value) {
        return "an I64".to_owned();
    }
    let name = coerce::type_name(value);
    if value.kind().is_atomic() {
        format!("a {name} vector of length {}", length(value))
    } else {
        format!("a {name}")
    }
}

unsafe fn do_array(call: &Call<'_>) -> R<Sexp> {
    let mut items = Vec::with_capacity(call.args.len());
    for arg in call.args {
        if arg.value == missing_arg() {
            return Err(call.error("a list item is empty"));
        }
        if arg.tag.kind() == SexpType::Symbol && !symbol_name(arg.tag).is_empty() {
            return Err(call.error("a list's items have no names; use a record for named fields"));
        }
        items.push(arg.value);
    }
    from_items(&items)?.map_err(|message| call.error(message))
}

/// `.ry_items(list, "I64")`: `list` itself, or an empty list of the named item type when `list` is
/// empty. An empty list built at run time from no items, such as `List.map` over an empty list, is
/// stored as `logical`, so the preflight wraps each list expression whose item type only the
/// checker knows (`preflight::elaborate`). The names are `"I64"`, `"F64"`, `"Str"` and
/// `"list"`, the storage of records, tuples, tags and nested lists. A dictionary or a set passes
/// through unchanged: its `"Dict<K, V>"` or `"Set<T>"` name is for typed code, which lays the
/// collection out by it.
///
/// Around a `List.from_r(x)` or `List.from_r_or(x, default)` the name is the item type the
/// checker gave the conversion, and the conversion gives a list of that type or fails
/// ([`checked_conversion`]); around a `List.from_r_missing(x)` it is the type of the items inside
/// `:Ok` ([`checked_missing`]); around a `Num.from_r(x)` it is `"I64"` or `"F64"`, and the
/// conversion gives that number or fails ([`numbers::checked_number`]); around a
/// `List.map_try(list, f)` it is the item type of the list inside `:Ok`. The test is the call's
/// text, because the preflight writes the wrapper around the standard library's calls only.
unsafe fn do_items(call: &Call<'_>) -> R<Sexp> {
    let list = call.arg(0);
    let converted = call.call.cdr().car();
    let conversion = (converted.kind() == SexpType::Language
        && converted.car().kind() == SexpType::Symbol)
        .then(|| symbol_name(converted.car()));
    if conversion.as_deref() == Some("Num.from_r") {
        let expected = match values::as_string_scalar(call.arg(1))?.as_deref() {
            Some("I64") => Items::I64,
            Some("F64") => Items::Double,
            _ => return Err(call.error("the number type must be \"I64\" or \"F64\"")),
        };
        return numbers::checked_number(converted, list, expected);
    }
    let mut list = list;
    let mut mapped_try = false;
    if conversion.as_deref() == Some("List.map_try")
        && let Some((name, Some(payload))) = crate::standard_library::tag_parts(list)?
        && name == "Ok"
        && payload.is_array()
        && length(payload) == 0
    {
        list = payload;
        mapped_try = true;
    }
    if !list.is_array() {
        return Ok(list);
    }
    let missing = conversion.as_deref() == Some("List.from_r_missing");
    let converts = missing
        || matches!(
            conversion.as_deref(),
            Some("List.from_r" | "List.from_r_or")
        );
    if length(list) != 0 && !converts {
        return Ok(list);
    }
    let name = values::as_string_scalar(call.arg(1))?;
    let expected = match name.as_deref() {
        Some("I64") => Items::I64,
        Some("F64") => Items::Double,
        Some("Str") => Items::Character,
        Some("list") => Items::RyValues,
        _ => return Err(call.error("the item type must be \"I64\", \"F64\", \"Str\" or \"list\"")),
    };
    if missing {
        return checked_missing(converted, list, expected);
    }
    if converts && expected != Items::RyValues {
        return checked_conversion(converted, list, expected);
    }
    if length(list) != 0 {
        return Ok(list);
    }
    let empty = empty_in(list, expected.storage())?;
    if mapped_try {
        return crate::standard_library::ok(empty);
    }
    Ok(empty)
}

/// The list the `List.from_r` call `conversion` gave, as a list of `expected` items, the type
/// the checker gave the conversion.
///
/// The checker types the conversion from R's vector types, and a vector R code types as
/// `double` holds integers whenever R computed it from integers (`abs(-3:3)`, `sample(5)`), as
/// a vector typed `integer` or `double` may hold logicals. R converts such a vector wherever
/// it needs the wider type, so the conversion does the same: `Bool` items become `I64` or
/// `F64`, and `I64` items become `F64`. An empty list has no items to tell its type by and
/// becomes an empty list of `expected`. Any other difference means R code gave a value its
/// types do not describe, which nothing can convert, so it is an error. The interpreter and
/// compiled typed code both convert through this function, so they agree on every vector.
pub unsafe fn checked_conversion(conversion: Sexp, list: Sexp, expected: Items) -> R<Sexp> {
    let found = items(list);
    if found == expected {
        return Ok(list);
    }
    if length(list) == 0 {
        return empty_in(list, expected.storage());
    }
    match (found, expected) {
        (Items::Logical | Items::Integer, Items::I64) => {
            let items = values::ints(list);
            let widened: Vec<i64> = items.iter().map(|&item| i64::from(item)).collect();
            numbers::list(&widened)
        }
        (Items::Logical | Items::Integer, Items::Double) => {
            let items = values::ints(list);
            let widened: Vec<f64> = items.iter().map(|&item| f64::from(item)).collect();
            Ok(finish(values::real_vector(&widened)?))
        }
        (Items::I64, Items::Double) => {
            let items = list.slice::<i64>();
            let widened: Vec<f64> = items.iter().map(|&item| item as f64).collect();
            Ok(finish(values::real_vector(&widened)?))
        }
        _ => Err(conversion_mismatch(
            &crate::deparse::deparse_first_line(conversion),
            format!("List<{}>", found.item_type()),
            format!("List<{}>", expected.item_type()),
            expected,
        )),
    }
}

/// The list the `List.from_r_missing` call `conversion` gave, with the items inside its `:Ok`
/// tags as `expected`, the type the checker gave them. They widen as [`checked_conversion`]
/// widens a list's items, and any other difference is the same error.
pub unsafe fn checked_missing(conversion: Sexp, list: Sexp, expected: Items) -> R<Sexp> {
    let missing = crate::standard_library::err("Missing")?;
    let count = length(list);
    let found = (0..count)
        .map(|position| list.element(position))
        .find(|&item| item != missing && item.kind() == SexpType::Record)
        .map(|item| match item.record_slot(0) {
            Slot::Real(_) => Items::Double,
            Slot::Integer(_) => Items::Integer,
            Slot::Logical(_) => Items::Logical,
            Slot::Handle(value) => items(value),
        });
    let Some(found) = found else {
        return Ok(list);
    };
    if found == expected {
        return Ok(list);
    }
    let widens = matches!(
        (found, expected),
        (Items::Logical | Items::Integer, Items::I64 | Items::Double) | (Items::I64, Items::Double)
    );
    if !widens {
        return Err(conversion_mismatch(
            &crate::deparse::deparse_first_line(conversion),
            format!("List<Result<{}, :Missing>>", found.item_type()),
            format!("List<Result<{}, :Missing>>", expected.item_type()),
            expected,
        ));
    }
    let mut items = Vec::with_capacity(count);
    for position in 0..count {
        let item = list.element(position);
        if item == missing || item.kind() != SexpType::Record {
            items.push(item);
            continue;
        }
        let number = match item.record_slot(0) {
            Slot::Integer(number) | Slot::Logical(number) => i64::from(number),
            Slot::Real(number) => number as i64,
            Slot::Handle(value) if value.kind() == SexpType::I64 => value.slice::<i64>()[0],
            Slot::Handle(value) => i64::from(values::ints(value)[0]),
        };
        let widened = match expected {
            Items::I64 => numbers::alloc(number)?,
            _ => values::scalar_real(number as f64)?,
        };
        items.push(crate::standard_library::ok(widened)?);
    }
    from_items(&items)?.map_err(crate::unwind::error)
}

/// The error of the conversion written `conversion` that gave a `found` where the type checker
/// expects an `expected`, a list of `items`.
fn conversion_mismatch(
    conversion: &str,
    found: String,
    expected: String,
    items: Items,
) -> crate::unwind::Unwind {
    crate::unwind::error(format!(
        "`{conversion}` gave a `{found}` where the type checker expects a `{expected}`, the type \
         of the R code it read: convert the vector to that type in R first{}",
        match items {
            Items::I64 => ", for example with `as.integer()`",
            Items::Double => ", for example with `as.numeric()`",
            Items::Character => ", for example with `as.character()`",
            _ => "",
        }
    ))
}

/// An empty list in `storage` with the room `list`, which is empty, set aside with
/// `List.with_capacity`.
unsafe fn empty_in(list: Sexp, storage: SexpType) -> R<Sexp> {
    if list.kind() == storage {
        return Ok(list);
    }
    if crate::heap().is_resizable(list) {
        return Ok(finish(crate::standard_library::resizable(
            storage,
            0,
            list.capacity() as usize,
        )?));
    }
    Ok(finish(alloc(storage, 0)?))
}

/// An Array of `items`, each a single non-NA value or a ry value, all of one kind; or why they
/// cannot form one. An empty Array is a logical vector of length zero.
pub unsafe fn from_items(items: &[Sexp]) -> R<Result<Sexp, String>> {
    let converted;
    let items = if items.iter().any(|&item| numbers::is_number(item)) {
        match literals_as_numbers(items)? {
            Ok(items) => {
                converted = items;
                &converted[..]
            }
            Err(message) => return Ok(Err(message)),
        }
    } else {
        items
    };
    let mut kind = None;
    for (position, &value) in items.iter().enumerate() {
        let item = match item_kind(value) {
            Ok(item) => item,
            Err(message) => return Ok(Err(message)),
        };
        match kind {
            None => kind = Some(item),
            Some(first) if first != item => {
                return Ok(Err(format!(
                    "a list's items must all have one type, but item 1 is {} and item {} is {}",
                    first.name(),
                    position + 1,
                    item.name()
                )));
            }
            Some(_) => {}
        }
    }
    let kind = kind.unwrap_or(Items::Logical);
    let result = alloc(kind.storage(), items.len())?;
    for (index, &value) in items.iter().enumerate() {
        store_single(kind, value, result, index);
    }
    Ok(Ok(finish(result)))
}

pub(crate) unsafe fn class_text(value: Sexp) -> String {
    values::strings(values::class_attr(value))
        .into_iter()
        .flatten()
        .map(|name| format!("\"{name}\""))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Whether a value has the packed list layout, which tests use to observe that an operation
/// keeps it.
unsafe fn do_is_list(call: &Call<'_>) -> R<Sexp> {
    values::scalar_bool(call.arg(0).is_array())
}

/// An operator applied to at least one Array: `operator` is its spelling, `operands` its one or
/// two arguments. Returns whether the strict rules govern it, checking them first: two Arrays
/// must have one item type and one length, and the operator must suit the items.
///
/// An operand that is neither an Array nor a single item of the Array's item type (an R
/// vector, an `NA`, a number of the other numeric type) makes it `false`: R's operator then
/// runs and the result is the plain R vector R would build, as an Array replacement does with a
/// value that is not an item. That keeps base R code working when it combines an Array with a
/// vector it derived, as `str()` does with `ob - signif(ob, digits)`. Typed code never gets
/// there, because the checker rejects such an operand.
pub unsafe fn check_operands(
    call: Sexp,
    operator: &str,
    class: OperatorClass,
    operands: &[Sexp],
) -> R<bool> {
    let arrays: Vec<Sexp> = operands
        .iter()
        .copied()
        .filter(|value| value.is_array())
        .collect();
    let Some(&first) = arrays.first() else {
        return Ok(false);
    };
    let kind = items(first);
    if let [left, right] = arrays[..] {
        if length(left) != length(right) {
            return Err(error_in(
                call,
                format!(
                    "`{operator}` needs lists of the same length, but they have {} and {} items; a list is never recycled",
                    length(left),
                    length(right)
                ),
            ));
        }
        if items(right) != kind {
            return Err(error_in(
                call,
                format!(
                    "`{operator}` needs operands with one item type, but one is {} and the other is {}; convert one explicitly",
                    kind.name(),
                    items(right).name()
                ),
            ));
        }
    }
    // No operator is defined on ry values, so their own message beats R's fallback error.
    let plain_items_fit = kind == Items::RyValues
        || operands
            .iter()
            .filter(|value| !value.is_array())
            .all(|&value| item_kind(value).is_ok_and(|found| found == kind));
    if !plain_items_fit {
        return Ok(false);
    }
    let allowed = match class {
        OperatorClass::Arithmetic => matches!(kind, Items::Integer | Items::Double | Items::I64),
        OperatorClass::Comparison => kind != Items::RyValues,
        OperatorClass::Logic => kind == Items::Logical,
    };
    if !allowed {
        return Err(error_in(
            call,
            format!(
                "`{operator}` is not defined for a list of {} items",
                kind.name()
            ),
        ));
    }
    Ok(true)
}

#[derive(Clone, Copy)]
pub enum OperatorClass {
    Arithmetic,
    Comparison,
    Logic,
}

/// The result of an operator on Arrays, which R computed as a plain vector, as an Array. A
/// missing value (integer overflow, `0 / 0`) is an error, because an Array cannot hold one.
pub unsafe fn finish_result(call: Sexp, operator: &str, result: Sexp) -> R<Sexp> {
    if let Some(&position) = missing_positions(result, 1).first() {
        return Err(error_in(
            call,
            format!(
                "`{operator}` produced a missing value at item {} (an integer overflow or an undefined result such as 0 / 0), which a list cannot hold",
                position + 1
            ),
        ));
    }
    // Small results may be shared constants; never flag one of those in place.
    let result =
        if values::maybe_shared(result) || length(result) <= 1 || values::has_attributes(result) {
            let copy = values::shallow_duplicate(result)?;
            values::clear_attributes(copy);
            copy
        } else {
            result
        };
    Ok(finish(result))
}

/// `array[i]`: the items that positions `i` select, as an Array. `array[]` is the Array itself.
pub unsafe fn subset(array: Sexp, indices: &[Sexp], call: Sexp) -> R<Sexp> {
    let index = match indices {
        [] => return Ok(array),
        [index] if *index == missing_arg() => return Ok(array),
        [index] => *index,
        _ => {
            return Err(error_in(
                call,
                "a list has one dimension, so `[` takes one index",
            ));
        }
    };
    let positions = positions(array, index, call)?;
    let kind = items(array);
    let result = alloc(kind.storage(), positions.len())?;
    for (target, &source) in positions.iter().enumerate() {
        copy_item(array, source, result, target);
    }
    Ok(finish(result))
}

/// `array[[i]]`: the item at position `i`, which must exist.
pub unsafe fn subset2(array: Sexp, indices: &[Sexp], call: Sexp) -> R<Sexp> {
    let position = single_position(array, indices, call, "[[")?;
    item(array, position)
}

/// `array[i] <- value`, where `value` is a single item or an Array with one item per position,
/// of the Array's item type. `None` means `value` is not that (an NA, an R vector, another item
/// type), and the caller then assigns into the plain R vector instead. That keeps R code working
/// when it receives an Array, as base `ifelse()` does when it assigns doubles into its logical
/// `test`. Typed code never gets there, because the checker rejects such a value; the rules it
/// cannot check, a position in bounds and no recycling, stay errors.
pub unsafe fn subassign(array: Sexp, indices: &[Sexp], value: Sexp, call: Sexp) -> R<Option<Sexp>> {
    let kind = items(array);
    if !fits(kind, value, false) {
        return refuse_mixed(kind, indices, value, call);
    }
    let positions = match indices {
        [] => (0..length(array)).collect(),
        [index] if *index == missing_arg() => (0..length(array)).collect(),
        [index] => positions(array, *index, call)?,
        _ => {
            return Err(error_in(
                call,
                "a list has one dimension, so `[<-` takes one index",
            ));
        }
    };
    if value.is_array() && length(value) != positions.len() {
        return Err(error_in(
            call,
            format!(
                "`[<-` assigns {} positions but the replacement list has {} items; a list is never recycled",
                positions.len(),
                length(value)
            ),
        ));
    }
    let target = writable(array)?;
    for (offset, &position) in positions.iter().enumerate() {
        if value.is_array() {
            copy_item(value, offset, target, position);
        } else {
            store_single(kind, value, target, position);
        }
    }
    Ok(Some(target))
}

/// `array[[i]] <- value`, under the rules of [`subassign`]: `None` when `value` is not one item
/// of the Array's item type, and an error when `i` is not one position in bounds.
pub unsafe fn subassign2(
    array: Sexp,
    indices: &[Sexp],
    value: Sexp,
    call: Sexp,
) -> R<Option<Sexp>> {
    let kind = items(array);
    if !fits(kind, value, true) {
        return refuse_mixed(kind, indices, value, call);
    }
    let position = single_position(array, indices, call, "[[<-")?;
    let target = writable(array)?;
    store_single(kind, value, target, position);
    Ok(Some(target))
}

/// The item at `position` as an R value: a fresh scalar, or the ry value the list holds.
pub unsafe fn item(array: Sexp, position: usize) -> R<Sexp> {
    match array.kind() {
        SexpType::Logical => values::scalar_logical(values::ints(array)[position]),
        SexpType::Integer => values::scalar_integer(values::ints(array)[position]),
        SexpType::Real => values::scalar_real(values::reals(array)[position]),
        SexpType::String => values::scalar_string_charsxp(values::string_elt(array, position)),
        SexpType::I64 => numbers::alloc(array.slice::<i64>()[position]),
        _ => Ok(values::list_elt(array, position)),
    }
}

/// A new Array of the items of `array` from `start` up to, not including, `end`, stored like
/// `array`.
pub unsafe fn slice(array: Sexp, start: usize, end: usize) -> R<Sexp> {
    gather(array, start..end.max(start))
}

/// A new Array of the items of `array` at `positions`, in that order, stored like `array`. The
/// items move in their packed form, so a million doubles reordered allocate one vector rather
/// than a million scalars.
pub unsafe fn gather(array: Sexp, positions: impl ExactSizeIterator<Item = usize>) -> R<Sexp> {
    let result = alloc(array.kind(), positions.len())?;
    for (target, source) in positions.enumerate() {
        copy_item(array, source, result, target);
    }
    Ok(finish(result))
}

unsafe fn copy_item(from: Sexp, source: usize, to: Sexp, target: usize) {
    match from.kind() {
        SexpType::Logical | SexpType::Integer => {
            values::ints_mut(to)[target] = values::ints(from)[source]
        }
        SexpType::Real => values::reals_mut(to)[target] = values::reals(from)[source],
        SexpType::I64 => to.slice_mut::<i64>()[target] = from.slice::<i64>()[source],
        SexpType::String => values::set_elt(to, target, values::string_elt(from, source)),
        _ => values::set_elt(to, target, values::list_elt(from, source)),
    }
}

/// Whether `value` is one item of the non-empty Array `array`'s item type, as a list literal
/// accepts it: an `I64` Array also takes a plain R number that holds a whole `I64`. It allocates
/// nothing, so an update checks every item before it changes the Array.
pub unsafe fn holds_item(array: Sexp, value: Sexp) -> bool {
    let kind = items(array);
    (kind == Items::I64 && whole_literal(value).is_some())
        || item_kind(value).is_ok_and(|item| item == kind)
}

/// Stores `value`, which [`holds_item`] accepted, at `position` of `array`.
pub unsafe fn store_item(array: Sexp, value: Sexp, position: usize) {
    let kind = items(array);
    match whole_literal(value) {
        Some(number) if kind == Items::I64 => array.slice_mut::<i64>()[position] = number,
        _ => store_single(kind, value, array, position),
    }
}

/// Swaps the items at `first` and `second` of `array` in its own storage.
pub unsafe fn swap_items(array: Sexp, first: usize, second: usize) {
    match items(array) {
        Items::Logical | Items::Integer => values::ints_mut(array).swap(first, second),
        Items::Double => values::reals_mut(array).swap(first, second),
        Items::I64 => array.slice_mut::<i64>().swap(first, second),
        Items::Character | Items::RyValues => {
            let (left, right) = (array.element(first), array.element(second));
            values::set_elt(array, first, right);
            values::set_elt(array, second, left);
        }
    }
}

/// A plain length-one R integer or double that holds a whole `I64`, which a list of `I64`s
/// takes as an unsuffixed literal converts. ALTREP is left to the general path, because reading
/// it may allocate.
unsafe fn whole_literal(value: Sexp) -> Option<i64> {
    let plain = matches!(value.kind(), SexpType::Integer | SexpType::Real)
        && !value.is_array()
        && !value.is_object()
        && !value.is_altrep();
    if !plain {
        return None;
    }
    numbers::r_source(value).ok().and_then(numbers::convert)
}

unsafe fn store_single(kind: Items, value: Sexp, to: Sexp, target: usize) {
    match kind {
        Items::Logical | Items::Integer => values::ints_mut(to)[target] = values::ints(value)[0],
        Items::Double => values::reals_mut(to)[target] = values::reals(value)[0],
        Items::Character => values::set_elt(to, target, values::string_elt(value, 0)),
        Items::I64 => to.slice_mut::<i64>()[target] = value.slice::<i64>()[0],
        Items::RyValues => values::set_elt(to, target, value),
    }
}

/// The Array itself when nothing else references it, or else a copy flagged as an Array again
/// (a copy drops the bit, see `values::duplicate`).
unsafe fn writable(array: Sexp) -> R<Sexp> {
    if values::maybe_shared(array) {
        Ok(finish(values::duplicate(array)?))
    } else {
        Ok(array)
    }
}

/// Whether `builtin` indexes a ry List when its first argument is an Array, where `I64`
/// positions and `List<I64>` positions are native arguments the position rules read directly.
pub fn indexes_by_numbers(builtin: &str) -> bool {
    matches!(builtin, "[" | "[[" | "[<-" | "[[<-")
}

/// The fallback for a value an Array cannot hold. An R vector takes it, but a `List<I64>` has no
/// R vector to fall back to, because its items cross into R only by an explicit conversion, and
/// an `I64` position is no R subscript, so the assignment typed code makes cannot fall back either.
unsafe fn refuse_mixed(kind: Items, indices: &[Sexp], value: Sexp, call: Sexp) -> R<Option<Sexp>> {
    if kind == Items::I64 {
        return Err(error_in(
            call,
            "a `List<I64>` holds only `I64` items; convert it with `List.to_r()` to assign anything else",
        ));
    }
    if indices.iter().any(|index| index.kind() == SexpType::I64) {
        let reason = match item_kind(value) {
            Err(reason) => reason,
            Ok(_) => format!(
                "a `List<{}>` holds only `{}` items, not {}",
                kind.item_type(),
                kind.item_type(),
                describe(value)
            ),
        };
        return Err(error_in(call, reason));
    }
    Ok(None)
}

/// Whether `value` can be stored in an Array of `kind` items: a single item of that kind, or
/// (for `[<-`, which assigns several positions) an Array of them. An Array of ry values holds an
/// Array as one item, so `[[<-` stores it whole.
unsafe fn fits(kind: Items, value: Sexp, single: bool) -> bool {
    if value.is_array() && !(single && kind == Items::RyValues) {
        return !single && items(value) == kind;
    }
    item_kind(value).is_ok_and(|found| found == kind)
}

/// An `I64` index (a position, or a list of them, as typed code writes them) as the R double
/// vector the position rules read; any other index as it is. Positions are list lengths, far
/// below 2^53, so the conversion is exact for every position in bounds.
unsafe fn native_positions(index: Sexp) -> R<Sexp> {
    if index.kind() != SexpType::I64 {
        return Ok(index);
    }
    let positions: Vec<f64> = index
        .slice::<i64>()
        .iter()
        .map(|&position| position as f64)
        .collect();
    values::real_vector(&positions)
}

/// The one position `[[` and `[[<-` take: a positive whole number in bounds.
unsafe fn single_position(array: Sexp, indices: &[Sexp], call: Sexp, operator: &str) -> R<usize> {
    let [index] = indices else {
        return Err(error_in(
            call,
            format!("`{operator}` on a list takes one position"),
        ));
    };
    // The usual position, an `I64` in bounds, needs no conversion.
    if let Some(position) = numbers::read(*index)
        && position >= 1
        && position as u64 <= length(array) as u64
    {
        return Ok(position as usize - 1);
    }
    let single = match index.kind() {
        SexpType::I64 if length(*index) == 1 => Some(index.slice::<i64>()[0] as f64),
        SexpType::Integer if length(*index) == 1 => Some(f64::from(values::ints(*index)[0])),
        SexpType::Real if length(*index) == 1 => Some(values::reals(*index)[0]),
        _ => None,
    };
    match single {
        Some(number) if number >= 1.0 => Ok(positions(array, *index, call)?[0]),
        // Zero and negative numbers select nothing or leave items out in R, which is never the
        // one item `[[` reads.
        Some(number) if number < 1.0 => Err(error_in(
            call,
            format!(
                "position {number} is out of bounds for a list of {} items; positions start at 1",
                length(array)
            ),
        )),
        Some(_) => Err(error_in(
            call,
            format!(
                "position NA is out of bounds for a list of {} items",
                length(array)
            ),
        )),
        None => Err(error_in(
            call,
            format!(
                "`{operator}` on a list takes one whole-number position, not {}",
                describe(*index)
            ),
        )),
    }
}

/// The positions an index selects, as in R but never producing an NA: whole numbers from 1 to
/// the length, or negative ones that leave positions out (zeros select nothing), or a logical
/// mask with one entry per item and no NA. Anything else is an error, because R would answer it
/// with NA or with names an Array does not have.
unsafe fn positions(array: Sexp, index: Sexp, call: Sexp) -> R<Vec<usize>> {
    let count = length(array);
    let index = values::materialize(native_positions(index)?)?;
    match index.kind() {
        SexpType::Logical => {
            let mask = values::ints(index);
            if mask.len() != count {
                return Err(error_in(
                    call,
                    format!(
                        "a logical mask needs one entry per item, but the list has {count} items and the mask {}",
                        mask.len()
                    ),
                ));
            }
            if let Some(position) = mask.iter().position(|&flag| flag == NA_LOGICAL) {
                return Err(error_in(
                    call,
                    format!("the logical mask is NA at {}", position + 1),
                ));
            }
            Ok(mask
                .iter()
                .enumerate()
                .filter(|(_, flag)| **flag != 0)
                .map(|(position, _)| position)
                .collect())
        }
        SexpType::Integer | SexpType::Real => {
            let numbers: Vec<f64> = if index.kind() == SexpType::Integer {
                values::ints(index)
                    .iter()
                    .map(|&number| {
                        if number == NA_INTEGER {
                            f64::NAN
                        } else {
                            f64::from(number)
                        }
                    })
                    .collect()
            } else {
                values::reals(index).to_vec()
            };
            let out_of_bounds = |number: f64| {
                let shown = if number.is_nan() {
                    "NA".to_owned()
                } else {
                    format!("{number}")
                };
                error_in(
                    call,
                    format!("position {shown} is out of bounds for a list of {count} items"),
                )
            };
            // R truncates a fractional position toward zero.
            let mut whole = Vec::with_capacity(numbers.len());
            for number in numbers {
                if number.is_nan() || number > count as f64 {
                    return Err(out_of_bounds(number));
                }
                whole.push(number.trunc());
            }
            if whole.iter().any(|&number| number < 0.0) {
                if whole.iter().any(|&number| number > 0.0) {
                    return Err(error_in(
                        call,
                        "an index cannot mix positive and negative positions",
                    ));
                }
                let mut keep = vec![true; count];
                for number in whole.into_iter().filter(|&number| number < 0.0) {
                    if let Some(slot) = keep.get_mut((-number) as usize - 1) {
                        *slot = false;
                    }
                }
                return Ok(keep
                    .iter()
                    .enumerate()
                    .filter(|(_, kept)| **kept)
                    .map(|(position, _)| position)
                    .collect());
            }
            Ok(whole
                .into_iter()
                .filter(|&number| number >= 1.0)
                .map(|number| number as usize - 1)
                .collect())
        }
        _ => Err(error_in(
            call,
            format!(
                "a list is indexed by positions or a logical mask, not {}",
                describe(index)
            ),
        )),
    }
}
