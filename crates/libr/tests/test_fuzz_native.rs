//! Fuzzing the native boundary and the API against models. One generator nests every
//! non-local-exit construct native code can set up (Rf_eval, R_tryEval, R_ToplevelExec,
//! R_tryCatchError, R_UnwindProtect, R_ExecWithCleanup and a cpp11-style C++ unwind) around
//! values and errors, and checks the outcome, the cleanups that ran, and that every C context,
//! protection and `R_alloc` block was released. The other drives random API sequences under
//! collection pressure and checks every stored object against a model. Another changes a call
//! in place between repeated evaluations and checks each result against the tree walker's.
//! `FUZZ_ITERS` scales them all.

#![cfg(unix)]

mod harness;

use {
    harness::*,
    std::ffi::c_int,
    syntax::testing::{SplitMix64, for_each_seed},
};

#[derive(Clone, Debug)]
enum Expression {
    Value(c_int),
    Error(String),
    Eval(Box<Expression>),
    TryEval(Box<Expression>),
    Toplevel(Box<Expression>),
    TryCatch(Box<Expression>),
    UnwindProtect(Box<Expression>),
    ExecWithCleanup(Box<Expression>),
    CppUnwind(Box<Expression>),
}

#[derive(Clone, Debug, PartialEq)]
enum Outcome {
    Integer(c_int),
    Text(String),
    Logical(bool),
    Error(String),
}

#[derive(Default, Debug, PartialEq)]
struct Effects {
    cleanups: c_int,
    destructors: c_int,
}

fn generate(rng: &mut SplitMix64, depth: usize) -> Expression {
    if depth == 0 || rng.chance(1, 4) {
        return if rng.chance(1, 2) {
            Expression::Value(rng.below(1000) as c_int)
        } else {
            Expression::Error(format!("e{}", rng.below(100)))
        };
    }
    let inner = Box::new(generate(rng, depth - 1));
    match rng.below(7) {
        0 => Expression::Eval(inner),
        1 => Expression::TryEval(inner),
        2 => Expression::Toplevel(inner),
        3 => Expression::TryCatch(inner),
        4 => Expression::UnwindProtect(inner),
        5 => Expression::ExecWithCleanup(inner),
        _ => Expression::CppUnwind(inner),
    }
}

/// What R does with the expression.
fn model(expression: &Expression, effects: &mut Effects) -> Outcome {
    match expression {
        Expression::Value(value) => Outcome::Integer(*value),
        Expression::Error(message) => Outcome::Error(format!("custom: {message}")),
        Expression::Eval(inner) => model(inner, effects),
        Expression::TryEval(inner) => match model(inner, effects) {
            Outcome::Error(message) => Outcome::Text(format!("Error: {message}\n")),
            other => other,
        },
        Expression::Toplevel(inner) => {
            Outcome::Logical(!matches!(model(inner, effects), Outcome::Error(_)))
        }
        Expression::TryCatch(inner) => match model(inner, effects) {
            Outcome::Error(message) => Outcome::Text(format!("caught: {message}")),
            other => other,
        },
        Expression::UnwindProtect(inner) | Expression::ExecWithCleanup(inner) => {
            let outcome = model(inner, effects);
            effects.cleanups += 1;
            outcome
        }
        Expression::CppUnwind(inner) => {
            let outcome = model(inner, effects);
            effects.destructors += 1;
            outcome
        }
    }
}

