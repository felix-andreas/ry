//! Real native packages built against ry's headers: brio from the benchmark closure and the
//! purpose-written `rytest`, called through `.Call` with correct results, including under
//! collection stress, with PROTECT imbalance, and with errors unwinding through native frames.

#![cfg(unix)]

mod harness;

use {
    harness::*,
    std::{
        ffi::{c_char, c_int},
        path::PathBuf,
        process::Command,
        sync::OnceLock,
    },
};

#[test]
fn brio_built_against_ry_headers_reads_and_writes_files() {
    let r = r();
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    let library = BUILT.get_or_init(|| build_package("brio", Headers::Ry));
    r.load(library);
    brio_round_trip(&r);
    r.stress(true);
    brio_round_trip(&r);
}

/// C code sorts primitives by their type, as rlang's `is_primitive_lazy` does, so the inline
/// `TYPEOF` agrees with `typeof()` where ry calls a primitive the other way than GNU R.
#[test]
fn c_code_sees_the_types_gnu_r_gives_primitives() {
    const SPECIAL: c_int = 7;
    const BUILTIN: c_int = 8;
    let r = r();
    rytest(&r);
    for (names, code, kind) in [
        (
            &["log", "rep", "round", "signif", "call", "quote", "[", "if"][..],
            SPECIAL,
            "special",
        ),
        (
            &["(", "browser", "sum", "exp", "length", "+", "c"][..],
            BUILTIN,
            "builtin",
        ),
    ] {
        for name in names {
            let function = r.eval_expression(r.symbol(name)).expect(name);
            let types = r.call("rytest_types", &[function]).expect(name);
            assert_eq!(r.integers(types), vec![code; 2], "TYPEOF({name})");
            let shown = r.eval("typeof", &[(None, function)]).expect(name);
            assert_eq!(r.strings(shown), vec![Some(kind.into())], "typeof({name})");
        }
    }
}

