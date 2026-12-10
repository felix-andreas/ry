//! ry's standard library: the `Result`, `List`, `Str`, `Num`, `Bool`, `Dict` and `Set` modules,
//! modeled on Roc's builtins. `types/std.Rtypes` declares their types and documents them, and the
//! design and user contract live in the docs (`development/design/standard-library.md`,
//! `reference/standard-library.mdx`, and the generated `reference/std/` pages).
//!
//! The functions are bound in a `package:ry` environment just above `package:base`, so any
//! definition a program or package makes of the same name comes first. Session startup moves them
//! into the `std` namespace and attaches it as `package:std` unless the prelude is off
//! ([`attach_package`]).
//! Every function is written for ry's own values, so each accepts a record, tuple or tag.
//!
//! A dictionary or set is a record object with a fixed layout (see `heap::records`): its keys as
//! one atomic vector, a dictionary's values as a list, and an open-addressing hash index as an
//! integer vector.
//!
//! The values are immutable to the program, but an update reuses its first argument when nothing
//! else can observe it: a temporary, or the value of `x` in `x <- Dict.insert(x, k, v)` when that
//! binding holds the only reference (`Call::reusable`, set by `eval::rebind`). A builtin flagged
//! with `reusing_first_argument` checks [`owned`] and then grows the value in place, so a loop
//! that keeps inserting or appending costs amortized constant time per step, as in Roc.

use {
    crate::{
        annotations::Entry,
        arith::Op,
        arrays,
        builtins::{Arg, BuiltinDef, BuiltinFn, Call, builtin},
        conditions, eval,
        numbers::{self, Overflow, Rounding},
        records, scope,
        sort::{IdenticalFlags, identical},
        unwind::{self, R, Unwind, error},
        values::{
            self, char_str, length, list_vector, missing_arg, nil, scalar_bool, scalar_integer,
            scalar_real, scalar_string,
        },
    },
    heap::{
        HeapError,
        object::{NA_INTEGER, NA_LOGICAL, Sexp, SexpType, Slot, is_na_real},
        records::{Fields, Layout, NativeKind},
    },
    rustc_hash::{FxHashSet, FxHasher},
    smallvec::SmallVec,
    std::{
        cmp::Ordering,
        hash::{Hash, Hasher},
        ops::Range,
        sync::LazyLock,
    },
};

/// A builtin of the library: it takes its arguments by name or position and accepts ry values.
const fn library(name: &'static str, function: crate::builtins::BuiltinFn) -> BuiltinDef {
    builtin(name, -1, function).accepting_native()
}

/// Builds a `BuiltinFn` from an inline body so one-line builtins stay in the table below.
macro_rules! builtin_fn {
    ($call:ident => $body:expr) => {{
        unsafe fn f($call: &Call<'_>) -> R<Sexp> {
            $body
        }
        f
    }};
}

/// Builds a `Num.*` `BuiltinFn` that delegates to `numbers` when an `I64` argument is present.
macro_rules! num_fn {
    ($call:ident => $body:expr) => {
        num_fn!($call => numbers::library($call); $body)
    };
    ($call:ident => $native:expr; $body:expr) => {
        builtin_fn!($call => {
            if numbers::has_number_argument($call) {
                return $native;
            }
            $body
        })
    };
}

/// Declares [`BUILTINS`] and [`IS_LEAF`] together so every builtin's leaf status is derived from
/// whether it takes a callback or updates its first argument in place.
macro_rules! library_builtins {
    (@def $name:literal, $func:expr) => { library($name, $func) };
    (@def $name:literal, $func:expr, callback) => { library($name, $func) };
    (@def $name:literal, $func:expr, reuses) => { library($name, $func).reusing_first_argument() };
    (@def $name:literal, $func:expr, callback, reuses) => {
        library($name, $func).reusing_first_argument()
    };
    (@def $name:literal, $func:expr, callback, invisible) => {
        library($name, $func).invisible()
    };
    (@leaf) => { true };
    (@leaf $($flag:ident),+) => { false };
    ($( $name:literal $( [$($flag:ident),+] )? => $func:expr ; )*) => {
        pub const BUILTINS: &[BuiltinDef] = &[
            $( library_builtins!(@def $name, $func $(, $($flag),+ )?) ),*
        ];
        const IS_LEAF: &[bool] = &[
            $( library_builtins!(@leaf $( $($flag),+ )?) ),*
        ];
    };
}

/// Whether the library builtin `name` never runs R code and never updates its first argument in
/// place, so compiled code may call it without saving its state first. Reading an ALTREP argument
/// can still run R code through its class's methods, so compiled code checks each boxed
/// argument's ALTREP flag before trusting the leaf. The test
/// `leaves_are_the_functions_without_callbacks` keeps this table equal to that rule.
pub fn is_leaf(name: &str) -> bool {
    static LEAVES: LazyLock<FxHashSet<&'static str>> = LazyLock::new(|| {
        BUILTINS
            .iter()
            .zip(IS_LEAF)
            .filter_map(|(definition, &leaf)| leaf.then_some(definition.name))
            .collect()
    });
    LEAVES.contains(name)
}

library_builtins! {
    "Result.is_ok" => builtin_fn!(call => {
        let [result] = arguments(call, ["result"])?;
        scalar_bool(result_parts(call, "result", result)?.0)
    });
    "Result.is_err" => builtin_fn!(call => {
        let [result] = arguments(call, ["result"])?;
        scalar_bool(!result_parts(call, "result", result)?.0)
    });
    "Result.with_default" => result_with_default;
    "Result.map" [callback] => result_map::<true>;
    "Result.map_err" [callback] => result_map::<false>;
    "Result.map_both" [callback] => result_map_both;
    "Result.and_then" [callback] => result_chain::<true>;
    "Result.on_err" [callback] => result_chain::<false>;
    "Result.map2" [callback] => result_map2;
    "List.from_r" => numbers::list_from_r::<{ numbers::NA_REFUSED }>;
    "List.from_r_or" => numbers::list_from_r::<{ numbers::NA_FILLED }>;
    "List.from_r_missing" => numbers::list_from_r::<{ numbers::NA_KEPT }>;
    "List.to_r" => list_to_r;
    "List.len" => builtin_fn!(call => {
        let [list] = arguments(call, ["list"])?;
        whole_number(list_count(call, "list", list)?)
    });
    "List.is_empty" => builtin_fn!(call => {
        let [list] = arguments(call, ["list"])?;
        scalar_bool(list_count(call, "list", list)? == 0)
    });
    "List.get" => list_get;
    "List.set" [reuses] => list_set;
    "List.update" [callback, reuses] => list_update;
    "List.append" [reuses] => list_append;
    "List.prepend" => list_prepend;
    "List.concat" [reuses] => list_concat;
    "List.single" => builtin_fn!(call => {
        let [value] = arguments(call, ["value"])?;
        new_list(&[value])
    });
    "List.repeat" => list_repeat;
    "List.range" => builtin_fn!(call => numbers::range(call, MAX_LIST_SIZE));
    "List.reverse" => builtin_fn!(call => {
        let [list] = arguments(call, ["list"])?;
        let count = list_count(call, "list", list)?;
        picked(call, list, (0..count).rev())
    });
    "List.join" => list_join;
    "List.map" [callback] => list_map::<false>;
    "List.map_with_index" [callback] => list_map::<true>;
    "List.map2" [callback] => list_map_n::<3>;
    "List.map3" [callback] => list_map_n::<4>;
    "List.map4" [callback] => list_map_n::<5>;
    "List.join_map" [callback] => list_join_map;
    "List.keep_if" [callback] => list_filter::<true>;
    "List.keep_if_try" [callback] => list_keep_if_try;
    "List.drop_if" [callback] => list_filter::<false>;
    "List.keep_oks" [callback] => list_keep_results::<true>;
    "List.keep_errs" [callback] => list_keep_results::<false>;
    "List.map_try" [callback] => list_map_try;
    "List.walk" [callback] => list_walk::<false, false, false, false>;
    "List.walk_backwards" [callback] => list_walk::<true, false, false, false>;
    "List.walk_until" [callback] => list_walk::<false, false, true, false>;
    "List.walk_backwards_until" [callback] => list_walk::<true, false, true, false>;
    "List.walk_with_index" [callback] => list_walk::<false, true, false, false>;
    "List.walk_with_index_until" [callback] => list_walk::<false, true, true, false>;
    "List.walk_from" [callback] => list_walk::<false, false, false, true>;
    "List.walk_from_until" [callback] => list_walk::<false, false, true, true>;
    "List.walk_try" [callback] => list_walk_try;
    "List.for_each" [callback, invisible] => list_for_each::<false>;
    "List.for_each_try" [callback] => list_for_each::<true>;
    "List.any" [callback] => builtin_fn!(call => scalar_bool(find(call, false)?.1.is_some()));
    "List.all" [callback] => list_all;
    "List.contains" => list_contains;
    "List.count_if" [callback] => list_count_if;
    "List.find_first" [callback] => list_find::<false, false>;
    "List.find_last" [callback] => list_find::<true, false>;
    "List.find_first_index" [callback] => list_find::<false, true>;
    "List.find_last_index" [callback] => list_find::<true, true>;
    "List.first" => list_end::<false>;
    "List.last" => list_end::<true>;
    "List.take_first" => list_slice::<true, false>;
    "List.take_last" => list_slice::<true, true>;
    "List.drop_first" => list_slice::<false, false>;
    "List.drop_last" => list_slice::<false, true>;
    "List.drop_at" => list_drop_at;
    "List.sublist" => list_sublist;
    "List.split_at" => list_split_at;
    "List.chunks_of" => list_chunks_of;
    "List.intersperse" => list_intersperse;
    "List.sort_with" [callback] => list_sort_with;
    "List.sum" => list_fold::<false>;
    "List.product" => list_fold::<true>;
    "List.min" => list_extreme::<false>;
    "List.max" => list_extreme::<true>;
    "List.starts_with" => list_affix::<true>;
    "List.ends_with" => list_affix::<false>;
    "List.sort_asc" => list_sort::<false>;
    "List.sort_desc" => list_sort::<true>;
    "List.swap" [reuses] => list_swap;
    "List.replace" => list_replace;
    "List.split_first" => list_split_around::<false>;
    "List.split_last" => list_split_around::<true>;
    "List.split_on" => list_split_on;
    "List.split_on_list" => list_split_on_list;
    "List.append_if_ok" [reuses] => list_append_if_ok;
    "List.prepend_if_ok" => list_prepend_if_ok;
    "List.concat_utf8" [reuses] => list_concat_utf8;
    "List.with_capacity" => list_with_capacity;
    "List.reserve" [reuses] => list_reserve;
    "List.release_excess_capacity" => list_release_excess_capacity;
    "Str.is_empty" => builtin_fn!(call => scalar_bool(one_string(call)?.is_empty()));
    "Str.concat" => str_concat;
    "Str.join_with" => str_join_with;
    "Str.split_on" => str_split_on;
    "Str.repeat" => str_repeat;
    "Str.starts_with" => builtin_fn!(call => {
        let (string, prefix) = two_strings(call, "prefix")?;
        scalar_bool(string.starts_with(&*prefix))
    });
    "Str.ends_with" => builtin_fn!(call => {
        let (string, suffix) = two_strings(call, "suffix")?;
        scalar_bool(string.ends_with(&*suffix))
    });
    "Str.contains" => builtin_fn!(call => {
        let (string, part) = two_strings(call, "part")?;
        scalar_bool(string.contains(&*part))
    });
    "Str.trim" => builtin_fn!(call => scalar_string(one_string(call)?.trim()));
    "Str.trim_start" => builtin_fn!(call => scalar_string(one_string(call)?.trim_start()));
    "Str.trim_end" => builtin_fn!(call => scalar_string(one_string(call)?.trim_end()));
    "Str.drop_prefix" => builtin_fn!(call => {
        let (string, prefix) = two_strings(call, "prefix")?;
        scalar_string(string.strip_prefix(&*prefix).unwrap_or(&string))
    });
    "Str.drop_suffix" => builtin_fn!(call => {
        let (string, suffix) = two_strings(call, "suffix")?;
        scalar_string(string.strip_suffix(&*suffix).unwrap_or(&string))
    });
    "Str.with_prefix" => builtin_fn!(call => {
        let (string, prefix) = two_strings(call, "prefix")?;
        scalar_string(&format!("{prefix}{string}"))
    });
    "Str.replace_each" => str_replace_each;
    "Str.replace_first" => str_replace_once::<false>;
    "Str.replace_last" => str_replace_once::<true>;
    "Str.split_first" => str_split_once::<false>;
    "Str.split_last" => str_split_once::<true>;
    "Str.count_utf8_bytes" => builtin_fn!(call => whole_number(one_string(call)?.len()));
    "Str.to_utf8" => builtin_fn!(call => {
        let string = one_string(call)?;
        number_list(string.as_bytes().iter().map(|&byte| i64::from(byte)))
    });
    "Str.from_utf8" => str_from_units::<8, false>;
    "Str.to_i64" => builtin_fn!(call => match one_string(call)?.parse::<i64>() {
        Ok(value) => ok(numbers::alloc(value)?),
        _ => err("InvalidNumStr"),
    });
    "Str.to_f64" => builtin_fn!(call => match one_string(call)?.parse::<f64>() {
        Ok(value) if !value.is_nan() => ok(scalar_real(value)?),
        _ => err("InvalidNumStr"),
    });
    "Str.from_r" => numbers::str_from_r;
    "Str.with_ascii_lowercased" => builtin_fn!(call => {
        scalar_string(&one_string(call)?.to_ascii_lowercase())
    });
    "Str.with_ascii_uppercased" => builtin_fn!(call => {
        scalar_string(&one_string(call)?.to_ascii_uppercase())
    });
    "Str.caseless_ascii_equals" => builtin_fn!(call => {
        let [first, second] = arguments(call, ["first", "second"])?;
        let first = text(call, "first", first)?;
        let second = text(call, "second", second)?;
        scalar_bool(first.eq_ignore_ascii_case(&second))
    });
    "Str.walk_utf8" [callback] => str_walk_bytes::<false>;
    "Str.walk_utf8_with_index" [callback] => str_walk_bytes::<true>;
    "Str.from_utf8_lossy" => str_from_units::<8, true>;
    "Str.to_utf16" => builtin_fn!(call => {
        let string = one_string(call)?;
        number_list(string.encode_utf16().map(i64::from))
    });
    "Str.from_utf16" => str_from_units::<16, false>;
    "Str.from_utf16_lossy" => str_from_units::<16, true>;
    "Str.to_utf32" => builtin_fn!(call => {
        let string = one_string(call)?;
        number_list(string.chars().map(|character| i64::from(u32::from(character))))
    });
    "Str.from_utf32" => str_from_units::<32, false>;
    "Str.from_utf32_lossy" => str_from_units::<32, true>;
    "Num.to_str" => num_fn!(call => numbers::text_of(call); match one_number(call)? {
        Number::Integer(value) => scalar_string(&value.to_string()),
        Number::Double(value) => scalar_string(&crate::format::format_real_alone(value, 15)),
    });
    "Num.compare" => num_fn!(call => ordering_tag(numbers::compare(call)?); {
        let (first, second) = two_numbers(call)?;
        let order = first
            .as_double()
            .partial_cmp(&second.as_double())
            .unwrap_or(Ordering::Equal);
        ordering_tag(order)
    });
    "Num.min" => num_extreme::<false>;
    "Num.max" => num_extreme::<true>;
    "Num.is_zero" => num_fn!(call => scalar_bool(one_number(call)?.as_double() == 0.0));
    "Num.is_positive" => num_fn!(call => scalar_bool(one_number(call)?.as_double() > 0.0));
    "Num.is_negative" => num_fn!(call => scalar_bool(one_number(call)?.as_double() < 0.0));
    "Num.is_even" => num_fn!(call => parity(call, 0.0));
    "Num.is_odd" => num_fn!(call => parity(call, 1.0));
    "Num.add_checked" => num_fn!(
        call => numbers::overflowing(call, Op::Add, Overflow::Check);
        checked(call, i32::checked_add, |left, right| left + right)
    );
    "Num.sub_checked" => num_fn!(
        call => numbers::overflowing(call, Op::Subtract, Overflow::Check);
        checked(call, i32::checked_sub, |left, right| left - right)
    );
    "Num.mul_checked" => num_fn!(
        call => numbers::overflowing(call, Op::Multiply, Overflow::Check);
        checked(call, i32::checked_mul, |left, right| left * right)
    );
    "Num.div_checked" => num_div::<true>;
    "Num.div_trunc_checked" => num_fn!(
        call => checked_division(call, i32::wrapping_div, |left, right| (left / right).trunc())
    );
    "Num.rem_checked" => num_fn!(
        call => checked_division(call, i32::wrapping_rem, |left, right| left % right)
    );
    "Num.sqrt_checked" => num_sqrt::<true>;
    "Num.log_checked" => num_log::<true>;
    "Num.is_lt" => num_fn!(call => comparison(call, |first, second| first < second));
    "Num.is_gt" => num_fn!(call => comparison(call, |first, second| first > second));
    "Num.is_lte" => num_fn!(call => comparison(call, |first, second| first <= second));
    "Num.is_gte" => num_fn!(call => comparison(call, |first, second| first >= second));
    "Num.is_approx_eq" => num_is_approx_eq;
    "Num.is_multiple_of" => num_fn!(call => {
        let (first, second) = two_numbers(call)?;
        let (first, second) = (first.as_double(), second.as_double());
        scalar_bool(if second == 0.0 {
            first == 0.0
        } else {
            first.is_finite() && first % second == 0.0
        })
    });
    "Num.is_finite" => num_fn!(call => scalar_bool(one_number(call)?.as_double().is_finite()));
    "Num.is_infinite" => num_fn!(call => scalar_bool(one_number(call)?.as_double().is_infinite()));
    "Num.abs" => num_fn!(call => numbers::absolute(call); unary(call, i32::abs, f64::abs));
    "Num.abs_diff" => num_fn!(call => num_abs_diff(call));
    "Num.neg" => num_fn!(call => unary(call, |value| -value, |value| -value));
    "Num.ceiling" => builtin_fn!(call => numbers::round(call, Rounding::Ceiling));
    "Num.floor" => builtin_fn!(call => numbers::round(call, Rounding::Floor));
    "Num.round" => builtin_fn!(call => numbers::round(call, Rounding::Nearest));
    "Num.pow" => num_fn!(call => {
        let [base, exponent] = arguments(call, ["base", "exponent"])?;
        let base = number(call, "base", base)?.as_double();
        let exponent = number(call, "exponent", exponent)?.as_double();
        defined(call, base.powf(exponent))
    });
    "Num.sin" => num_fn!(call => real_function(call, f64::sin));
    "Num.cos" => num_fn!(call => real_function(call, f64::cos));
    "Num.tan" => num_fn!(call => real_function(call, f64::tan));
    "Num.atan" => num_fn!(call => real_function(call, f64::atan));
    "Num.add_saturated" => num_fn!(
        call => numbers::overflowing(call, Op::Add, Overflow::Saturate);
        saturated(call, |left, right| left + right, |left, right| left + right)
    );
    "Num.sub_saturated" => num_fn!(
        call => numbers::overflowing(call, Op::Subtract, Overflow::Saturate);
        saturated(call, |left, right| left - right, |left, right| left - right)
    );
    "Num.mul_saturated" => num_fn!(
        call => numbers::overflowing(call, Op::Multiply, Overflow::Saturate);
        saturated(call, |left, right| left * right, |left, right| left * right)
    );
    "Num.div_ceil_checked" => num_fn!(
        call => checked_division(call, ceiling_division, |left, right| (left / right).ceil())
    );
    "Num.truncate" => builtin_fn!(call => numbers::round(call, Rounding::Truncate));
    "Num.to_f64" => numbers::num_to_f64;
    "Num.to_i64" => numbers::num_to_i64;
    "Num.to_i64_checked" => numbers::num_to_i64_checked;
    "Num.add_wrap" => numbers::num_add_wrap;
    "Num.sub_wrap" => numbers::num_sub_wrap;
    "Num.mul_wrap" => numbers::num_mul_wrap;
    "Num.from_r" => numbers::num_from_r;
    "Num.to_r" => numbers::num_to_r;
    "Bool.from_r" => numbers::bool_from_r;
    "Num.add" => num_fn!(
        call => unchecked(call, "Num.add_checked", i32::checked_add, |left, right| left + right)
    );
    "Num.sub" => num_fn!(
        call => unchecked(call, "Num.sub_checked", i32::checked_sub, |left, right| left - right)
    );
    "Num.mul" => num_fn!(
        call => unchecked(call, "Num.mul_checked", i32::checked_mul, |left, right| left * right)
    );
    "Num.div" => num_div::<false>;
    "Num.div_trunc" => num_fn!(
        call => unchecked_division(call, "Num.div_trunc_checked", i32::wrapping_div, |left, right| (left / right).trunc())
    );
    "Num.div_ceil" => num_fn!(
        call => unchecked_division(call, "Num.div_ceil_checked", ceiling_division, |left, right| (left / right).ceil())
    );
    "Num.rem" => num_fn!(
        call => unchecked_division(call, "Num.rem_checked", i32::wrapping_rem, |left, right| left % right)
    );
    "Num.pow_int" => num_fn!(call => num_pow_int(call));
    "Num.sqrt" => num_sqrt::<false>;
    "Num.log" => num_log::<false>;
    "Num.exp" => num_fn!(call => real_function(call, f64::exp));
    "Num.asin" => num_fn!(call => inverse_trigonometric(call, f64::asin));
    "Num.acos" => num_fn!(call => inverse_trigonometric(call, f64::acos));
    "Num.is_nan" => num_fn!(call => num_is_nan(call));
    "Num.bitwise_and" => num_fn!(call => bitwise(call, |left, right| left & right));
    "Num.bitwise_or" => num_fn!(call => bitwise(call, |left, right| left | right));
    "Num.bitwise_xor" => num_fn!(call => bitwise(call, |left, right| left ^ right));
    "Num.bitwise_not" => num_fn!(call => {
        let [number] = arguments(call, ["number"])?;
        bits_value(call, !integer_argument(call, "number", number)?)
    });
    "Num.shift_left_by" => num_fn!(call => shift(call, |number, bits| number << bits));
    "Num.shift_right_by" => num_fn!(call => shift(call, |number, bits| number >> bits));
    "Num.shift_right_zf_by" => num_fn!(
        call => shift(call, |number, bits| ((number as u32) >> bits) as i32)
    );
    "Num.count_one_bits" => num_fn!(call => bit_count(call, i32::count_ones));
    "Num.count_leading_zero_bits" => num_fn!(call => bit_count(call, i32::leading_zeros));
    "Num.count_trailing_zero_bits" => num_fn!(call => bit_count(call, i32::trailing_zeros));
    "Bool.and" => builtin_fn!(call => {
        let (first, second) = two_flags(call)?;
        scalar_bool(first && second)
    });
    "Bool.or" => builtin_fn!(call => {
        let (first, second) = two_flags(call)?;
        scalar_bool(first || second)
    });
    "Bool.not" => builtin_fn!(call => {
        let [value] = arguments(call, ["value"])?;
        scalar_bool(!flag(call, "value", value)?)
    });
    "Bool.is_eq" => builtin_fn!(call => {
        let [first, second] = arguments(call, ["first", "second"])?;
        scalar_bool(identical(first, second, &IdenticalFlags::default()))
    });
    "Bool.is_not_eq" => builtin_fn!(call => {
        let [first, second] = arguments(call, ["first", "second"])?;
        scalar_bool(!identical(first, second, &IdenticalFlags::default()))
    });
    "Dict.empty" => collection_empty::<DICT>;
    "Dict.with_capacity" => collection_with_capacity::<DICT>;
    "Dict.single" => collection_single::<DICT>;
    "Dict.from_list" => collection_from_list::<DICT>;
    "Dict.to_list" => collection_to_list::<DICT>;
    "Dict.len" => collection_len::<DICT>;
    "Dict.is_empty" => collection_is_empty::<DICT>;
    "Dict.get" => dict_get;
    "Dict.contains" => collection_contains::<DICT>;
    "Dict.insert" [reuses] => collection_insert::<DICT>;
    "Dict.remove" => collection_remove::<DICT>;
    "Dict.update" [callback, reuses] => dict_update;
    "Dict.keys" => dict_keys;
    "Dict.values" => dict_values;
    "Dict.walk" [callback] => collection_walk::<DICT, false>;
    "Dict.map" [callback] => dict_map;
    "Dict.keep_if" [callback] => collection_filter::<DICT, true>;
    "Dict.drop_if" [callback] => collection_filter::<DICT, false>;
    "Dict.insert_all" [reuses] => collection_merge::<DICT>;
    "Dict.keep_shared" => collection_intersect::<DICT, true>;
    "Dict.remove_all" => collection_intersect::<DICT, false>;
    "Dict.walk_until" [callback] => collection_walk::<DICT, true>;
    "Dict.join_map" [callback] => collection_join_map::<DICT>;
    "Dict.reserve" [reuses] => collection_reserve::<DICT>;
    "Dict.capacity" => collection_capacity::<DICT>;
    "Dict.release_excess_capacity" => collection_release_excess_capacity::<DICT>;
    "Dict.clear" => builtin_fn!(call => {
        one_collection::<DICT>(call)?;
        Collection::new(NativeKind::Dict).write()
    });
    "Set.empty" => collection_empty::<SET>;
    "Set.with_capacity" => collection_with_capacity::<SET>;
    "Set.single" => collection_single::<SET>;
    "Set.from_list" => collection_from_list::<SET>;
    "Set.to_list" => collection_to_list::<SET>;
    "Set.len" => collection_len::<SET>;
    "Set.is_empty" => collection_is_empty::<SET>;
    "Set.contains" => collection_contains::<SET>;
    "Set.insert" [reuses] => collection_insert::<SET>;
    "Set.remove" => collection_remove::<SET>;
    "Set.union" [reuses] => collection_merge::<SET>;
    "Set.intersection" => collection_intersect::<SET, true>;
    "Set.difference" => collection_intersect::<SET, false>;
    "Set.walk" [callback] => collection_walk::<SET, false>;
    "Set.map" [callback] => set_map;
    "Set.keep_if" [callback] => collection_filter::<SET, true>;
    "Set.drop_if" [callback] => collection_filter::<SET, false>;
    "Set.walk_until" [callback] => collection_walk::<SET, true>;
    "Set.join_map" [callback] => collection_join_map::<SET>;
    "Set.reserve" [reuses] => collection_reserve::<SET>;
    "Set.capacity" => collection_capacity::<SET>;
    "Set.release_excess_capacity" => collection_release_excess_capacity::<SET>;
}