/// The R call that evaluates the expression.
fn build(r: &R, expression: &Expression) -> Sexp {
    let wrap = |routine: &str, inner: &Expression, with_env: bool| {
        let quoted = r.quote(build(r, inner));
        let mut arguments = vec![(None, r.string(routine)), (None, quoted)];
        if with_env {
            arguments.push((None, r.data("R_GlobalEnv")));
        }
        r.call_expression(".Call", &arguments)
    };
    match expression {
        Expression::Value(value) => r.call_expression("identity", &[(None, r.integer(*value))]),
        Expression::Error(message) => r.call_expression(
            ".Call",
            &[(None, r.string("rytest_error")), (None, r.string(message))],
        ),
        Expression::Eval(inner) => wrap("rytest_eval", inner, true),
        Expression::TryEval(inner) => wrap("rytest_try_eval", inner, false),
        Expression::Toplevel(inner) => wrap("rytest_toplevel", inner, false),
        Expression::TryCatch(inner) => wrap("rytest_try_catch", inner, false),
        Expression::UnwindProtect(inner) => wrap("rytest_unwind_protect", inner, false),
        Expression::ExecWithCleanup(inner) => wrap("rytest_exec_with_cleanup", inner, false),
        Expression::CppUnwind(inner) => wrap("rytest_cpp_unwind", inner, false),
    }
}

fn observe(r: &R, value: Result<Sexp, String>) -> Outcome {
    match value {
        Err(message) => Outcome::Error(
            message
                .strip_prefix("Error: ")
                .unwrap_or(&message)
                .trim_end_matches('\n')
                .to_owned(),
        ),
        Ok(value) => match r.type_of(value) {
            INTSXP => Outcome::Integer(r.integers(value)[0]),
            LGLSXP => Outcome::Logical(r.integers(value)[0] != 0),
            STRSXP => Outcome::Text(r.strings(value)[0].clone().unwrap_or_default()),
            kind => panic!("an unexpected result of type {kind}"),
        },
    }
}

fn counters(r: &R) -> Effects {
    let cleanups = r.integers(r.call("rytest_cleanup_state", &[]).expect("cleanup state"))[0];
    let destructors = r.integers(r.call("rytest_destructor_count", &[]).expect("destructors"))[0];
    Effects {
        cleanups,
        destructors,
    }
}

#[test]
fn fuzz_nested_non_local_exits() {
    let r = r();
    rytest(&r);
    let contexts = unsafe { (r.api().ry_context_depth)() };
    let arena = unsafe { (r.api().ry_arena_bytes)() };
    for_each_seed(150, |seed| {
        let mut rng = SplitMix64(0x5eed ^ seed);
        let mark = r.protected.get();
        r.stress(seed % 10 == 9);
        let expression = generate(&mut rng, 5);
        let mut expected_effects = Effects::default();
        let expected = model(&expression, &mut expected_effects);
        let depth = r.runtime_protect_depth();
        let before = counters(&r);
        let call = build(&r, &expression);
        let outcome = observe(&r, r.eval_expression(call));
        r.stress(false);
        let after = counters(&r);
        let effects = Effects {
            cleanups: after.cleanups - before.cleanups,
            destructors: after.destructors - before.destructors,
        };
        assert_eq!(outcome, expected, "{expression:?}");
        assert_eq!(effects, expected_effects, "{expression:?}");
        assert_eq!(
            unsafe { (r.api().ry_context_depth)() },
            contexts,
            "{expression:?} left a C context"
        );
        assert_eq!(
            r.runtime_protect_depth(),
            depth,
            "{expression:?} left the PROTECT stack unbalanced"
        );
        assert_eq!(
            unsafe { (r.api().ry_arena_bytes)() },
            arena,
            "{expression:?} kept R_alloc memory"
        );
        r.release_to(mark);
    });
}

#[derive(Clone, Debug)]
enum Stored {
    Integers(Vec<c_int>),
    Text(Vec<u8>),
}