#[test]
fn routines_return_correct_values() {
    let r = r();
    rytest(&r);
    let five = r.integer(5);
    let list = r
        .call("rytest_make_list", &[five])
        .expect("rytest_make_list");
    assert_eq!(r.type_of(list), VECSXP);
    assert_eq!(r.length(list), 5);
    assert_eq!(r.strings(r.element(list, 4)), vec![Some("item_5".into())]);
    let names = unsafe { (r.api().Rf_getAttrib)(list, r.data("R_NamesSymbol")) };
    assert_eq!(r.strings(names)[0], Some("n1".into()));
    // GNU R removes an attribute before it rejects NULL, so removing one from NULL succeeds.
    let removed = unsafe { (r.api().Rf_setAttrib)(r.nil(), r.data("R_NamesSymbol"), r.nil()) };
    assert_eq!(removed, r.nil());

    let matrix = r
        .call("rytest_matrix", &[r.integer(2), r.integer(3)])
        .expect("rytest_matrix");
    assert_eq!(r.integers(matrix), vec![2, 3, 1, 1]);

    // GNU R's `nrows` and `ncols` take the length and one column for anything without a
    // `dim`, `NULL` included, which is how xts's `rbind(x, NULL)` sizes the `NULL`. A data
    // frame has no `dim`, so it counts its columns as rows. The session has no base R, so the
    // values are built from primitives.
    let eval = |function: &str, arguments: &[Sexp]| {
        let arguments: Vec<(Option<&str>, Sexp)> =
            arguments.iter().map(|&argument| (None, argument)).collect();
        r.eval(function, &arguments).expect(function)
    };
    let sequence = |count: c_int| eval(":", &[r.integer(1), r.integer(count)]);
    let with_dim = |count: c_int, extents: &[c_int]| {
        let extents: Vec<Sexp> = extents.iter().map(|&extent| r.integer(extent)).collect();
        eval("dim<-", &[sequence(count), eval("c", &extents)])
    };
    let columns = eval("list", &[sequence(4), sequence(4)]);
    let data_frame = eval("class<-", &[columns, r.string("data.frame")]);
    for (name, value, extents) in [
        ("NULL", r.nil(), [0, 1]),
        ("1:5", sequence(5), [5, 1]),
        ("a string", r.string("a"), [1, 1]),
        ("list(1, 2, 3)", eval("list", &[r.real(1.0); 3]), [3, 1]),
        (
            "expression(1, 2)",
            eval("expression", &[r.real(1.0); 2]),
            [2, 1],
        ),
        ("a 2 x 3 matrix", with_dim(6, &[2, 3]), [2, 3]),
        ("a 2 x 3 x 4 array", with_dim(24, &[2, 3, 4]), [2, 3]),
        ("a one-dimensional array", with_dim(3, &[3]), [3, 1]),
        ("a data frame of two columns", data_frame, [2, 1]),
    ] {
        let result = r.call("rytest_extents", &[value]).expect(name);
        assert_eq!(r.integers(result), extents, "nrows and ncols of {name}");
    }
    let call = r.call_expression("f", &[(None, r.symbol("x"))]);
    let global = r.data("R_GlobalEnv");
    let function = r.eval_expression(r.symbol("sum")).expect("sum");
    for (name, value) in [
        ("a call", r.quote(call)),
        ("an environment", global),
        ("a function", function),
        ("a symbol", r.quote(r.symbol("a"))),
    ] {
        let error = r.call("rytest_extents", &[value]).expect_err(name);
        assert_eq!(error, "Error: object is not a matrix\n", "{name}");
    }

    let environment = r
        .call("rytest_environment", &[])
        .expect("rytest_environment");
    assert_eq!(r.integers(environment), vec![7, 0, 8, 1, 1]);

    let lookups = r.call("rytest_get_var", &[]).expect("rytest_get_var");
    assert_eq!(r.integers(lookups), vec![1, 1, 1, 1, 7, 1, 7]);
    let error = r
        .call("rytest_get_var_unbound", &[])
        .expect_err("an unbound name");
    assert_eq!(error, "Error: object 'rytest.unbound' not found\n");

    let error = r
        .call("rytest_null_eval", &[])
        .expect_err("a C NULL environment");
    assert_eq!(
        error,
        "Error: 'rho' cannot be C NULL: detected in C-level eval\n"
    );
    let outcomes = r
        .call("rytest_null_try_eval", &[])
        .expect("rytest_null_try_eval");
    assert_eq!(r.integers(outcomes), vec![0, 9, 1, 4]);
    let error = r
        .call("rytest_null_new_object", &[])
        .expect_err("a C NULL class definition");
    assert_eq!(
        error,
        "Error: C level NEW macro called with null class definition pointer\n"
    );

    let strings = r.call("rytest_strings", &[]).expect("rytest_strings");
    assert_eq!(
        r.strings(strings),
        vec![
            Some("caf\u{e9}".into()),
            Some("latin1".into()),
            Some("ascii".into()),
            Some("interned".into()),
            None,
            Some("trunc".into())
        ]
    );
    let error = r
        .call("rytest_embedded_nul", &[])
        .expect_err("an embedded NUL is an error");
    assert_eq!(error, "Error: embedded nul in string: 'a\\0b'\n");

    let callable = r
        .call("rytest_call_callable", &[r.real(21.0)])
        .expect("a registered C callable");
    assert_eq!(r.reals(callable), vec![42.0]);
    let error = r
        .call("rytest_missing_callable", &[])
        .expect_err("a missing callable");
    assert_eq!(
        error,
        "Error: function 'nothing' not provided by package 'nopkg'\n"
    );

    let arity = r
        .call("rytest_sum", &[])
        .expect_err("a registered arity is checked");
    assert!(
        arity.contains("Incorrect number of arguments (0), expecting 1 for 'rytest_sum'"),
        "{arity}"
    );
    let unknown = r
        .call("no_such_routine", &[])
        .expect_err("an unknown routine");
    assert_eq!(
        unknown,
        "Error in .Call(\"no_such_routine\") : \n  C symbol name \"no_such_routine\" not in load table\n"
    );
}

/// `FRAME` builds a pairlist that GNU R would find in the environment itself, so it must outlive
/// the handout window for as long as the native call runs.
#[test]
fn frame_snapshots_live_until_the_call_returns() {
    let r = r();
    rytest(&r);
    let value = r
        .call("rytest_frame_lifetime", &[r.integer(10_000)])
        .expect("rytest_frame_lifetime");
    assert_eq!(r.integers(value), vec![7]);
}