/// The library's values that are not functions, which `attach` binds beside the builtins.
pub const CONSTANTS: &[(&str, Constant)] = &[
    ("Bool.true", Constant::Logical(true)),
    ("Bool.false", Constant::Logical(false)),
    ("Num.pi", Constant::Double(std::f64::consts::PI)),
    ("Num.tau", Constant::Double(std::f64::consts::TAU)),
    ("Num.e", Constant::Double(std::f64::consts::E)),
    ("Num.max_i64", Constant::I64(i64::MAX)),
    ("Num.min_i64", Constant::I64(i64::MIN)),
    ("Num.max_f64", Constant::Double(f64::MAX)),
    ("Num.min_f64", Constant::Double(f64::MIN)),
    ("Num.infinity_f64", Constant::Double(f64::INFINITY)),
    ("Num.nan_f64", Constant::Double(f64::NAN)),
];

#[derive(Clone, Copy)]
pub enum Constant {
    Logical(bool),
    Double(f64),
    /// A native `I64`.
    I64(i64),
}

/// The environment the builtins of `package:ry` are bound in. S3 method lookup falls back to it,
/// because lookup from the global environment skips the search path, and with base R loaded the
/// environment is no longer on it.
pub fn builtins_env() -> Option<Sexp> {
    if !crate::is_installed() {
        return None;
    }
    crate::interp().builtins_env
}

/// Creates `package:ry` just above `package:base` and binds the library in it. At startup the
/// global environment's enclosure is the base environment, and `library()` attaches between the
/// global environment and its enclosure, so `package:ry` stays the last entry before base.
pub(crate) unsafe fn attach() -> Sexp {
    let heap = crate::heap();
    let base = heap.known().base_env;
    let global = heap.known().global_env;
    let env = heap
        .alloc_environment(base)
        .unwrap_or_else(|failure| panic!("cannot create `package:ry`: {failure}"));
    heap.set_enclosure(global, env);
    heap.preserve(env);
    crate::interp().builtins_env = Some(env);
    let name = values::install("name")
        .and_then(|symbol| Ok((symbol, scalar_string("package:ry")?)))
        .and_then(|(symbol, value)| values::set_attr(env, symbol, value));
    if name.is_err() {
        panic!("cannot name the `package:ry` environment");
    }
    for &(name, constant) in CONSTANTS {
        let bound = scope(|| {
            let symbol = values::install(name)?;
            let value = match constant {
                Constant::Logical(flag) => scalar_bool(flag)?,
                Constant::Double(number) => scalar_real(number)?,
                Constant::I64(number) => numbers::alloc(number)?,
            };
            eval::define(symbol, value, env)?;
            Ok(nil())
        });
        if bound.is_err() {
            panic!("cannot bind `{name}` in `package:ry`");
        }
    }
    env
}

/// Registers the `ry` and `std` namespaces and attaches them at position 2 of the search path.
/// The tables' crate adds its user-facing functions and S3 methods as R source
/// ([`crate::extensions::Tables`]).
pub unsafe fn attach_package() -> R<()> {
    let tables = crate::interp().extensions.tables;
    let namespace = crate::session::eval_text(
        &namespace_source("ry", "The ry runtime"),
        values::global_env(),
    )?;
    crate::session::eval_text(
        &namespace_source("std", "The ry standard library"),
        values::global_env(),
    )?;
    for source in tables.package {
        crate::session::eval_text(source, namespace)?;
    }
    let library_names = names()
        .map(|name| format!("{name:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    crate::session::eval_text(
        &attach_source(&format!("c({library_names})"), crate::interp().prelude),
        values::global_env(),
    )?;
    for source in tables.methods {
        crate::session::eval_text(source, values::global_env())?;
    }
    Ok(())
}

/// A registered namespace in the shape `loadNamespace` builds, so `ry::DataFrame`, `std::List.map`
/// and `asNamespace("std")` work like they do for an installed package.
fn namespace_source(name: &str, title: &str) -> String {
    format!(
        r#"
local({{
  ns <- new.env(hash = TRUE, parent = .BaseNamespaceEnv)
  info <- new.env(hash = TRUE, parent = baseenv())
  assign(".__NAMESPACE__.", info, envir = ns)
  # `.S3methods()` lists every loaded namespace's table, so one without it fails `ls()`.
  assign(".__S3MethodsTable__.", new.env(hash = TRUE, parent = baseenv()), envir = ns)
  info$spec <- c(name = "{name}", version = "0.0.0")
  # `packageDescription()`, which `sessionInfo()` calls for every loaded namespace, reads a
  # DESCRIPTION from the namespace's path. ry has no installed package directory, so the path
  # is a directory written on first use in the session's temporary directory.
  makeActiveBinding("path", local({{
    path <- NULL
    function() {{
      if (is.null(path)) {{
        path <<- file.path(tempdir(), "{name}")
        dir.create(path, showWarnings = FALSE)
        writeLines(c("Package: {name}", "Version: 0.0.0", "Title: {title}", "License: GPL (>= 2)"),
                   file.path(path, "DESCRIPTION"))
      }}
      path
    }}
  }}), info)
  info$imports <- list(base = TRUE)
  info$dynlibs <- character()
  info$S3methods <- matrix(NA_character_, 0L, 4L)
  info$lazydata <- new.env(hash = TRUE, parent = baseenv())
  .Internal(registerNamespace("{name}", ns))
  ns
}})
"#
    )
}

/// Moves the bootstrap builtins into their namespaces, the standard library's (`library_names`)
/// into `std` and the rest into `ry`, exports every function of both, and attaches them at
/// position 2: `package:ry` always, and `package:std` in front of it when `prelude` is on. The
/// builtins bind everything in a `package:ry` just above base, which plain code without base R
/// uses; once the default packages are attached, that environment is replaced by the packages in
/// front of them, so `col` masks `base::col` and `std::List.map` resolves through the namespace.
fn attach_source(library_names: &str, prelude: bool) -> String {
    let prelude = if prelude { "TRUE" } else { "FALSE" };
    format!(
        r#"
local({{
  ns <- asNamespace("ry")
  std <- asNamespace("std")
  library <- as.environment("package:ry")
  library_names <- {library_names}
  builtins <- ls(library, all.names = TRUE)
  for (name in builtins) {{
    assign(name, get(name, envir = library), envir = if (name %in% library_names) std else ns)
  }}
  detach("package:ry", character.only = TRUE)
  attach_namespace <- function(ns, functions, name) {{
    exports <- new.env(hash = TRUE, parent = baseenv())
    for (f in functions) assign(f, f, envir = exports)
    assign("exports", exports, envir = ns[[".__NAMESPACE__."]])
    env <- attach(NULL, pos = 2L, name = name)
    for (f in functions) assign(f, get(f, envir = ns), envir = env)
  }}
  attach_namespace(ns, setdiff(union(ls(ns), builtins), library_names), "package:ry")
  if ({prelude}) {{
    attach_namespace(std, library_names, "package:std")
  }} else {{
    exports <- new.env(hash = TRUE, parent = baseenv())
    for (f in library_names) assign(f, f, envir = exports)
    assign("exports", exports, envir = std[[".__NAMESPACE__."]])
  }}
  invisible(NULL)
}})
"#
    )
}

// Arguments and errors.

/// The arguments for `formals`, matched by name or position. Every formal is required.
pub(crate) unsafe fn arguments<const N: usize>(
    call: &Call<'_>,
    formals: [&str; N],
) -> R<[Sexp; N]> {
    // Nearly every call passes exactly the formals by position, which needs no matching.
    if call.args.len() == N && call.args.iter().all(|arg| arg.tag == nil()) {
        let mut values = [nil(); N];
        for (index, arg) in call.args.iter().enumerate() {
            if arg.value == missing_arg() {
                return Err(call.error(format!(
                    "`{}()` needs the argument `{}`",
                    call.name(),
                    formals[index]
                )));
            }
            values[index] = arg.value;
        }
        return Ok(values);
    }
    // With no `...` formal, the matcher itself refuses an argument it cannot place.
    let (matched, _) = call.match_args(&formals)?;
    let mut values = [nil(); N];
    for (index, formal) in formals.iter().enumerate() {
        match matched.get(index).copied().flatten() {
            Some(value) if value != missing_arg() => values[index] = value,
            _ => {
                return Err(
                    call.error(format!("`{}()` needs the argument `{formal}`", call.name()))
                );
            }
        }
    }
    Ok(values)
}

/// An error naming the parameter and what it needs, as in "`list` must be a list, not a double
/// vector". A parameter written as a call, `f()`, stands for the value that function returned,
/// and the error reads "`f` must return ...".
pub(crate) fn wrong(
    call: &Call<'_>,
    parameter: &str,
    needed: &str,
    value: Sexp,
) -> crate::unwind::Unwind {
    // SAFETY: describing a value only reads it.
    let found = unsafe { describe(value) };
    match parameter.strip_suffix("()") {
        Some(function) => call.error(format!("`{function}` must return {needed}, not {found}")),
        None => call.error(format!("`{parameter}` must be {needed}, not {found}")),
    }
}

/// A short phrase for a value's kind: "a double vector", "NULL", "a ry tag".
unsafe fn describe(value: Sexp) -> String {
    match value.kind() {
        SexpType::Nil => "NULL".to_owned(),
        SexpType::Record => format!("a ry {}", records::native_kind(value).type_name()),
        SexpType::I64 if value.is_array() => "a ry List<I64>".to_owned(),
        SexpType::I64 => "a ry I64".to_owned(),
        SexpType::Logical => vector_phrase(value, "logical"),
        SexpType::Integer => vector_phrase(value, "integer"),
        SexpType::Real => vector_phrase(value, "double"),
        SexpType::Complex => vector_phrase(value, "complex"),
        SexpType::String => vector_phrase(value, "character"),
        SexpType::Raw => vector_phrase(value, "raw"),
        SexpType::List => "a list".to_owned(),
        SexpType::Closure | SexpType::Builtin | SexpType::Special => "a function".to_owned(),
        SexpType::Environment => "an environment".to_owned(),
        kind => format!("a value of type {}", kind.name()),
    }
}

unsafe fn vector_phrase(value: Sexp, kind: &str) -> String {
    let article = if kind.starts_with(['a', 'e', 'i', 'o', 'u']) {
        "an"
    } else {
        "a"
    };
    match length(value) {
        1 => match missing_scalar(value) {
            Some(missing) => missing.to_owned(),
            None => format!("{article} {kind} value"),
        },
        count => format!("{article} {kind} vector of length {count}"),
    }
}

/// How a length-one vector that holds no usable value reads in an error: `NA` or `NaN`.
unsafe fn missing_scalar(value: Sexp) -> Option<&'static str> {
    let value = values::materialize(value).ok()?;
    let missing = match value.kind() {
        SexpType::Logical | SexpType::Integer => values::ints(value)[0] == NA_INTEGER,
        SexpType::Real if is_na_real(values::reals(value)[0]) => true,
        SexpType::Real if values::reals(value)[0].is_nan() => return Some("`NaN`"),
        SexpType::String => value.element(0) == values::na_string(),
        _ => false,
    };
    missing.then_some("`NA`")
}

/// The elements of an R list. A list's names are not part of the library's model, so they are
/// dropped.
unsafe fn list_elements(call: &Call<'_>, parameter: &str, value: Sexp) -> R<Vec<Sexp>> {
    let count = list_count(call, parameter, value)?;
    (0..count).map(|index| list_item(value, index)).collect()
}

/// The length of a list argument, refusing anything that is not a list. A function that reads
/// a few items checks its argument with this instead of [`list_elements`], so its cost does not
/// grow with the list.
unsafe fn list_count(call: &Call<'_>, parameter: &str, value: Sexp) -> R<usize> {
    if !value.is_array() && value.kind() != SexpType::List {
        return Err(wrong(call, parameter, "a list", value));
    }
    Ok(length(value))
}

/// Item `index` of a list argument [`list_count`] accepted.
unsafe fn list_item(value: Sexp, index: usize) -> R<Sexp> {
    if value.is_array() {
        return scope(|| arrays::item(value, index));
    }
    Ok(value.element(index))
}

/// Runs `body` while the call holds a reference to `list`, the way an R closure's argument
/// does, so a callback that assigns into the list with `<<-` copies it instead of changing the
/// items the call is still reading one at a time.
unsafe fn holding<T>(list: Sexp, body: impl FnOnce() -> R<T>) -> R<T> {
    list.increment_refcount();
    let result = body();
    list.decrement_refcount();
    result
}

/// A part of a collection the library builds from its arguments: a run of one list's items, or
/// one new item.
enum Piece {
    Run(Sexp, Range<usize>),
    Item(Sexp),
}

/// The collection of the items of `pieces` in order, as [`sequence`] builds it from them, except
/// that an empty result keeps the storage of the first Array a run reads, as [`subset`] keeps
/// `like`'s. When `like` and every non-empty run are Arrays of one item type that each new item
/// has too, the items move in their packed form, so appending to a million doubles copies one
/// vector instead of boxing a million numbers.
unsafe fn assembled(call: &Call<'_>, like: Sexp, pieces: &[Piece]) -> R<Sexp> {
    'packed: {
        if !like.is_array() {
            break 'packed;
        }
        let (mut first, mut source, mut total) = (None, None::<Sexp>, 0usize);
        for piece in pieces {
            match piece {
                Piece::Run(list, range) if range.is_empty() => {
                    if list.is_array() {
                        first.get_or_insert(*list);
                    }
                }
                Piece::Run(list, range) => {
                    if !list.is_array() || list.is_altrep() {
                        break 'packed;
                    }
                    match source {
                        Some(kind) if arrays::items(kind) != arrays::items(*list) => break 'packed,
                        Some(_) => {}
                        None => source = Some(*list),
                    }
                    first.get_or_insert(*list);
                    total += range.len();
                }
                Piece::Item(_) => total += 1,
            }
        }
        let Some(source) = source else {
            match first {
                Some(list) if total == 0 => return arrays::empty_of(list.kind()),
                _ => break 'packed,
            }
        };
        let fits = |piece: &Piece| match piece {
            Piece::Item(value) => arrays::holds_item(source, *value),
            Piece::Run(..) => true,
        };
        if !pieces.iter().all(fits) {
            break 'packed;
        }
        let result = values::alloc(source.kind(), total)?;
        // Strings and ry values are written uncounted and counted once at the end.
        let references = matches!(source.kind(), SexpType::String | SexpType::List);
        let mut at = 0;
        for piece in pieces {
            match piece {
                Piece::Run(_, range) if range.is_empty() => {}
                Piece::Run(list, range) => {
                    let end = at + range.len();
                    match source.kind() {
                        SexpType::Logical | SexpType::Integer => values::ints_mut(result)[at..end]
                            .copy_from_slice(&values::ints(*list)[range.clone()]),
                        SexpType::Real => values::reals_mut(result)[at..end]
                            .copy_from_slice(&values::reals(*list)[range.clone()]),
                        SexpType::I64 => result.slice_mut::<i64>()[at..end]
                            .copy_from_slice(&list.slice::<i64>()[range.clone()]),
                        _ => result.slice_mut::<Sexp>()[at..end]
                            .copy_from_slice(&list.slice::<Sexp>()[range.clone()]),
                    }
                    at = end;
                }
                Piece::Item(value) => {
                    match source.kind() {
                        SexpType::String => result.slice_mut::<Sexp>()[at] = value.element(0),
                        SexpType::List => result.slice_mut::<Sexp>()[at] = *value,
                        _ => arrays::store_item(result, *value, at),
                    }
                    at += 1;
                }
            }
        }
        if references {
            crate::heap().count_written_elements(result);
        }
        return Ok(arrays::finish(result));
    }
    let mut items = Vec::new();
    for piece in pieces {
        match piece {
            Piece::Run(list, range) => {
                for index in range.clone() {
                    items.push(list_item(*list, index)?);
                }
            }
            Piece::Item(value) => items.push(*value),
        }
    }
    sequence(call, like, &items)
}

/// A collection the library returns: an Array when the collection the call works on (`like`)
/// is one, so `List.map` over an Array gives an Array, and an R list otherwise. Only that
/// argument decides, because an item argument may itself be an Array (`List.append(xs, [1])`).
/// Items an Array cannot hold, such as the vectors a mapped function returned, are an error
/// rather than a silent fall back to a list.
unsafe fn sequence(call: &Call<'_>, like: Sexp, items: &[Sexp]) -> R<Sexp> {
    if !like.is_array() {
        return list_vector(items);
    }
    arrays::from_items(items)?.map_err(|message| {
        call.error(format!(
            "`{}()` received a list, so its result must be one too: {message}",
            call.name()
        ))
    })
}

/// A collection whose items are drawn from `like`'s own items, as `List.keep_if` and
/// `List.sublist` build. An empty result keeps `like`'s storage, so an `I64` list filtered down
/// to nothing is an empty `I64` list rather than `logical(0)`: the items it would hold come from
/// `like`, so their type is known without a guess.
unsafe fn subset(call: &Call<'_>, like: Sexp, items: &[Sexp]) -> R<Sexp> {
    if items.is_empty() && like.is_array() {
        return arrays::empty_of(like.kind());
    }
    sequence(call, like, items)
}

/// The items of `list` at `positions`, in that order, as [`subset`] would build them. An Array's
/// items stay packed instead of passing through one boxed value each.
unsafe fn picked(
    call: &Call<'_>,
    list: Sexp,
    positions: impl ExactSizeIterator<Item = usize>,
) -> R<Sexp> {
    if list.is_array() {
        return arrays::gather(list, positions);
    }
    let items: Vec<Sexp> = positions.map(|index| list.element(index)).collect();
    subset(call, list, &items)
}

