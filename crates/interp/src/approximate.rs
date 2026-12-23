//! Approximate matching: `agrep`, `agrepl`, `adist` and `aregexec`, and the approximate regular
//! expressions of TRE, whose bounds such as `{+}` or `{~1}` allow edits in one part of a pattern.
//! All of them run on one matcher, [`ApproximateRegex`], which follows TRE's approximate matcher
//! that GNU R uses.
//!
//! An edit is an insertion (a text character the pattern does not have), a deletion (a pattern
//! character the text lacks) or a substitution, each with its own cost. The match may start and
//! end anywhere in the text. `adist` without `partial` compares whole strings instead, with a
//! weighted edit-distance table ([`align`]).

use {
    crate::{
        arith::real_at,
        builtins::{BuiltinDef, Call, internal},
        conditions::warning,
        strings::{flag, subject_at, translate},
        unwind::{R, error},
        values::{self, alloc, get_attr, length, set_attr, set_elt, symbols},
    },
    heap::object::{NA_INTEGER, Sexp, SexpType, is_na_real},
    regex_syntax::{
        ParserBuilder,
        hir::{Class, Hir, HirKind, Look},
    },
    rustc_hash::FxHashSet,
    syntax::is_letter,
};

pub const BUILTINS: &[BuiltinDef] = &[
    internal("agrep", 8, |call| unsafe { agrep(call, false) }),
    internal("agrepl", 8, |call| unsafe { agrep(call, true) }),
    internal("adist", 8, adist),
    internal("aregexec", 7, aregexec),
];

/// `.Internal(agrep(pattern, x, ignore.case, value, costs, bounds, useBytes, fixed))`, and
/// `agrepl` with the same arguments: the elements of `x` that TRE's `regaexec` finds a match in
/// within `bounds` and `costs`, which apply to the whole pattern ([`whole_pattern_params`]).
unsafe fn agrep(call: &Call<'_>, logical: bool) -> R<Sexp> {
    let pattern = call.arg(0);
    let text = call.arg(1);
    let ignore_case = flag(call.arg(2));
    let value = flag(call.arg(3)) && !logical;
    let use_bytes = flag(call.arg(6));
    let fixed = flag(call.arg(7));
    if pattern.kind() != SexpType::String || length(pattern) < 1 {
        return Err(call.error("invalid 'pattern' argument"));
    }
    if length(pattern) > 1 {
        warning("argument 'pattern' has length > 1 and only the first element will be used")?;
    }
    if text.kind() != SexpType::String && text != values::nil() {
        return Err(call.error("invalid 'x' argument"));
    }
    let count = length(text);
    let Some(pattern) = subject_at(pattern, 0, use_bytes) else {
        return na_result(text, count, value);
    };
    if pattern.is_empty() {
        return Err(call.error("'pattern' must be a non-empty character string"));
    }
    let regex = compile(&pattern, fixed, ignore_case)
        .map_err(|reason| call.error(format!("regcomp error:  '{reason}'")))?;
    let params = whole_pattern_params(call.arg(5), call.arg(4), pattern.chars().count())?;
    let mut hits = Vec::with_capacity(count);
    let mut characters: Vec<char> = Vec::new();
    for index in 0..count {
        let found = match subject_at(text, index, use_bytes) {
            Some(element) => {
                characters.clear();
                characters.extend(element.chars());
                regex.search_with(&characters, false, &params)?.is_some()
            }
            None => false,
        };
        hits.push(found);
    }
    if logical {
        let result = alloc(SexpType::Logical, count)?;
        for (index, &hit) in hits.iter().enumerate() {
            values::ints_mut(result)[index] = hit as i32;
        }
        return Ok(result);
    }
    let matched: Vec<usize> = (0..count).filter(|&index| hits[index]).collect();
    if value {
        let result = alloc(SexpType::String, matched.len())?;
        for (slot, &index) in matched.iter().enumerate() {
            set_elt(result, slot, text.element(index));
        }
        let names = get_attr(text, symbols().names);
        if names != values::nil() {
            let kept = alloc(SexpType::String, matched.len())?;
            for (slot, &index) in matched.iter().enumerate() {
                set_elt(kept, slot, names.element(index));
            }
            set_attr(result, symbols().names, kept)?;
        }
        return Ok(result);
    }
    let indices: Vec<i32> = matched.iter().map(|&index| index as i32 + 1).collect();
    values::integer_vector(&indices)
}

/// The result for an `NA` pattern: `NA` for every element, keeping the names when `value`. GNU
/// R gives `agrepl` the integer `NA`s of `agrep` too.
unsafe fn na_result(text: Sexp, count: usize, value: bool) -> R<Sexp> {
    if value {
        let result = alloc(SexpType::String, count)?;
        for index in 0..count {
            set_elt(result, index, values::na_string());
        }
        let names = get_attr(text, symbols().names);
        if names != values::nil() {
            set_attr(result, symbols().names, names)?;
        }
        return Ok(result);
    }
    let result = alloc(SexpType::Integer, count)?;
    values::ints_mut(result).fill(NA_INTEGER);
    Ok(result)
}

/// A pattern as TRE compiles it for `agrep`, `adist` and `aregexec`: literal when `fixed`, as
/// `REG_LITERAL` makes it, or with its approximate scopes. The error is TRE's reason.
fn compile(pattern: &str, fixed: bool, ignore_case: bool) -> Result<ApproximateRegex, String> {
    let (expression, scopes) = if fixed {
        (regex_syntax::escape(pattern), Vec::new())
    } else {
        let translated = translate(pattern);
        if let Some(problem) = translated.problem {
            return Err(problem.to_owned());
        }
        (translated.pattern, translated.scopes)
    };
    ApproximateRegex::compile(&expression, &scopes, ignore_case)
}