/// GNU R's number formatting API and the binding-cell and string-buffer entry points GNU R
/// exports without declaring them, as packages call them.
#[test]
fn formatting_and_variable_locations() {
    let r = r();
    rytest(&r);
    let results = r.call("rytest_api_extras", &[]).expect("rytest_api_extras");
    let results: Vec<String> = r.strings(results).into_iter().flatten().collect();
    assert_eq!(
        results,
        vec![
            "6 2 0 [  1.50]",
            "5 0 1 [1e-10]",
            "41 42 ry_extras_value 1",
            "1",
            "1 2 3 4",
            "grown 1",
            "  7  FALSE",
        ]
    );
}

#[test]
fn coercion_follows_r() {
    let r = r();
    rytest(&r);
    let texts = r.keep(unsafe { (r.api().Rf_allocVector)(STRSXP, 5) });
    for (index, text) in ["1.5", "  2e3 ", "abc", "NA", "0x1F"].iter().enumerate() {
        let element = unsafe {
            (r.api().Rf_mkCharLenCE)(text.as_ptr() as *const c_char, text.len() as c_int, 0)
        };
        unsafe { (r.api().SET_STRING_ELT)(texts, index as isize, element) };
    }
    let reals = r
        .call("rytest_coerce", &[texts, r.integer(REALSXP)])
        .expect("coerce to double");
    let values = r.reals(reals);
    assert_eq!(values[0], 1.5);
    assert_eq!(values[1], 2000.0);
    assert!(values[2].is_nan() && values[3].is_nan());
    assert_eq!(values[4], 31.0);
    assert_eq!(r.warnings(), vec!["NAs introduced by coercion".to_owned()]);

    let doubles = r.keep(unsafe { (r.api().Rf_allocVector)(REALSXP, 7) });
    unsafe { std::slice::from_raw_parts_mut((r.api().REAL)(doubles), 7) }.copy_from_slice(&[
        0.1,
        100000.0,
        123456.0,
        1.0 / 3.0,
        1e-5,
        -2.5,
        1e15,
    ]);
    let strings = r
        .call("rytest_coerce", &[doubles, r.integer(STRSXP)])
        .expect("coerce to character");
    assert_eq!(
        r.strings(strings),
        [
            "0.1",
            "1e+05",
            "123456",
            "0.333333333333333",
            "1e-05",
            "-2.5",
            "1e+15"
        ]
        .map(|text| Some(text.to_owned()))
        .to_vec()
    );
    let big = r.real(3e10);
    let integers = r
        .call("rytest_coerce", &[big, r.integer(INTSXP)])
        .expect("coerce to integer");
    assert_eq!(r.integers(integers), vec![i32::MIN]);
    assert!(
        r.warnings()
            .contains(&"NAs introduced by coercion to integer range".to_owned())
    );
}