/// A list the library builds from scratch: a ry list when its items can form one, and an R list
/// when they cannot, as when a dictionary holds R vectors.
unsafe fn new_list(items: &[Sexp]) -> R<Sexp> {
    match arrays::from_items(items)? {
        Ok(list) => Ok(list),
        Err(_) => list_vector(items),
    }
}

/// `values` as a ry list of `I64`s.
unsafe fn number_list(values: impl Iterator<Item = i64>) -> R<Sexp> {
    numbers::list(&values.collect::<Vec<_>>())
}

/// A length, count or 1-based position as the `I64` its signature promises.
pub unsafe fn whole_number(value: usize) -> R<Sexp> {
    let value = i64::try_from(value).map_err(|_| error(format!("{value} does not fit I64")))?;
    numbers::alloc(value)
}

unsafe fn function(call: &Call<'_>, parameter: &str, value: Sexp) -> R<Callback> {
    if !values::is_function(value) {
        return Err(wrong(call, parameter, "a function", value));
    }
    Callback::new(value)
}

/// A function the library calls back, checked once per library call. A closure whose formals
/// have no `...` binds its arguments by position, which skips argument matching on every item,
/// and a library function that runs no R code (a [`is_leaf`] builtin, such as `Str.trim`) is
/// called directly.
#[derive(Clone, Copy)]
struct Callback {
    function: Sexp,
    /// The number of formals, for a closure without `...`.
    formals: Option<usize>,
    /// The Rust function of a leaf library builtin.
    leaf: Option<BuiltinFn>,
}

impl Callback {
    unsafe fn new(function: Sexp) -> R<Callback> {
        let mut callback = Callback {
            function,
            formals: None,
            leaf: None,
        };
        if function.kind() == SexpType::Builtin {
            let definition = eval::builtin_def(function)?;
            if is_leaf(definition.name) {
                callback.leaf = Some(definition.function);
            }
            return Ok(callback);
        }
        if function.kind() != SexpType::Closure {
            return Ok(callback);
        }
        let mut count = 0;
        let mut formal = function.car();
        while formal.kind() == SexpType::Pairlist {
            if formal.tag() == values::symbols().dots {
                return Ok(callback);
            }
            count += 1;
            formal = formal.cdr();
        }
        callback.formals = Some(count);
        Ok(callback)
    }
}

/// Calls `callback` with positional `arguments`. A closure given an argument for each formal
/// binds them directly; anything else takes the interpreter's ordinary call path.
///
/// The frame's call quotes the argument values, `(f)(5)`, as the ordinary path does. Naming the
/// formals instead, as GNU R's `FUN(X[[i]], ...)` does, would be wrong here: `sys.call()` and
/// `match.call()` evaluate such a call in the caller's frame, where the formal names find the
/// caller's own variables.
unsafe fn invoke(call: &Call<'_>, callback: Callback, arguments: &[Sexp]) -> R<Sexp> {
    let arguments: SmallVec<[Arg; 4]> = arguments
        .iter()
        .map(|&value| Arg { tag: nil(), value })
        .collect();
    if let Some(leaf) = callback.leaf {
        return call_leaf(call, callback.function, leaf, &arguments);
    }
    match callback.formals {
        Some(formals) if formals == arguments.len() => {
            let function = callback.function;
            let mut items: SmallVec<[(Sexp, Sexp); 4]> = SmallVec::new();
            items.push((nil(), function));
            items.extend(arguments.iter().map(|argument| (nil(), argument.value)));
            let form = values::pairlist(&items, SexpType::Language)?;
            crate::heap().root(form);
            let Some(frame) = eval::bind_slots(form, function, &arguments)? else {
                return eval::run_on_heap_frame(
                    form,
                    function,
                    &arguments,
                    call.env()?,
                    None,
                    Entry::Unchecked,
                );
            };
            eval::run_frame(
                form,
                function,
                eval::CallFrame::Slots(frame),
                call.env()?,
                &arguments,
                Entry::Unchecked,
                &[],
            )
        }
        _ => {
            crate::moves::calling_back(callback.function)?;
            eval::apply(nil(), callback.function, &arguments, call.env()?)
        }
    }
}

/// Calls a leaf library builtin without building the call `eval::apply` would build for it.
/// The leaf reports its errors against `function` itself, which stands in for the call until
/// an error needs the real one, `(f)(value)` as `eval::apply` builds it, so the condition is the
/// same either way.
unsafe fn call_leaf(
    call: &Call<'_>,
    function: Sexp,
    leaf: BuiltinFn,
    arguments: &[Arg],
) -> R<Sexp> {
    let context = Call {
        call: function,
        op: function,
        args: arguments,
        rho: call.rho,
        frame: call.frame,
        reusable: None,
    };
    match scope(|| leaf(&context)).and_then(|value| unwind::raise_parked().map(|()| value)) {
        Err(Unwind::Error(mut failure)) => {
            if failure.call == function {
                failure.call = eval::build_call(function, arguments)?;
            }
            Err(conditions::signal_error(failure))
        }
        result => result,
    }
}

/// A predicate's answer, which must be `TRUE` or `FALSE`.
unsafe fn verdict(call: &Call<'_>, parameter: &str, value: Sexp) -> R<bool> {
    if value.kind() == SexpType::Logical && length(value) == 1 {
        match values::as_logical_scalar(value) {
            NA_LOGICAL => {}
            flag => return Ok(flag != 0),
        }
    }
    Err(wrong(
        call,
        &format!("{parameter}()"),
        "`TRUE` or `FALSE`",
        value,
    ))
}

/// A whole number that fits an R integer, given as an integer or a whole double.
unsafe fn whole(call: &Call<'_>, parameter: &str, value: Sexp) -> R<i64> {
    if let Some(number) = numbers::read(value) {
        return Ok(number);
    }
    if length(value) == 1 && !value.is_object() {
        match value.kind() {
            SexpType::Integer => {
                let number = values::as_integer_scalar(value);
                if number != NA_INTEGER {
                    return Ok(i64::from(number));
                }
            }
            SexpType::Real => {
                let number = values::as_real_scalar(value);
                if number.is_finite()
                    && number.fract() == 0.0
                    && number.abs() <= f64::from(i32::MAX)
                {
                    return Ok(number as i64);
                }
            }
            _ => {}
        }
    }
    Err(wrong(call, parameter, "a whole number", value))
}

unsafe fn count(call: &Call<'_>, parameter: &str, value: Sexp) -> R<usize> {
    let number = whole(call, parameter, value)?;
    usize::try_from(number)
        .map_err(|_| call.error(format!("`{parameter}` must be zero or more, not {number}")))
}

/// A length-one string that is not `NA`.
unsafe fn text<'a>(call: &Call<'_>, parameter: &str, value: Sexp) -> R<std::borrow::Cow<'a, str>> {
    if value.kind() == SexpType::String && length(value) == 1 {
        let charsxp = value.element(0);
        if charsxp != values::na_string() {
            return Ok(char_str(charsxp));
        }
    }
    Err(wrong(call, parameter, "a single string", value))
}

// Tags.