/// `.Internal(adist(x, y, costs, counts, fixed, partial, ignore.case, useBytes))`.
///
/// Unless `partial`, the R wrapper passes `x` and `y` as lists of character codes and the
/// distances come from a weighted edit-distance table, which also yields the transformation
/// (`trafos`). With `partial`, `x` holds patterns, literal when `fixed`, and the distance is the
/// cost of the best match TRE's `regaexec` finds in `y` with unbounded edits, which also yields
/// its offsets; a text without one is infinitely far.
unsafe fn adist(call: &Call<'_>) -> R<Sexp> {
    let (x, y, costs) = (call.arg(0), call.arg(1), call.arg(2));
    let counts = flag(call.arg(3));
    let fixed = flag(call.arg(4));
    let partial = flag(call.arg(5));
    let (rows, columns) = (length(x), length(y));
    let cells = rows * columns;
    if !fixed && !partial {
        warning("argument 'partial = FALSE' will be ignored")?;
    }
    let distances = alloc(SexpType::Real, cells)?;
    let edit_counts = alloc(SexpType::Integer, cells * 3)?;
    let mut extra = Vec::new();
    if !partial {
        // GNU R reads the arguments as lists here even when `fixed = FALSE` left them strings.
        for (argument, needed) in [(x, rows > 0), (y, cells > 0)] {
            if needed && argument.kind() != SexpType::List {
                return Err(call.error(format!(
                    "VECTOR_ELT() can only be applied to a 'list', not a '{}'",
                    crate::coerce::type_name(argument)
                )));
            }
        }
        let cost_at = |index: usize| -> f64 {
            if index < length(costs) {
                real_at(costs, index)
            } else {
                1.0
            }
        };
        let (insertion, deletion, substitution) = (cost_at(0), cost_at(1), cost_at(2));
        let trafos = alloc(SexpType::String, cells)?;
        let codes = |list: Sexp, index: usize| -> Option<Vec<i32>> {
            let element = list.element(index);
            let codes = match element.kind() {
                SexpType::Integer => values::ints(element).to_vec(),
                SexpType::Real => values::reals(element)
                    .iter()
                    .map(|&code| code as i32)
                    .collect(),
                _ => Vec::new(),
            };
            (!codes.contains(&NA_INTEGER)).then_some(codes)
        };
        for row in 0..rows {
            let source = codes(x, row);
            for column in 0..columns {
                let cell = row + column * rows;
                let (Some(source), Some(target)) = (&source, codes(y, column)) else {
                    values::reals_mut(distances)[cell] = values::na_real();
                    // GNU R leaves the insertion count at 0 for a missing string.
                    values::ints_mut(edit_counts)[cell] = 0;
                    for kind in 1..3 {
                        values::ints_mut(edit_counts)[cell + kind * cells] = NA_INTEGER;
                    }
                    set_elt(trafos, cell, values::mkchar("")?);
                    continue;
                };
                let alignment = align(source, &target, insertion, deletion, substitution);
                values::reals_mut(distances)[cell] = alignment.distance;
                let tally = b"IDS".map(|operation| {
                    alignment
                        .operations
                        .iter()
                        .filter(|&&op| op == operation)
                        .count()
                });
                for (kind, count) in tally.iter().enumerate() {
                    values::ints_mut(edit_counts)[cell + kind * cells] = *count as i32;
                }
                let text = String::from_utf8_lossy(&alignment.operations);
                set_elt(trafos, cell, values::mkchar(&text)?);
            }
        }
        if counts {
            extra.push(("trafos", trafos, false));
        }
    } else {
        let ignore_case = flag(call.arg(6));
        let use_bytes = flag(call.arg(7));
        if costs.kind() != SexpType::Integer || length(costs) < 3 {
            return Err(error("invalid 'costs' or 'bounds' argument"));
        }
        let costs = values::ints(costs);
        // TRE's `tre_regaparams_default` with the costs: no bound on any edit.
        let params = Params {
            insertion_cost: Some(costs[0]),
            deletion_cost: Some(costs[1]),
            substitution_cost: Some(costs[2]),
            cost_limit: NO_BOUND,
            insertions: NO_BOUND,
            deletions: NO_BOUND,
            substitutions: NO_BOUND,
            edits: NO_BOUND,
        };
        let offsets = alloc(SexpType::Integer, cells * 2)?;
        let mut characters: Vec<char> = Vec::new();
        for row in 0..rows {
            let regex = match subject_at(x, row, use_bytes) {
                Some(pattern) => Some(
                    compile(&pattern, fixed, ignore_case)
                        .map_err(|reason| call.error(format!("regcomp error:  '{reason}'")))?,
                ),
                None => None,
            };
            for column in 0..columns {
                let cell = row + column * rows;
                let (distance, entries) = match (&regex, subject_at(y, column, use_bytes)) {
                    (Some(regex), Some(text)) => {
                        characters.clear();
                        characters.extend(text.chars());
                        match regex.search_costs(&characters, &params)? {
                            Some(found) => (
                                f64::from(found.cost),
                                [
                                    found.insertions,
                                    found.deletions,
                                    found.substitutions,
                                    found.start as i32 + 1,
                                    found.end as i32,
                                ],
                            ),
                            None => (f64::INFINITY, [NA_INTEGER, NA_INTEGER, NA_INTEGER, -1, -1]),
                        }
                    }
                    _ => (
                        values::na_real(),
                        [NA_INTEGER, NA_INTEGER, NA_INTEGER, -1, -1],
                    ),
                };
                values::reals_mut(distances)[cell] = distance;
                for (kind, &count) in entries.iter().take(3).enumerate() {
                    values::ints_mut(edit_counts)[cell + kind * cells] = count;
                }
                values::ints_mut(offsets)[cell] = entries[3];
                values::ints_mut(offsets)[cell + cells] = entries[4];
            }
        }
        if counts {
            extra.push(("offsets", offsets, true));
        }
    }
    let row_names = get_attr(x, symbols().names);
    let column_names = get_attr(y, symbols().names);
    let nil = values::nil();
    let matrix_dim = values::integer_vector(&[rows as i32, columns as i32])?;
    let matrix_dimnames = if row_names == nil && column_names == nil {
        nil
    } else {
        values::list_vector(&[row_names, column_names])?
    };
    let shape = |object: Sexp, layers: &[&str]| -> R<()> {
        if layers.is_empty() {
            set_attr(object, symbols().dim, matrix_dim)?;
            if matrix_dimnames != nil {
                set_attr(object, symbols().dimnames, matrix_dimnames)?;
            }
            return Ok(());
        }
        let dim = values::integer_vector(&[rows as i32, columns as i32, layers.len() as i32])?;
        set_attr(object, symbols().dim, dim)?;
        let dimnames =
            values::list_vector(&[row_names, column_names, values::string_vector(layers)?])?;
        set_attr(object, symbols().dimnames, dimnames)
    };
    shape(distances, &[])?;
    if counts {
        shape(edit_counts, &["ins", "del", "sub"])?;
        set_attr(distances, values::install("counts")?, edit_counts)?;
        for (name, object, layered) in extra {
            shape(object, if layered { &["first", "last"] } else { &[] })?;
            set_attr(distances, values::install(name)?, object)?;
        }
    }
    Ok(distances)
}

/// A cheapest transformation of one sequence into another.
struct Alignment {
    distance: f64,
    /// `M`atch, `I`nsertion of a target element, `D`eletion of a source element, or
    /// `S`ubstitution, in order.
    operations: Vec<u8>,
}