#[test]
fn fuzz_api_sequences_keep_objects_intact() {
    let r = r();
    rytest(&r);
    let names = r.data::<Sexp>("R_NamesSymbol");
    for_each_seed(12, |seed| {
        let mut rng = SplitMix64(seed);
        let mark = r.protected.get();
        r.stress(seed % 3 == 2);
        const SLOTS: usize = 16;
        let store = r.keep(unsafe { (r.api().Rf_allocVector)(VECSXP, SLOTS as isize) });
        let mut model: Vec<Option<Stored>> = vec![None; SLOTS];
        for _ in 0..120 {
            let slot = rng.below(SLOTS);
            match rng.below(6) {
                0 | 1 => {
                    let length = rng.below(40);
                    let values: Vec<c_int> = (0..length)
                        .map(|_| (rng.next_u64() as c_int).max(i32::MIN + 1))
                        .collect();
                    let vector = unsafe { (r.api().Rf_allocVector)(INTSXP, length as isize) };
                    unsafe {
                        std::slice::from_raw_parts_mut((r.api().INTEGER)(vector), length)
                            .copy_from_slice(&values);
                        (r.api().SET_VECTOR_ELT)(store, slot as isize, vector);
                    }
                    model[slot] = Some(Stored::Integers(values));
                }
                2 => {
                    let bytes: Vec<u8> = (0..rng.below(8))
                        .map(|_| b"abxy\xc3\xa9 "[rng.below(7)])
                        .collect();
                    let text = std::ffi::CString::new(bytes.clone()).expect("no NUL");
                    let vector = unsafe { (r.api().Rf_mkString)(text.as_ptr()) };
                    unsafe { (r.api().SET_VECTOR_ELT)(store, slot as isize, vector) };
                    model[slot] = Some(Stored::Text(bytes));
                }
                3 => {
                    // Character and back: integers survive the round trip exactly.
                    if let Some(Stored::Integers(values)) = &model[slot] {
                        let vector = r.element(store, slot);
                        let text =
                            r.keep(unsafe { (r.api().Rf_coerceVector)(vector, STRSXP as u32) });
                        let back = unsafe { (r.api().Rf_coerceVector)(text, INTSXP as u32) };
                        assert_eq!(&r.integers(back), values);
                        let copy = unsafe { (r.api().Rf_duplicate)(vector) };
                        assert_eq!(
                            unsafe { (r.api().R_compute_identical)(vector, copy, 16) },
                            1
                        );
                    }
                }
                4 => {
                    if let Some(Stored::Integers(values)) = &model[slot] {
                        let vector = r.element(store, slot);
                        let labels =
                            r.keep(unsafe { (r.api().Rf_coerceVector)(vector, STRSXP as u32) });
                        unsafe { (r.api().Rf_setAttrib)(vector, names, labels) };
                        let read = unsafe { (r.api().Rf_getAttrib)(vector, names) };
                        let expected: Vec<Option<String>> =
                            values.iter().map(|value| Some(value.to_string())).collect();
                        assert_eq!(r.strings(read), expected);
                    }
                }
                _ => unsafe { (r.api().ry_collect)((rng.below(3) == 0) as c_int) },
            }
            for (index, stored) in model.iter().enumerate() {
                let element = r.element(store, index);
                match stored {
                    None => assert_eq!(element, r.nil()),
                    Some(Stored::Integers(values)) => assert_eq!(&r.integers(element), values),
                    Some(Stored::Text(bytes)) => {
                        assert_eq!(
                            r.strings(element),
                            vec![Some(String::from_utf8_lossy(bytes).into_owned())]
                        );
                    }
                }
            }
        }
        r.stress(false);
        r.release_to(mark);
    });
}