/// The tags the library returns on its hot paths, interned once per interpreter. Building
/// `:Ok(value)` then costs one allocation and no symbol or layout lookup, and an error without a
/// payload, such as `:Err(:KeyNotFound)`, is one shared value: a tag is immutable, so sharing it
/// is unobservable.
#[derive(Default)]
pub struct Tags {
    layouts: Vec<(&'static str, usize, u32)>,
    errors: Vec<(&'static str, Sexp)>,
}

impl Tags {
    pub(crate) fn is_empty(&self) -> bool {
        self.layouts.is_empty() && self.errors.is_empty()
    }

    pub fn trace(&self, marker: &mut heap::Marker<'_>) {
        for &(_, error) in &self.errors {
            // SAFETY: the collector runs on the interpreter's thread, and the cache keeps each
            // error alive for the interpreter's lifetime.
            unsafe { marker.mark(error) };
        }
    }
}

pub(crate) unsafe fn tag(name: &'static str, payload: &[Sexp]) -> R<Sexp> {
    let cached = crate::interp()
        .library_tags
        .layouts
        .iter()
        .find(|(cached, arity, _)| *cached == name && *arity == payload.len())
        .map(|&(_, _, layout)| layout);
    let layout = match cached {
        Some(layout) => layout,
        None => {
            let symbol = values::install(name)?;
            let heap = crate::heap();
            let id = heap.layouts.intern_tag(symbol);
            let layout = heap.layouts.intern(Layout {
                tag: Some(id),
                fields: Fields::Positional(payload.len() as u32),
            });
            crate::interp()
                .library_tags
                .layouts
                .push((name, payload.len(), layout));
            layout
        }
    };
    let heap = crate::heap();
    let object = heap
        .alloc_record(layout, payload)
        .map_err(|failure| error(failure.to_string()))?;
    heap.root(object);
    Ok(object)
}

pub(crate) unsafe fn ok(value: Sexp) -> R<Sexp> {
    tag("Ok", &[value])
}

/// `:Err(:Name)`.
pub(crate) unsafe fn err(name: &'static str) -> R<Sexp> {
    if let Some(&(_, error)) = crate::interp()
        .library_tags
        .errors
        .iter()
        .find(|(cached, _)| *cached == name)
    {
        return Ok(error);
    }
    let reason = tag(name, &[])?;
    let error = tag("Err", &[reason])?;
    crate::interp().library_tags.errors.push((name, error));
    Ok(error)
}

unsafe fn record(fields: &[(&str, Sexp)]) -> R<Sexp> {
    let mut items = Vec::with_capacity(fields.len());
    for &(name, value) in fields {
        items.push((Some(values::install(name)?), value));
    }
    records::make(None, &items).map_err(error)
}

/// The name and the single payload value of a tag, or `None` for anything else.
pub(crate) unsafe fn tag_parts(value: Sexp) -> R<Option<(String, Option<Sexp>)>> {
    if value.kind() != SexpType::Record {
        return Ok(None);
    }
    let layout = records::layout(value);
    let Some(id) = layout.tag else {
        return Ok(None);
    };
    let payload = match &layout.fields {
        Fields::Positional(1) => Some(records::slot_value(value, 0)?),
        Fields::Positional(0) => None,
        _ => return Ok(Some((records::tag_name(id), Some(value)))),
    };
    Ok(Some((records::tag_name(id), payload)))
}

/// `Ok(true, value)` for `:Ok(value)` and `Ok(false, error)` for `:Err(error)`.
unsafe fn result_parts(call: &Call<'_>, parameter: &str, value: Sexp) -> R<(bool, Sexp)> {
    match tag_parts(value)? {
        Some((name, Some(payload))) if name == "Ok" => Ok((true, payload)),
        Some((name, Some(payload))) if name == "Err" => Ok((false, payload)),
        _ => Err(wrong(
            call,
            parameter,
            "a result, `:Ok(value)` or `:Err(error)`",
            value,
        )),
    }
}

/// A function's result that must itself be a result, as `and_then`'s `f` returns.
unsafe fn returned_result(call: &Call<'_>, parameter: &str, value: Sexp) -> R<(bool, Sexp)> {
    result_parts(call, &format!("{parameter}()"), value)
}

// Result.

unsafe fn result_with_default(call: &Call<'_>) -> R<Sexp> {
    let [result, default] = arguments(call, ["result", "default"])?;
    match result_parts(call, "result", result)? {
        (true, value) => Ok(value),
        (false, _) => Ok(default),
    }
}

unsafe fn result_map<const ON_OK: bool>(call: &Call<'_>) -> R<Sexp> {
    let [result, f] = arguments(call, ["result", "f"])?;
    let f = function(call, "f", f)?;
    let (is_ok, payload) = result_parts(call, "result", result)?;
    if is_ok != ON_OK {
        return Ok(result);
    }
    let mapped = invoke(call, f, &[payload])?;
    if ON_OK {
        ok(mapped)
    } else {
        tag("Err", &[mapped])
    }
}

unsafe fn result_map_both(call: &Call<'_>) -> R<Sexp> {
    let [result, on_ok, on_err] = arguments(call, ["result", "on_ok", "on_err"])?;
    let on_ok = function(call, "on_ok", on_ok)?;
    let on_err = function(call, "on_err", on_err)?;
    match result_parts(call, "result", result)? {
        (true, value) => ok(invoke(call, on_ok, &[value])?),
        (false, reason) => tag("Err", &[invoke(call, on_err, &[reason])?]),
    }
}

unsafe fn result_chain<const ON_OK: bool>(call: &Call<'_>) -> R<Sexp> {
    let [result, f] = arguments(call, ["result", "f"])?;
    let f = function(call, "f", f)?;
    let (is_ok, payload) = result_parts(call, "result", result)?;
    if is_ok != ON_OK {
        return Ok(result);
    }
    let next = invoke(call, f, &[payload])?;
    returned_result(call, "f", next)?;
    Ok(next)
}

unsafe fn result_map2(call: &Call<'_>) -> R<Sexp> {
    let [first, second, f] = arguments(call, ["first", "second", "f"])?;
    let f = function(call, "f", f)?;
    let (first_ok, left) = result_parts(call, "first", first)?;
    let (second_ok, right) = result_parts(call, "second", second)?;
    match (first_ok, second_ok) {
        (true, true) => ok(invoke(call, f, &[left, right])?),
        (false, _) => Ok(first),
        (true, false) => Ok(second),
    }
}

// List.

/// `List.to_r(list)`: a list of length-one values as one R vector. Native numbers convert as
/// `Num.to_r` converts them, and integers and doubles together give a double vector.
unsafe fn list_to_r(call: &Call<'_>) -> R<Sexp> {
    let [list] = arguments(call, ["list"])?;
    // An Array of R scalars is already the R vector without the Array bit, which a copy drops.
    if list.is_array()
        && length(list) > 0
        && matches!(
            list.kind(),
            SexpType::Logical | SexpType::Integer | SexpType::Real | SexpType::String
        )
    {
        return values::duplicate(list);
    }
    let mut items = list_elements(call, "list", list)?;
    for item in &mut items {
        if let Some(number) = numbers::read(*item) {
            *item = numbers::to_r(call, number)?;
        }
    }
    let mut kind: Option<SexpType> = None;
    for &item in &items {
        let atomic = matches!(
            item.kind(),
            SexpType::Logical
                | SexpType::Integer
                | SexpType::Real
                | SexpType::Complex
                | SexpType::String
                | SexpType::Raw
        );
        if !atomic || length(item) != 1 {
            return Err(wrong(call, "list", "a list of atomic scalars", item));
        }
        kind = Some(match (kind, item.kind()) {
            (None, found) => found,
            (Some(current), found) if current == found => current,
            (Some(SexpType::Integer), SexpType::Real)
            | (Some(SexpType::Real), SexpType::Integer) => SexpType::Real,
            (Some(current), found) => {
                return Err(call.error(format!(
                    "`list` must hold elements of one atomic type, and it mixes {} and {}",
                    current.name(),
                    found.name()
                )));
            }
        });
    }
    let kind = kind.unwrap_or(SexpType::Logical);
    let vector = values::alloc(kind, items.len())?;
    for (index, &item) in items.iter().enumerate() {
        let item = values::materialize(item)?;
        match kind {
            SexpType::Logical | SexpType::Integer => {
                vector.slice_mut::<i32>()[index] = values::ints(item)[0];
            }
            SexpType::Real => vector.slice_mut::<f64>()[index] = values::as_real_scalar(item),
            SexpType::Complex => {
                vector.slice_mut::<heap::object::Rcomplex>()[index] = values::complexes(item)[0];
            }
            SexpType::Raw => vector.slice_mut::<u8>()[index] = item.slice::<u8>()[0],
            _ => crate::heap().set_element(vector, index, item.element(0)),
        }
    }
    Ok(vector)
}

/// A 1-based position as a 0-based index into `count` elements, if it is in range.
fn position(index: i64, count: usize) -> Option<usize> {
    let index = usize::try_from(index).ok()?;
    (1..=count).contains(&index).then(|| index - 1)
}

unsafe fn same_list_item(list: Sexp, at: usize, value: Sexp, flags: &IdenticalFlags) -> R<bool> {
    scope(|| Ok(identical(list_item(list, at)?, value, flags)))
}

unsafe fn list_get(call: &Call<'_>) -> R<Sexp> {
    let [list, index] = arguments(call, ["list", "index"])?;
    let count = list_count(call, "list", list)?;
    let index = whole(call, "index", index)?;
    match position(index, count) {
        Some(at) => ok(list_item(list, at)?),
        None => err("OutOfBounds"),
    }
}

unsafe fn list_set(call: &Call<'_>) -> R<Sexp> {
    let [list, index, value] = arguments(call, ["list", "index", "value"])?;
    if owned_for(call, list, value) {
        let index = whole(call, "index", index)?;
        if let Some(at) = position(index, length(list)) {
            replace_owned(list, at, value)?;
        }
        return Ok(list);
    }
    let count = list_count(call, "list", list)?;
    let index = whole(call, "index", index)?;
    match position(index, count) {
        Some(at) => assembled(
            call,
            list,
            &[
                Piece::Run(list, 0..at),
                Piece::Item(value),
                Piece::Run(list, at + 1..count),
            ],
        ),
        None => assembled(call, list, &[Piece::Run(list, 0..count)]),
    }
}

unsafe fn list_update(call: &Call<'_>) -> R<Sexp> {
    let [list, index, f] = arguments(call, ["list", "index", "f"])?;
    let count = list_count(call, "list", list)?;
    let index = whole(call, "index", index)?;
    let f = function(call, "f", f)?;
    let Some(at) = position(index, count) else {
        return picked(call, list, 0..count);
    };
    let current = list_item(list, at)?;
    let value = holding(list, || invoke(call, f, &[current]))?;
    // Ownership is checked after the callback, which may have stored the list somewhere. A
    // callback that returns the list itself must not store it inside itself.
    if value != list && owned_for(call, list, value) {
        replace_owned(list, at, value)?;
        return Ok(list);
    }
    assembled(
        call,
        list,
        &[
            Piece::Run(list, 0..at),
            Piece::Item(value),
            Piece::Run(list, at + 1..count),
        ],
    )
}

unsafe fn list_append(call: &Call<'_>) -> R<Sexp> {
    let [list, value] = arguments(call, ["list", "value"])?;
    if let Some(grown) = append_owned(call, list, &[value])? {
        return Ok(grown);
    }
    let count = list_count(call, "list", list)?;
    assembled(
        call,
        list,
        &[Piece::Run(list, 0..count), Piece::Item(value)],
    )
}

unsafe fn list_prepend(call: &Call<'_>) -> R<Sexp> {
    let [list, value] = arguments(call, ["list", "value"])?;
    let count = list_count(call, "list", list)?;
    assembled(
        call,
        list,
        &[Piece::Item(value), Piece::Run(list, 0..count)],
    )
}

unsafe fn list_concat(call: &Call<'_>) -> R<Sexp> {
    let [first, second] = arguments(call, ["first", "second"])?;
    // An owned Array grows by the other Array's packed items, unless both are one list, whose
    // storage the copy would read while writing it.
    if owned_array(call, first)
        && first != second
        && second.is_array()
        && !second.is_altrep()
        && length(second) > 0
        && first.kind() == second.kind()
    {
        let (count, added) = (length(first), length(second));
        let grown = grown_to(first, count + added)?;
        let end = count + added;
        match grown.kind() {
            SexpType::Logical | SexpType::Integer => {
                values::ints_mut(grown)[count..end].copy_from_slice(&values::ints(second)[..added])
            }
            SexpType::Real => values::reals_mut(grown)[count..end]
                .copy_from_slice(&values::reals(second)[..added]),
            SexpType::I64 => grown.slice_mut::<i64>()[count..end]
                .copy_from_slice(&second.slice::<i64>()[..added]),
            _ => {
                for offset in 0..added {
                    crate::heap().set_element(grown, count + offset, second.element(offset));
                }
            }
        }
        return Ok(grown);
    }
    if owned_collection_list(call, first) {
        let added = list_elements(call, "second", second)?;
        if let Some(grown) = append_owned(call, first, &added)? {
            return Ok(grown);
        }
    }
    let before = list_count(call, "first", first)?;
    let after = list_count(call, "second", second)?;
    assembled(
        call,
        first,
        &[Piece::Run(first, 0..before), Piece::Run(second, 0..after)],
    )
}

unsafe fn list_repeat(call: &Call<'_>) -> R<Sexp> {
    let [value, times] = arguments(call, ["value", "count"])?;
    let times = list_size(call, count(call, "count", times)?)?;
    let mut items = Vec::new();
    items
        .try_reserve_exact(times)
        .map_err(|_| error(format!("cannot allocate a list of {times} elements")))?;
    items.resize(times, value);
    new_list(&items)
}

/// The longest list `List.repeat` and `List.range` build: R's longest vector that an integer index
/// still reaches, so `l[[i]]` with an integer `i` can read every element.
const MAX_LIST_SIZE: usize = i32::MAX as usize;

fn list_size(call: &Call<'_>, size: usize) -> R<usize> {
    if size > MAX_LIST_SIZE {
        return Err(call.error(format!(
            "the list would have {size} elements, more than the limit of {MAX_LIST_SIZE}"
        )));
    }
    Ok(size)
}

unsafe fn list_join(call: &Call<'_>) -> R<Sexp> {
    let [lists] = arguments(call, ["lists"])?;
    let mut pieces = Vec::new();
    for inner in list_elements(call, "lists", lists)? {
        if inner.kind() != SexpType::List && !inner.is_array() {
            return Err(wrong(call, "lists", "a list of lists", inner));
        }
        pieces.push(Piece::Run(inner, 0..length(inner)));
    }
    assembled(call, lists, &pieces)
}

unsafe fn list_map<const WITH_INDEX: bool>(call: &Call<'_>) -> R<Sexp> {
    let [list, f] = arguments(call, ["list", "f"])?;
    let count = list_count(call, "list", list)?;
    let f = function(call, "f", f)?;
    let mut mapped = Vec::with_capacity(count);
    holding(list, || {
        for at in 0..count {
            mapped.push(scope(|| {
                let item = list_item(list, at)?;
                if WITH_INDEX {
                    let index = whole_number(at + 1)?;
                    invoke(call, f, &[item, index])
                } else {
                    invoke(call, f, &[item])
                }
            })?);
        }
        Ok(())
    })?;
    sequence(call, list, &mapped)
}

const MAP_FORMALS: [&str; 4] = ["first", "second", "third", "fourth"];

/// Calls `f` with the elements at each position of `N - 1` lists, up to the shortest one.
unsafe fn list_map_n<const N: usize>(call: &Call<'_>) -> R<Sexp> {
    let formals: [&str; N] =
        std::array::from_fn(|at| if at + 1 == N { "f" } else { MAP_FORMALS[at] });
    let args = arguments(call, formals)?;
    let mut shortest = usize::MAX;
    for at in 0..N - 1 {
        shortest = shortest.min(list_count(call, formals[at], args[at])?);
    }
    let f = function(call, "f", args[N - 1])?;
    let mut mapped = Vec::with_capacity(shortest);
    for &list in &args[..N - 1] {
        list.increment_refcount();
    }
    let visited = (|| -> R<()> {
        for at in 0..shortest {
            mapped.push(scope(|| {
                let mut row = SmallVec::<[Sexp; 4]>::new();
                for &list in &args[..N - 1] {
                    row.push(list_item(list, at)?);
                }
                invoke(call, f, &row)
            })?);
        }
        Ok(())
    })();
    for &list in &args[..N - 1] {
        list.decrement_refcount();
    }
    visited?;
    sequence(call, args[0], &mapped)
}

unsafe fn list_join_map(call: &Call<'_>) -> R<Sexp> {
    let [list, f] = arguments(call, ["list", "f"])?;
    let count = list_count(call, "list", list)?;
    let f = function(call, "f", f)?;
    let mut joined = Vec::with_capacity(count);
    holding(list, || {
        for at in 0..count {
            let inner = scope(|| invoke(call, f, &[list_item(list, at)?]))?;
            if inner.kind() != SexpType::List && !inner.is_array() {
                return Err(wrong(call, "f()", "a list", inner));
            }
            joined.push(Piece::Run(inner, 0..length(inner)));
        }
        Ok(())
    })?;
    assembled(call, list, &joined)
}

/// The elements for which `predicate` answers `KEEP`.
unsafe fn list_filter<const KEEP: bool>(call: &Call<'_>) -> R<Sexp> {
    let [list, predicate] = arguments(call, ["list", "predicate"])?;
    let count = list_count(call, "list", list)?;
    let predicate = function(call, "predicate", predicate)?;
    let mut kept = Vec::new();
    holding(list, || {
        for at in 0..count {
            let answer = scope(|| invoke(call, predicate, &[list_item(list, at)?]))?;
            if verdict(call, "predicate", answer)? == KEEP {
                kept.push(at);
            }
        }
        Ok(())
    })?;
    picked(call, list, kept.into_iter())
}

/// The elements for which `predicate` returns `:Ok(TRUE)`, stopping at the first `:Err`.
unsafe fn list_keep_if_try(call: &Call<'_>) -> R<Sexp> {
    let [list, predicate] = arguments(call, ["list", "predicate"])?;
    let count = list_count(call, "list", list)?;
    let predicate = function(call, "predicate", predicate)?;
    let mut kept = Vec::new();
    let failed = holding(list, || {
        for at in 0..count {
            let result = scope(|| invoke(call, predicate, &[list_item(list, at)?]))?;
            match returned_result(call, "predicate", result)? {
                (true, answer) => {
                    if verdict(call, "predicate", answer)? {
                        kept.push(at);
                    }
                }
                (false, _) => return Ok(Some(result)),
            }
        }
        Ok(None)
    })?;
    match failed {
        Some(result) => Ok(result),
        None => ok(picked(call, list, kept.into_iter())?),
    }
}

/// The payloads of the results `f` returns that are `:Ok` (when `OKS`) or `:Err`.
unsafe fn list_keep_results<const OKS: bool>(call: &Call<'_>) -> R<Sexp> {
    let [list, f] = arguments(call, ["list", "f"])?;
    let count = list_count(call, "list", list)?;
    let f = function(call, "f", f)?;
    let mut kept = Vec::new();
    holding(list, || {
        for at in 0..count {
            let result = scope(|| invoke(call, f, &[list_item(list, at)?]))?;
            let (is_ok, payload) = returned_result(call, "f", result)?;
            if is_ok == OKS {
                kept.push(payload);
            }
        }
        Ok(())
    })?;
    sequence(call, list, &kept)
}

unsafe fn list_map_try(call: &Call<'_>) -> R<Sexp> {
    let [list, f] = arguments(call, ["list", "f"])?;
    let count = list_count(call, "list", list)?;
    let f = function(call, "f", f)?;
    let mut mapped = Vec::with_capacity(count);
    let failed = holding(list, || {
        for at in 0..count {
            let result = scope(|| invoke(call, f, &[list_item(list, at)?]))?;
            match returned_result(call, "f", result)? {
                (true, value) => mapped.push(value),
                (false, _) => return Ok(Some(result)),
            }
        }
        Ok(None)
    })?;
    match failed {
        Some(result) => Ok(result),
        None => ok(sequence(call, list, &mapped)?),
    }
}

/// A `walk_until` step: `Ok(state)` for `:Continue(state)` and `Err(state)` for `:Break(state)`.
unsafe fn walk_step(call: &Call<'_>, step: Sexp) -> R<Result<Sexp, Sexp>> {
    match tag_parts(step)? {
        Some((name, Some(next))) if name == "Continue" => Ok(Ok(next)),
        Some((name, Some(last))) if name == "Break" => Ok(Err(last)),
        _ => Err(wrong(
            call,
            "f()",
            "`:Continue(state)` or `:Break(state)`",
            step,
        )),
    }
}

/// Folds `f` over the list's items: backwards, with 1-based index, stopping on `:Break`, or
/// starting from a 1-based `index` argument according to the const flags.
unsafe fn list_walk<
    const BACKWARDS: bool,
    const WITH_INDEX: bool,
    const UNTIL: bool,
    const FROM: bool,
>(
    call: &Call<'_>,
) -> R<Sexp> {
    let (list, index, state, f) = if FROM {
        let [list, index, state, f] = arguments(call, ["list", "index", "state", "f"])?;
        (list, Some(index), state, f)
    } else {
        let [list, state, f] = arguments(call, ["list", "state", "f"])?;
        (list, None, state, f)
    };
    let count = list_count(call, "list", list)?;
    let start = match index {
        Some(index) => start_position(call, "index", index)?,
        None => 0,
    };
    let f = function(call, "f", f)?;
    let from = start.min(count);
    let steps = count - from;
    holding(list, || {
        let mut state = state;
        for step_index in 0..steps {
            let at = if BACKWARDS {
                count - 1 - step_index
            } else {
                from + step_index
            };
            let step = scope(|| {
                let item = list_item(list, at)?;
                if WITH_INDEX {
                    let index = whole_number(at + 1)?;
                    invoke(call, f, &[state, item, index])
                } else {
                    invoke(call, f, &[state, item])
                }
            })?;
            if !UNTIL {
                state = step;
                continue;
            }
            match walk_step(call, step)? {
                Ok(next) => state = next,
                Err(last) => return Ok(last),
            }
        }
        Ok(state)
    })
}

unsafe fn list_walk_try(call: &Call<'_>) -> R<Sexp> {
    let [list, state, f] = arguments(call, ["list", "state", "f"])?;
    let count = list_count(call, "list", list)?;
    let f = function(call, "f", f)?;
    let mut state = state;
    let failed = holding(list, || {
        for at in 0..count {
            let step = scope(|| invoke(call, f, &[state, list_item(list, at)?]))?;
            match returned_result(call, "f", step)? {
                (true, next) => state = next,
                (false, _) => return Ok(Some(step)),
            }
        }
        Ok(None)
    })?;
    match failed {
        Some(step) => Ok(step),
        None => ok(state),
    }
}

unsafe fn list_for_each<const TRY: bool>(call: &Call<'_>) -> R<Sexp> {
    let [list, f] = arguments(call, ["list", "f"])?;
    let count = list_count(call, "list", list)?;
    let f = function(call, "f", f)?;
    holding(list, || {
        for at in 0..count {
            let result = scope(|| invoke(call, f, &[list_item(list, at)?]))?;
            if TRY && !returned_result(call, "f", result)?.0 {
                return Ok(result);
            }
        }
        if TRY { ok(nil()) } else { Ok(nil()) }
    })
}

/// The position of the first (or, `from_end`, the last) element `predicate` accepts.
unsafe fn find(call: &Call<'_>, from_end: bool) -> R<(Sexp, Option<usize>)> {
    let [list, predicate] = arguments(call, ["list", "predicate"])?;
    let count = list_count(call, "list", list)?;
    let predicate = function(call, "predicate", predicate)?;
    let found = holding(list, || {
        for at in 0..count {
            let at = if from_end { count - 1 - at } else { at };
            let answer = scope(|| invoke(call, predicate, &[list_item(list, at)?]))?;
            if verdict(call, "predicate", answer)? {
                return Ok(Some(at));
            }
        }
        Ok(None)
    })?;
    Ok((list, found))
}

unsafe fn list_all(call: &Call<'_>) -> R<Sexp> {
    let [list, predicate] = arguments(call, ["list", "predicate"])?;
    let count = list_count(call, "list", list)?;
    let predicate = function(call, "predicate", predicate)?;
    holding(list, || {
        for at in 0..count {
            let answer = scope(|| invoke(call, predicate, &[list_item(list, at)?]))?;
            if !verdict(call, "predicate", answer)? {
                return scalar_bool(false);
            }
        }
        scalar_bool(true)
    })
}

unsafe fn list_contains(call: &Call<'_>) -> R<Sexp> {
    let [list, value] = arguments(call, ["list", "value"])?;
    // A number is compared by value, which is what `identical` decides for a plain number that
    // is not `NaN`, without boxing an Array's items or walking `identical` per element.
    let plain = |item: Sexp| {
        length(item) == 1 && item.attrib() == nil() && !item.is_altrep() && !item.is_array()
    };
    if plain(value) {
        match value.kind() {
            SexpType::Real if !values::as_real_scalar(value).is_nan() => {
                let wanted = values::as_real_scalar(value);
                if list.is_array() && list.kind() == SexpType::Real {
                    return scalar_bool(values::reals(list).contains(&wanted));
                }
                if list.kind() == SexpType::List && !list.is_array() {
                    let count = list_count(call, "list", list)?;
                    let flags = IdenticalFlags::default();
                    return scalar_bool((0..count).any(|index| {
                        let item = list.element(index);
                        if item.kind() == SexpType::Real && plain(item) {
                            values::as_real_scalar(item) == wanted
                        } else {
                            identical(item, value, &flags)
                        }
                    }));
                }
            }
            SexpType::Integer if list.is_array() && list.kind() == SexpType::Integer => {
                return scalar_bool(values::ints(list).contains(&values::as_integer_scalar(value)));
            }
            _ => {}
        }
    }
    let count = list_count(call, "list", list)?;
    let flags = IdenticalFlags::default();
    for at in 0..count {
        if same_list_item(list, at, value, &flags)? {
            return scalar_bool(true);
        }
    }
    scalar_bool(false)
}

unsafe fn list_count_if(call: &Call<'_>) -> R<Sexp> {
    let [list, predicate] = arguments(call, ["list", "predicate"])?;
    let count = list_count(call, "list", list)?;
    let predicate = function(call, "predicate", predicate)?;
    let mut counted: usize = 0;
    holding(list, || {
        for at in 0..count {
            let answer = scope(|| invoke(call, predicate, &[list_item(list, at)?]))?;
            if verdict(call, "predicate", answer)? {
                counted += 1;
            }
        }
        Ok(())
    })?;
    whole_number(counted)
}

unsafe fn list_find<const FROM_END: bool, const INDEX: bool>(call: &Call<'_>) -> R<Sexp> {
    match find(call, FROM_END)? {
        (_, Some(at)) if INDEX => ok(whole_number(at + 1)?),
        (list, Some(at)) => ok(list_item(list, at)?),
        (_, None) => err("NotFound"),
    }
}

/// What `List.find_first` and its kin answer for the element of `list` at `position`, or for
/// none: `:Ok` of the element, or of its 1-based position when `index`, else `:Err(:NotFound)`.
/// Compiled loops that find the position themselves build their answer here.
pub unsafe fn found(list: Sexp, position: Option<usize>, index: bool) -> R<Sexp> {
    match position {
        Some(at) if index => ok(whole_number(at + 1)?),
        Some(at) => ok(list.element(at)),
        None => err("NotFound"),
    }
}

/// The keys vector, the values list (`NULL` for a set) and the length of a dictionary or set
/// of `kind`, or `None` for any other value. Compiled loops walk the two vectors directly.
pub unsafe fn collection_parts(object: Sexp, kind: NativeKind) -> R<Option<(Sexp, Sexp, usize)>> {
    if object.kind() != SexpType::Record || records::native_kind(object) != kind {
        return Ok(None);
    }
    let keys = records::slot_value(object, 0)?;
    let stored = match kind {
        NativeKind::Dict => records::slot_value(object, 1)?,
        _ => nil(),
    };
    Ok(Some((keys, stored, length(keys))))
}

unsafe fn list_end<const LAST: bool>(call: &Call<'_>) -> R<Sexp> {
    let [list] = arguments(call, ["list"])?;
    match list_count(call, "list", list)? {
        0 => err("ListWasEmpty"),
        count => ok(list_item(list, if LAST { count - 1 } else { 0 })?),
    }
}

/// The list, its length, and a count of elements clamped to that length.
unsafe fn list_and_count(call: &Call<'_>) -> R<(Sexp, usize, usize)> {
    let [list, taken] = arguments(call, ["list", "count"])?;
    let total = list_count(call, "list", list)?;
    let taken = count(call, "count", taken)?.min(total);
    Ok((list, total, taken))
}

unsafe fn list_slice<const TAKE: bool, const FROM_END: bool>(call: &Call<'_>) -> R<Sexp> {
    let (list, total, amount) = list_and_count(call)?;
    let range = match (TAKE, FROM_END) {
        (true, false) => 0..amount,
        (true, true) => total - amount..total,
        (false, false) => amount..total,
        (false, true) => 0..total - amount,
    };
    picked(call, list, range)
}

unsafe fn list_drop_at(call: &Call<'_>) -> R<Sexp> {
    let [list, index] = arguments(call, ["list", "index"])?;
    let count = list_count(call, "list", list)?;
    let index = whole(call, "index", index)?;
    match position(index, count) {
        Some(at) => assembled(
            call,
            list,
            &[Piece::Run(list, 0..at), Piece::Run(list, at + 1..count)],
        ),
        None => picked(call, list, 0..count),
    }
}

/// A 1-based start position as a 0-based index, which may lie past the end.
unsafe fn start_position(call: &Call<'_>, parameter: &str, value: Sexp) -> R<usize> {
    match usize::try_from(whole(call, parameter, value)?) {
        Ok(start) if start >= 1 => Ok(start - 1),
        _ => Err(wrong(call, parameter, "a position of 1 or more", value)),
    }
}

unsafe fn list_sublist(call: &Call<'_>) -> R<Sexp> {
    let [list, start, taken] = arguments(call, ["list", "start", "count"])?;
    let total = list_count(call, "list", list)?;
    let start = start_position(call, "start", start)?;
    let taken = count(call, "count", taken)?;
    let from = start.min(total);
    let to = from.saturating_add(taken).min(total);
    picked(call, list, from..to)
}

unsafe fn list_split_at(call: &Call<'_>) -> R<Sexp> {
    let (list, total, before) = list_and_count(call)?;
    let first = picked(call, list, 0..before)?;
    let others = picked(call, list, before..total)?;
    record(&[("before", first), ("others", others)])
}

unsafe fn list_chunks_of(call: &Call<'_>) -> R<Sexp> {
    let [list, size] = arguments(call, ["list", "size"])?;
    let total = list_count(call, "list", list)?;
    let size = count(call, "size", size)?;
    // The chunks are lists, so an empty result is a list of lists without an item to tell by.
    if (size == 0 || total == 0) && list.is_array() {
        return arrays::empty_of(SexpType::List);
    }
    if size == 0 {
        return sequence(call, list, &[]);
    }
    let mut chunks = Vec::with_capacity(total.div_ceil(size));
    for start in (0..total).step_by(size) {
        chunks.push(picked(call, list, start..total.min(start + size))?);
    }
    sequence(call, list, &chunks)
}

unsafe fn list_intersperse(call: &Call<'_>) -> R<Sexp> {
    let [list, separator] = arguments(call, ["list", "separator"])?;
    let count = list_count(call, "list", list)?;
    let mut spaced = Vec::with_capacity((count * 2).saturating_sub(1));
    for index in 0..count {
        if index > 0 {
            spaced.push(Piece::Item(separator));
        }
        spaced.push(Piece::Run(list, index..index + 1));
    }
    assembled(call, list, &spaced)
}

/// An ordering tag, `:LT`, `:EQ` or `:GT`.
unsafe fn ordering(call: &Call<'_>, parameter: &str, value: Sexp) -> R<Ordering> {
    match tag_parts(value)? {
        Some((name, None)) if name == "LT" => Ok(Ordering::Less),
        Some((name, None)) if name == "EQ" => Ok(Ordering::Equal),
        Some((name, None)) if name == "GT" => Ok(Ordering::Greater),
        _ => Err(wrong(call, parameter, "`:LT`, `:EQ` or `:GT`", value)),
    }
}

unsafe fn ordering_tag(order: Ordering) -> R<Sexp> {
    tag(
        match order {
            Ordering::Less => "LT",
            Ordering::Equal => "EQ",
            Ordering::Greater => "GT",
        },
        &[],
    )
}

unsafe fn list_sort_with(call: &Call<'_>) -> R<Sexp> {
    let [list, compare] = arguments(call, ["list", "compare"])?;
    let mut items = list_elements(call, "list", list)?;
    let compare = function(call, "compare", compare)?;
    // A merge sort of our own, because the comparator is user code: it can fail, and it need not
    // be a total order, which the standard library's sorts are allowed to panic on.
    let mut buffer = items.clone();
    merge_sort(&mut items, &mut buffer, &mut |left, right| {
        let answer = scope(|| invoke(call, compare, &[left, right]))?;
        ordering(call, "compare()", answer)
    })?;
    subset(call, list, &items)
}

/// A stable merge sort of `items`, with `buffer` as scratch space of the same length.
unsafe fn merge_sort(
    items: &mut [Sexp],
    buffer: &mut [Sexp],
    compare: &mut dyn FnMut(Sexp, Sexp) -> R<Ordering>,
) -> R<()> {
    let count = items.len();
    if count <= 1 {
        return Ok(());
    }
    let middle = count / 2;
    merge_sort(&mut items[..middle], &mut buffer[..middle], compare)?;
    merge_sort(&mut items[middle..], &mut buffer[middle..], compare)?;
    buffer.copy_from_slice(items);
    let (mut left, mut right, mut out) = (0, middle, 0);
    while left < middle && right < count {
        if compare(buffer[right], buffer[left])? == Ordering::Less {
            items[out] = buffer[right];
            right += 1;
        } else {
            items[out] = buffer[left];
            left += 1;
        }
        out += 1;
    }
    let rest = if left < middle {
        &buffer[left..middle]
    } else {
        &buffer[right..count]
    };
    items[out..].copy_from_slice(rest);
    Ok(())
}

/// A number the library computes with: a length-one integer or double that is not `NA`.
#[derive(Clone, Copy)]
enum Number {
    Integer(i32),
    Double(f64),
}

impl Number {
    fn as_double(self) -> f64 {
        match self {
            Number::Integer(value) => f64::from(value),
            Number::Double(value) => value,
        }
    }
}

unsafe fn number(call: &Call<'_>, parameter: &str, value: Sexp) -> R<Number> {
    if length(value) == 1 && !value.is_object() {
        match value.kind() {
            SexpType::Integer => {
                let number = values::as_integer_scalar(value);
                if number != NA_INTEGER {
                    return Ok(Number::Integer(number));
                }
            }
            SexpType::Real => {
                let number = values::as_real_scalar(value);
                if !number.is_nan() {
                    return Ok(Number::Double(number));
                }
            }
            _ => {}
        }
    }
    Err(wrong(call, parameter, "a single number", value))
}

unsafe fn number_value(number: Number) -> R<Sexp> {
    match number {
        Number::Integer(value) => scalar_integer(value),
        Number::Double(value) => scalar_real(value),
    }
}

/// The numbers of a list, all integers or (if any is a double) all doubles.
unsafe fn list_numbers(call: &Call<'_>) -> R<Vec<Number>> {
    let [list] = arguments(call, ["list"])?;
    // A numeric Array's storage already holds the numbers, so it is read without boxing them.
    if list.is_array() {
        match list.kind() {
            SexpType::Real => {
                return Ok(values::reals(list)
                    .iter()
                    .map(|&number| Number::Double(number))
                    .collect());
            }
            SexpType::Integer => {
                return Ok(values::ints(list)
                    .iter()
                    .map(|&number| Number::Integer(number))
                    .collect());
            }
            _ => {}
        }
    }
    let items = list_elements(call, "list", list)?;
    let mut numbers = Vec::with_capacity(items.len());
    for item in items {
        numbers.push(number(call, "list", item)?);
    }
    if numbers
        .iter()
        .any(|number| matches!(number, Number::Double(_)))
    {
        for number in &mut numbers {
            *number = Number::Double(number.as_double());
        }
    }
    Ok(numbers)
}

/// The items of a list of `I64`s, read without converting them; `None` for any other list. An
/// empty list of `I64`s counts, so its sum is the `I64` 0 its type promises.
unsafe fn native_numbers(call: &Call<'_>) -> R<Option<Vec<i64>>> {
    let [list] = arguments(call, ["list"])?;
    if list.kind() != SexpType::I64 || !list.is_array() {
        return Ok(None);
    }
    Ok(Some(list.slice::<i64>().to_vec()))
}

// Doubles are added in order in double precision, which is what a loop written in ry over the
// list computes and what compiled code does. R's `sum()` accumulates in x87 long double, so the
// two can differ in the last bits.
unsafe fn list_fold<const PRODUCT: bool>(call: &Call<'_>) -> R<Sexp> {
    let start_i32 = if PRODUCT { 1 } else { 0 };
    if let Some(items) = native_numbers(call)? {
        let op = if PRODUCT { Op::Multiply } else { Op::Add };
        let name = call.name();
        let mut total = i64::from(start_i32);
        for item in items {
            total =
                numbers::binary(name, op, total, item).map_err(|message| call.error(message))?;
        }
        return numbers::alloc(total);
    }
    let fold_doubles = |items: &[f64]| {
        items.iter().fold(f64::from(start_i32), |total, &item| {
            if PRODUCT { total * item } else { total + item }
        })
    };
    // A double Array is totaled straight from its storage, which skips building a million boxed
    // numbers for a million-item Array.
    let [list] = arguments(call, ["list"])?;
    if list.is_array() && list.kind() == SexpType::Real {
        return defined(call, fold_doubles(values::reals(list)));
    }
    let numbers = list_numbers(call)?;
    if numbers
        .iter()
        .any(|number| matches!(number, Number::Double(_)))
    {
        let doubles: Vec<f64> = numbers.iter().map(|number| number.as_double()).collect();
        return defined(call, fold_doubles(&doubles));
    }
    let mut total: i32 = start_i32;
    for number in numbers {
        let Number::Integer(item) = number else {
            continue;
        };
        let next = if PRODUCT {
            total.checked_mul(item)
        } else {
            total.checked_add(item)
        };
        total = match next.filter(|value| *value != NA_INTEGER) {
            Some(value) => value,
            None => {
                return Err(call
                    .error("the integer result overflows; convert the elements to doubles first"));
            }
        };
    }
    number_value(Number::Integer(total))
}

unsafe fn list_extreme<const MAX: bool>(call: &Call<'_>) -> R<Sexp> {
    let wanted = if MAX {
        Ordering::Greater
    } else {
        Ordering::Less
    };
    let [list] = arguments(call, ["list"])?;
    if list.is_array() && list.kind() == SexpType::Real {
        // An Array holds no `NA`, so every comparison is defined.
        let mut items = values::reals(list).iter().copied();
        let Some(first) = items.next() else {
            return err("ListWasEmpty");
        };
        let best = items.fold(first, |best, item| {
            if item.partial_cmp(&best) == Some(wanted) {
                item
            } else {
                best
            }
        });
        return ok(scalar_real(best)?);
    }
    if let Some(items) = native_numbers(call)? {
        let Some((&first, rest)) = items.split_first() else {
            return err("ListWasEmpty");
        };
        let mut best = first;
        for &item in rest {
            if item.cmp(&best) == wanted {
                best = item;
            }
        }
        return ok(numbers::alloc(best)?);
    }
    let numbers = list_numbers(call)?;
    let Some(mut best) = numbers.first().copied() else {
        return err("ListWasEmpty");
    };
    for &number in &numbers[1..] {
        if number.as_double().partial_cmp(&best.as_double()) == Some(wanted) {
            best = number;
        }
    }
    ok(number_value(best)?)
}

unsafe fn list_affix<const AT_START: bool>(call: &Call<'_>) -> R<Sexp> {
    let parameter = if AT_START { "prefix" } else { "suffix" };
    let [list, part] = arguments(call, ["list", parameter])?;
    let total = list_count(call, "list", list)?;
    let part = list_elements(call, parameter, part)?;
    if part.len() > total {
        return scalar_bool(false);
    }
    let start = if AT_START { 0 } else { total - part.len() };
    let flags = IdenticalFlags::default();
    for (offset, &wanted) in part.iter().enumerate() {
        if !same_list_item(list, start + offset, wanted, &flags)? {
            return scalar_bool(false);
        }
    }
    scalar_bool(true)
}

unsafe fn list_sort<const DESCENDING: bool>(call: &Call<'_>) -> R<Sexp> {
    let [list] = arguments(call, ["list"])?;
    if let Some(mut items) = native_numbers(call)? {
        items.sort_by(|left, right| {
            let order = left.cmp(right);
            if DESCENDING { order.reverse() } else { order }
        });
        return numbers::list(&items);
    }
    // A numeric Array is sorted in its own storage type, so its items are never boxed.
    if list.is_array() && !list.is_altrep() {
        match list.kind() {
            SexpType::Real => {
                let mut items = values::reals(list).to_vec();
                // An Array holds no `NaN`, so the comparison is total.
                items.sort_by(|left, right| {
                    let order = left.partial_cmp(right).unwrap_or(Ordering::Equal);
                    if DESCENDING { order.reverse() } else { order }
                });
                let sorted = values::alloc(SexpType::Real, items.len())?;
                values::reals_mut(sorted).copy_from_slice(&items);
                return Ok(arrays::finish(sorted));
            }
            SexpType::Integer => {
                let mut items = values::ints(list).to_vec();
                items.sort_by(|left, right| {
                    let order = left.cmp(right);
                    if DESCENDING { order.reverse() } else { order }
                });
                let sorted = values::alloc(SexpType::Integer, items.len())?;
                values::ints_mut(sorted).copy_from_slice(&items);
                return Ok(arrays::finish(sorted));
            }
            _ => {}
        }
    }
    let mut numbers = list_numbers(call)?;
    // `number` refuses `NaN`, so the comparison is total.
    numbers.sort_by(|left, right| {
        let order = left
            .as_double()
            .partial_cmp(&right.as_double())
            .unwrap_or(Ordering::Equal);
        if DESCENDING { order.reverse() } else { order }
    });
    let mut items = Vec::with_capacity(numbers.len());
    for number in numbers {
        items.push(number_value(number)?);
    }
    subset(call, list, &items)
}

unsafe fn list_swap(call: &Call<'_>) -> R<Sexp> {
    let [list, first, second] = arguments(call, ["list", "first", "second"])?;
    let first = whole(call, "first", first)?;
    let second = whole(call, "second", second)?;
    if owned_collection_list(call, list) {
        let count = length(list);
        if let (Some(left), Some(right)) = (position(first, count), position(second, count)) {
            if list.is_array() {
                if crate::moves::tracking() {
                    crate::moves::replacing(list, left, arrays::item(list, left)?);
                    crate::moves::replacing(list, right, arrays::item(list, right)?);
                }
                arrays::swap_items(list, left, right);
            } else {
                let (left_value, right_value) = (list.element(left), list.element(right));
                crate::moves::replacing(list, left, left_value);
                crate::moves::replacing(list, right, right_value);
                let heap = crate::heap();
                heap.set_element(list, left, right_value);
                heap.set_element(list, right, left_value);
            }
        }
        return Ok(list);
    }
    let count = list_count(call, "list", list)?;
    let (Some(left), Some(right)) = (position(first, count), position(second, count)) else {
        return assembled(call, list, &[Piece::Run(list, 0..count)]);
    };
    let (low, high) = (left.min(right), left.max(right));
    let swapped = if low == high {
        vec![Piece::Run(list, 0..count)]
    } else {
        vec![
            Piece::Run(list, 0..low),
            Piece::Run(list, high..high + 1),
            Piece::Run(list, low + 1..high),
            Piece::Run(list, low..low + 1),
            Piece::Run(list, high + 1..count),
        ]
    };
    assembled(call, list, &swapped)
}

unsafe fn list_replace(call: &Call<'_>) -> R<Sexp> {
    let [list, index, value] = arguments(call, ["list", "index", "value"])?;
    let count = list_count(call, "list", list)?;
    let index = whole(call, "index", index)?;
    let (replaced, previous) = match position(index, count) {
        Some(at) => {
            let previous = list_item(list, at)?;
            let replaced = assembled(
                call,
                list,
                &[
                    Piece::Run(list, 0..at),
                    Piece::Item(value),
                    Piece::Run(list, at + 1..count),
                ],
            )?;
            (replaced, previous)
        }
        None => (assembled(call, list, &[Piece::Run(list, 0..count)])?, value),
    };
    record(&[("list", replaced), ("value", previous)])
}

/// Splits the list around its first (or, `LAST`, its final) element identical to `delimiter`.
unsafe fn list_split_around<const LAST: bool>(call: &Call<'_>) -> R<Sexp> {
    let [list, delimiter] = arguments(call, ["list", "delimiter"])?;
    let count = list_count(call, "list", list)?;
    let flags = IdenticalFlags::default();
    let mut found = None;
    for at in 0..count {
        let at = if LAST { count - 1 - at } else { at };
        if same_list_item(list, at, delimiter, &flags)? {
            found = Some(at);
            break;
        }
    }
    match found {
        Some(at) => {
            let before = picked(call, list, 0..at)?;
            let after = picked(call, list, at + 1..count)?;
            ok(record(&[("before", before), ("after", after)])?)
        }
        None => err("NotFound"),
    }
}

/// The pieces of `list`'s `count` items between occurrences of the non-empty `delimiter` run.
unsafe fn split_pieces(call: &Call<'_>, list: Sexp, count: usize, delimiter: &[Sexp]) -> R<Sexp> {
    let flags = IdenticalFlags::default();
    let mut pieces = Vec::new();
    let (mut start, mut at) = (0, 0);
    'windows: while at + delimiter.len() <= count {
        for (offset, &wanted) in delimiter.iter().enumerate() {
            if !same_list_item(list, at + offset, wanted, &flags)? {
                at += 1;
                continue 'windows;
            }
        }
        pieces.push(picked(call, list, start..at)?);
        at += delimiter.len();
        start = at;
    }
    pieces.push(picked(call, list, start..count)?);
    sequence(call, list, &pieces)
}

unsafe fn list_split_on(call: &Call<'_>) -> R<Sexp> {
    let [list, delimiter] = arguments(call, ["list", "delimiter"])?;
    let count = list_count(call, "list", list)?;
    split_pieces(call, list, count, &[delimiter])
}

unsafe fn list_split_on_list(call: &Call<'_>) -> R<Sexp> {
    let [list, delimiter] = arguments(call, ["list", "delimiter"])?;
    let count = list_count(call, "list", list)?;
    let delimiter = list_elements(call, "delimiter", delimiter)?;
    if delimiter.is_empty() {
        return sequence(call, list, &[picked(call, list, 0..count)?]);
    }
    split_pieces(call, list, count, &delimiter)
}

unsafe fn list_append_if_ok(call: &Call<'_>) -> R<Sexp> {
    let [list, result] = arguments(call, ["list", "result"])?;
    let (is_ok, value) = result_parts(call, "result", result)?;
    if !is_ok && owned_collection_list(call, list) {
        return Ok(list);
    }
    if is_ok && let Some(grown) = append_owned(call, list, &[value])? {
        return Ok(grown);
    }
    let count = list_count(call, "list", list)?;
    let mut pieces = vec![Piece::Run(list, 0..count)];
    if is_ok {
        pieces.push(Piece::Item(value));
    }
    assembled(call, list, &pieces)
}

unsafe fn list_prepend_if_ok(call: &Call<'_>) -> R<Sexp> {
    let [list, result] = arguments(call, ["list", "result"])?;
    let (is_ok, value) = result_parts(call, "result", result)?;
    let count = list_count(call, "list", list)?;
    let mut pieces = Vec::with_capacity(2);
    if is_ok {
        pieces.push(Piece::Item(value));
    }
    pieces.push(Piece::Run(list, 0..count));
    assembled(call, list, &pieces)
}

unsafe fn list_concat_utf8(call: &Call<'_>) -> R<Sexp> {
    let [list, string] = arguments(call, ["list", "string"])?;
    let string = text(call, "string", string)?.into_owned();
    let mut bytes = Vec::with_capacity(string.len());
    for &byte in string.as_bytes() {
        bytes.push(numbers::alloc(i64::from(byte))?);
    }
    if let Some(grown) = append_owned(call, list, &bytes)? {
        return Ok(grown);
    }
    let count = list_count(call, "list", list)?;
    let mut pieces = vec![Piece::Run(list, 0..count)];
    pieces.extend(bytes.into_iter().map(Piece::Item));
    assembled(call, list, &pieces)
}

unsafe fn list_with_capacity(call: &Call<'_>) -> R<Sexp> {
    let [capacity] = arguments(call, ["capacity"])?;
    let capacity = count(call, "capacity", capacity)?;
    Ok(arrays::finish(resizable(SexpType::Logical, 0, capacity)?))
}

unsafe fn list_reserve(call: &Call<'_>) -> R<Sexp> {
    let [list, spare] = arguments(call, ["list", "spare"])?;
    let spare = count(call, "spare", spare)?;
    // An Array the call does not own is copied by its next update anyway.
    if list.is_array() {
        if length(list) == 0 {
            let room = spare.max(if crate::heap().is_resizable(list) {
                list.capacity() as usize
            } else {
                0
            });
            return Ok(arrays::finish(resizable(SexpType::Logical, 0, room)?));
        }
        if !owned_array(call, list) {
            return Ok(list);
        }
        let needed = length(list).saturating_add(spare);
        if crate::heap().is_resizable(list) && needed <= list.capacity() as usize {
            return Ok(list);
        }
        return Ok(arrays::finish(with_capacity(list, needed)?));
    }
    let items = list_elements(call, "list", list)?;
    let needed = items.len().saturating_add(spare);
    if owned_list(call, list)
        && crate::heap().is_resizable(list)
        && needed <= list.capacity() as usize
    {
        return Ok(list);
    }
    let grown = resizable(SexpType::List, items.len(), needed)?;
    for (at, &item) in items.iter().enumerate() {
        crate::heap().set_element(grown, at, item);
    }
    Ok(grown)
}

/// The list with no room beyond its elements: the list itself when it has none to give back.
unsafe fn list_release_excess_capacity(call: &Call<'_>) -> R<Sexp> {
    let [list] = arguments(call, ["list"])?;
    let count = list_count(call, "list", list)?;
    if list.is_array() || !crate::heap().is_resizable(list) || list.capacity() as usize <= count {
        return Ok(list);
    }
    let exact = resizable(SexpType::List, count, count)?;
    for at in 0..count {
        crate::heap().set_element(exact, at, list.element(at));
    }
    Ok(exact)
}

// Str.

unsafe fn one_string<'a>(call: &Call<'_>) -> R<std::borrow::Cow<'a, str>> {
    let [string] = arguments(call, ["string"])?;
    text(call, "string", string)
}