#[test]
fn errors_unwind_through_native_frames() {
    let r = r();
    rytest(&r);
    let baseline_contexts = unsafe { (r.api().ry_context_depth)() };
    let baseline_depth = r.runtime_protect_depth();
    let message = r.string("inner");
    let error = r
        .call("rytest_error", &[message])
        .expect_err("Rf_error unwinds");
    assert_eq!(error, "Error: custom: inner\n");
    let error = r
        .call("rytest_errorcall", &[])
        .expect_err("Rf_errorcall unwinds");
    assert_eq!(error, "Error in f(1L) : boom\n");

    // An error two native frames deep: rytest_eval -> Rf_eval -> .Call -> rytest_error.
    let inner_call = r.call_expression(
        ".Call",
        &[(None, r.string("rytest_error")), (None, message)],
    );
    let inner = r.quote(inner_call);
    let global: Sexp = r.data("R_GlobalEnv");
    let error = r
        .call("rytest_eval", &[inner, global])
        .expect_err("a nested error reaches the outer call");
    let inner = inner_call;
    let inner = r.quote(inner);
    assert_eq!(error, "Error: custom: inner\n");

    // GNU R gives a foreign call a context of its own, which a traceback lists and
    // `sys.calls()` does not.
    let traceback = r.call_expression(
        ".Internal",
        &[(
            None,
            r.call_expression("traceback", &[(None, r.integer(0))]),
        )],
    );
    let calls = r
        .call("rytest_eval", &[r.quote(traceback), global])
        .expect("the calls on the stack");
    let calls = r.keep(unsafe { (r.api().Rf_coerceVector)(calls, VECSXP as u32) });
    assert_eq!(r.length(calls), 1, "only the foreign call is on the stack");
    let text = r.strings(r.element(calls, 0));
    assert!(
        text[0]
            .as_deref()
            .is_some_and(|line| line.starts_with(".Call(\"rytest_eval\"")),
        "{text:?}"
    );
    let sys_calls = r.call_expression(".Internal", &[(None, r.call_expression("sys.calls", &[]))]);
    let calls = r
        .call("rytest_eval", &[r.quote(sys_calls), global])
        .expect("sys.calls()");
    assert_eq!(r.type_of(calls), NILSXP);

    // A nested R error (stop) inside native code, stopped by R_tryEvalSilent in native code.
    let stop = r.call_expression("stop", &[(None, r.string("from stop"))]);
    let stop = r.quote(stop);
    let caught = r
        .call("rytest_try_eval", &[stop])
        .expect("R_tryEvalSilent stops the error");
    assert_eq!(r.strings(caught), vec![Some("Error: from stop\n".into())]);

    // A call whose argument cells are LANGSXP (`LCONS(fun, LCONS(arg, R_NilValue))`) still
    // passes its argument.
    let identity = r
        .eval_expression(r.symbol("identity"))
        .expect("identity is bound");
    let three = r.integer(3);
    let value = r
        .call("rytest_lcons_call", &[identity, three])
        .expect("the LCONS call evaluates");
    assert_eq!(r.integers(value), vec![3]);

    // R_ToplevelExec reports and stops the error, then returns FALSE.
    let toplevel = r
        .call("rytest_toplevel", &[inner])
        .expect("R_ToplevelExec returns");
    assert_eq!(r.integers(toplevel), vec![0]);
    assert!(
        String::from_utf8_lossy(&CONSOLE.lock().expect("console")).contains("Error: custom: inner")
    );
    let fine = r.call_expression("identity", &[(None, r.integer(3))]);
    let fine = r.quote(fine);
    assert_eq!(
        r.integers(r.call("rytest_toplevel", &[fine]).expect("toplevel")),
        vec![1]
    );

    // R_tryCatchError hands the handler the condition object.
    let handled = r
        .call("rytest_try_catch", &[inner])
        .expect("the handler's value");
    assert_eq!(
        r.strings(handled),
        vec![Some("caught: custom: inner".into())]
    );

    // R_UnwindProtect runs its cleanup with jump = TRUE and then continues the unwind.
    let before = r.integers(r.call("rytest_cleanup_state", &[]).expect("state"))[0];
    let error = r
        .call("rytest_unwind_protect", &[inner])
        .expect_err("the unwind continues");
    assert_eq!(error, "Error: custom: inner\n");
    assert_eq!(
        r.integers(r.call("rytest_cleanup_state", &[]).expect("state")),
        vec![before + 1, 1]
    );
    let value = r.call("rytest_unwind_protect", &[fine]).expect("no unwind");
    assert_eq!(r.integers(value), vec![3]);
    assert_eq!(
        r.integers(r.call("rytest_cleanup_state", &[]).expect("state")),
        vec![before + 2, 0]
    );

    // R_ExecWithCleanup runs the cleanup on both paths.
    r.call("rytest_exec_with_cleanup", &[inner])
        .expect_err("the error continues");
    r.call("rytest_exec_with_cleanup", &[fine])
        .expect("no error");
    assert_eq!(
        r.integers(r.call("rytest_cleanup_state", &[]).expect("state"))[0],
        before + 4
    );

    // C++ destructors run when the error unwinds through C++ frames, cpp11-style.
    let destructors = r.integers(r.call("rytest_destructor_count", &[]).expect("count"))[0];
    let error = r
        .call("rytest_cpp_unwind", &[inner])
        .expect_err("the error continues past C++");
    assert_eq!(error, "Error: custom: inner\n");
    assert_eq!(
        r.integers(r.call("rytest_destructor_count", &[]).expect("count"))[0],
        destructors + 1
    );

    assert_eq!(
        unsafe { (r.api().ry_context_depth)() },
        baseline_contexts,
        "every C context was popped"
    );
    assert_eq!(
        r.runtime_protect_depth(),
        baseline_depth,
        "every jump restored the PROTECT stack"
    );
}