/// The weighted edit distance from `source` to `target`. Among equally cheap
/// transformations, the traceback from the end prefers a match, then an insertion, then a
/// deletion, then a substitution, which is the transformation GNU R reports.
fn align(
    source: &[i32],
    target: &[i32],
    insertion: f64,
    deletion: f64,
    substitution: f64,
) -> Alignment {
    let width = target.len() + 1;
    let mut table = vec![0.0; (source.len() + 1) * width];
    for (row, source_code) in std::iter::once(None)
        .chain(source.iter().map(Some))
        .enumerate()
    {
        for (column, target_code) in std::iter::once(None)
            .chain(target.iter().map(Some))
            .enumerate()
        {
            table[row * width + column] = match (source_code, target_code) {
                (None, None) => 0.0,
                (None, Some(_)) => table[column - 1] + insertion,
                (Some(_), None) => table[(row - 1) * width] + deletion,
                (Some(source_code), Some(target_code)) => {
                    let diagonal = table[(row - 1) * width + column - 1]
                        + if source_code == target_code {
                            0.0
                        } else {
                            substitution
                        };
                    let inserted = table[row * width + column - 1] + insertion;
                    let deleted = table[(row - 1) * width + column] + deletion;
                    diagonal.min(inserted).min(deleted)
                }
            };
        }
    }
    let (mut row, mut column) = (source.len(), target.len());
    let distance = table[row * width + column];
    let mut operations = Vec::with_capacity(row.max(column));
    while row > 0 || column > 0 {
        let here = table[row * width + column];
        let matched = row > 0
            && column > 0
            && source[row - 1] == target[column - 1]
            && table[(row - 1) * width + column - 1] == here;
        let operation = if matched {
            b'M'
        } else if column > 0 && table[row * width + column - 1] + insertion == here {
            b'I'
        } else if row > 0 && table[(row - 1) * width + column] + deletion == here {
            b'D'
        } else if row > 0 && column > 0 {
            b'S'
        } else if column > 0 {
            b'I'
        } else {
            b'D'
        };
        if matches!(operation, b'M' | b'S' | b'D') {
            row -= 1;
        }
        if matches!(operation, b'M' | b'S' | b'I') {
            column -= 1;
        }
        operations.push(operation);
    }
    operations.reverse();
    Alignment {
        distance,
        operations,
    }
}

/// `.Internal(aregexec(pattern, text, bounds, costs, ignore.case, fixed, useBytes))`: for each
/// text, the start and the length of the best approximate match and of each group in it, as
/// TRE's `regaexec` finds them with `bounds` and `costs` applying to the whole pattern. A group
/// the match leaves unset starts at 0 with length 0, and a text without a match gets -1.
unsafe fn aregexec(call: &Call<'_>) -> R<Sexp> {
    let pattern = call.arg(0);
    let text = call.arg(1);
    let mut ignore_case = flag(call.arg(4));
    let fixed = flag(call.arg(5));
    let use_bytes = flag(call.arg(6));
    if fixed && ignore_case {
        warning("argument 'ignore.case = TRUE' will be ignored")?;
        ignore_case = false;
    }
    if pattern.kind() != SexpType::String || length(pattern) < 1 {
        return Err(call.error("invalid 'pattern' argument"));
    }
    let Some(pattern_text) = subject_at(pattern, 0, use_bytes) else {
        return Err(call.error("invalid 'pattern' argument"));
    };
    if length(pattern) > 1 {
        warning("argument 'pattern' has length > 1 and only the first element will be used")?;
    }
    if text.kind() != SexpType::String {
        return Err(call.error("invalid 'text' argument"));
    }
    if pattern_text.is_empty() {
        return Err(call.error("'pattern' must be a non-empty character string"));
    }
    let regex = compile(&pattern_text, fixed, ignore_case)
        .map_err(|reason| call.error(format!("regcomp error: '{reason}'")))?;
    let params = whole_pattern_params(call.arg(2), call.arg(3), pattern_text.chars().count())?;
    let match_length = values::install("match.length")?;
    let count = length(text);
    let result = alloc(SexpType::List, count)?;
    crate::heap().root(result);
    let mut characters: Vec<char> = Vec::new();
    for index in 0..count {
        let charsxp = text.element(index);
        let (starts, lengths) = if charsxp == values::na_string() {
            (vec![NA_INTEGER], vec![NA_INTEGER])
        } else {
            characters.clear();
            if use_bytes {
                characters.extend(charsxp.bytes().iter().map(|&byte| char::from(byte)));
            } else {
                characters.extend(values::char_str(charsxp).chars());
            }
            match regex.search_with(&characters, false, &params)? {
                Some((start, end, groups)) => std::iter::once(Some((start, end)))
                    .chain(groups)
                    .map(|span| match span {
                        Some((start, end)) => (start as i32 + 1, (end - start) as i32),
                        None => (0, 0),
                    })
                    .unzip(),
                None => (vec![-1], vec![-1]),
            }
        };
        let found = starts.len() > 1 || starts[0] > 0;
        let positions = values::integer_vector(&starts)?;
        set_elt(result, index, positions);
        set_attr(positions, match_length, values::integer_vector(&lengths)?)?;
        if use_bytes && found {
            set_attr(
                positions,
                values::install("useBytes")?,
                values::scalar_bool(true)?,
            )?;
        }
    }
    Ok(result)
}

/// GNU R's `amatch_regaparams`: the edit costs, and the bounds of `.amatch_bounds` (the cost,
/// insertions, deletions, substitutions and all edits, `NA` for none), a bound below 1 being a
/// fraction of the pattern length (times the largest cost, for the cost) rounded up. GNU R reads
/// the insertion bound as TRE's bound on deletions and the deletion bound as its bound on
/// insertions, and so does this.
unsafe fn whole_pattern_params(bounds: Sexp, costs: Sexp, pattern_length: usize) -> R<Params> {
    if costs.kind() != SexpType::Integer || length(costs) < 3 || length(bounds) < 5 {
        return Err(error("invalid 'costs' or 'bounds' argument"));
    }
    let costs = values::ints(costs);
    let cost_at = |index: usize| costs[index];
    let (insertion, deletion, substitution) = (cost_at(0), cost_at(1), cost_at(2));
    let largest = f64::from(insertion.max(deletion).max(substitution));
    let length = pattern_length as f64;
    let bound_at = |index: usize, scale: f64| -> i32 {
        let bound = real_at(bounds, index);
        if is_na_real(bound) {
            return NO_BOUND;
        }
        let bound = if bound < 1.0 { bound * scale } else { bound };
        bound.ceil().clamp(f64::from(i32::MIN), f64::from(NO_BOUND)) as i32
    };
    Ok(Params {
        insertion_cost: Some(insertion),
        deletion_cost: Some(deletion),
        substitution_cost: Some(substitution),
        cost_limit: bound_at(0, length * largest),
        deletions: bound_at(1, length),
        insertions: bound_at(2, length),
        substitutions: bound_at(3, length),
        edits: bound_at(4, length),
    })
}

/// A state of the Thompson automaton that [`ApproximateRegex::compile`] folds into positions.
enum State {
    /// Consumes one character in `ranges`.
    Character {
        ranges: Vec<(char, char)>,
        next: usize,
    },
    Split(Vec<usize>),
    Look {
        look: Look,
        next: usize,
    },
    /// Records the text position in capture slot `slot`.
    Save {
        slot: usize,
        next: usize,
    },
    /// Enters or leaves approximate scope `scope` of a TRE pattern.
    Settings {
        scope: usize,
        enter: bool,
        next: usize,
    },
    Match,
}