/// The string and one more string argument named `other`.
unsafe fn two_strings<'a>(
    call: &Call<'_>,
    other: &str,
) -> R<(std::borrow::Cow<'a, str>, std::borrow::Cow<'a, str>)> {
    let [string, second] = arguments(call, ["string", other])?;
    Ok((text(call, "string", string)?, text(call, other, second)?))
}

unsafe fn str_concat(call: &Call<'_>) -> R<Sexp> {
    let [first, second] = arguments(call, ["first", "second"])?;
    let mut joined = text(call, "first", first)?.into_owned();
    joined.push_str(&text(call, "second", second)?);
    scalar_string(&joined)
}

unsafe fn str_join_with(call: &Call<'_>) -> R<Sexp> {
    let [strings, separator] = arguments(call, ["strings", "separator"])?;
    let separator = text(call, "separator", separator)?;
    let mut parts = Vec::new();
    for item in list_elements(call, "strings", strings)? {
        parts.push(text(call, "strings", item)?.into_owned());
    }
    scalar_string(&parts.join(&separator))
}

unsafe fn str_split_on(call: &Call<'_>) -> R<Sexp> {
    let (string, separator) = two_strings(call, "separator")?;
    let pieces: Vec<&str> = if separator.is_empty() {
        vec![&*string]
    } else {
        string.split(&*separator).collect()
    };
    let mut items = Vec::with_capacity(pieces.len());
    for piece in pieces {
        items.push(scalar_string(piece)?);
    }
    new_list(&items)
}

unsafe fn str_repeat(call: &Call<'_>) -> R<Sexp> {
    let [string, times] = arguments(call, ["string", "count"])?;
    let string = text(call, "string", string)?;
    let times = count(call, "count", times)?;
    // A result past R's limit on a string's bytes fails before it is built, which would
    // otherwise ask for gigabytes only to give them back.
    if string
        .len()
        .checked_mul(times)
        .is_none_or(|total| total > i32::MAX as usize)
    {
        return Err(HeapError::StringTooLong.into());
    }
    scalar_string(&string.repeat(times))
}

/// The string, the literal pattern and the replacement.
unsafe fn replacement_arguments(call: &Call<'_>) -> R<(String, String, String)> {
    let [string, pattern, replacement] = arguments(call, ["string", "pattern", "replacement"])?;
    Ok((
        text(call, "string", string)?.into_owned(),
        text(call, "pattern", pattern)?.into_owned(),
        text(call, "replacement", replacement)?.into_owned(),
    ))
}

unsafe fn str_replace_each(call: &Call<'_>) -> R<Sexp> {
    let (string, pattern, replacement) = replacement_arguments(call)?;
    if pattern.is_empty() {
        return scalar_string(&string);
    }
    scalar_string(&string.replace(&pattern, &replacement))
}

unsafe fn str_replace_once<const LAST: bool>(call: &Call<'_>) -> R<Sexp> {
    let (string, pattern, replacement) = replacement_arguments(call)?;
    let found = if LAST {
        string.rfind(&pattern)
    } else {
        string.find(&pattern)
    };
    match found.filter(|_| !pattern.is_empty()) {
        Some(at) => scalar_string(&format!(
            "{}{replacement}{}",
            &string[..at],
            &string[at + pattern.len()..]
        )),
        None => scalar_string(&string),
    }
}

unsafe fn str_split_once<const LAST: bool>(call: &Call<'_>) -> R<Sexp> {
    let (string, separator) = two_strings(call, "separator")?;
    let found = if LAST {
        string.rfind(&*separator)
    } else {
        string.find(&*separator)
    };
    match found {
        Some(at) => {
            let before = scalar_string(&string[..at])?;
            let after = scalar_string(&string[at + separator.len()..])?;
            ok(record(&[("before", before), ("after", after)])?)
        }
        None => err("NotFound"),
    }
}

/// A Unicode encoding the standard library converts strings to and from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnicodeEncoding {
    Utf8,
    Utf16,
    Utf32,
}

/// What decoding a list of code units gives.
#[derive(Debug, PartialEq, Eq)]
pub enum Decoded {
    Text(String),
    /// The units are not valid in the encoding, which only a strict decoding reports.
    Invalid,
    /// The unit at a 0-based position cannot be a code unit of the encoding at all, which is an
    /// error in both decodings: a UTF-8 unit outside 0 to 255 or a UTF-16 unit outside 0 to
    /// 65535. Every number is a possible UTF-32 unit, valid or not.
    OutOfRange {
        position: usize,
        unit: i64,
    },
}

/// Decodes code units, the one definition of `Str.from_utf8`, `Str.from_utf16` and
/// `Str.from_utf32` and their lossy forms in every tier. A lossy decoding replaces each invalid
/// sequence with U+FFFD. R strings cannot hold NUL, so a NUL is invalid like any other unit a
/// string cannot carry.
pub fn decode(encoding: UnicodeEncoding, units: &[i64], lossy: bool) -> Decoded {
    if let Some(position) = units.iter().position(|&unit| !in_range(encoding, unit)) {
        return Decoded::OutOfRange {
            position,
            unit: units[position],
        };
    }
    let text = match encoding {
        UnicodeEncoding::Utf8 => {
            let bytes: Vec<u8> = units.iter().map(|&unit| unit as u8).collect();
            if lossy {
                String::from_utf8_lossy(&bytes).into_owned()
            } else {
                match String::from_utf8(bytes) {
                    Ok(text) => text,
                    Err(_) => return Decoded::Invalid,
                }
            }
        }
        UnicodeEncoding::Utf16 => {
            let units: Vec<u16> = units.iter().map(|&unit| unit as u16).collect();
            if lossy {
                String::from_utf16_lossy(&units)
            } else {
                match String::from_utf16(&units) {
                    Ok(text) => text,
                    Err(_) => return Decoded::Invalid,
                }
            }
        }
        UnicodeEncoding::Utf32 => {
            let mut text = String::with_capacity(units.len());
            for &unit in units {
                match u32::try_from(unit).ok().and_then(char::from_u32) {
                    Some(character) if character != '\0' => text.push(character),
                    _ if lossy => text.push('\u{FFFD}'),
                    _ => return Decoded::Invalid,
                }
            }
            return Decoded::Text(text);
        }
    };
    if !text.contains('\0') {
        Decoded::Text(text)
    } else if lossy {
        Decoded::Text(text.replace('\0', "\u{FFFD}"))
    } else {
        Decoded::Invalid
    }
}

/// Whether a number can be a code unit of the encoding at all, valid or not.
pub fn in_range(encoding: UnicodeEncoding, unit: i64) -> bool {
    match encoding {
        UnicodeEncoding::Utf8 => (0..=255).contains(&unit),
        UnicodeEncoding::Utf16 => (0..=65535).contains(&unit),
        UnicodeEncoding::Utf32 => true,
    }
}

/// `Str.from_utf8`, `Str.from_utf16` or `Str.from_utf32`, or a lossy form.
unsafe fn str_from_units<const BITS: u8, const LOSSY: bool>(call: &Call<'_>) -> R<Sexp> {
    let (encoding, parameter, reason) = match BITS {
        8 => (UnicodeEncoding::Utf8, "bytes", "BadUtf8"),
        16 => (UnicodeEncoding::Utf16, "units", "BadUtf16"),
        _ => (UnicodeEncoding::Utf32, "code_points", "BadUtf32"),
    };
    let [list] = arguments(call, [parameter])?;
    let mut units = Vec::new();
    // Each item is checked whole and in range before the next, so the first bad item reports.
    for (position, item) in list_elements(call, parameter, list)?
        .into_iter()
        .enumerate()
    {
        let unit = whole(call, parameter, item)?;
        if !in_range(encoding, unit) {
            return Err(out_of_range(call, parameter, encoding, position, unit));
        }
        units.push(unit);
    }
    match decode(encoding, &units, LOSSY) {
        Decoded::Text(text) if LOSSY => scalar_string(&text),
        Decoded::Text(text) => ok(scalar_string(&text)?),
        Decoded::Invalid => err(reason),
        Decoded::OutOfRange { position, unit } => {
            Err(out_of_range(call, parameter, encoding, position, unit))
        }
    }
}