#[test]
fn protect_imbalance_is_reported_and_repaired() {
    let r = r();
    rytest(&r);
    let depth = r.runtime_protect_depth();
    let value = r
        .call("rytest_protect_leak", &[])
        .expect("a leak is not an error");
    assert_eq!(r.integers(value), vec![1]);
    assert_eq!(
        r.runtime_protect_depth(),
        depth,
        "the leaked protections are dropped"
    );
    let warnings = r.warnings();
    let numbers: Vec<c_int> = warnings
        .first()
        .and_then(|warning| warning.strip_prefix("stack imbalance in '.Call', "))
        .map(|rest| {
            rest.split(" then ")
                .filter_map(|number| number.parse().ok())
                .collect()
        })
        .unwrap_or_default();
    assert!(
        matches!(numbers.as_slice(), [entry, exit] if exit - entry == 2),
        "{warnings:?}"
    );

    let error = r
        .call("rytest_unprotect_too_many", &[])
        .expect_err("unprotecting the caller's objects");
    assert_eq!(
        error,
        "Error: unprotect(): only 1 protected items, can't unprotect 2\n"
    );
    let error = r
        .call("rytest_protect_overflow", &[])
        .expect_err("the stack has a limit");
    assert_eq!(error, "Error: protect(): protection stack overflow\n");
    let error = r
        .call("rytest_protect_depth_error", &[])
        .expect_err("an error");
    assert_eq!(error, "Error: failing with three objects protected\n");
    assert_eq!(r.runtime_protect_depth(), depth);
}

#[test]
fn r_alloc_memory_is_released_on_return_and_on_error() {
    let r = r();
    rytest(&r);
    let baseline = unsafe { (r.api().ry_arena_bytes)() };
    let sum = r
        .call("rytest_r_alloc", &[r.integer(1000)])
        .expect("rytest_r_alloc");
    assert_eq!(r.reals(sum), vec![499500.0]);
    assert_eq!(
        unsafe { (r.api().ry_arena_bytes)() },
        baseline,
        "released when .Call returns"
    );
    let error = r
        .call("rytest_r_alloc_error", &[r.integer(100_000)])
        .expect_err("an error");
    assert_eq!(error, "Error: failing while holding R_alloc memory\n");
    assert_eq!(
        unsafe { (r.api().ry_arena_bytes)() },
        baseline,
        "released by the jump"
    );
}