/// Compiles `hir` into states that continue at `next`, and returns its entry state.
fn compile_hir(hir: &Hir, next: usize, states: &mut Vec<State>, roles: &[Option<Role>]) -> usize {
    match hir.kind() {
        HirKind::Empty => next,
        HirKind::Literal(literal) => {
            let text = String::from_utf8_lossy(&literal.0);
            text.chars().rev().fold(next, |next, character| {
                push(
                    states,
                    State::Character {
                        ranges: vec![(character, character)],
                        next,
                    },
                )
            })
        }
        HirKind::Class(Class::Unicode(class)) => {
            let ranges = class
                .ranges()
                .iter()
                .map(|range| (range.start(), range.end()))
                .collect();
            push(states, State::Character { ranges, next })
        }
        HirKind::Class(Class::Bytes(class)) => {
            let ranges = class
                .ranges()
                .iter()
                .map(|range| (char::from(range.start()), char::from(range.end())))
                .collect();
            push(states, State::Character { ranges, next })
        }
        HirKind::Look(look) => push(states, State::Look { look: *look, next }),
        HirKind::Capture(capture) => match roles.get(capture.index as usize).copied().flatten() {
            Some(Role::Group(group)) => {
                let close = push(
                    states,
                    State::Save {
                        slot: 2 * group + 1,
                        next,
                    },
                );
                let body = compile_hir(&capture.sub, close, states, roles);
                push(
                    states,
                    State::Save {
                        slot: 2 * group,
                        next: body,
                    },
                )
            }
            Some(Role::Scope(scope)) => {
                let leave = push(
                    states,
                    State::Settings {
                        scope,
                        enter: false,
                        next,
                    },
                );
                let body = compile_hir(&capture.sub, leave, states, roles);
                push(
                    states,
                    State::Settings {
                        scope,
                        enter: true,
                        next: body,
                    },
                )
            }
            None => compile_hir(&capture.sub, next, states, roles),
        },
        HirKind::Concat(parts) => parts
            .iter()
            .rev()
            .fold(next, |next, part| compile_hir(part, next, states, roles)),
        HirKind::Alternation(branches) => {
            // The last branch first, so that states are made in reverse pattern order.
            let mut entries: Vec<usize> = branches
                .iter()
                .rev()
                .map(|branch| compile_hir(branch, next, states, roles))
                .collect();
            entries.reverse();
            push(states, State::Split(entries))
        }
        HirKind::Repetition(repetition) => {
            // The copies follow TRE's expansion, because which positions a path occupies decides
            // which match starts it blocks: `x*` and `x+` are one copy of `x` with a loop, `x{m,}`
            // is `m` copies followed by `x*`, and `x{m,n}` is `m` copies followed by nested
            // optional ones.
            let (mut entry, required) = match repetition.max {
                None => {
                    let split = push(states, State::Split(Vec::new()));
                    let body = compile_hir(&repetition.sub, split, states, roles);
                    if let Some(State::Split(targets)) = states.get_mut(split) {
                        *targets = vec![body, next];
                    }
                    match repetition.min {
                        1 => (body, 0),
                        min => (split, min),
                    }
                }
                Some(max) => {
                    let mut entry = next;
                    for _ in repetition.min..max {
                        let body = compile_hir(&repetition.sub, entry, states, roles);
                        entry = push(states, State::Split(vec![body, next]));
                    }
                    (entry, repetition.min)
                }
            };
            for _ in 0..required {
                entry = compile_hir(&repetition.sub, entry, states, roles);
            }
            entry
        }
    }
}

fn push(states: &mut Vec<State>, state: State) -> usize {
    states.push(state);
    states.len() - 1
}

/// What a capture group of a translated pattern stands for.
#[derive(Clone, Copy)]
enum Role {
    /// A capture group of the R pattern, numbered from 0.
    Group(usize),
    /// An approximate scope, which the translation writes as a group named
    /// `tre_approximate_<scope>`.
    Scope(usize),
}

/// The name prefix of the groups that mark approximate scopes in a translated pattern.
pub(crate) const SCOPE_GROUP: &str = "tre_approximate_";

/// The role of each capture group of `hir`, by capture index.
fn capture_roles(hir: &Hir) -> Vec<Option<Role>> {
    fn collect(hir: &Hir, captures: &mut Vec<(u32, Option<usize>)>) {
        match hir.kind() {
            HirKind::Capture(capture) => {
                let scope = capture
                    .name
                    .as_deref()
                    .and_then(|name| name.strip_prefix(SCOPE_GROUP))
                    .and_then(|scope| scope.parse().ok());
                captures.push((capture.index, scope));
                collect(&capture.sub, captures);
            }
            HirKind::Repetition(repetition) => collect(&repetition.sub, captures),
            HirKind::Concat(parts) | HirKind::Alternation(parts) => {
                for part in parts {
                    collect(part, captures);
                }
            }
            _ => {}
        }
    }
    let mut captures = Vec::new();
    collect(hir, &mut captures);
    captures.sort_unstable_by_key(|&(index, _)| index);
    let mut roles = vec![None; captures.last().map_or(0, |&(index, _)| index as usize + 1)];
    let mut groups = 0;
    for (index, scope) in captures {
        roles[index as usize] = Some(match scope {
            Some(scope) => Role::Scope(scope),
            None => {
                groups += 1;
                Role::Group(groups - 1)
            }
        });
    }
    roles
}

/// The settings of one approximate bound, as TRE's `tre_parse_bound` leaves them: `None` is a
/// setting the bound leaves unset, so that the enclosing settings stay in force.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ApproximateSettings {
    pub(crate) insertion_cost: Option<i64>,
    pub(crate) deletion_cost: Option<i64>,
    pub(crate) substitution_cost: Option<i64>,
    pub(crate) cost_limit: i64,
    pub(crate) insertions: Option<i64>,
    pub(crate) deletions: Option<i64>,
    pub(crate) substitutions: Option<i64>,
    pub(crate) edits: i64,
}

/// A pattern with approximate scopes, matched as TRE's approximate matcher
/// (`tre_tnfa_run_approx`) does, because R code relies on its exact results: `^a{+}$` allows
/// insertions only before the `a`, so it matches `"ba"` but not `"ab"`.
///
/// TRE matches over positions, each of which consumes one pattern character, and the
/// transitions between them carry the assertions, capture tags and settings met on the way. The
/// pattern is built here as a Thompson automaton and then folded into the same shape: a
/// position per character state plus the final position, with the epsilon paths between them
/// as transitions.
///
/// Two of TRE's accidents are not reproduced. Nested scopes combine their settings in path
/// order, where TRE can read uninitialized memory, and ties between equally costly paths follow
/// the POSIX subexpression rule over the capture slots, where TRE compares the tags it places.
pub(crate) struct ApproximateRegex {
    positions: Vec<Position>,
    initial: Vec<Transition>,
    final_position: usize,
    group_count: usize,
    /// Whether some `{...}` scope sets costs or limits, so that paths count costs per scope
    /// depth as well as in total.
    scoped: bool,
}