/// The error for a unit at a 0-based position that cannot be a code unit of the encoding.
fn out_of_range(
    call: &Call<'_>,
    parameter: &str,
    encoding: UnicodeEncoding,
    position: usize,
    unit: i64,
) -> Unwind {
    let largest = if encoding == UnicodeEncoding::Utf8 {
        255
    } else {
        65535
    };
    call.error(format!(
        "`{parameter}` must hold numbers from 0 to {largest}, but item {} is {unit}",
        position + 1
    ))
}

/// Folds `f` over the string's UTF-8 bytes, passing each byte's 1-based position too when
/// `WITH_INDEX`.
unsafe fn str_walk_bytes<const WITH_INDEX: bool>(call: &Call<'_>) -> R<Sexp> {
    let [string, state, f] = arguments(call, ["string", "state", "f"])?;
    let string = text(call, "string", string)?.into_owned();
    let f = function(call, "f", f)?;
    let mut state = state;
    for (at, &byte) in string.as_bytes().iter().enumerate() {
        state = scope(|| {
            let byte = numbers::alloc(i64::from(byte))?;
            if WITH_INDEX {
                let index = whole_number(at + 1)?;
                invoke(call, f, &[state, byte, index])
            } else {
                invoke(call, f, &[state, byte])
            }
        })?;
    }
    Ok(state)
}

// Num.

unsafe fn one_number(call: &Call<'_>) -> R<Number> {
    let [value] = arguments(call, ["number"])?;
    number(call, "number", value)
}

/// Two numbers, both integers or (if either is a double) both doubles.
unsafe fn two_numbers(call: &Call<'_>) -> R<(Number, Number)> {
    let [first, second] = arguments(call, ["first", "second"])?;
    let first = number(call, "first", first)?;
    let second = number(call, "second", second)?;
    Ok(match (first, second) {
        (Number::Integer(_), Number::Integer(_)) => (first, second),
        _ => (
            Number::Double(first.as_double()),
            Number::Double(second.as_double()),
        ),
    })
}

unsafe fn num_extreme<const MAX: bool>(call: &Call<'_>) -> R<Sexp> {
    if numbers::has_number_argument(call) {
        return numbers::extreme(call, MAX);
    }
    let (first, second) = two_numbers(call)?;
    let pick_second = if MAX {
        second.as_double() > first.as_double()
    } else {
        second.as_double() < first.as_double()
    };
    number_value(if pick_second { second } else { first })
}

/// Whether the number is whole and its remainder by two is `remainder`.
unsafe fn parity(call: &Call<'_>, remainder: f64) -> R<Sexp> {
    let value = one_number(call)?.as_double();
    scalar_bool(value.is_finite() && value.fract() == 0.0 && (value % 2.0).abs() == remainder)
}

/// `:Ok(result)` of an arithmetic operation, `:Err(:Overflow)` when an integer result does
/// not fit or a double result of finite operands is infinite, and `:Err(:Undefined)` for a
/// `NaN` result (`Inf - Inf`).
unsafe fn checked(
    call: &Call<'_>,
    integer: fn(i32, i32) -> Option<i32>,
    double: fn(f64, f64) -> f64,
) -> R<Sexp> {
    match two_numbers(call)? {
        (Number::Integer(first), Number::Integer(second)) => {
            match integer(first, second).filter(|value| *value != NA_INTEGER) {
                Some(value) => ok(scalar_integer(value)?),
                None => err("Overflow"),
            }
        }
        (first, second) => {
            let (first, second) = (first.as_double(), second.as_double());
            let value = double(first, second);
            if value.is_infinite() && first.is_finite() && second.is_finite() {
                err("Overflow")
            } else {
                defined_ok(value)
            }
        }
    }
}

/// A checked operation's double result as `:Ok(value)`, or `:Err(:Undefined)` when it is `NaN`
/// (`Inf / Inf`), since no library function returns `NaN`.
unsafe fn defined_ok(value: f64) -> R<Sexp> {
    if value.is_nan() {
        return err("Undefined");
    }
    ok(scalar_real(value)?)
}

/// A division by a nonzero divisor, which keeps the operands' number type, or `None` for a zero
/// divisor. The integer operation cannot overflow: only `i32::MIN / -1` does, and `i32::MIN` is
/// `NA`.
unsafe fn divide(
    call: &Call<'_>,
    integer: fn(i32, i32) -> i32,
    double: fn(f64, f64) -> f64,
) -> R<Option<Number>> {
    let (first, second) = two_numbers(call)?;
    if second.as_double() == 0.0 {
        return Ok(None);
    }
    Ok(Some(match (first, second) {
        (Number::Integer(first), Number::Integer(second)) => {
            Number::Integer(integer(first, second))
        }
        (first, second) => Number::Double(double(first.as_double(), second.as_double())),
    }))
}

/// [`divide`] with a zero divisor as `:Err(:DivByZero)` and a `NaN` quotient as
/// `:Err(:Undefined)`.
unsafe fn checked_division(
    call: &Call<'_>,
    integer: fn(i32, i32) -> i32,
    double: fn(f64, f64) -> f64,
) -> R<Sexp> {
    match divide(call, integer, double)? {
        Some(Number::Double(quotient)) => defined_ok(quotient),
        Some(quotient) => ok(number_value(quotient)?),
        None => err("DivByZero"),
    }
}

/// [`divide`] with a zero divisor as an error that points at the checked variant.
unsafe fn unchecked_division(
    call: &Call<'_>,
    checked: &str,
    integer: fn(i32, i32) -> i32,
    double: fn(f64, f64) -> f64,
) -> R<Sexp> {
    match divide(call, integer, double)? {
        Some(Number::Integer(quotient)) => scalar_integer(quotient),
        Some(Number::Double(quotient)) => defined(call, quotient),
        None => Err(call.error(format!(
            "`second` is zero; `{checked}()` returns `:Err(:DivByZero)` instead"
        ))),
    }
}

fn ceiling_division(left: i32, right: i32) -> i32 {
    let rounds_up = left % right != 0 && (left < 0) == (right < 0);
    left / right + i32::from(rounds_up)
}

unsafe fn num_div<const CHECKED: bool>(call: &Call<'_>) -> R<Sexp> {
    if numbers::has_number_argument(call) {
        return numbers::library(call);
    }
    let (first, second) = two_numbers(call)?;
    if second.as_double() == 0.0 {
        return if CHECKED {
            err("DivByZero")
        } else {
            Err(call
                .error("`second` is zero; `Num.div_checked()` returns `:Err(:DivByZero)` instead"))
        };
    }
    let quotient = first.as_double() / second.as_double();
    if CHECKED {
        defined_ok(quotient)
    } else {
        defined(call, quotient)
    }
}

unsafe fn num_sqrt<const CHECKED: bool>(call: &Call<'_>) -> R<Sexp> {
    if numbers::has_number_argument(call) {
        return numbers::library(call);
    }
    let value = one_number(call)?.as_double();
    if value < 0.0 {
        return if CHECKED {
            err("SqrtOfNegative")
        } else {
            Err(call.error(format!(
                "`number` must not be negative, not {}; `Num.sqrt_checked()` returns `:Err(:SqrtOfNegative)` instead",
                crate::format::format_real_alone(value, 15)
            )))
        };
    }
    let root = scalar_real(value.sqrt())?;
    if CHECKED { ok(root) } else { Ok(root) }
}

unsafe fn num_log<const CHECKED: bool>(call: &Call<'_>) -> R<Sexp> {
    if numbers::has_number_argument(call) {
        return numbers::library(call);
    }
    let value = one_number(call)?.as_double();
    if value <= 0.0 {
        return if CHECKED {
            err("LogNeedsPositive")
        } else {
            Err(call.error(format!(
                "`number` must be positive, not {}; `Num.log_checked()` returns `:Err(:LogNeedsPositive)` instead",
                crate::format::format_real_alone(value, 15)
            )))
        };
    }
    let logarithm = scalar_real(value.ln())?;
    if CHECKED {
        ok(logarithm)
    } else {
        Ok(logarithm)
    }
}

/// Compares two numbers with `holds`.
unsafe fn comparison(call: &Call<'_>, holds: fn(f64, f64) -> bool) -> R<Sexp> {
    let (first, second) = two_numbers(call)?;
    scalar_bool(holds(first.as_double(), second.as_double()))
}

unsafe fn num_is_approx_eq(call: &Call<'_>) -> R<Sexp> {
    let formals = ["first", "second", "rtol", "atol"];
    let (matched, _) = call.match_args(&formals)?;
    let supplied = |at: usize| {
        matched
            .get(at)
            .copied()
            .flatten()
            .filter(|&value| value != missing_arg())
    };
    let mut numbers = [0.0, 0.0, 0.00001, 0.00000001];
    for (at, formal) in formals.iter().enumerate() {
        match supplied(at) {
            Some(value) => numbers[at] = number(call, formal, value)?.as_double(),
            None if at < 2 => {
                return Err(call.error(format!(
                    "`Num.is_approx_eq()` needs the argument `{formal}`"
                )));
            }
            None => {}
        }
    }
    let [first, second, rtol, atol] = numbers;
    let tolerance = atol.max(rtol * first.abs().max(second.abs()));
    scalar_bool(first == second || (first - second).abs() <= tolerance)
}

/// Applies an operation that keeps the number type. An integer cannot overflow here, because
/// `NA` takes the one value, `i32::MIN`, whose negation does not fit.
unsafe fn unary(call: &Call<'_>, integer: fn(i32) -> i32, double: fn(f64) -> f64) -> R<Sexp> {
    match one_number(call)? {
        Number::Integer(value) => scalar_integer(integer(value)),
        Number::Double(value) => scalar_real(double(value)),
    }
}

unsafe fn num_abs_diff(call: &Call<'_>) -> R<Sexp> {
    match two_numbers(call)? {
        (Number::Integer(first), Number::Integer(second)) => {
            match i32::try_from((i64::from(first) - i64::from(second)).abs()) {
                Ok(value) => scalar_integer(value),
                Err(_) => Err(call
                    .error("the integer result overflows; convert the numbers to doubles first")),
            }
        }
        (first, second) => defined(call, (first.as_double() - second.as_double()).abs()),
    }
}

/// A function of one number whose result is a double; a `NaN` result (`Num.sin(Inf)`) is an
/// error.
unsafe fn real_function(call: &Call<'_>, function: fn(f64) -> f64) -> R<Sexp> {
    defined(call, function(one_number(call)?.as_double()))
}

/// An operation whose integer result is clamped to the integers R can hold, `-2147483647` to
/// `2147483647`, and whose double result is the plain one, with `NaN` (`Inf - Inf`) an error.
unsafe fn saturated(
    call: &Call<'_>,
    integer: fn(i64, i64) -> i64,
    double: fn(f64, f64) -> f64,
) -> R<Sexp> {
    match two_numbers(call)? {
        (Number::Integer(first), Number::Integer(second)) => {
            let value = integer(i64::from(first), i64::from(second));
            let limit = i64::from(i32::MAX);
            scalar_integer(value.clamp(-limit, limit) as i32)
        }
        (first, second) => defined(call, double(first.as_double(), second.as_double())),
    }
}

/// An operation that fails loudly where its checked variant returns a tag, as Roc's unchecked
/// arithmetic crashes: an integer result that does not fit is an error naming `checked`.
unsafe fn unchecked(
    call: &Call<'_>,
    checked: &str,
    integer: fn(i32, i32) -> Option<i32>,
    double: fn(f64, f64) -> f64,
) -> R<Sexp> {
    match two_numbers(call)? {
        (Number::Integer(first), Number::Integer(second)) => {
            match integer(first, second).filter(|value| *value != NA_INTEGER) {
                Some(value) => scalar_integer(value),
                None => Err(call.error(format!(
                    "the integer result overflows; `{checked}()` returns `:Err(:Overflow)` instead"
                ))),
            }
        }
        (first, second) => defined(call, double(first.as_double(), second.as_double())),
    }
}

/// An unchecked operation's double result, where `NaN` (as from `Inf - Inf`) is an error: no
/// library function returns `NaN`, and a checked twin returns `:Err(:Undefined)` instead.
unsafe fn defined(call: &Call<'_>, value: f64) -> R<Sexp> {
    if value.is_nan() {
        return Err(call.error("the result is undefined (`NaN`)"));
    }
    scalar_real(value)
}

unsafe fn num_pow_int(call: &Call<'_>) -> R<Sexp> {
    let [base, exponent] = arguments(call, ["base", "exponent"])?;
    let base = whole(call, "base", base)? as i32;
    let exponent = whole(call, "exponent", exponent)?;
    let Ok(exponent) = u32::try_from(exponent) else {
        return Err(call.error(format!(
            "`exponent` must be zero or more, not {exponent}; `Num.pow()` takes any exponent"
        )));
    };
    match base
        .checked_pow(exponent)
        .filter(|value| *value != NA_INTEGER)
    {
        Some(value) => scalar_integer(value),
        None => {
            Err(call.error("the integer result overflows; `Num.pow()` returns a double instead"))
        }
    }
}

/// An inverse sine or cosine, whose argument must lie in `[-1, 1]`.
unsafe fn inverse_trigonometric(call: &Call<'_>, function: fn(f64) -> f64) -> R<Sexp> {
    let value = one_number(call)?.as_double();
    if !(-1.0..=1.0).contains(&value) {
        return Err(call.error(format!(
            "`number` must be from -1 to 1, not {}",
            crate::format::format_real_alone(value, 15)
        )));
    }
    scalar_real(function(value))
}

/// The one library function that takes `NaN`, since telling it apart is its job. `NA` is still
/// refused, as everywhere.
unsafe fn num_is_nan(call: &Call<'_>) -> R<Sexp> {
    let [value] = arguments(call, ["number"])?;
    if value.kind() == SexpType::Real && length(value) == 1 && !value.is_object() {
        let number = values::as_real_scalar(value);
        if !is_na_real(number) {
            return scalar_bool(number.is_nan());
        }
    }
    number(call, "number", value)?;
    scalar_bool(false)
}

/// The integer argument named `parameter`, as an `i32`.
unsafe fn integer_argument(call: &Call<'_>, parameter: &str, value: Sexp) -> R<i32> {
    // `whole` admits magnitudes up to `i32::MAX`, so the conversion is exact.
    Ok(whole(call, parameter, value)? as i32)
}

/// A bit pattern as an R integer. The one pattern that does not fit is `i32::MIN`, which R
/// reserves for `NA`.
unsafe fn bits_value(call: &Call<'_>, value: i32) -> R<Sexp> {
    if value == NA_INTEGER {
        return Err(call.error(
            "the result is -2147483648, which an R integer cannot hold because it stands for `NA`",
        ));
    }
    scalar_integer(value)
}

/// A bitwise operation on two R integers' 32 two's-complement bits (`I64` runs in `numbers::library`).
unsafe fn bitwise(call: &Call<'_>, operation: fn(i32, i32) -> i32) -> R<Sexp> {
    let [first, second] = arguments(call, ["first", "second"])?;
    let first = integer_argument(call, "first", first)?;
    let second = integer_argument(call, "second", second)?;
    bits_value(call, operation(first, second))
}

/// Shifts an R integer's 32 bits by `bits` from 0 to 31 (`I64` runs in `numbers::library`).
unsafe fn shift(call: &Call<'_>, operation: fn(i32, u32) -> i32) -> R<Sexp> {
    let [number, bits] = arguments(call, ["number", "bits"])?;
    let number = integer_argument(call, "number", number)?;
    let bits = whole(call, "bits", bits)?;
    match u32::try_from(bits).ok().filter(|bits| *bits < 32) {
        Some(bits) => bits_value(call, operation(number, bits)),
        None => Err(call.error(format!("`bits` must be from 0 to 31, not {bits}"))),
    }
}

/// A count of an R integer's 32 bits; an `I64`'s 64 bits count in `numbers::library`.
unsafe fn bit_count(call: &Call<'_>, count: fn(i32) -> u32) -> R<Sexp> {
    let [number] = arguments(call, ["number"])?;
    scalar_integer(count(integer_argument(call, "number", number)?) as i32)
}

// Bool.

/// A logical argument that is `TRUE` or `FALSE`.
unsafe fn flag(call: &Call<'_>, parameter: &str, value: Sexp) -> R<bool> {
    if value.kind() == SexpType::Logical && length(value) == 1 && !value.is_object() {
        match values::as_logical_scalar(value) {
            NA_LOGICAL => {}
            flag => return Ok(flag != 0),
        }
    }
    Err(wrong(call, parameter, "`TRUE` or `FALSE`", value))
}

unsafe fn two_flags(call: &Call<'_>) -> R<(bool, bool)> {
    let [first, second] = arguments(call, ["first", "second"])?;
    Ok((flag(call, "first", first)?, flag(call, "second", second)?))
}

// In-place updates.

/// Whether the library function `name` may update its first argument in place, which the
/// compiler asks of every `x <- f(x, ...)` it compiles.
pub fn reuses_first_argument(name: &str) -> bool {
    static REUSING: LazyLock<FxHashSet<&'static str>> = LazyLock::new(|| {
        BUILTINS
            .iter()
            .filter(|definition| definition.reuses_first_argument)
            .map(|definition| definition.name)
            .collect()
    });
    REUSING.contains(name)
}

/// Whether the call may update `value` in place: nothing else references it, because it is a
/// temporary or because its only holder is the binding the result is assigned back to. This is
/// reference counting's version of Roc's uniqueness check.
unsafe fn owned(call: &Call<'_>, value: Sexp) -> bool {
    !value.is_altrep()
        && (value.refcount() == 0 || (call.reusable == Some(value) && value.refcount() == 1))
}

/// Whether `list` is a list the call owns. A list with attributes is copied instead, because the
/// copy drops its names (see [`list_elements`]).
unsafe fn owned_list(call: &Call<'_>, list: Sexp) -> bool {
    // An Array of ry values is a list too, but an update must check its items, so it copies.
    list.kind() == SexpType::List && !list.is_array() && list.attrib() == nil() && owned(call, list)
}

/// Whether the call owns a non-empty Array, which it may then update in place. An empty Array
/// is stored as `logical` until its first item decides its type, so it is rebuilt instead.
unsafe fn owned_array(call: &Call<'_>, list: Sexp) -> bool {
    list.is_array() && length(list) > 0 && owned(call, list)
}

/// Whether the call owns a plain list ([`owned_list`]) or a non-empty Array ([`owned_array`]).
unsafe fn owned_collection_list(call: &Call<'_>, list: Sexp) -> bool {
    owned_list(call, list) || owned_array(call, list)
}

/// Whether the call may store `value` into `list` in place: it owns the list, and `value` fits
/// the list's item type when the list is an Array.
unsafe fn owned_for(call: &Call<'_>, list: Sexp, value: Sexp) -> bool {
    owned_list(call, list) || (owned_array(call, list) && arrays::holds_item(list, value))
}

/// `items` appended in place to a list or Array the call owns, within its capacity when it has
/// room and otherwise in a resizable copy with twice the room, so repeated appends cost
/// amortized constant time. `None` when the call does not own `list`, or when an item does not
/// fit an Array's item type: the caller then builds a new list, which reports that item.
unsafe fn append_owned(call: &Call<'_>, list: Sexp, items: &[Sexp]) -> R<Option<Sexp>> {
    let array = list.is_array();
    let heap = crate::heap();
    if array && length(list) == 0 {
        // An empty Array is stored as `logical` until its first items decide its storage, so
        // they go into a new Array that keeps the room `List.with_capacity` set aside.
        if !heap.is_resizable(list) || list.capacity() as usize <= items.len() {
            return Ok(None);
        }
        let Ok(first) = arrays::from_items(items)? else {
            return Ok(None);
        };
        return Ok(Some(arrays::finish(with_capacity(
            first,
            list.capacity() as usize,
        )?)));
    }
    let owned = if array {
        owned_array(call, list) && items.iter().all(|&item| arrays::holds_item(list, item))
    } else {
        owned_list(call, list)
    };
    if !owned {
        return Ok(None);
    }
    let count = length(list);
    let list = grown_to(list, count + items.len())?;
    for (offset, &item) in items.iter().enumerate() {
        if array {
            arrays::store_item(list, item, count + offset);
        } else {
            heap.set_element(list, count + offset, item);
        }
    }
    Ok(Some(list))
}

/// `list`, a list or Array the call owns, resized to `needed` items, within its capacity when it
/// has room and otherwise as a resizable copy with twice the room, so repeated appends cost
/// amortized constant time. The new items hold `nil` or zero until the caller stores them.
unsafe fn grown_to(list: Sexp, needed: usize) -> R<Sexp> {
    let heap = crate::heap();
    let count = length(list);
    let list = if heap.is_resizable(list) && needed <= list.capacity() as usize {
        list
    } else {
        let grown = with_capacity(list, needed.max(count * 2).max(4))?;
        // A copy drops the Array bit, which the grown list must carry again.
        if list.is_array() {
            arrays::finish(grown)
        } else {
            grown
        }
    };
    heap.resize_vector(list, needed as isize)?;
    Ok(list)
}

/// Replaces item `at` of a list or Array that [`owned_for`] accepted with `value`, recording the
/// old item for a move in progress. An Array's old item is read out as a fresh value only while
/// a move needs it.
unsafe fn replace_owned(list: Sexp, at: usize, value: Sexp) -> R<()> {
    if list.is_array() {
        if crate::moves::tracking() {
            crate::moves::replacing(list, at, arrays::item(list, at)?);
        }
        arrays::store_item(list, value, at);
    } else {
        crate::moves::replacing(list, at, list.element(at));
        crate::heap().set_element(list, at, value);
    }
    Ok(())
}

/// A fresh resizable vector of `kind` with room for `capacity` elements and length `count`.
pub(crate) unsafe fn resizable(kind: SexpType, count: usize, capacity: usize) -> R<Sexp> {
    let heap = crate::heap();
    let vector = heap.alloc_resizable_vector(kind, capacity.max(count) as isize)?;
    heap.root(vector);
    heap.resize_vector(vector, count as isize)?;
    Ok(vector)
}