#[test]
fn objects_survive_collection_and_finalizers_run() {
    let r = r();
    rytest(&r);
    for stress in [false, true] {
        r.stress(stress);
        let churn = r
            .call(
                "rytest_gc_churn",
                &[r.integer(if stress { 120 } else { 2000 })],
            )
            .expect("rytest_gc_churn");
        let n = if stress { 120.0 } else { 2000.0 };
        assert_eq!(r.reals(churn), vec![3.0 * n * (n - 1.0) / 2.0]);
        let temporaries = r
            .call("rytest_unprotected_temporaries", &[r.integer(500)])
            .expect("handle scope");
        assert_eq!(r.integers(r.element(temporaries, 0)), vec![42]);
        assert_eq!(
            r.strings(r.element(temporaries, 1)),
            vec![Some("kept".into())]
        );
    }
    r.stress(false);
    assert!(r.stats().major_collections > 0);

    let before = r.integers(r.call("rytest_finalized", &[]).expect("count"))[0];
    let pointer = r
        .call("rytest_external_ptr", &[r.integer(5)])
        .expect("an external pointer");
    assert_eq!(r.type_of(pointer), EXTPTRSXP);
    assert_eq!(
        r.integers(r.call("rytest_external_value", &[pointer]).expect("value")),
        vec![5]
    );
    unsafe { (r.api().ry_collect)(1) };
    assert_eq!(
        r.integers(r.call("rytest_finalized", &[]).expect("count"))[0],
        before,
        "still reachable"
    );
    // Drop the only reference: the harness's own protection of the pointer and its call.
    unsafe { (r.api().Rf_unprotect)(r.protected.get()) };
    r.protected.set(0);
    unsafe { (r.api().ry_collect)(1) };
    assert_eq!(
        r.integers(r.call("rytest_finalized", &[]).expect("count"))[0],
        before + 5
    );

    // A short loop keeps the dropped pointer among the call's recent handouts; a long one lets
    // the collection inside the call reclaim it, and with it the first pointer.
    let finalized = |r: &R| r.integers(r.call("rytest_finalized", &[]).expect("count"))[0];
    let before = finalized(&r);
    r.call("rytest_dropped_temporary", &[r.integer(100), r.integer(10)])
        .expect("a short loop");
    assert_eq!(finalized(&r), before, "a recent handout stays rooted");
    r.call("rytest_dropped_temporary", &[r.integer(1), r.integer(5000)])
        .expect("a long loop");
    assert_eq!(finalized(&r), before + 101, "old handouts are released");
}

/// Native code may permute the elements of a list or character vector through any element
/// pointer, read-only ones included, as data.table's `setcolorder` does with `memcpy` through
/// `DATAPTR_RO`. The collector remembers an old vector's young children per 128-element card, so
/// a young element moved from a dirty card onto a clean one must still be found by the next
/// minor collection, whose barrier check fails otherwise.
#[test]
fn element_pointers_keep_permuted_young_elements_alive() {
    let r = r();
    rytest(&r);
    let accessors = [
        "DATAPTR_RO",
        "(DATAPTR_RO)",
        "STRING_PTR_RO or VECTOR_PTR_RO",
        "DATAPTR_OR_NULL",
        "DATAPTR",
        "STRING_PTR or VECTOR_PTR",
    ];
    for kind in [VECSXP, STRSXP] {
        for (via, accessor) in accessors.iter().enumerate() {
            let vector = r.keep(unsafe { (r.api().Rf_allocVector)(kind, 300) });
            r.collect(true);
            let value = 1000 + via as c_int;
            r.call(
                "rytest_set_young",
                &[vector, r.integer(250), r.integer(value)],
            )
            .expect("the store");
            r.call("rytest_reverse_handles", &[vector, r.integer(via as c_int)])
                .expect("the permutation");
            r.verify(true);
            r.collect(false);
            r.collect(false);
            r.verify(false);
            let moved = 300 - 1 - 250;
            if kind == STRSXP {
                assert_eq!(
                    r.strings(vector)[moved],
                    Some(format!("young {value}")),
                    "a string moved through {accessor}"
                );
            } else {
                assert_eq!(
                    r.integers(r.element(vector, moved)),
                    vec![value],
                    "a list element moved through {accessor}"
                );
            }
        }
    }
}

#[test]
fn altrep_objects_dispatch_to_their_class() {
    let r = r();
    rytest(&r);
    let sequence = r
        .call("rytest_sequence", &[r.integer(10), r.integer(5)])
        .expect("an ALTREP sequence");
    assert_eq!(r.type_of(sequence), INTSXP);
    assert_eq!(r.length(sequence), 5);
    let info = r.call("rytest_sequence_info", &[sequence]).expect("info");
    assert_eq!(r.integers(info), vec![1, 0, 12, 1, 14, 1]);
    let sum = r
        .call("rytest_sum", &[sequence])
        .expect("INTEGER_RO on ALTREP");
    assert_eq!(r.reals(sum), vec![60.0]);
    let copy = r
        .call("rytest_duplicate", &[sequence])
        .expect("duplicate materializes");
    assert_eq!(r.integers(r.element(copy, 1)), vec![10, 11, 12, 13, 14]);
    let strings = r
        .call("rytest_coerce", &[sequence, r.integer(STRSXP)])
        .expect("coerce ALTREP");
    assert_eq!(r.strings(strings)[4], Some("14".into()));
}