/// A match: its character range and the character range of each capture group.
pub(crate) type ApproximateMatch = (usize, usize, Vec<Option<(usize, usize)>>);

struct Position {
    /// The characters this position consumes; the final position consumes none.
    ranges: Vec<(char, char)>,
    transitions: Vec<Transition>,
}

#[derive(Clone)]
struct Transition {
    target: usize,
    /// The assertions on the way, as a set of `ASSERT_*` bits.
    assertions: u8,
    /// The capture slots set to the position where the transition is taken.
    saves: Vec<usize>,
    /// The settings met on the way, combined; `None` when there were none.
    settings: Option<[Setting; SETTING_COUNT]>,
}

/// One entry of TRE's parameter array.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Setting {
    Unset,
    Default,
    Value(i32),
}

const COST_INSERTION: usize = 0;
const COST_DELETION: usize = 1;
const COST_SUBSTITUTION: usize = 2;
const COST_LIMIT: usize = 3;
const MOST_INSERTIONS: usize = 4;
const MOST_DELETIONS: usize = 5;
const MOST_SUBSTITUTIONS: usize = 6;
const MOST_EDITS: usize = 7;
const DEPTH: usize = 8;
const SETTING_COUNT: usize = 9;

const ASSERT_LINE_START: u8 = 1;
const ASSERT_LINE_END: u8 = 2;
const ASSERT_WORD_START: u8 = 4;
const ASSERT_WORD_END: u8 = 8;
const ASSERT_WORD_BOUNDARY: u8 = 16;
const ASSERT_NOT_WORD_BOUNDARY: u8 = 32;

/// TRE's `INT_MAX`, the bound that stands for no bound.
pub(crate) const UNBOUNDED: i64 = NO_BOUND as i64;

const NO_BOUND: i32 = i32::MAX;

/// The deepest nesting of settings TRE's matcher has room for.
const MOST_DEPTH: usize = 3;

/// Indices into a level of [`Reach::costs`].
const COST: usize = 0;
const INSERTIONS: usize = 1;
const DELETIONS: usize = 2;
const SUBSTITUTIONS: usize = 3;

/// The settings in force on a path: TRE's `regaparams_t`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Params {
    insertion_cost: Option<i32>,
    deletion_cost: Option<i32>,
    substitution_cost: Option<i32>,
    cost_limit: i32,
    insertions: i32,
    deletions: i32,
    substitutions: i32,
    edits: i32,
}

/// The cost of an edit when nothing sets it.
const DEFAULT_COST: i32 = 1;

/// What `regexec` passes to TRE's approximate matcher: unit costs and no edits at all, so
/// that edits happen only inside a scope that allows them. An edit whose cost a scope leaves
/// unset is free inside the scope, but still costs [`DEFAULT_COST`] toward the whole match.
const DEFAULT_PARAMS: Params = Params {
    insertion_cost: Some(DEFAULT_COST),
    deletion_cost: Some(DEFAULT_COST),
    substitution_cost: Some(DEFAULT_COST),
    cost_limit: 0,
    insertions: NO_BOUND,
    deletions: NO_BOUND,
    substitutions: NO_BOUND,
    edits: 0,
};

/// The cheapest known path to a position, at one text position: TRE's
/// `tre_tnfa_approx_reach_t` without the capture slots, which live beside it. Every path step
/// copies one, so it is kept small: the settings are an index into the search's table of them,
/// a pattern without `{...}` scopes has one cost level (`LEVELS`), and no field stores the count
/// of all edits, which is the sum of the three kinds.
#[derive(Clone, Copy)]
struct Reach<const LEVELS: usize> {
    /// The text position the entry belongs to; older entries are stale.
    at: i32,
    /// Where the match on this path starts.
    start: i32,
    /// The settings in force, as an index into the search's [`ParamsTable`].
    params: u32,
    depth: u8,
    /// The cost and the edit counts within each nesting level of settings, with the totals at
    /// level 0.
    costs: [[i32; 4]; LEVELS],
}

impl<const LEVELS: usize> Reach<LEVELS> {
    const UNREACHED: Self = Reach {
        at: -2,
        start: -1,
        params: 0,
        depth: 0,
        costs: [[0; 4]; LEVELS],
    };
}

/// The distinct settings the paths of one search have met, the whole pattern's first. Scopes
/// combine into few distinct settings, so a path refers to them by index.
struct ParamsTable(Vec<Params>);

impl ParamsTable {
    fn index_of(&mut self, params: Params) -> u32 {
        let index = match self.0.iter().position(|known| *known == params) {
            Some(index) => index,
            None => {
                self.0.push(params);
                self.0.len() - 1
            }
        };
        index as u32
    }
}

/// The number of edits of all kinds a cost level counts.
fn edits(level: [i32; 4]) -> i32 {
    level[INSERTIONS] + level[DELETIONS] + level[SUBSTITUTIONS]
}

impl ApproximateRegex {
    /// Compiles a translated pattern whose approximate scopes have `scopes` as their settings.
    pub(crate) fn compile(
        pattern: &str,
        scopes: &[ApproximateSettings],
        ignore_case: bool,
    ) -> Result<ApproximateRegex, String> {
        let hir = ParserBuilder::new()
            .case_insensitive(ignore_case)
            .build()
            .parse(pattern)
            .map_err(|failure| failure.to_string())?;
        let roles = capture_roles(&hir);
        let group_count = roles
            .iter()
            .filter(|role| matches!(role, Some(Role::Group(_))))
            .count();
        let mut states = vec![State::Match];
        let start = compile_hir(&hir, 0, &mut states, &roles);
        // TRE numbers positions in pattern order with the final one last, and an equally costly
        // path through a lower position wins. States are made in reverse pattern order after the
        // final one, so they are numbered backwards.
        let mut position_of = vec![usize::MAX; states.len()];
        let mut positions = Vec::new();
        for index in (1..states.len()).rev().chain([0]) {
            let ranges = match &states[index] {
                State::Character { ranges, .. } => ranges.clone(),
                State::Match => Vec::new(),
                _ => continue,
            };
            position_of[index] = positions.len();
            positions.push(Position {
                ranges,
                transitions: Vec::new(),
            });
        }
        let initial = transitions_from(start, &states, &position_of, scopes);
        for (index, state) in states.iter().enumerate() {
            if let State::Character { next, .. } = state {
                positions[position_of[index]].transitions =
                    transitions_from(*next, &states, &position_of, scopes);
            }
        }
        let scoped = initial
            .iter()
            .chain(positions.iter().flat_map(|position| &position.transitions))
            .any(|transition| {
                transition.settings.is_some_and(
                    |settings| matches!(settings[DEPTH], Setting::Value(depth) if depth > 0),
                )
            });
        Ok(ApproximateRegex {
            positions,
            initial,
            final_position: position_of[0],
            group_count,
            scoped,
        })
    }