/// A resizable copy of the atomic vector, `I64` vector or list `vector` with room for `capacity` elements.
unsafe fn with_capacity(vector: Sexp, capacity: usize) -> R<Sexp> {
    let count = length(vector);
    let grown = resizable(vector.kind(), count, capacity)?;
    match vector.kind() {
        SexpType::Real => grown
            .slice_mut::<f64>()
            .copy_from_slice(values::reals(vector)),
        SexpType::Integer | SexpType::Logical => grown
            .slice_mut::<i32>()
            .copy_from_slice(values::ints(vector)),
        SexpType::I64 => grown
            .slice_mut::<i64>()
            .copy_from_slice(vector.slice::<i64>()),
        _ => {
            for index in 0..count {
                crate::heap().set_element(grown, index, vector.element(index));
            }
        }
    }
    Ok(grown)
}

/// Whether the call owns the dictionary or set `object` and every vector inside it, which only
/// the collection holds, so [`insert_in_place`] may grow them. An empty collection has no key
/// vector yet and is rebuilt instead.
unsafe fn owned_collection(call: &Call<'_>, object: Sexp) -> bool {
    if !owned(call, object) {
        return false;
    }
    let heap = crate::heap();
    let kind = records::native_kind(object);
    let index = index_slot(kind);
    (0..object.record_slot_count()).all(|slot| match object.record_slot(slot) {
        Slot::Handle(part) => {
            part != nil() && part.refcount() <= 1 && (slot == index || heap.is_resizable(part))
        }
        _ => false,
    })
}

/// Whether the key vector of a collection holds keys of `kind` without changing its type: an
/// integer joins double keys as a double, but a double turns integer keys into doubles, which
/// [`Collection::insert`] does by rebuilding.
unsafe fn keys_hold(object: Sexp, kind: KeyKind) -> bool {
    let keys = object.record_handle(0);
    match (keys.and_then(|keys| key_kind_of(keys)), kind) {
        (Some(KeyKind::Double), KeyKind::Integer) => true,
        (Some(stored), kind) => stored == kind,
        (None, _) => false,
    }
}

/// Inserts `key` (with `value` for a dictionary) into a collection the call owns, which
/// [`owned_collection`] and [`keys_hold`] confirmed. The key and value vectors double their
/// capacity when full, and the index is rebuilt at half load, as [`Collection`] does.
unsafe fn insert_in_place(object: Sexp, key: Key, value: Sexp) -> R<()> {
    let heap = crate::heap();
    let kind = records::native_kind(object);
    let is_dict = kind == NativeKind::Dict;
    let index_at = index_slot(kind);
    let (Some(mut keys), Some(index)) = (object.record_handle(0), object.record_handle(index_at))
    else {
        return Err(error("a dictionary or set lost its key vector"));
    };
    let slot = match probe(values::ints(index), key, |position| key_at(keys, position)) {
        Ok(position) => {
            if is_dict && let Some(stored) = object.record_handle(1) {
                crate::moves::replacing(object, position, stored.element(position));
                heap.set_element(stored, position, value);
            }
            return Ok(());
        }
        Err(slot) => slot,
    };
    let count = length(keys);
    if count == keys.capacity() as usize {
        let capacity = (count * 2).max(8);
        keys = with_capacity(keys, capacity)?;
        heap.set_record_slot(object, 0, keys);
        if let Some(stored) = object.record_handle(1).filter(|_| is_dict) {
            let grown = with_capacity(stored, capacity)?;
            heap.set_record_slot(object, 1, grown);
        }
    }
    heap.resize_vector(keys, count as isize + 1)?;
    match (keys.kind(), key) {
        (SexpType::Logical, Key::Logical(flag)) => keys.slice_mut::<i32>()[count] = i32::from(flag),
        (SexpType::Integer, Key::Number(number)) => keys.slice_mut::<i32>()[count] = number as i32,
        (SexpType::Real, Key::Number(number)) => keys.slice_mut::<f64>()[count] = number,
        (SexpType::String, Key::Text(text)) | (SexpType::List, Key::Native(text)) => {
            heap.set_element(keys, count, text)
        }
        _ => return Err(error("a key does not fit its collection's key vector")),
    }
    if let Some(stored) = object.record_handle(1).filter(|_| is_dict) {
        heap.resize_vector(stored, count as isize + 1)?;
        heap.set_element(stored, count, value);
    }
    let entries = count + 1;
    if entries * 2 > length(index) {
        let rebuilt = build_index(entries, entries, |position| key_at(keys, position))?;
        heap.set_record_slot(object, index_at, values::integer_vector(&rebuilt)?);
    } else {
        index.slice_mut::<i32>()[slot] = entries as i32;
    }
    Ok(())
}

/// The open-addressing index over `count` keys, with room for `room` keys: a power of two at
/// least twice that, so it is never more than half full, whose entries are a key's position plus
/// one.
unsafe fn build_index(
    count: usize,
    room: usize,
    key_at_position: impl Fn(usize) -> Key,
) -> R<Vec<i32>> {
    let size = room
        .max(count)
        .checked_mul(2)
        .and_then(usize::checked_next_power_of_two)
        .filter(|&size| size <= i32::MAX as usize)
        .ok_or_else(|| {
            error(format!(
                "cannot index a collection with room for {room} keys"
            ))
        })?
        .max(SMALLEST_INDEX);
    let mut index = Vec::new();
    index
        .try_reserve_exact(size)
        .map_err(|_| error(format!("cannot allocate an index for {room} keys")))?;
    index.resize(size, 0);
    for position in 0..count {
        if let Err(slot) = probe(&index, key_at_position(position), &key_at_position) {
            index[slot] = position as i32 + 1;
        }
    }
    Ok(index)
}

/// The smallest open-addressing index, which every collection has even when empty.
const SMALLEST_INDEX: usize = 8;

/// The room of an empty collection. It has no key vector until its first key fixes the key
/// type, so its index, which is rebuilt at half load, is what says how many keys fit.
fn empty_room(keys: Sexp, index: &[i32]) -> usize {
    if keys == nil() { index.len() / 2 } else { 0 }
}

/// A dictionary or set with room for `spare` more keys without growing: `object` itself when the
/// call owns it, and otherwise a copy.
unsafe fn reserve_collection(call: &Call<'_>, object: Sexp, spare: usize) -> R<Sexp> {
    let count = entry_count(object);
    if count == 0 {
        let keys = records::slot_value(object, 0)?;
        let kind = records::native_kind(object);
        let index = records::slot_value(object, index_slot(kind))?;
        if empty_room(keys, values::ints(index)) >= spare {
            return Ok(object);
        }
        return Collection::with_room(kind, spare)?.write();
    }
    let object = if owned_collection(call, object) {
        object
    } else {
        Collection::read(object)?.write()?
    };
    let heap = crate::heap();
    heap.root(object);
    let kind = records::native_kind(object);
    let room = count.saturating_add(spare);
    if room > i32::MAX as usize / 2 {
        // Positions in the index are `i32`, and the index holds twice the room.
        return Err(error(format!("cannot reserve room for {room} keys")));
    }
    let parts = if kind == NativeKind::Dict { 2 } else { 1 };
    for slot in 0..parts {
        if let Some(part) = object.record_handle(slot)
            && (part.capacity() as usize) < room
        {
            let grown = with_capacity(part, room)?;
            heap.set_record_slot(object, slot, grown);
        }
    }
    let index_at = index_slot(kind);
    let wanted = (room * 2).next_power_of_two().max(8);
    if let (Some(keys), Some(index)) = (object.record_handle(0), object.record_handle(index_at))
        && length(index) < wanted
    {
        let rebuilt = build_index(count, room, |position| key_at(keys, position))?;
        heap.set_record_slot(object, index_at, values::integer_vector(&rebuilt)?);
    }
    Ok(object)
}

// Dict and Set storage.

/// A key or set element: a logical, a number (an integer and the equal double are one key, as
/// `1L == 1` in R), a string, or a native number object, which only equals a number of its own
/// type.
#[derive(Clone, Copy)]
enum Key {
    Logical(bool),
    Number(f64),
    Text(Sexp),
    Native(Sexp),
}

/// The type of a collection's keys. Integer keys become double keys once a double joins them, as
/// `c(1L, 1)` does. Native number keys live in a list of the number objects.
#[derive(Clone, Copy, PartialEq, Eq)]
enum KeyKind {
    Logical,
    Integer,
    Double,
    Text,
    Native,
}

impl KeyKind {
    fn name(self) -> &'static str {
        match self {
            KeyKind::Logical => "logical",
            KeyKind::Integer => "integer",
            KeyKind::Double => "double",
            KeyKind::Text => "character",
            KeyKind::Native => "I64",
        }
    }
}

/// The value an `I64` key hashes and compares by, which [`key_in`] has checked exists.
unsafe fn native_key_bits(key: Sexp) -> Option<i64> {
    numbers::read(key)
}

/// The key type of a collection whose keys are `stored` once it also holds a key of type `kind`,
/// or the error for a key of another type, which inserting and looking up both raise: the
/// checker rejects such a key, so only code it could not type reaches this.
fn joined_key_kind(
    call: &Call<'_>,
    collection: NativeKind,
    stored: Option<KeyKind>,
    kind: KeyKind,
) -> R<KeyKind> {
    match stored {
        None => Ok(kind),
        Some(current) if current == kind => Ok(current),
        Some(KeyKind::Integer | KeyKind::Double)
            if matches!(kind, KeyKind::Integer | KeyKind::Double) =>
        {
            Ok(KeyKind::Double)
        }
        Some(current) => {
            let what = if collection == NativeKind::Dict {
                "dict's keys"
            } else {
                "set's elements"
            };
            Err(call.error(format!(
                "the {what} are {}, and this one is {}; a collection holds one type",
                current.name(),
                kind.name()
            )))
        }
    }
}

unsafe fn key_equal(left: Key, right: Key) -> bool {
    match (left, right) {
        (Key::Logical(left), Key::Logical(right)) => left == right,
        (Key::Number(left), Key::Number(right)) => left == right,
        (Key::Text(left), Key::Text(right)) => left == right || left.bytes() == right.bytes(),
        (Key::Native(left), Key::Native(right)) => {
            left == right || native_key_bits(left) == native_key_bits(right)
        }
        _ => false,
    }
}

unsafe fn key_hash(key: Key) -> u64 {
    let mut hasher = FxHasher::default();
    match key {
        Key::Logical(flag) => (0u8, flag).hash(&mut hasher),
        // `-0` and `0` are one key, so they must hash alike.
        Key::Number(number) => (1u8, (number + 0.0).to_bits()).hash(&mut hasher),
        Key::Text(text) => (2u8, text.bytes()).hash(&mut hasher),
        Key::Native(number) => (3u8, native_key_bits(number)).hash(&mut hasher),
    }
    // FxHash's final multiply carries entropy only toward the high bits, and the index masks
    // the low ones: whole numbers as doubles differ only in their high bits, so without this
    // mix every integer key would share one probe chain. This is the finalizer of MurmurHash3.
    let mut hash = hasher.finish();
    hash ^= hash >> 33;
    hash = hash.wrapping_mul(0xff51_afd7_ed55_8ccd);
    hash ^= hash >> 33;
    hash = hash.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    hash ^ (hash >> 33)
}

/// The key a length-one value names, refusing `NA`, `NaN` and the atomic types that are not keys.
unsafe fn key_of(call: &Call<'_>, parameter: &str, value: Sexp) -> R<(Key, KeyKind)> {
    let needed = "a single logical, number or string";
    if length(value) != 1 || value.is_object() {
        return Err(wrong(call, parameter, needed, value));
    }
    let materialized = values::materialize(value)?;
    key_in(materialized).ok_or_else(|| wrong(call, parameter, needed, value))
}

/// The key a length-one, materialized, attribute-free value names, if it is one.
unsafe fn key_in(value: Sexp) -> Option<(Key, KeyKind)> {
    match value.kind() {
        SexpType::Logical => match values::ints(value)[0] {
            NA_LOGICAL => None,
            flag => Some((Key::Logical(flag != 0), KeyKind::Logical)),
        },
        SexpType::Integer => integer_key(values::ints(value)[0]),
        SexpType::Real => double_key(values::reals(value)[0]),
        SexpType::String => {
            let text = value.element(0);
            (text != values::na_string()).then_some((Key::Text(text), KeyKind::Text))
        }
        SexpType::I64 => {
            native_key_bits(value)?;
            Some((Key::Native(value), KeyKind::Native))
        }
        _ => None,
    }
}

fn integer_key(number: i32) -> Option<(Key, KeyKind)> {
    (number != NA_INTEGER).then_some((Key::Number(f64::from(number)), KeyKind::Integer))
}

fn double_key(number: f64) -> Option<(Key, KeyKind)> {
    (!number.is_nan()).then_some((Key::Number(number), KeyKind::Double))
}

/// The key at `index` of a collection's key vector.
unsafe fn key_at(keys: Sexp, index: usize) -> Key {
    match keys.kind() {
        SexpType::Logical => Key::Logical(values::ints(keys)[index] != 0),
        SexpType::Integer => Key::Number(f64::from(values::ints(keys)[index])),
        SexpType::Real => Key::Number(values::reals(keys)[index]),
        SexpType::List => Key::Native(keys.element(index)),
        _ => Key::Text(keys.element(index)),
    }
}

unsafe fn key_kind_of(keys: Sexp) -> Option<KeyKind> {
    match keys.kind() {
        SexpType::Logical => Some(KeyKind::Logical),
        SexpType::Integer => Some(KeyKind::Integer),
        SexpType::Real => Some(KeyKind::Double),
        SexpType::String => Some(KeyKind::Text),
        SexpType::List if length(keys) > 0 => {
            numbers::is_number(keys.element(0)).then_some(KeyKind::Native)
        }
        _ => None,
    }
}

/// The key as an R value of the collection's key type.
unsafe fn key_value(key: Key, kind: KeyKind) -> R<Sexp> {
    match (key, kind) {
        (Key::Logical(flag), _) => scalar_bool(flag),
        (Key::Number(number), KeyKind::Integer) => scalar_integer(number as i32),
        (Key::Number(number), _) => scalar_real(number),
        (Key::Text(text), _) => values::scalar_string_charsxp(text),
        // A number object is immutable, so the collection's own one is shared.
        (Key::Native(number), _) => Ok(number),
    }
}

/// The slot index of the hash index in a collection's layout.
fn index_slot(kind: NativeKind) -> usize {
    if kind == NativeKind::Dict { 2 } else { 1 }
}

/// A collection being built: its keys in insertion order, a dictionary's values beside them, and
/// the open-addressing index, whose entries are a key's position plus one (zero is empty).
struct Collection {
    kind: NativeKind,
    key_kind: Option<KeyKind>,
    keys: Vec<Key>,
    values: Vec<Sexp>,
    index: Vec<i32>,
    /// How many keys the written storage holds before it grows, when that is more than it has.
    room: usize,
}

impl Collection {
    fn new(kind: NativeKind) -> Collection {
        Collection {
            kind,
            key_kind: None,
            keys: Vec::new(),
            values: Vec::new(),
            index: vec![0; SMALLEST_INDEX],
            room: 0,
        }
    }

    /// An empty collection with room for `room` keys.
    unsafe fn with_room(kind: NativeKind, room: usize) -> R<Collection> {
        Ok(Collection {
            index: build_index(0, room, |_| Key::Logical(false))?,
            room,
            ..Collection::new(kind)
        })
    }

    unsafe fn read(object: Sexp) -> R<Collection> {
        let kind = records::native_kind(object);
        let keys = records::slot_value(object, 0)?;
        let count = length(keys);
        let mut collection = Collection {
            kind,
            key_kind: key_kind_of(keys),
            keys: (0..count).map(|index| key_at(keys, index)).collect(),
            values: Vec::new(),
            index: values::ints(records::slot_value(object, index_slot(kind))?).to_vec(),
            room: 0,
        };
        collection.room = empty_room(keys, &collection.index);
        if kind == NativeKind::Dict {
            let stored = records::slot_value(object, 1)?;
            collection.values = (0..count).map(|index| stored.element(index)).collect();
        }
        Ok(collection)
    }

    unsafe fn find(&self, key: Key) -> Option<usize> {
        probe(&self.index, key, |position| self.keys[position]).ok()
    }

    /// Adds `key` (with `value` for a dictionary), replacing the value of an existing key.
    unsafe fn insert(&mut self, call: &Call<'_>, key: Key, kind: KeyKind, value: Sexp) -> R<()> {
        self.key_kind = Some(joined_key_kind(call, self.kind, self.key_kind, kind)?);
        match probe(&self.index, key, |position| self.keys[position]) {
            Ok(position) => {
                if self.kind == NativeKind::Dict {
                    self.values[position] = value;
                }
            }
            Err(slot) => {
                self.keys.push(key);
                if self.kind == NativeKind::Dict {
                    self.values.push(value);
                }
                self.index[slot] = self.keys.len() as i32;
                if self.keys.len() * 2 > self.index.len() {
                    self.rebuild_index()?;
                }
            }
        }
        Ok(())
    }

    /// Keeps the entries for which `keep(position)` holds.
    unsafe fn retain(&mut self, mut keep: impl FnMut(usize) -> R<bool>) -> R<()> {
        let mut keys = Vec::with_capacity(self.keys.len());
        let mut values = Vec::with_capacity(self.values.len());
        for position in 0..self.keys.len() {
            if keep(position)? {
                keys.push(self.keys[position]);
                if self.kind == NativeKind::Dict {
                    values.push(self.values[position]);
                }
            }
        }
        // An emptied collection forgets its key type, so it is the same value as `Dict.empty()`
        // and accepts keys of any type again.
        if keys.is_empty() {
            self.key_kind = None;
        }
        self.keys = keys;
        self.values = values;
        self.rebuild_index()
    }

    unsafe fn rebuild_index(&mut self) -> R<()> {
        self.index = build_index(self.keys.len(), self.keys.len(), |position| {
            self.keys[position]
        })?;
        self.room = 0;
        Ok(())
    }

    unsafe fn write(&self) -> R<Sexp> {
        let count = self.keys.len();
        let capacity = count.max(self.room);
        let keys = match self.key_kind {
            None => nil(),
            Some(KeyKind::Logical) => {
                let vector = resizable(SexpType::Logical, count, capacity)?;
                for (slot, key) in vector.slice_mut::<i32>().iter_mut().zip(&self.keys) {
                    *slot = i32::from(matches!(key, Key::Logical(true)));
                }
                vector
            }
            Some(KeyKind::Integer) => {
                let vector = resizable(SexpType::Integer, count, capacity)?;
                for (slot, key) in vector.slice_mut::<i32>().iter_mut().zip(&self.keys) {
                    if let Key::Number(number) = key {
                        *slot = *number as i32;
                    }
                }
                vector
            }
            Some(KeyKind::Double) => {
                let vector = resizable(SexpType::Real, count, capacity)?;
                for (slot, key) in vector.slice_mut::<f64>().iter_mut().zip(&self.keys) {
                    if let Key::Number(number) = key {
                        *slot = *number;
                    }
                }
                vector
            }
            Some(kind @ (KeyKind::Text | KeyKind::Native)) => {
                let storage = if kind == KeyKind::Text {
                    SexpType::String
                } else {
                    SexpType::List
                };
                let vector = resizable(storage, count, capacity)?;
                for (position, key) in self.keys.iter().enumerate() {
                    if let Key::Text(element) | Key::Native(element) = key {
                        crate::heap().set_element(vector, position, *element);
                    }
                }
                vector
            }
        };
        let index = values::integer_vector(&self.index)?;
        let (fields, slots) = if self.kind == NativeKind::Dict {
            let stored = resizable(SexpType::List, count, capacity)?;
            for (position, &value) in self.values.iter().enumerate() {
                crate::heap().set_element(stored, position, value);
            }
            (Fields::Dict, vec![keys, stored, index])
        } else {
            (Fields::Set, vec![keys, index])
        };
        records::alloc(Layout { tag: None, fields }, &slots)
            .map_err(|failure| error(failure.to_string()))
    }

    unsafe fn key_value(&self, position: usize) -> R<Sexp> {
        key_value(
            self.keys[position],
            self.key_kind.unwrap_or(KeyKind::Logical),
        )
    }
}

/// Probes `index` for `key`: `Ok(position)` when a stored key equals it, or `Err(slot)` with the
/// empty slot where it belongs. The index is never full, because it is rebuilt at half load.
unsafe fn probe(
    index: &[i32],
    key: Key,
    key_at_position: impl Fn(usize) -> Key,
) -> Result<usize, usize> {
    let mask = index.len() - 1;
    let mut slot = key_hash(key) as usize & mask;
    loop {
        match index[slot] {
            0 => return Err(slot),
            stored => {
                let position = stored as usize - 1;
                if key_equal(key_at_position(position), key) {
                    return Ok(position);
                }
            }
        }
        slot = (slot + 1) & mask;
    }
}

/// The position of `key`, of type `key_kind`, in a stored collection, looked up through its index
/// without copying it. A key of another type than the collection's is an error.
unsafe fn lookup(call: &Call<'_>, object: Sexp, key: Key, key_kind: KeyKind) -> R<Option<usize>> {
    let kind = records::native_kind(object);
    let keys = records::slot_value(object, 0)?;
    if keys == nil() {
        return Ok(None);
    }
    joined_key_kind(call, kind, key_kind_of(keys), key_kind)?;
    let index = records::slot_value(object, index_slot(kind))?;
    Ok(probe(values::ints(index), key, |position| key_at(keys, position)).ok())
}

unsafe fn collection(call: &Call<'_>, parameter: &str, value: Sexp, kind: NativeKind) -> R<Sexp> {
    if value.kind() == SexpType::Record && records::native_kind(value) == kind {
        return Ok(value);
    }
    let needed = if kind == NativeKind::Dict {
        "a dict"
    } else {
        "a set"
    };
    Err(wrong(call, parameter, needed, value))
}

/// A new dictionary or set holding the first `entries` entries of `object`, with the values at
/// the `replaced` positions put back, newest first, as they were before in-place updates.
pub(crate) unsafe fn collection_prefix(
    object: Sexp,
    entries: usize,
    replaced: &[(usize, Sexp)],
) -> R<Sexp> {
    let mut collection = Collection::read(object)?;
    collection.keys.truncate(entries);
    if collection.kind == NativeKind::Dict {
        collection.values.truncate(entries);
        for &(position, old) in replaced.iter().rev() {
            if let Some(slot) = collection.values.get_mut(position) {
                *slot = old;
            }
        }
    }
    if collection.keys.is_empty() {
        collection.key_kind = None;
    }
    collection.rebuild_index()?;
    collection.write()
}