/// A random object for the accessor comparison: every vector kind, ALTREP sequences, nested
/// lists and expression vectors, pairlists and calls with tags, and NULL.
fn random_object(r: &R, rng: &mut SplitMix64, depth: usize) -> Sexp {
    let length = rng.below(12);
    let choice = if depth == 0 {
        rng.below(8)
    } else {
        rng.below(11)
    };
    match choice {
        0 => r.nil(),
        1..=4 => {
            let kind = [LGLSXP, INTSXP, REALSXP, RAWSXP][choice - 1];
            let vector = r.keep(unsafe { (r.api().Rf_allocVector)(kind, length as isize) });
            unsafe {
                match kind {
                    REALSXP => std::slice::from_raw_parts_mut((r.api().REAL)(vector), length)
                        .iter_mut()
                        .for_each(|value| *value = f64::from_bits(rng.next_u64())),
                    RAWSXP => std::slice::from_raw_parts_mut((r.api().RAW)(vector), length)
                        .iter_mut()
                        .for_each(|value| *value = rng.next_u64() as u8),
                    _ => std::slice::from_raw_parts_mut((r.api().INTEGER)(vector), length)
                        .iter_mut()
                        .for_each(|value| *value = rng.next_u64() as c_int),
                }
            }
            vector
        }
        5 => {
            let vector = r.keep(unsafe { (r.api().Rf_allocVector)(STRSXP, length as isize) });
            for index in 0..length {
                let element = if rng.chance(1, 5) {
                    r.data("R_NaString")
                } else {
                    let bytes: Vec<u8> = (0..rng.below(6))
                        .map(|_| b"abz\xc3\xa9 "[rng.below(6)])
                        .collect();
                    unsafe {
                        (r.api().Rf_mkCharLenCE)(bytes.as_ptr().cast(), bytes.len() as c_int, 1)
                    }
                };
                unsafe { (r.api().SET_STRING_ELT)(vector, index as isize, element) };
            }
            vector
        }
        6 => {
            const CPLXSXP: c_int = 15;
            let vector = r.keep(unsafe { (r.api().Rf_allocVector)(CPLXSXP, length as isize) });
            let parts = unsafe { (r.api().DATAPTR)(vector) }.cast::<f64>();
            for index in 0..2 * length {
                unsafe { *parts.add(index) = f64::from_bits(rng.next_u64()) };
            }
            vector
        }
        7 => r.keep(
            r.call(
                "rytest_sequence",
                &[
                    r.integer(rng.below(100) as c_int),
                    r.integer(length as c_int),
                ],
            )
            .expect("an ALTREP sequence"),
        ),
        8 | 9 => {
            const EXPRSXP: c_int = 20;
            let kind = if choice == 8 { VECSXP } else { EXPRSXP };
            let list = r.keep(unsafe { (r.api().Rf_allocVector)(kind, length as isize) });
            for index in 0..length {
                let element = random_object(r, rng, depth - 1);
                unsafe { (r.api().SET_VECTOR_ELT)(list, index as isize, element) };
            }
            list
        }
        _ => {
            let mut cells = r.nil();
            for position in (0..length.max(1)).rev() {
                let value = random_object(r, rng, depth - 1);
                cells = r.keep(unsafe {
                    if position == 0 && choice == 10 {
                        (r.api().Rf_lcons)(r.symbol("f"), cells)
                    } else {
                        (r.api().Rf_cons)(value, cells)
                    }
                });
                if rng.chance(1, 2) {
                    unsafe { (r.api().SET_TAG)(cells, r.symbol(&format!("t{position}"))) };
                }
            }
            cells
        }
    }
}

/// The inline accessors in `Rinternals.h` read the object header directly, so they must agree
/// with the libR functions on every object, including the ones they hand back to libR.
#[test]
fn fuzz_inline_accessors_agree_with_libr() {
    let r = r();
    rytest(&r);
    for_each_seed(400, |seed| {
        let mut rng = SplitMix64(0xacce55 ^ seed);
        let mark = r.protected.get();
        let object = random_object(&r, &mut rng, 3);
        let disagreement = r
            .call("rytest_accessor_agreement", &[r.quote(object)])
            .expect("the comparison runs");
        assert_eq!(
            r.strings(disagreement),
            vec![Some(String::new())],
            "seed {seed}: the inline accessor disagrees with libR"
        );
        r.release_to(mark);
    });
}