#[test]
fn duplicate_and_identical() {
    let r = r();
    rytest(&r);
    let values = r.keep(unsafe { (r.api().Rf_allocVector)(REALSXP, 3) });
    unsafe { std::slice::from_raw_parts_mut((r.api().REAL)(values), 3) }
        .copy_from_slice(&[1.0, 2.0, 3.0]);
    let pair = r.call("rytest_duplicate", &[values]).expect("duplicate");
    assert_eq!(
        r.reals(r.element(pair, 0)),
        vec![1.0, 2.0, 3.0],
        "the original is untouched"
    );
    assert_eq!(r.reals(r.element(pair, 1)), vec![-1.0, 2.0, 3.0]);
    let same = r
        .call("rytest_identical", &[values, r.element(pair, 0)])
        .expect("identical");
    assert_eq!(r.integers(same), vec![1]);
    let different = r
        .call("rytest_identical", &[values, r.element(pair, 1)])
        .expect("identical");
    assert_eq!(r.integers(different), vec![0]);
}

#[test]
fn warnings_are_collected() {
    let r = r();
    rytest(&r);
    let value = r
        .call("rytest_warning", &[])
        .expect("a warning does not unwind");
    assert_eq!(r.integers(value), vec![1]);
    assert_eq!(r.warnings(), vec!["careful: 42".to_owned()]);
}

/// The generator against GNU R's own output for `set.seed(42)`.
#[test]
fn the_random_number_generator_matches_gnu_r() {
    let r = r();
    rytest(&r);
    unsafe { (r.api().ry_set_seed)(42) };
    let uniform = r.call("rytest_unif", &[r.integer(5)]).expect("unif_rand");
    unsafe { (r.api().ry_set_seed)(42) };
    let sample = r
        .call("rytest_sample", &[r.real(10.0), r.integer(8)])
        .expect("R_unif_index");
    let uniform = r.reals(uniform);
    let sample = r.integers(sample);
    if !gnu_r_available() {
        return;
    }
    let output = Command::new("Rscript")
        .args([
            "-e",
            "set.seed(42); cat(sprintf('%.17g', runif(5)), sep = '\\n'); set.seed(42); cat(sample.int(10, 8, replace = TRUE), sep = '\\n')",
        ])
        .output()
        .expect("Rscript");
    let expected: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_owned)
        .collect();
    let expected_uniform: Vec<f64> = expected[..5]
        .iter()
        .map(|line| line.parse().expect("a double"))
        .collect();
    let expected_sample: Vec<c_int> = expected[5..]
        .iter()
        .map(|line| line.parse().expect("an integer"))
        .collect();
    assert_eq!(uniform, expected_uniform);
    assert_eq!(sample, expected_sample);
}