    pub(crate) fn group_count(&self) -> usize {
        self.group_count
    }

    /// The best match in `text`, as TRE's approximate matcher finds it: the cheapest, then the
    /// one that starts first, then the one that ends last. `not_bol` keeps `^` from matching at
    /// the start, as `REG_NOTBOL` does for the searches after the first in `gsub`.
    pub(crate) fn search(&self, text: &[char], not_bol: bool) -> R<Option<ApproximateMatch>> {
        self.search_with(text, not_bol, &DEFAULT_PARAMS)
    }

    /// The best match as TRE's `regaexec` reports it to `adist`, with its cost and edits.
    fn search_costs(&self, text: &[char], defaults: &Params) -> R<Option<Found>> {
        if self.scoped {
            self.search_levels::<{ MOST_DEPTH + 1 }>(text, false, defaults)
        } else {
            self.search_levels::<1>(text, false, defaults)
        }
    }

    /// [`search`](Self::search) as TRE's `regaexec` runs it, with `defaults` as the settings
    /// of the whole pattern, which its approximate scopes start from.
    pub(crate) fn search_with(
        &self,
        text: &[char],
        not_bol: bool,
        defaults: &Params,
    ) -> R<Option<ApproximateMatch>> {
        let found = if self.scoped {
            self.search_levels::<{ MOST_DEPTH + 1 }>(text, not_bol, defaults)?
        } else {
            self.search_levels::<1>(text, not_bol, defaults)?
        };
        Ok(found.map(|found| (found.start, found.end, found.groups)))
    }

    fn search_levels<const LEVELS: usize>(
        &self,
        text: &[char],
        not_bol: bool,
        defaults: &Params,
    ) -> R<Option<Found>> {
        let count = self.positions.len();
        let slot_count = 2 * self.group_count;
        let mut table = ParamsTable(vec![*defaults]);
        let mut reach = vec![Reach::<LEVELS>::UNREACHED; count];
        let mut reach_next = vec![Reach::<LEVELS>::UNREACHED; count];
        let mut slots = vec![-1i32; count * slot_count];
        let mut slots_next = vec![-1i32; count * slot_count];
        let mut path_slots = vec![-1i32; slot_count];
        let mut best = Best {
            end: -1,
            start: -1,
            level: [NO_BOUND, 0, 0, 0],
            slots: vec![-1; slot_count],
        };
        // The deletion phase's worklist, read from `head` on.
        let mut queue: Vec<usize> = Vec::with_capacity(count);
        // The positions reached at the current and the next text position, so the loops below
        // visit only those; each phase sorts them, because ties go to the lower position.
        let mut active: Vec<usize> = Vec::with_capacity(count);
        let mut active_next: Vec<usize> = Vec::with_capacity(count);
        // The entry each initial transition makes, which differs between text positions only in
        // `at` and `start`. `None` marks settings TRE rejects, reported when the entry is made.
        let mut initial_entries = Vec::with_capacity(self.initial.len());
        for transition in &self.initial {
            let mut entry = Reach::<LEVELS>::UNREACHED;
            initial_entries.push(match &transition.settings {
                Some(settings) => apply_settings(&mut entry, settings, &mut table)
                    .ok()
                    .map(|()| entry),
                None => Some(entry),
            });
        }
        let mut position = 0;
        loop {
            let here = position as i32;
            // Initial positions join until a match without edits is found.
            if best.level[COST] > 0 {
                for (transition, initial) in self.initial.iter().zip(&initial_entries) {
                    let target = transition.target;
                    if reach_next[target].at >= here
                        || assertions_fail(transition.assertions, text, position, not_bol)
                    {
                        continue;
                    }
                    let Some(initial) = initial else {
                        if let Some(settings) = &transition.settings {
                            apply_settings(&mut reach_next[target], settings, &mut table)?;
                        }
                        continue;
                    };
                    active_next.push(target);
                    let entry = &mut reach_next[target];
                    *entry = Reach {
                        at: here,
                        start: here,
                        ..*initial
                    };
                    let target_slots = &mut slots_next[target * slot_count..][..slot_count];
                    target_slots.fill(-1);
                    for &slot in &transition.saves {
                        target_slots[slot] = here;
                    }
                    if target == self.final_position {
                        best.record(here, entry, target_slots);
                    }
                }
            }
            // An insertion skips a text character and stays at the same position.
            for &id in &active {
                let source = &reach[id];
                let params = &table.0[source.params as usize];
                let depth = usize::from(source.depth);
                let level = source.costs[depth];
                let cost = level[COST].saturating_add(params.insertion_cost.unwrap_or(0));
                if cost > params.cost_limit
                    || level[INSERTIONS] + 1 > params.insertions
                    || edits(level) + 1 > params.edits
                {
                    continue;
                }
                let total = if depth > 0 {
                    source.costs[0][COST].saturating_add(
                        params
                            .insertion_cost
                            .or(defaults.insertion_cost)
                            .unwrap_or(DEFAULT_COST),
                    )
                } else {
                    cost
                };
                if reach_next[id].at == here {
                    if total >= reach_next[id].costs[0][COST] {
                        continue;
                    }
                } else {
                    active_next.push(id);
                }
                let mut entry = Reach {
                    at: here,
                    ..*source
                };
                count_edit(&mut entry, depth, cost, total, INSERTIONS, 1);
                reach_next[id] = entry;
                slots_next[id * slot_count..][..slot_count]
                    .copy_from_slice(&slots[id * slot_count..][..slot_count]);
            }
            // A deletion takes a transition without consuming its character, repeatedly, until
            // no position can be reached more cheaply.
            active_next.sort_unstable();
            queue.clear();
            queue.extend_from_slice(&active_next);
            let mut head = 0;
            while let Some(&id) = queue.get(head) {
                head += 1;
                let source = reach_next[id];
                let params = &table.0[source.params as usize];
                let depth = usize::from(source.depth);
                let level = source.costs[depth];
                let cost = level[COST].saturating_add(params.deletion_cost.unwrap_or(0));
                if cost > params.cost_limit
                    || level[DELETIONS] + 1 > params.deletions
                    || edits(level) + 1 > params.edits
                {
                    continue;
                }
                let total = if depth > 0 {
                    source.costs[0][COST].saturating_add(
                        params
                            .deletion_cost
                            .or(defaults.deletion_cost)
                            .unwrap_or(DEFAULT_COST),
                    )
                } else {
                    cost
                };
                for transition in &self.positions[id].transitions {
                    let target = transition.target;
                    if assertions_fail(transition.assertions, text, position, not_bol) {
                        continue;
                    }
                    path_slots.copy_from_slice(&slots_next[id * slot_count..][..slot_count]);
                    for &slot in &transition.saves {
                        path_slots[slot] = here;
                    }
                    let target_slots = &slots_next[target * slot_count..][..slot_count];
                    if loses(
                        &reach_next[target],
                        here,
                        total,
                        source.start,
                        &path_slots,
                        target_slots,
                    ) {
                        continue;
                    }
                    let mut entry = Reach { at: here, ..source };
                    if let Some(settings) = &transition.settings {
                        apply_settings(&mut entry, settings, &mut table)?;
                    }
                    // TRE takes the new settings but stays at the nesting level it came from.
                    entry.depth = source.depth;
                    count_edit(&mut entry, depth, cost, total, DELETIONS, 1);
                    if reach_next[target].at != here {
                        active_next.push(target);
                    }
                    reach_next[target] = entry;
                    slots_next[target * slot_count..][..slot_count].copy_from_slice(&path_slots);
                    if target == self.final_position {
                        best.record(here, &entry, &path_slots);
                    }
                    queue.push(target);
                }
            }
            let Some(&character) = text.get(position) else {
                break;
            };
            position += 1;
            let here = position as i32;
            std::mem::swap(&mut reach, &mut reach_next);
            std::mem::swap(&mut slots, &mut slots_next);
            std::mem::swap(&mut active, &mut active_next);
            active.sort_unstable();
            active_next.clear();
            // Each reached position consumes the character, exactly or as a substitution.
            for &id in &active {
                let source = &reach[id];
                let exact = self.positions[id]
                    .ranges
                    .iter()
                    .any(|&(low, high)| low <= character && character <= high);
                let depth = usize::from(source.depth);
                let level = source.costs[depth];
                let (cost, total, error) = if exact {
                    (level[COST], source.costs[0][COST], 0)
                } else {
                    let params = &table.0[source.params as usize];
                    let cost = level[COST].saturating_add(params.substitution_cost.unwrap_or(0));
                    if cost > params.cost_limit
                        || level[SUBSTITUTIONS] + 1 > params.substitutions
                        || edits(level) + 1 > params.edits
                    {
                        continue;
                    }
                    let total = if depth > 0 {
                        source.costs[0][COST].saturating_add(
                            params
                                .substitution_cost
                                .or(defaults.substitution_cost)
                                .unwrap_or(DEFAULT_COST),
                        )
                    } else {
                        cost
                    };
                    (cost, total, 1)
                };
                for transition in &self.positions[id].transitions {
                    let target = transition.target;
                    if assertions_fail(transition.assertions, text, position, not_bol) {
                        continue;
                    }
                    path_slots.copy_from_slice(&slots[id * slot_count..][..slot_count]);
                    for &slot in &transition.saves {
                        path_slots[slot] = here;
                    }
                    let target_slots = &slots_next[target * slot_count..][..slot_count];
                    if loses(
                        &reach_next[target],
                        here,
                        total,
                        source.start,
                        &path_slots,
                        target_slots,
                    ) {
                        continue;
                    }
                    let mut entry = Reach {
                        at: here,
                        ..*source
                    };
                    if let Some(settings) = &transition.settings {
                        apply_settings(&mut entry, settings, &mut table)?;
                    }
                    count_edit(&mut entry, depth, cost, total, SUBSTITUTIONS, error);
                    if reach_next[target].at != here {
                        active_next.push(target);
                    }
                    reach_next[target] = entry;
                    slots_next[target * slot_count..][..slot_count].copy_from_slice(&path_slots);
                    if target == self.final_position {
                        best.record(here, &entry, &path_slots);
                    }
                }
            }
        }
        if best.end < 0 {
            return Ok(None);
        }
        let groups = best
            .slots
            .chunks(2)
            .map(|pair| match pair {
                &[start, end] if start >= 0 && end >= 0 => Some((start as usize, end as usize)),
                _ => None,
            })
            .collect();
        let [cost, insertions, deletions, substitutions] = best.level;
        Ok(Some(Found {
            start: best.start as usize,
            end: best.end as usize,
            groups,
            cost,
            insertions,
            deletions,
            substitutions,
        }))
    }
}