// Compiled code. The optimizing tier calls the hot collection builtins through these, without
// an argument list or a handle scope. `None` means the call would raise an error, and compiled
// code then hands the call back to tier 0, which raises it.

/// A key as compiled code holds it: an unboxed integer or double, or a boxed value.
#[derive(Clone, Copy)]
pub enum CompiledKey {
    Integer(i32),
    Double(f64),
    Value(Sexp),
}

/// The entry count of `value` when it is a collection of `kind`.
pub unsafe fn compiled_count(value: Sexp, kind: NativeKind) -> Option<usize> {
    (value.kind() == SexpType::Record && records::native_kind(value) == kind)
        .then(|| entry_count(value))
}

/// The position of `key` in `collection`, a collection of `kind`, with `Some(None)` when it is
/// absent.
pub unsafe fn compiled_position(
    collection: Sexp,
    kind: NativeKind,
    key: CompiledKey,
) -> Option<Option<usize>> {
    if collection.kind() != SexpType::Record || records::native_kind(collection) != kind {
        return None;
    }
    let (key, key_kind) = match key {
        CompiledKey::Integer(number) => integer_key(number)?,
        CompiledKey::Double(number) => double_key(number)?,
        CompiledKey::Value(value) => {
            if length(value) != 1 || value.is_object() || value.is_altrep() {
                return None;
            }
            key_in(value)?
        }
    };
    // A single key is stored unboxed in the slot; the general path reads it.
    let Slot::Handle(keys) = collection.record_slot(0) else {
        return None;
    };
    match (key_kind_of(keys)?, key_kind) {
        (stored, given) if stored == given => {}
        (KeyKind::Integer | KeyKind::Double, KeyKind::Integer | KeyKind::Double) => {}
        _ => return None,
    }
    let Slot::Handle(index) = collection.record_slot(index_slot(kind)) else {
        return None;
    };
    Some(probe(values::ints(index), key, |position| key_at(keys, position)).ok())
}

/// What `Dict.get()` returns for the entry at `position` of `dict`, or for a missing key.
pub unsafe fn compiled_get_result(dict: Sexp, position: Option<usize>) -> R<Sexp> {
    match position {
        Some(position) => ok(records::slot_value(dict, 1)?.element(position)),
        None => err("KeyNotFound"),
    }
}

/// The number of entries of a dictionary or set, `length()`'s answer for one.
pub(crate) unsafe fn entry_count(object: Sexp) -> usize {
    match object.record_slot(0) {
        Slot::Handle(keys) => length(keys),
        _ => 1,
    }
}

/// A dictionary's `(key, value)` pairs or a set's elements, in insertion order, as `deparse`,
/// `print` and `as.list()` show them.
pub(crate) unsafe fn entries(object: Sexp) -> R<Vec<(Sexp, Option<Sexp>)>> {
    let collection = Collection::read(object)?;
    let mut entries = Vec::with_capacity(collection.keys.len());
    for position in 0..collection.keys.len() {
        let value = collection.values.get(position).copied();
        entries.push((collection.key_value(position)?, value));
    }
    Ok(entries)
}

/// Whether two dictionaries (or two sets) hold the same entries, in whatever order: the
/// collections are value types, and insertion order is not part of their value.
pub(crate) unsafe fn collections_identical(
    left: Sexp,
    right: Sexp,
    flags: &IdenticalFlags,
) -> bool {
    let (Ok(left), Ok(right)) = (Collection::read(left), Collection::read(right)) else {
        return false;
    };
    left.kind == right.kind
        && left.key_kind == right.key_kind
        && left.keys.len() == right.keys.len()
        && left
            .keys
            .iter()
            .enumerate()
            .all(|(position, &key)| match right.find(key) {
                Some(other) => {
                    left.kind == NativeKind::Set
                        || identical(left.values[position], right.values[other], flags)
                }
                None => false,
            })
}

/// For `all.equal()`: when two dictionaries (or two sets) hold the same keys, each key's label
/// with the two values stored under it (none for a set), so the caller can compare the values
/// with tolerance; `None` when the keys differ.
pub(crate) unsafe fn paired_entries(
    left: Sexp,
    right: Sexp,
) -> R<Option<Vec<(String, Sexp, Sexp)>>> {
    let (left, right) = (Collection::read(left)?, Collection::read(right)?);
    if left.kind != right.kind
        || left.key_kind != right.key_kind
        || left.keys.len() != right.keys.len()
    {
        return Ok(None);
    }
    let mut pairs = Vec::new();
    for (position, &key) in left.keys.iter().enumerate() {
        let Some(other) = right.find(key) else {
            return Ok(None);
        };
        if left.kind == NativeKind::Dict {
            let label = match key {
                Key::Logical(flag) => {
                    if flag {
                        "TRUE".to_owned()
                    } else {
                        "FALSE".to_owned()
                    }
                }
                Key::Number(number) if left.key_kind == Some(KeyKind::Integer) => {
                    format!("{}L", number as i32)
                }
                Key::Number(number) => number.to_string(),
                Key::Text(text) => format!("{:?}", char_str(text)),
                Key::Native(number) => match numbers::read(number) {
                    Some(number) => numbers::literal(number),
                    None => String::new(),
                },
            };
            pairs.push((label, left.values[position], right.values[other]));
        }
    }
    Ok(Some(pairs))
}

/// `as.list()`: a dictionary becomes a list of `(key, value)` tuples, and a set a list of its
/// elements.
pub(crate) unsafe fn as_list(object: Sexp) -> R<Sexp> {
    let mut items = Vec::new();
    for (key, value) in entries(object)? {
        items.push(match value {
            Some(value) => records::make(None, &[(None, key), (None, value)]).map_err(error)?,
            None => key,
        });
    }
    new_list(&items)
}

// Dict and Set.

const DICT: bool = true;
const SET: bool = false;

const fn collection_kind<const IS_DICT: bool>() -> NativeKind {
    if IS_DICT {
        NativeKind::Dict
    } else {
        NativeKind::Set
    }
}

const fn collection_param<const IS_DICT: bool>() -> &'static str {
    if IS_DICT { "dict" } else { "set" }
}

const fn key_param<const IS_DICT: bool>() -> &'static str {
    if IS_DICT { "key" } else { "element" }
}

unsafe fn one_collection<const IS_DICT: bool>(call: &Call<'_>) -> R<Sexp> {
    let parameter = collection_param::<IS_DICT>();
    let [object] = arguments(call, [parameter])?;
    collection(call, parameter, object, collection_kind::<IS_DICT>())
}

unsafe fn collection_and_key<const IS_DICT: bool>(call: &Call<'_>) -> R<(Sexp, Key, KeyKind)> {
    let (parameter, key_name) = (collection_param::<IS_DICT>(), key_param::<IS_DICT>());
    let [object, key] = arguments(call, [parameter, key_name])?;
    let object = collection(call, parameter, object, collection_kind::<IS_DICT>())?;
    let (key, kind) = key_of(call, key_name, key)?;
    Ok((object, key, kind))
}

unsafe fn collection_empty<const IS_DICT: bool>(call: &Call<'_>) -> R<Sexp> {
    arguments(call, [])?;
    Collection::new(collection_kind::<IS_DICT>()).write()
}

unsafe fn collection_with_capacity<const IS_DICT: bool>(call: &Call<'_>) -> R<Sexp> {
    let [capacity] = arguments(call, ["capacity"])?;
    let capacity = count(call, "capacity", capacity)?;
    Collection::with_room(collection_kind::<IS_DICT>(), capacity)?.write()
}

unsafe fn collection_single<const IS_DICT: bool>(call: &Call<'_>) -> R<Sexp> {
    let (key_argument, value) = if IS_DICT {
        let [key, value] = arguments(call, ["key", "value"])?;
        (key, value)
    } else {
        let [element] = arguments(call, ["element"])?;
        (element, nil())
    };
    let (key, kind) = key_of(call, key_param::<IS_DICT>(), key_argument)?;
    let mut collection = Collection::new(collection_kind::<IS_DICT>());
    collection.insert(call, key, kind, value)?;
    collection.write()
}

/// The `(key, value)` pair a `Dict.from_list` element must be.
unsafe fn pair(call: &Call<'_>, item: Sexp) -> R<(Sexp, Sexp)> {
    if item.kind() == SexpType::Record {
        let layout = records::layout(item);
        if layout.tag.is_none() && layout.fields == Fields::Positional(2) {
            return Ok((records::slot_value(item, 0)?, records::slot_value(item, 1)?));
        }
    }
    Err(wrong(
        call,
        "pairs",
        "a list of `(key, value)` tuples",
        item,
    ))
}

unsafe fn collection_from_list<const IS_DICT: bool>(call: &Call<'_>) -> R<Sexp> {
    let parameter = if IS_DICT { "pairs" } else { "list" };
    let [items] = arguments(call, [parameter])?;
    let mut collection = Collection::new(collection_kind::<IS_DICT>());
    for item in list_elements(call, parameter, items)? {
        let (key_argument, value) = if IS_DICT {
            pair(call, item)?
        } else {
            (item, nil())
        };
        let (key, kind) = key_of(call, parameter, key_argument)?;
        collection.insert(call, key, kind, value)?;
    }
    collection.write()
}

unsafe fn collection_to_list<const IS_DICT: bool>(call: &Call<'_>) -> R<Sexp> {
    as_list(one_collection::<IS_DICT>(call)?)
}

unsafe fn collection_len<const IS_DICT: bool>(call: &Call<'_>) -> R<Sexp> {
    whole_number(entry_count(one_collection::<IS_DICT>(call)?))
}

unsafe fn collection_is_empty<const IS_DICT: bool>(call: &Call<'_>) -> R<Sexp> {
    scalar_bool(entry_count(one_collection::<IS_DICT>(call)?) == 0)
}

unsafe fn dict_get(call: &Call<'_>) -> R<Sexp> {
    let (object, key, kind) = collection_and_key::<DICT>(call)?;
    match lookup(call, object, key, kind)? {
        Some(position) => ok(records::slot_value(object, 1)?.element(position)),
        None => err("KeyNotFound"),
    }
}

unsafe fn collection_contains<const IS_DICT: bool>(call: &Call<'_>) -> R<Sexp> {
    let (object, key, kind) = collection_and_key::<IS_DICT>(call)?;
    scalar_bool(lookup(call, object, key, kind)?.is_some())
}

unsafe fn collection_insert<const IS_DICT: bool>(call: &Call<'_>) -> R<Sexp> {
    let (object, key_argument, value) = if IS_DICT {
        let [object, key, value] = arguments(call, ["dict", "key", "value"])?;
        (object, key, value)
    } else {
        let [object, element] = arguments(call, ["set", "element"])?;
        (object, element, nil())
    };
    let object = collection(
        call,
        collection_param::<IS_DICT>(),
        object,
        collection_kind::<IS_DICT>(),
    )?;
    let (key, kind) = key_of(call, key_param::<IS_DICT>(), key_argument)?;
    if owned_collection(call, object) && keys_hold(object, kind) {
        insert_in_place(object, key, value)?;
        return Ok(object);
    }
    let mut collection = Collection::read(object)?;
    collection.insert(call, key, kind, value)?;
    collection.write()
}

unsafe fn collection_remove<const IS_DICT: bool>(call: &Call<'_>) -> R<Sexp> {
    let (object, key, kind) = collection_and_key::<IS_DICT>(call)?;
    let Some(removed) = lookup(call, object, key, kind)? else {
        return Ok(object);
    };
    let mut collection = Collection::read(object)?;
    collection.retain(|position| Ok(position != removed))?;
    collection.write()
}

unsafe fn dict_update(call: &Call<'_>) -> R<Sexp> {
    let [object, key_argument, f] = arguments(call, ["dict", "key", "f"])?;
    let object = collection(call, "dict", object, NativeKind::Dict)?;
    let (key, kind) = key_of(call, "key", key_argument)?;
    if owned_collection(call, object) && keys_hold(object, kind) {
        let f = function(call, "f", f)?;
        let found = lookup(call, object, key, kind)?;
        let current = match found {
            Some(position) => ok(records::slot_value(object, 1)?.element(position))?,
            None => err("Missing")?,
        };
        let next = invoke(call, f, &[current])?;
        let (is_ok, value) = returned_result(call, "f", next)?;
        // Ownership is checked again after the callback, which may have stored the dictionary.
        if is_ok && owned_collection(call, object) {
            insert_in_place(object, key, value)?;
            return Ok(object);
        }
        if !is_ok && found.is_none() {
            return Ok(object);
        }
        let mut collection = Collection::read(object)?;
        match (is_ok, found) {
            (true, _) => collection.insert(call, key, kind, value)?,
            (false, removed) => collection.retain(|position| Ok(Some(position) != removed))?,
        }
        return collection.write();
    }
    let mut collection = Collection::read(object)?;
    joined_key_kind(call, NativeKind::Dict, collection.key_kind, kind)?;
    let f = function(call, "f", f)?;
    let found = collection.find(key);
    let current = match found {
        Some(position) => ok(collection.values[position])?,
        None => err("Missing")?,
    };
    let next = invoke(call, f, &[current])?;
    match returned_result(call, "f", next)? {
        (true, value) => collection.insert(call, key, kind, value)?,
        (false, _) => {
            if let Some(removed) = found {
                collection.retain(|position| Ok(position != removed))?;
            }
        }
    }
    collection.write()
}

unsafe fn dict_keys(call: &Call<'_>) -> R<Sexp> {
    let keys: Vec<Sexp> = entries(one_collection::<DICT>(call)?)?
        .into_iter()
        .map(|(key, _)| key)
        .collect();
    new_list(&keys)
}

unsafe fn dict_values(call: &Call<'_>) -> R<Sexp> {
    let collection = Collection::read(one_collection::<DICT>(call)?)?;
    new_list(&collection.values)
}

unsafe fn collection_walk<const IS_DICT: bool, const UNTIL: bool>(call: &Call<'_>) -> R<Sexp> {
    let parameter = collection_param::<IS_DICT>();
    let [object, state, f] = arguments(call, [parameter, "state", "f"])?;
    let object = collection(call, parameter, object, collection_kind::<IS_DICT>())?;
    let collection = Collection::read(object)?;
    let f = function(call, "f", f)?;
    let mut state = state;
    for position in 0..collection.keys.len() {
        let step = scope(|| {
            let key = collection.key_value(position)?;
            if IS_DICT {
                invoke(call, f, &[state, key, collection.values[position]])
            } else {
                invoke(call, f, &[state, key])
            }
        })?;
        if !UNTIL {
            state = step;
            continue;
        }
        match walk_step(call, step)? {
            Ok(next) => state = next,
            Err(last) => return Ok(last),
        }
    }
    Ok(state)
}

unsafe fn dict_map(call: &Call<'_>) -> R<Sexp> {
    let [object, f] = arguments(call, ["dict", "f"])?;
    let mut collection = Collection::read(collection(call, "dict", object, NativeKind::Dict)?)?;
    let f = function(call, "f", f)?;
    for position in 0..collection.keys.len() {
        let value = collection.values[position];
        collection.values[position] = scope(|| {
            let key = collection.key_value(position)?;
            invoke(call, f, &[key, value])
        })?;
    }
    collection.write()
}

unsafe fn set_map(call: &Call<'_>) -> R<Sexp> {
    let [object, f] = arguments(call, ["set", "f"])?;
    let source = Collection::read(collection(call, "set", object, NativeKind::Set)?)?;
    let f = function(call, "f", f)?;
    let mut mapped = Collection::new(NativeKind::Set);
    for position in 0..source.keys.len() {
        let element = scope(|| {
            let element = source.key_value(position)?;
            invoke(call, f, &[element])
        })?;
        let (key, kind) = key_of(call, "f()", element)?;
        mapped.insert(call, key, kind, nil())?;
    }
    mapped.write()
}

unsafe fn collection_filter<const IS_DICT: bool, const KEEP: bool>(call: &Call<'_>) -> R<Sexp> {
    let parameter = collection_param::<IS_DICT>();
    let [object, predicate] = arguments(call, [parameter, "predicate"])?;
    let object = collection(call, parameter, object, collection_kind::<IS_DICT>())?;
    let mut collection = Collection::read(object)?;
    let predicate = function(call, "predicate", predicate)?;
    let keys: Vec<Sexp> = (0..collection.keys.len())
        .map(|position| collection.key_value(position))
        .collect::<R<_>>()?;
    let stored = collection.values.clone();
    collection.retain(|position| {
        let answer = scope(|| {
            if IS_DICT {
                invoke(call, predicate, &[keys[position], stored[position]])
            } else {
                invoke(call, predicate, &[keys[position]])
            }
        })?;
        Ok(verdict(call, "predicate", answer)? == KEEP)
    })?;
    collection.write()
}

/// Inserts every entry of `second` into `first`, whose values `second`'s replace. An owned
/// `first` whose keys hold `second`'s grows in place.
unsafe fn collection_merge<const IS_DICT: bool>(call: &Call<'_>) -> R<Sexp> {
    let kind = collection_kind::<IS_DICT>();
    let [first_object, second_object] = arguments(call, ["first", "second"])?;
    let first_object = collection(call, "first", first_object, kind)?;
    let second_object = collection(call, "second", second_object, kind)?;
    let second = Collection::read(second_object)?;
    if owned_collection(call, first_object)
        && second
            .key_kind
            .is_none_or(|second_kind| keys_hold(first_object, second_kind))
    {
        for (position, &key) in second.keys.iter().enumerate() {
            let value = second.values.get(position).copied().unwrap_or_else(nil);
            insert_in_place(first_object, key, value)?;
        }
        return Ok(first_object);
    }
    let mut first = Collection::read(first_object)?;
    let second_kind = second.key_kind.unwrap_or(KeyKind::Logical);
    for (position, &key) in second.keys.iter().enumerate() {
        let value = second.values.get(position).copied().unwrap_or_else(nil);
        let key_kind = match (key, second_kind) {
            (Key::Number(_), KeyKind::Integer) => KeyKind::Integer,
            _ => second_kind,
        };
        first.insert(call, key, key_kind, value)?;
    }
    first.write()
}

/// Keeps the entries of `first` whose key `second` has (`SHARED`) or lacks. For dictionaries a
/// shared entry also needs an identical value, as Roc's `keep_shared` does.
unsafe fn collection_intersect<const IS_DICT: bool, const SHARED: bool>(
    call: &Call<'_>,
) -> R<Sexp> {
    let kind = collection_kind::<IS_DICT>();
    let [first, second] = arguments(call, ["first", "second"])?;
    let mut first = Collection::read(collection(call, "first", first, kind)?)?;
    let second = Collection::read(collection(call, "second", second, kind)?)?;
    let flags = IdenticalFlags::default();
    let keys = first.keys.clone();
    let stored = first.values.clone();
    first.retain(|position| {
        let found = second.find(keys[position]).filter(|&other| {
            !SHARED || !IS_DICT || identical(stored[position], second.values[other], &flags)
        });
        Ok(found.is_some() == SHARED)
    })?;
    first.write()
}

/// Unions the collections `f` returns for each entry of `object`, a later entry's value
/// replacing an earlier one's.
unsafe fn collection_join_map<const IS_DICT: bool>(call: &Call<'_>) -> R<Sexp> {
    let (parameter, kind) = (collection_param::<IS_DICT>(), collection_kind::<IS_DICT>());
    let [object, f] = arguments(call, [parameter, "f"])?;
    let source = Collection::read(collection(call, parameter, object, kind)?)?;
    let f = function(call, "f", f)?;
    let mut joined = Collection::new(kind);
    for position in 0..source.keys.len() {
        let inner = scope(|| {
            let key = source.key_value(position)?;
            match source.values.get(position) {
                Some(&value) => invoke(call, f, &[key, value]),
                None => invoke(call, f, &[key]),
            }
        })?;
        let inner = Collection::read(collection(call, "f()", inner, kind)?)?;
        let inner_kind = inner.key_kind.unwrap_or(KeyKind::Logical);
        for (at, &key) in inner.keys.iter().enumerate() {
            let value = inner.values.get(at).copied().unwrap_or_else(nil);
            joined.insert(call, key, inner_kind, value)?;
        }
    }
    joined.write()
}

unsafe fn collection_reserve<const IS_DICT: bool>(call: &Call<'_>) -> R<Sexp> {
    let parameter = collection_param::<IS_DICT>();
    let [object, spare] = arguments(call, [parameter, "spare"])?;
    let object = collection(call, parameter, object, collection_kind::<IS_DICT>())?;
    let spare = count(call, "spare", spare)?;
    reserve_collection(call, object, spare)
}

/// How many entries the collection holds before it must grow its storage.
unsafe fn collection_capacity<const IS_DICT: bool>(call: &Call<'_>) -> R<Sexp> {
    let object = one_collection::<IS_DICT>(call)?;
    let keys = records::slot_value(object, 0)?;
    let capacity = if keys == nil() {
        let index = records::slot_value(object, index_slot(collection_kind::<IS_DICT>()))?;
        empty_room(keys, values::ints(index))
    } else if crate::heap().is_resizable(keys) {
        keys.capacity() as usize
    } else {
        length(keys)
    };
    whole_number(capacity)
}

/// The collection with no room beyond its entries: the collection itself when it has none.
unsafe fn collection_release_excess_capacity<const IS_DICT: bool>(call: &Call<'_>) -> R<Sexp> {
    let object = one_collection::<IS_DICT>(call)?;
    let count = entry_count(object);
    let index = records::slot_value(object, index_slot(collection_kind::<IS_DICT>()))?;
    let excess = object
        .record_handle(0)
        .is_some_and(|keys| crate::heap().is_resizable(keys) && keys.capacity() as usize > count)
        || length(index) > (count * 2).next_power_of_two().max(SMALLEST_INDEX);
    if !excess {
        return Ok(object);
    }
    let mut collection = Collection::read(object)?;
    collection.rebuild_index()?;
    collection.write()
}

/// The names the library binds, for the test that keeps them equal to `types/std.Rtypes`.
pub fn names() -> impl Iterator<Item = &'static str> {
    BUILTINS
        .iter()
        .map(|definition| definition.name)
        .chain(CONSTANTS.iter().map(|&(name, _)| name))
}