/// Inputs GNU R accepts that ry once mishandled: escaped temporaries in the next collection, a
/// routine that returns C `NULL`, a non-list `CDR`, and `finally` when a handler raises.
#[test]
fn edge_cases_gnu_r_accepts() {
    let r = r();
    rytest(&r);
    r.call("rytest_escaped_temporary", &[])
        .expect("escaped temporaries");
    unsafe {
        (r.api().ry_collect)(0);
        (r.api().ry_collect)(0);
        (r.api().ry_collect)(1);
    }
    let value = r.call("rytest_return_null", &[]).expect("a NULL return");
    assert_eq!(value, r.nil());
    assert_eq!(
        r.warnings(),
        vec!["converting NULL pointer to R NULL".to_owned()]
    );
    let tail = r
        .call("rytest_setcdr_any", &[])
        .expect("SETCDR with a vector");
    assert_eq!(r.integers(tail), vec![2]);
    let left = r.call("rytest_remove_dim", &[]).expect("remove dim");
    assert_eq!(r.integers(left), vec![0], "removing dim drops dimnames");
    let late = r
        .call("rytest_dimnames_filled_late", &[])
        .expect("dimnames filled after setAttrib");
    assert_eq!(
        r.strings(late),
        vec![Some("c".to_owned()), Some("d".to_owned())]
    );
    let class_table = r
        .call("rytest_check_class_table", &[])
        .expect("R_check_class_etc on an empty-string-terminated table");
    assert_eq!(r.integers(class_table), vec![-1, 1]);
    let dim_names = r.call("rytest_named_dim", &[]).expect("a named dim");
    assert_eq!(
        r.strings(dim_names),
        vec![Some("x".to_owned()), Some("y".to_owned())]
    );
    let kept = r
        .call("rytest_dim_keeps_names", &[])
        .expect("names after setting dim");
    assert_eq!(
        r.strings(kept),
        ["a", "b", "c", "d"]
            .map(|name| Some(name.to_owned()))
            .to_vec()
    );
    // GNU R reads a string up to its first NUL, so text trimmed in place reads shorter.
    let trimmed = r
        .call("rytest_trim_in_place", &[r.string(" m / s ")])
        .expect("a string trimmed in place");
    let false_value = r.data("R_FalseValue");
    let substituted = r.eval_expression(r.call_expression(
        ".Internal",
        &[(
            None,
            r.call_expression(
                "sub",
                &[
                    (None, r.string("$")),
                    (None, r.string("!")),
                    (None, trimmed),
                    (None, false_value),
                    (None, r.data("R_TrueValue")),
                    (None, false_value),
                    (None, false_value),
                ],
            ),
        )],
    ));
    assert_eq!(
        r.strings(substituted.expect("sub on a string trimmed in place")),
        vec![Some("m / s!".to_owned())]
    );

    let message = r.string("inner");
    let inner = r.call_expression(
        ".Call",
        &[(None, r.string("rytest_error")), (None, message)],
    );
    let inner = r.quote(inner);
    let before = r.integers(r.call("rytest_cleanup_state", &[]).expect("state"))[0];
    let error = r
        .call("rytest_try_catch_failing_handler", &[inner])
        .expect_err("the handler's error continues");
    assert_eq!(error, "Error: from the handler\n");
    assert_eq!(
        r.integers(r.call("rytest_cleanup_state", &[]).expect("state"))[0],
        before + 1
    );
}

/// `R_maphashC` visits every entry it collected even when a callback removes the rest from the
/// table and forces a collection, so the later callbacks see the keys and values stored.
#[test]
fn hash_table_walk_keeps_unvisited_entries_alive() {
    let r = r();
    rytest(&r);
    r.call("rytest_maphash_fill", &[]).expect("fill");
    r.stress(true);
    let corrupt = r.call("rytest_maphash", &[]).expect("maphash");
    r.stress(false);
    assert_eq!(r.integers(corrupt), vec![0]);
    assert_eq!(r.runtime_protect_depth(), 0);
}

/// Package code's `malloc` buffers come from glibc, whose heap holds nothing else of ry's, so with
/// glibc's defaults freeing them shrank the heap and the next call faulted every page in again.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn freed_native_buffers_stay_resident() {
    let _r = r();
    const BUFFERS: usize = 8;
    const BYTES: usize = 64 << 10;
    let round = || {
        // SAFETY: each block is written within its length and freed once.
        unsafe {
            let blocks: Vec<*mut libc::c_void> =
                (0..BUFFERS).map(|_| libc::malloc(BYTES)).collect();
            for &block in &blocks {
                assert!(!block.is_null(), "malloc failed");
                std::ptr::write_bytes(block.cast::<u8>(), 1, BYTES);
            }
            for block in blocks {
                libc::free(block);
            }
        }
    };
    let faults = || {
        // SAFETY: `getrusage` fills the zeroed struct it is given.
        unsafe {
            let mut usage: libc::rusage = std::mem::zeroed();
            libc::getrusage(libc::RUSAGE_THREAD, &mut usage);
            usage.ru_minflt
        }
    };
    round();
    let before = faults();
    for _ in 0..50 {
        round();
    }
    let pages = (BUFFERS * BYTES / 4096) as libc::c_long;
    let faulted = faults() - before;
    assert!(
        faulted < pages,
        "50 rounds of {BUFFERS} freed {BYTES}-byte buffers faulted {faulted} pages"
    );
}