/// A match with what it cost: TRE's `regamatch_t`.
struct Found {
    start: usize,
    end: usize,
    groups: Vec<Option<(usize, usize)>>,
    cost: i32,
    insertions: i32,
    deletions: i32,
    substitutions: i32,
}

/// The best match found so far.
struct Best {
    end: i32,
    start: i32,
    /// The total cost and edit counts of the match ([`Reach::costs`] level 0).
    level: [i32; 4],
    slots: Vec<i32>,
}

impl Best {
    /// Takes a match ending at `end` if it is cheaper, or as cheap and starts no later.
    fn record<const LEVELS: usize>(&mut self, end: i32, entry: &Reach<LEVELS>, slots: &[i32]) {
        let (cost, known) = (entry.costs[0][COST], self.level[COST]);
        if self.end < 0 || cost < known || (cost == known && entry.start <= self.start) {
            self.end = end;
            self.start = entry.start;
            self.level = entry.costs[0];
            self.slots.copy_from_slice(slots);
        }
    }
}

/// Whether a path costing `total` from a match start of `start`, with capture slots `slots`,
/// loses to the entry already at the target: a costlier path loses, and so does an equally
/// costly one that starts later. Between equal starts the POSIX subexpression rule decides, as
/// TRE's tag order does: the first group that differs should start earlier and end later.
fn loses<const LEVELS: usize>(
    existing: &Reach<LEVELS>,
    here: i32,
    total: i32,
    start: i32,
    slots: &[i32],
    existing_slots: &[i32],
) -> bool {
    if existing.at != here {
        return false;
    }
    let known = existing.costs[0][COST];
    if total != known {
        return total > known;
    }
    if start != existing.start {
        return start > existing.start;
    }
    for (index, (&new, &old)) in slots.iter().zip(existing_slots).enumerate() {
        if new != old {
            let is_start = index % 2 == 0;
            return if is_start { new > old } else { new < old };
        }
    }
    true
}

/// Charges an edit of kind `kind` (`count` of them, 0 or 1) at nesting level `depth`, whose cost
/// becomes `cost`, with `total` as the overall cost.
fn count_edit<const LEVELS: usize>(
    entry: &mut Reach<LEVELS>,
    depth: usize,
    cost: i32,
    total: i32,
    kind: usize,
    count: i32,
) {
    entry.costs[depth][COST] = cost;
    entry.costs[depth][kind] += count;
    if depth > 0 {
        entry.costs[0][COST] = total;
        entry.costs[0][kind] += count;
    }
}