/// Closures an R function defines while its frame keeps its variables in slots, so the
/// closure's environment is made only when something reads it. Native code reads it through
/// `CLOENV` while the frame runs, keeps the closure past the frame's return with
/// `R_PreserveObject` and calls it later, or gets it back as the function's value, and the
/// frame assigns the variable again after making the closure. Native code must see the frame's
/// bindings as they are at each moment.
#[test]
fn fuzz_native_code_reads_closures_over_slot_frames() {
    let r = r_with_base();
    rytest(&r);
    let parsed = r
        .eval(
            "parse",
            &[(
                Some("text"),
                r.string("closure_case_call <- function(f) f()"),
            )],
        )
        .expect("the helper parses");
    r.eval("eval", &[(None, parsed)])
        .expect("the helper defines");
    for_each_seed(80, |seed| {
        let mut rng = SplitMix64(0xc105e ^ seed);
        let mark = r.protected.get();
        r.stress(seed % 10 == 9);
        let (start, factor, step) = (rng.below(50), 1 + rng.below(9), 1 + rng.below(20));
        let read = rng.chance(1, 2);
        let keep = rng.chance(1, 2);
        let returned = rng.chance(1, 3);
        let name = format!("closure_case_{seed}");
        let mut body = format!("  v <- a + {start}L\n  g <- function() v * {factor}L\n");
        if read {
            body += "  seen <- .Call(\"rytest_closure_lookup\", g, \"v\")\n";
        } else {
            body += "  seen <- NULL\n";
        }
        if keep {
            body += "  .Call(\"rytest_keep_callback\", g)\n";
        }
        body += &format!("  v <- v + {step}L\n");
        body += if returned { "  g\n" } else { "  seen\n" };
        let source = format!("{name} <- function(a) {{\n{body}}}\n");
        let parsed = r
            .eval("parse", &[(Some("text"), r.string(&source))])
            .expect("the case parses");
        r.eval("eval", &[(None, parsed)]).expect("the case defines");
        for round in 0..4 {
            let argument = round as c_int;
            let value = r
                .eval(&name, &[(None, r.integer(argument))])
                .unwrap_or_else(|message| panic!("seed {seed}: {message}\n{source}"));
            let defined = argument + start as c_int;
            let final_value = (defined + step as c_int) * factor as c_int;
            if returned {
                let called = r.eval("closure_case_call", &[(None, value)]);
                assert_eq!(
                    called.map(|value| r.integers(value)),
                    Ok(vec![final_value]),
                    "seed {seed}, round {round}: the returned closure\n{source}"
                );
            } else if read {
                assert_eq!(
                    r.integers(value),
                    vec![defined],
                    "seed {seed}, round {round}: CLOENV during the call\n{source}"
                );
            } else {
                assert_eq!(r.type_of(value), 0, "seed {seed}, round {round}\n{source}");
            }
            if keep {
                let called = r
                    .call("rytest_run_callback", &[])
                    .expect("the callback runs");
                assert_eq!(
                    r.integers(called),
                    vec![final_value],
                    "seed {seed}, round {round}: the kept callback\n{source}"
                );
            }
        }
        r.stress(false);
        r.release_to(mark);
    });
}

/// Native code preserves an unforced promise it read from a variable of a running call's
/// environment and forces it after the call returned. Nothing counted holds the promise then,
/// so only `R_PreserveObject` says the environment it evaluates in must outlive the frame.
#[test]
fn native_code_forces_a_kept_promise_after_its_slot_frame_returned() {
    let r = r_with_base();
    rytest(&r);
    let source = "kept_promise_case <- function(a) {\n  \
                  delayedAssign(\"lazy\", a + 1L)\n  \
                  .Call(\"rytest_keep_promise\", environment(), \"lazy\")\n\
                  }\n";
    let parsed = r
        .eval("parse", &[(Some("text"), r.string(source))])
        .expect("the case parses");
    r.eval("eval", &[(None, parsed)]).expect("the case defines");
    for round in 0..4 {
        r.stress(round % 2 == 1);
        let kind = r
            .eval("kept_promise_case", &[(None, r.integer(round))])
            .expect("the case runs");
        assert_eq!(
            r.integers(kind),
            vec![5],
            "round {round}: the variable holds a promise"
        );
        let forced = r
            .call("rytest_force_promise", &[])
            .expect("the promise forces");
        assert_eq!(r.integers(forced), vec![round + 1], "round {round}");
    }
    r.stress(false);
}