/// TRE's `tre_set_params`. An unset substitution cost makes substitutions free within the scope
/// (TRE stores the unset marker as the cost), while they still count at the default cost
/// overall. TRE asserts that settings nest at most three deep, and R reports a failed
/// assertion as an error.
fn apply_settings<const LEVELS: usize>(
    entry: &mut Reach<LEVELS>,
    settings: &[Setting; SETTING_COUNT],
    table: &mut ParamsTable,
) -> R<()> {
    let current_depth = usize::from(entry.depth);
    let depth = match settings[DEPTH] {
        Setting::Value(depth) => depth.max(0) as usize,
        Setting::Unset | Setting::Default => current_depth,
    };
    if depth > MOST_DEPTH {
        return Err(error(
            "assertion 'value <= 3' failed in executing regexp: file 'tre-match-approx.c', line 141\n",
        ));
    }
    if depth > current_depth {
        for level in &mut entry.costs[current_depth + 1..=depth] {
            *level = [0; 4];
        }
    }
    entry.depth = depth as u8;
    let defaults = table.0[0];
    let mut params = table.0[entry.params as usize];
    let cost = |setting: Setting, current: Option<i32>, default: Option<i32>| match setting {
        Setting::Default => default,
        Setting::Unset => current,
        Setting::Value(value) => Some(value),
    };
    params.insertion_cost = cost(
        settings[COST_INSERTION],
        params.insertion_cost,
        defaults.insertion_cost,
    );
    params.deletion_cost = cost(
        settings[COST_DELETION],
        params.deletion_cost,
        defaults.deletion_cost,
    );
    params.substitution_cost = cost(
        settings[COST_SUBSTITUTION],
        None,
        defaults.substitution_cost,
    );
    let limit = |setting: Setting, current: i32, default: i32| match setting {
        Setting::Default => default,
        Setting::Unset => current,
        Setting::Value(value) => value,
    };
    params.cost_limit = limit(settings[COST_LIMIT], params.cost_limit, defaults.cost_limit);
    params.insertions = limit(
        settings[MOST_INSERTIONS],
        params.insertions,
        defaults.insertions,
    );
    params.deletions = limit(
        settings[MOST_DELETIONS],
        params.deletions,
        defaults.deletions,
    );
    params.substitutions = limit(
        settings[MOST_SUBSTITUTIONS],
        params.substitutions,
        defaults.substitutions,
    );
    params.edits = limit(settings[MOST_EDITS], params.edits, defaults.edits);
    entry.params = table.index_of(params);
    Ok(())
}

/// TRE's assertion check: whether any assertion in `assertions` fails at text position
/// `position`. TRE's `\b` holds at both ends of the text whatever is there, and its `\B` at
/// neither.
#[inline]
fn assertions_fail(assertions: u8, text: &[char], position: usize, not_bol: bool) -> bool {
    if assertions == 0 {
        return false;
    }
    let word = |character: Option<&char>| {
        character.is_some_and(|&character| {
            character == '_' || character.is_ascii_digit() || is_letter(character)
        })
    };
    let before = word(position.checked_sub(1).and_then(|index| text.get(index)));
    let at_end = position >= text.len();
    let after = word(text.get(position));
    let has = |bit: u8| assertions & bit != 0;
    (has(ASSERT_LINE_START) && (position > 0 || not_bol))
        || (has(ASSERT_LINE_END) && !at_end)
        || (has(ASSERT_WORD_START) && (before || !after))
        || (has(ASSERT_WORD_END) && (!before || after))
        || (has(ASSERT_WORD_BOUNDARY) && position != 0 && !at_end && before == after)
        || (has(ASSERT_NOT_WORD_BOUNDARY) && (position == 0 || at_end || before != after))
}

/// The transitions from Thompson state `from` to the positions its epsilon paths reach, in
/// priority order. A state is entered once per set of assertions, so the first path to it
/// decides its capture slots and settings.
fn transitions_from(
    from: usize,
    states: &[State],
    position_of: &[usize],
    scopes: &[ApproximateSettings],
) -> Vec<Transition> {
    let mut transitions = Vec::new();
    let mut seen = FxHashSet::default();
    let mut stack = vec![(
        from,
        Transition {
            target: usize::MAX,
            assertions: 0,
            saves: Vec::new(),
            settings: None,
        },
    )];
    while let Some((state, mut path)) = stack.pop() {
        if !seen.insert((state, path.assertions)) {
            continue;
        }
        match &states[state] {
            State::Character { .. } | State::Match => {
                path.target = position_of[state];
                transitions.push(path);
            }
            State::Split(targets) => {
                for &target in targets.iter().rev() {
                    stack.push((target, path.clone()));
                }
            }
            State::Look { look, next } => {
                path.assertions |= assertion_bit(*look);
                stack.push((*next, path));
            }
            State::Save { slot, next } => {
                path.saves.push(*slot);
                stack.push((*next, path));
            }
            State::Settings { scope, enter, next } => {
                let entered = scope_settings(*scope, *enter, scopes);
                let combined = path.settings.get_or_insert([Setting::Unset; SETTING_COUNT]);
                for (setting, new) in combined.iter_mut().zip(entered) {
                    if new != Setting::Unset {
                        *setting = new;
                    }
                }
                stack.push((*next, path));
            }
        }
    }
    transitions
}

/// The parameter array TRE puts on entering (`enter`) or leaving scope `scope`. Scopes are
/// numbered in the order TRE expands them, so the scope entered sits one level deeper than the
/// number of scopes before it, and leaving restores the defaults at that number.
fn scope_settings(
    scope: usize,
    enter: bool,
    scopes: &[ApproximateSettings],
) -> [Setting; SETTING_COUNT] {
    let depth = Setting::Value(scope as i32 + i32::from(enter));
    let settings = match scopes.get(scope) {
        Some(settings) if enter => settings,
        _ => {
            let mut defaults = [Setting::Default; SETTING_COUNT];
            defaults[DEPTH] = depth;
            return defaults;
        }
    };
    let value = |value: i64| Setting::Value(value.clamp(i64::from(i32::MIN), UNBOUNDED) as i32);
    let optional = |bound: Option<i64>| bound.map_or(Setting::Unset, value);
    let mut array = [Setting::Unset; SETTING_COUNT];
    array[COST_INSERTION] = optional(settings.insertion_cost);
    array[COST_DELETION] = optional(settings.deletion_cost);
    array[COST_SUBSTITUTION] = optional(settings.substitution_cost);
    array[COST_LIMIT] = value(settings.cost_limit);
    array[MOST_INSERTIONS] = optional(settings.insertions);
    array[MOST_DELETIONS] = optional(settings.deletions);
    array[MOST_SUBSTITUTIONS] = optional(settings.substitutions);
    array[MOST_EDITS] = value(settings.edits);
    array[DEPTH] = depth;
    array
}

fn assertion_bit(look: Look) -> u8 {
    match look {
        Look::Start | Look::StartLF | Look::StartCRLF => ASSERT_LINE_START,
        Look::End | Look::EndLF | Look::EndCRLF => ASSERT_LINE_END,
        Look::WordStartAscii | Look::WordStartUnicode => ASSERT_WORD_START,
        Look::WordEndAscii | Look::WordEndUnicode => ASSERT_WORD_END,
        Look::WordAscii | Look::WordUnicode => ASSERT_WORD_BOUNDARY,
        Look::WordAsciiNegate | Look::WordUnicodeNegate => ASSERT_NOT_WORD_BOUNDARY,
        _ => 0,
    }
}