/// A forced promise shows C code no environment (`PRENV` is `NULL`) and no gp bit beyond GNU R's
/// `PRSEEN`, as in GNU R: an argument that compiled argument code fills, one passed in `...`, and
/// one a callee of the argument's code looks up in the frame being called (`exists`), which
/// detaches the reference while it is being forced.
#[test]
fn native_code_sees_a_forced_argument_as_gnu_r_does() {
    let r = r_with_base();
    rytest(&r);
    r.eval_text(
        "forced_fields_running <- function(x) { x; .Call(\"rytest_promise_fields\", environment(), \"x\") }\n\
         forced_fields_caller <- function(i) forced_fields_running(i + 1L)\n\
         forced_fields_dots <- function(...) { ..1; .Call(\"rytest_promise_fields\", environment(), \"...\") }\n\
         forced_fields_dots_caller <- function(i) forced_fields_dots(i + 1L)\n\
         forced_fields_frames <- NULL\n\
         forced_fields_detached <- function(x) { y <- x; z <- x + 1L; NULL }\n\
         forced_fields_frames_of <- function(i) {\n\
             forced_fields_frames <<- sys.frames()\n\
             stopifnot(exists(\"x\", forced_fields_frames[[length(forced_fields_frames) - 1L]], inherits = FALSE))\n\
             i + 1L\n\
         }\n\
         forced_fields_detaching <- function(i) forced_fields_detached(forced_fields_frames_of(i))",
    )
    .expect("the case defines");
    // The callers compile at their second call, so the later rounds take tier 0's paths.
    for round in 0..4 {
        let running = r
            .eval("forced_fields_caller", &[(None, r.integer(round))])
            .expect("the running case runs");
        assert_eq!(r.integers(running), vec![5, 0, 0], "round {round}: running");
        let dots = r
            .eval("forced_fields_dots_caller", &[(None, r.integer(round))])
            .expect("the dots case runs");
        assert_eq!(r.integers(dots), vec![5, 0, 0], "round {round}: dots");
        r.eval("forced_fields_detaching", &[(None, r.integer(round))])
            .expect("the detaching case runs");
        let detached = r
            .eval_text(
                "frames <- forced_fields_frames\n\
                 .Call(\"rytest_promise_fields\", frames[[length(frames) - 1L]], \"x\")",
            )
            .expect("the detached promise reads");
        assert_eq!(
            r.integers(detached),
            vec![5, 0, 0],
            "round {round}: detached"
        );
    }
}

/// Native code evaluates one call object many times, as data.table evaluates a grouped `j`, and
/// changes it in place between evaluations the ways C code can: `SETCADR` of an argument or of
/// a nested call, a write through `INTEGER()` into a constant, an argument cell retyped to
/// `LANGSXP` as `LCONS` builds it, a different function, and a rebound variable. The call
/// compiles from its third evaluation, so each result is checked against the tree walker's
/// result for a fresh duplicate, which is evaluated once and never compiles.
#[test]
fn fuzz_native_code_reevaluates_a_changing_call() {
    let r = r_with_base();
    r.eval_text(
        "native_eval_pick <- function(x, y) if (length(x) > 1L) x[2L] + y else x - y\n\
         native_eval_a <- 3L\nnative_eval_b <- c(1L, 2L, 3L)",
    )
    .expect("the helpers define");
    for_each_seed(60, |seed| {
        let mut rng = SplitMix64(0xe7a1 ^ seed);
        let mark = r.protected.get();
        r.stress(seed % 10 == 9);
        // A call that changed shape three times runs on the walker for good, so each seed takes
        // several calls through a few steps each, and most steps leave the shape alone.
        for round in 0..6 {
            let call = random_call(&r, &mut rng, 3);
            for step in 0..8 {
                change_call(&r, &mut rng, call);
                for _ in 0..1 + rng.below(4) {
                    let fresh = r.keep(unsafe { (r.api().Rf_duplicate)(call) });
                    let expected = r.eval_expression(fresh);
                    let actual = r.eval_expression(call);
                    let agree = match (&expected, &actual) {
                        (Ok(expected), Ok(actual)) => unsafe {
                            (r.api().R_compute_identical)(*expected, *actual, 16) != 0
                        },
                        (Err(expected), Err(actual)) => expected == actual,
                        _ => false,
                    };
                    assert!(
                        agree,
                        "seed {seed}, call {round}, step {step}: the walker gave {} and the \
                         evaluated call {}",
                        describe(&r, &expected),
                        describe(&r, &actual)
                    );
                }
            }
        }
        r.stress(false);
        r.release_to(mark);
    });
}

const LANGSXP: c_int = 6;
const FUNCTIONS: [&str; 6] = ["+", "-", "*", "c", "max", "native_eval_pick"];

/// One in-place change to `call` or to the variables it reads, or none.
fn change_call(r: &R, rng: &mut SplitMix64, call: Sexp) {
    let api = r.api();
    let cells = argument_cells(r, call);
    let cell = cells[rng.below(cells.len())];
    let value = unsafe { (api.CAR)(cell) };
    match rng.below(16) {
        0 => {
            let leaf = random_leaf(r, rng);
            unsafe { (api.SETCAR)(cell, leaf) };
        }
        1 => {
            let nested = random_call(r, rng, 1);
            unsafe { (api.SETCAR)(cell, nested) };
        }
        2..=4 if unsafe { (api.TYPEOF)(value) } == INTSXP => {
            let length = unsafe { (api.XLENGTH)(value) } as usize;
            let index = rng.below(length);
            unsafe { *(api.INTEGER)(value).add(index) = rng.below(50) as c_int };
        }
        5 => unsafe { (api.SET_TYPEOF)(cell, LANGSXP as u32) },
        6 => {
            let function = r.symbol(FUNCTIONS[rng.below(FUNCTIONS.len())]);
            unsafe { (api.SETCAR)(call, function) };
        }
        7..=10 => {
            let name = r.symbol("native_eval_a");
            let value = r.integer(rng.below(20) as c_int);
            let assignment = r.call_expression("<-", &[(None, name), (None, value)]);
            r.eval_expression(assignment).expect("the assignment runs");
        }
        _ => {}
    }
}

/// A call to one of [`FUNCTIONS`] with two arguments, each a leaf or, above depth zero, a call.
fn random_call(r: &R, rng: &mut SplitMix64, depth: usize) -> Sexp {
    let mut arguments = Vec::new();
    for _ in 0..2 {
        let argument = if depth > 0 && rng.chance(1, 3) {
            random_call(r, rng, depth - 1)
        } else {
            random_leaf(r, rng)
        };
        arguments.push((None, argument));
    }
    r.call_expression(FUNCTIONS[rng.below(FUNCTIONS.len())], &arguments)
}

/// An integer scalar, a three-element integer vector, or a variable.
fn random_leaf(r: &R, rng: &mut SplitMix64) -> Sexp {
    match rng.below(4) {
        0 => r.integer(rng.below(100) as c_int),
        1 => {
            let vector = r.keep(unsafe { (r.api().Rf_allocVector)(INTSXP, 3) });
            for index in 0..3 {
                unsafe { *(r.api().INTEGER)(vector).add(index) = rng.below(100) as c_int };
            }
            vector
        }
        2 => r.symbol("native_eval_a"),
        _ => r.symbol("native_eval_b"),
    }
}

/// The argument cells of `call` and of every call nested in its arguments.
fn argument_cells(r: &R, call: Sexp) -> Vec<Sexp> {
    let api = r.api();
    let mut cells = Vec::new();
    let mut cell = unsafe { (api.CDR)(call) };
    while cell != r.nil() {
        cells.push(cell);
        let value = unsafe { (api.CAR)(cell) };
        if unsafe { (api.TYPEOF)(value) } == LANGSXP {
            cells.extend(argument_cells(r, value));
        }
        cell = unsafe { (api.CDR)(cell) };
    }
    cells
}

fn describe(r: &R, outcome: &Result<Sexp, String>) -> String {
    match outcome {
        Ok(value) if r.type_of(*value) == INTSXP => format!("{:?}", r.integers(*value)),
        Ok(value) => format!("a value of type {}", r.type_of(*value)),
        Err(message) => format!("the error {message:?}"),
    }
}
