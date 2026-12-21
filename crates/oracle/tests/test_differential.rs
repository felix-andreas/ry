//! Differential fuzzing of ry's runtime: random programs from `oracle::fuzz` run under GNU R,
//! under ry's tier-0 interpreter (`RY_JIT=off`) and with every body compiled (`RY_JIT=stress`),
//! and all three must agree on stdout, messages, warnings, errors and the last value. A smaller
//! pass runs the same programs under collection stress and compares them with ry unstressed.
//!
//! The seeds start at `FUZZ_SEED` (default 0) and `FUZZ_ITERS` sets how many run. Both passes
//! skip when GNU R or ry's runtime (`target/debug/ry` with `libR.so` beside it) is missing, so
//! build them first with `cargo build -p ry-lang -p libr`.

use {
    oracle::{
        Engine, EngineError, ProcessEngine,
        corpus::{
            Snippet, check_corpus_seed, load_corpus, render_corpus_divergences, split_snippets,
        },
        fuzz::{
            MEMORY_LIMIT, ProgramKind, SeedReport, check_seed, compare_engines,
            format_numbers_program, frame_preamble, frame_regression_programs,
            native_helpers_program, parse_data_program, program, render_divergences,
            sprintf_program, trace_back_program,
        },
        gnu_r_available,
        reduce::{Effort, Signature, reduce_divergence},
        ry_runtime_available,
    },
    std::{
        path::{Path, PathBuf},
        time::{Duration, Instant},
    },
    syntax::testing::{fuzz_iterations, fuzz_seeds},
};

/// A debug build runs a fuzz program in a few seconds, so a run this long is a hang.
const TIMEOUT: Duration = Duration::from_secs(120);
/// GNU R's limit on a corpus mutant. A debug build of ry runs a tight loop about 25 times slower
/// than GNU R, so a mutant GNU R needs longer for (a loop bound turned into
/// `.Machine$integer.max`) cannot finish under ry within [`TIMEOUT`] and is not compared.
const REFERENCE_TIMEOUT: Duration = Duration::from_secs(4);
/// Corpus mutants once reported as runaways, each a case file, the index of its snippet and the
/// seed whose mutation of that snippet is run, whichever snippet the seed picks in the whole
/// corpus. Seed 10 bounds a loop by `.Machine$integer.max`, which GNU R needs about 40 seconds
/// for, so the mutant is not compared.
const CORPUS_REGRESSIONS: &[(&str, usize, u64)] =
    &[("environments__first_call_of_a_loop.R", 0, 10)];
/// Collecting on every allocation makes a fuzz program take up to a few minutes on a busy machine.
const TORTURE_TIMEOUT: Duration = Duration::from_secs(900);
/// Seeds outside the default range whose programs once diverged, run on every pass:
/// 24 reported an unbound variable against the wrong call once a closure ran compiled, and 9571
/// read a freed argument reference after a collection landed between detaching it from the pool
/// and binding it into `str`'s frame.
const REGRESSION_SEEDS: &[u64] = &[24, 9571];

#[test]
fn programs_are_deterministic() {
    for seed in 0..64 {
        assert_eq!(
            program(seed),
            program(seed),
            "seed {seed} generated two programs"
        );
    }
    assert_ne!(program(0), program(1));
}

#[test]
fn fuzz_programs_agree_across_tiers() {
    if !gnu_r_available() {
        eprintln!("skipped: GNU R is not installed");
        return;
    }
    if !ry_runtime_available() {
        eprintln!("skipped: ry's runtime is not built; run `cargo build -p ry-lang -p libr`");
        return;
    }
    let gnu_r = ProcessEngine::gnu_r()
        .with_timeout(TIMEOUT)
        .with_memory_limit(MEMORY_LIMIT)
        .observing();
    let tier0 = ProcessEngine::ry_tier0()
        .with_timeout(TIMEOUT)
        .with_memory_limit(MEMORY_LIMIT)
        .observing();
    let jit = ProcessEngine::ry_jit()
        .with_timeout(TIMEOUT)
        .with_memory_limit(MEMORY_LIMIT)
        .observing();
    let mut reports = run_seeds(&gnu_r, &[&tier0, &jit], fuzz_iterations(8));
    // A generator that drifts into erroring early would compare almost nothing, so most
    // programs must run to the end under GNU R.
    let completed = reports
        .iter()
        .filter(|report| report.reference.errors.is_empty())
        .count();
    assert!(
        completed * 10 >= reports.len() * 6,
        "only {completed} of {} programs ran without an error under GNU R",
        reports.len()
    );
    let directory = scratch_directory();
    for &seed in REGRESSION_SEEDS {
        reports.push(
            check_seed(
                ProgramKind::Grammar,
                seed,
                &gnu_r,
                &[&tier0, &jit],
                &directory,
            )
            .unwrap_or_else(|error| panic!("seed {seed}: {} failed: {error}", gnu_r.name())),
        );
    }
    std::fs::remove_dir_all(&directory).expect("remove the fuzz scratch directory");
    assert_agree(&reports);
}

/// A metamorphic program compares its own forms and prints `DIFFERENT` for one that disagrees,
/// so it needs no GNU R: no form may disagree under the interpreter, and compiled code must
/// give the interpreter's values, conditions and printed text.
#[test]
fn fuzz_metamorphic_forms_agree_across_tiers() {
    if !ry_runtime_available() {
        eprintln!("skipped: ry's runtime is not built; run `cargo build -p ry-lang -p libr`");
        return;
    }
    let tier0 = ProcessEngine::ry_tier0()
        .with_timeout(TIMEOUT)
        .with_memory_limit(MEMORY_LIMIT)
        .observing();
    let jit = ProcessEngine::ry_jit()
        .with_timeout(TIMEOUT)
        .with_memory_limit(MEMORY_LIMIT)
        .observing();
    let reports = run_kind(
        ProgramKind::Metamorphic,
        &tier0,
        &[&jit],
        fuzz_iterations(8),
    );
    let disagreeing: Vec<String> = reports
        .iter()
        .filter(|report| report.reference.stdout.contains("DIFFERENT"))
        .map(|report| {
            format!(
                "metamorphic seed {} under {}:\n{}\nprogram: cargo run -q -p oracle -- fuzz --kind metamorphic --seed {} --print",
                report.seed,
                tier0.name(),
                report
                    .reference
                    .stdout
                    .lines()
                    .filter(|line| line.contains("DIFFERENT"))
                    .collect::<Vec<_>>()
                    .join("\n"),
                report.seed
            )
        })
        .collect();
    assert!(
        disagreeing.is_empty(),
        "forms that must agree differ:\n{}",
        disagreeing.join("\n")
    );
    assert_agree(&reports);
}

/// The builtins programs call a few hundred base functions on the value zoo. Without GNU R the
/// values prove nothing, but every call must return or signal an R error under the interpreter,
/// and compiled code must agree with it.
#[test]
fn fuzz_builtins_agree_across_tiers() {
    if !ry_runtime_available() {
        eprintln!("skipped: ry's runtime is not built; run `cargo build -p ry-lang -p libr`");
        return;
    }
    let tier0 = ProcessEngine::ry_tier0()
        .with_timeout(TIMEOUT)
        .with_memory_limit(MEMORY_LIMIT)
        .observing();
    let jit = ProcessEngine::ry_jit()
        .with_timeout(TIMEOUT)
        .with_memory_limit(MEMORY_LIMIT)
        .observing();
    assert_agree(&run_kind(
        ProgramKind::Builtins,
        &tier0,
        &[&jit],
        fuzz_iterations(8),
    ));
}

/// The api programs call functions from the table of everything base, stats and utils export
/// with arguments of any type. No call may crash or hang the interpreter, and compiled code must
/// agree with it; `just fuzz-kind api` compares the same programs with GNU R.
#[test]
fn fuzz_api_calls_agree_across_tiers() {
    if !ry_runtime_available() {
        eprintln!("skipped: ry's runtime is not built; run `cargo build -p ry-lang -p libr`");
        return;
    }
    let prepare = |engine: ProcessEngine| {
        engine
            .with_timeout(TIMEOUT)
            .with_memory_limit(MEMORY_LIMIT)
            .observing()
    };
    let tier0 = prepare(ProcessEngine::ry_tier0());
    let jit = prepare(ProcessEngine::ry_jit());
    assert_agree(&run_kind(
        ProgramKind::Api,
        &tier0,
        &[&jit],
        fuzz_iterations(8),
    ));
}

/// The io programs write zoo values with one writer and read the file with several readers.
/// No round trip may crash or hang the interpreter, and compiled code must agree with it;
/// `just fuzz-kind io` compares the same programs with GNU R.
#[test]
fn fuzz_io_round_trips_agree_across_tiers() {
    if !ry_runtime_available() {
        eprintln!("skipped: ry's runtime is not built; run `cargo build -p ry-lang -p libr`");
        return;
    }
    let prepare = |engine: ProcessEngine| {
        engine
            .with_timeout(TIMEOUT)
            .with_memory_limit(MEMORY_LIMIT)
            .observing()
    };
    let tier0 = prepare(ProcessEngine::ry_tier0());
    let jit = prepare(ProcessEngine::ry_jit());
    assert_agree(&run_kind(
        ProgramKind::Io,
        &tier0,
        &[&jit],
        fuzz_iterations(8),
    ));
}

/// The language programs call closures built from promises, frames, conditions, dispatch and
/// quoted code one, a few and sixty times. No call may crash or hang the interpreter, and
/// compiled code must agree with it; `just fuzz-kind language` compares the same programs with
/// GNU R.
#[test]
fn fuzz_language_constructs_agree_across_tiers() {
    if !ry_runtime_available() {
        eprintln!("skipped: ry's runtime is not built; run `cargo build -p ry-lang -p libr`");
        return;
    }
    let prepare = |engine: ProcessEngine| {
        engine
            .with_timeout(TIMEOUT)
            .with_memory_limit(MEMORY_LIMIT)
            .observing()
    };
    let tier0 = prepare(ProcessEngine::ry_tier0());
    let jit = prepare(ProcessEngine::ry_jit());
    assert_agree(&run_kind(
        ProgramKind::Language,
        &tier0,
        &[&jit],
        fuzz_iterations(8),
    ));
}

/// Perturbed programs: a grammar, metamorphic or language program with statements inserted into
/// its function bodies that never run or have no effect on the result. They change what the
/// compiler sees (slots, constants, branch targets) and nothing else, so compiled code must
/// agree with the interpreter; `just fuzz-kind perturbed` compares the same programs with GNU R.
#[test]
fn fuzz_perturbed_programs_agree_across_tiers() {
    if !ry_runtime_available() {
        eprintln!("skipped: ry's runtime is not built; run `cargo build -p ry-lang -p libr`");
        return;
    }
    let prepare = |engine: ProcessEngine| {
        engine
            .with_timeout(TIMEOUT)
            .with_memory_limit(MEMORY_LIMIT)
            .observing()
    };
    let tier0 = prepare(ProcessEngine::ry_tier0());
    let jit = prepare(ProcessEngine::ry_jit());
    assert_agree(&run_kind(
        ProgramKind::Perturbed,
        &tier0,
        &[&jit],
        fuzz_iterations(8),
    ));
}

/// Frame programs: DataFrame verb chains under ry against the base-R model of their documented
/// contract that the program's prelude defines under GNU R, plus the fixed programs that pin
/// column names equal to a verb's formals and R's `%%` and `%/%` edge cases.
#[test]
fn fuzz_frame_queries_match_their_model() {
    if !gnu_r_available() || !ry_runtime_available() {
        eprintln!("skipped: GNU R or ry's runtime is not available");
        return;
    }
    let gnu_r = ProcessEngine::gnu_r()
        .with_timeout(TIMEOUT)
        .with_memory_limit(MEMORY_LIMIT)
        .observing();
    let tier0 = ProcessEngine::ry_tier0()
        .with_timeout(TIMEOUT)
        .with_memory_limit(MEMORY_LIMIT)
        .observing();
    let jit = ProcessEngine::ry_jit()
        .with_timeout(TIMEOUT)
        .with_memory_limit(MEMORY_LIMIT)
        .observing();
    let reports = run_kind(
        ProgramKind::Frame,
        &gnu_r,
        &[&tier0, &jit],
        fuzz_iterations(8),
    );
    // A model or a generator that drifts into failing would compare only the word "error".
    let (lines, failed) = reports
        .iter()
        .flat_map(|report| report.reference.stdout.lines())
        .fold((0, 0), |(lines, failed), line| {
            (lines + 1, failed + usize::from(line == "error"))
        });
    assert!(
        failed * 4 <= lines,
        "{failed} of {lines} lines GNU R printed for frame programs are errors"
    );
    assert_agree(&reports);
    let directory = scratch_directory();
    for (index, source) in frame_regression_programs().iter().enumerate() {
        let path = directory.join(format!("frame_regression_{index}.R"));
        std::fs::write(&path, source).expect("write the frame regression program");
        let expected = gnu_r
            .run(&path)
            .unwrap_or_else(|error| panic!("frame regression {index}: GNU R failed: {error}"));
        assert!(
            !expected.stdout.lines().any(|line| line == "error"),
            "frame regression {index} fails under the model:\n{}",
            expected.stdout
        );
        let (divergences, _) = compare_engines(source, &gnu_r, &expected, &[&tier0, &jit], &path);
        assert!(
            divergences.is_empty(),
            "frame regression {index} diverges:\n{source}\n{}",
            divergences
                .iter()
                .map(|divergence| format!("--- {} ---\n{}", divergence.engine, divergence.detail))
                .collect::<Vec<_>>()
                .join("\n")
        );
    }
    std::fs::remove_dir_all(&directory).expect("remove the fuzz scratch directory");
}

/// The frame kind's dump must notice one changed cell and one swapped pair of rows where the
/// order is fixed, and must not notice the swap where the order is left open.
#[test]
fn frame_dump_reports_a_changed_cell_and_a_row_swap() {
    if !gnu_r_available() {
        eprintln!("skipped: GNU R is not installed");
        return;
    }
    let gnu_r = ProcessEngine::gnu_r()
        .with_timeout(TIMEOUT)
        .with_memory_limit(MEMORY_LIMIT)
        .observing();
    let check = |ordered: &str, a: &str, b: &str| {
        format!(
            "{}frame_check({ordered}, function() {{\n  t1 <- DataFrame(a = c({a}), b = c({b}))\n  DataFrame.filter(t1, Expr.col(\"a\") > 0L)\n}})\n",
            frame_preamble()
        )
    };
    let original = r#"1L, 2L, 3L"#;
    let labels = r#""x", "y", "z""#;
    let directory = scratch_directory();
    let differs = |reference: &str, changed: &str| {
        let reference_path = directory.join("frame_canary_reference.R");
        let changed_path = directory.join("frame_canary_changed.R");
        std::fs::write(&reference_path, reference).expect("write the canary program");
        std::fs::write(&changed_path, changed).expect("write the canary program");
        let expected = gnu_r
            .run(&reference_path)
            .expect("run the canary under GNU R");
        let (divergences, _) =
            compare_engines(reference, &gnu_r, &expected, &[&gnu_r], &changed_path);
        !divergences.is_empty()
    };
    assert!(
        !differs(
            &check("TRUE", original, labels),
            &check("TRUE", original, labels)
        ),
        "the canary differs from itself"
    );
    assert!(
        differs(
            &check("TRUE", original, labels),
            &check("TRUE", original, r#""x", "y", "w""#)
        ),
        "a changed cell went unreported"
    );
    assert!(
        differs(
            &check("TRUE", original, labels),
            &check("TRUE", "2L, 1L, 3L", r#""y", "x", "z""#)
        ),
        "a row swap went unreported where the order is fixed"
    );
    assert!(
        !differs(
            &check("FALSE", original, labels),
            &check("FALSE", "2L, 1L, 3L", r#""y", "x", "z""#)
        ),
        "a row swap was reported where the order is left open"
    );
    std::fs::remove_dir_all(&directory).expect("remove the fuzz scratch directory");
}

#[test]
fn fuzz_programs_survive_gc_torture() {
    if !gnu_r_available() || !ry_runtime_available() {
        eprintln!("skipped: GNU R or ry's runtime is not available");
        return;
    }
    // Torture is compared with ry unstressed, so it reports what collection stress changes and
    // not the divergences from GNU R that the pass above already reports.
    let ry = ProcessEngine::ry()
        .with_timeout(TIMEOUT)
        .with_memory_limit(MEMORY_LIMIT);
    let torture = ProcessEngine::ry_gc_torture()
        .with_timeout(TORTURE_TIMEOUT)
        .with_memory_limit(MEMORY_LIMIT);
    let young = ProcessEngine::ry_gc_torture_young()
        .with_timeout(TORTURE_TIMEOUT)
        .with_memory_limit(MEMORY_LIMIT);
    let mut reports = run_seeds(&ry, &[&torture, &young], fuzz_iterations(3).div_ceil(3));
    let directory = scratch_directory();
    for &seed in REGRESSION_SEEDS {
        reports.push(
            check_seed(
                ProgramKind::Grammar,
                seed,
                &ry,
                &[&torture, &young],
                &directory,
            )
            .unwrap_or_else(|error| panic!("seed {seed}: {} failed: {error}", ry.name())),
        );
    }
    std::fs::remove_dir_all(&directory).expect("remove the fuzz scratch directory");
    assert_agree(&reports);
}

fn run_seeds(reference: &dyn Engine, engines: &[&dyn Engine], count: usize) -> Vec<SeedReport> {
    run_kind(ProgramKind::Grammar, reference, engines, count)
}

fn run_kind(
    kind: ProgramKind,
    reference: &dyn Engine,
    engines: &[&dyn Engine],
    count: usize,
) -> Vec<SeedReport> {
    let first: u64 = std::env::var("FUZZ_SEED")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let directory = scratch_directory();
    let started = Instant::now();
    let reports: Vec<SeedReport> = (first..first + count as u64)
        .map(|seed| {
            check_seed(kind, seed, reference, engines, &directory).unwrap_or_else(|error| {
                panic!(
                    "{} seed {seed}: {} failed: {error}\nprogram: cargo run -q -p oracle -- fuzz --kind {} --seed {seed} --print",
                    kind.name(),
                    reference.name(),
                    kind.name()
                )
            })
        })
        .collect();
    std::fs::remove_dir_all(&directory).expect("remove the fuzz scratch directory");
    eprintln!(
        "{count} {} programs from seed {first} under {} and {} in {:.1} s",
        kind.name(),
        reference.name(),
        engines
            .iter()
            .map(|engine| engine.name())
            .collect::<Vec<_>>()
            .join(", "),
        started.elapsed().as_secs_f64()
    );
    reports
}

fn assert_agree(reports: &[SeedReport]) {
    let failures: Vec<String> = reports
        .iter()
        .filter(|report| !report.divergences.is_empty())
        .map(render_divergences)
        .collect();
    assert!(
        failures.is_empty(),
        "{} of {} programs diverged:\n{}",
        failures.len(),
        reports.len(),
        failures.join("\n")
    );
}

/// The native withr helpers and base fast paths must give what their own R bodies give from the
/// same state, at tier 0 and under the JIT.
#[test]
fn fuzz_native_helpers_match_their_r_bodies() {
    if !ry_runtime_available() {
        eprintln!("skipped: ry's runtime is not built; run `cargo build -p ry-lang -p libr`");
        return;
    }
    let engines = [
        ProcessEngine::ry_tier0()
            .with_timeout(TIMEOUT)
            .with_memory_limit(MEMORY_LIMIT),
        ProcessEngine::ry_jit()
            .with_timeout(TIMEOUT)
            .with_memory_limit(MEMORY_LIMIT),
    ];
    let directory = scratch_directory();
    for seed in fuzz_seeds(8) {
        let script = directory.join(format!("native_helpers_{seed}.R"));
        std::fs::write(&script, native_helpers_program(seed)).expect("write the fuzz program");
        for engine in &engines {
            let outcome = engine
                .run(&script)
                .unwrap_or_else(|error| panic!("seed {seed}: {} failed: {error}", engine.name()));
            if outcome.stdout.contains("withr 3.0.3 is not installed") {
                eprintln!("skipped: withr 3.0.3 is not installed for ry");
                std::fs::remove_dir_all(&directory).expect("remove the fuzz scratch directory");
                return;
            }
            let checks = outcome
                .stdout
                .lines()
                .filter(|line| line.starts_with("check "))
                .count();
            let differing = outcome
                .stdout
                .lines()
                .any(|line| line.starts_with("check ") && !line.ends_with(": TRUE"));
            assert!(
                checks == 12 && !differing && outcome.errors.is_empty(),
                "seed {seed} under {}: {:?}\n{}\nreplay with FUZZ_SEED={seed} cargo test -p oracle --test test_differential fuzz_native_helpers",
                engine.name(),
                outcome.errors,
                outcome.stdout
            );
        }
    }
    std::fs::remove_dir_all(&directory).expect("remove the fuzz scratch directory");
}

/// The reducer keeps a crash while GNU R still runs every candidate to completion. The crashing
/// engine is a shell script that kills itself with SIGSEGV when the program mentions `boom`, so
/// the test needs GNU R but not ry.
#[cfg(unix)]
#[test]
fn reduction_keeps_a_crash_on_a_program_gnu_r_completes() {
    use std::os::unix::fs::PermissionsExt;
    if !gnu_r_available() {
        eprintln!("skipped: GNU R is not installed");
        return;
    }
    let directory = scratch_directory();
    let script = directory.join("crashes-on-boom.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\ngrep -q boom \"$1\" && kill -SEGV $$\nexit 1\n",
    )
    .expect("write the crashing engine");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("make the crashing engine executable");
    let engine = ProcessEngine::from_command(&script.display().to_string())
        .expect("a command line names an engine");
    let gnu_r = ProcessEngine::gnu_r()
        .with_timeout(TIMEOUT)
        .with_memory_limit(MEMORY_LIMIT);
    let program = "x <- 1:10\nprint(sum(x))\nboom <- function(n) n * 2\ny <- boom(3)\nprint(y)\nz <- paste(\"a\", \"b\")\n";
    let checkpoint = directory.join("smallest.R");
    let effort = Effort {
        budget: 200,
        deadline: None,
        jobs: 3,
        checkpoint: Some(&checkpoint),
    };
    let reduction = reduce_divergence(program, &gnu_r, &engine, &directory, &effort)
        .unwrap_or_else(|error| panic!("the reduction failed: {error}"));
    let checkpointed = std::fs::read_to_string(&checkpoint).expect("read the checkpoint");
    std::fs::remove_dir_all(&directory).expect("remove the fuzz scratch directory");
    assert_eq!(
        reduction.signature,
        Signature::Crashed("signal: 11 (SIGSEGV)".to_string())
    );
    assert_eq!(reduction.program, "boom <- NULL\n");
    assert_eq!(checkpointed, reduction.program);
    assert_eq!(reduction.bytes_after, reduction.program.len());
}

/// An engine that prints without end is killed once its output passes the harness's limit,
/// long before its timeout, so it cannot fill the harness's memory while the timeout runs.
#[cfg(unix)]
#[test]
fn an_engine_that_prints_without_end_is_killed_for_its_output() {
    use std::os::unix::fs::PermissionsExt;
    let directory = scratch_directory();
    let script = directory.join("prints-forever.sh");
    std::fs::write(
        &script,
        "#!/bin/sh
exec yes\n",
    )
    .expect("write the printing engine");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("make the printing engine executable");
    let engine = ProcessEngine::from_command(&script.display().to_string())
        .expect("a command line names an engine")
        .with_timeout(Duration::from_secs(600));
    let program = directory.join("program.R");
    std::fs::write(&program, "print(1)\n").expect("write the program");
    let started = Instant::now();
    let outcome = engine.run(&program);
    let elapsed = started.elapsed();
    std::fs::remove_dir_all(&directory).expect("remove the scratch directory");
    match outcome {
        Err(EngineError::Failed(message)) => assert!(
            message.contains("was killed after printing more than"),
            "{message}"
        ),
        other => panic!("the engine was not killed for its output: {other:?}"),
    }
    assert!(elapsed < Duration::from_secs(300), "took {elapsed:?}");
}

fn scratch_directory() -> PathBuf {
    let directory = std::env::temp_dir().join(format!(
        "ry-oracle-differential-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&directory).expect("create the fuzz scratch directory");
    directory
}

/// rlang's `trace_back()` runs natively on ry, and the native trace must be `identical()` to the
/// one the function's R body builds from the same frame, on random stacks, at tier 0 and under
/// the JIT. `FUZZ_SEED` replays a failing program.
#[test]
fn fuzz_native_trace_back_matches_its_r_body() {
    if !ry_runtime_available() {
        eprintln!("skipped: ry's runtime is not built; run `cargo build -p ry-lang -p libr`");
        return;
    }
    let engines = [
        ProcessEngine::ry_tier0()
            .with_timeout(TIMEOUT)
            .with_memory_limit(MEMORY_LIMIT),
        ProcessEngine::ry_jit()
            .with_timeout(TIMEOUT)
            .with_memory_limit(MEMORY_LIMIT),
    ];
    let directory = scratch_directory();
    for seed in fuzz_seeds(4) {
        let script = directory.join(format!("trace_back_{seed}.R"));
        std::fs::write(&script, trace_back_program(seed)).expect("write the fuzz program");
        for engine in &engines {
            let outcome = engine
                .run(&script)
                .unwrap_or_else(|error| panic!("seed {seed}: {} failed: {error}", engine.name()));
            if outcome.stdout.contains("rlang is not installed") {
                eprintln!("skipped: rlang is not installed for ry");
                std::fs::remove_dir_all(&directory).expect("remove the fuzz scratch directory");
                return;
            }
            let lines: Vec<&str> = outcome.stdout.lines().collect();
            let differing: Vec<&&str> = lines
                .iter()
                .filter(|line| !line.ends_with(": TRUE"))
                .collect();
            assert!(
                lines.len() == 8 && differing.is_empty() && outcome.errors.is_empty(),
                "seed {seed} under {}: {differing:?} {:?}\n{}\nreplay with FUZZ_SEED={seed} cargo test -p oracle --test test_differential fuzz_native_trace_back",
                engine.name(),
                outcome.errors,
                outcome.stdout
            );
        }
    }
    std::fs::remove_dir_all(&directory).expect("remove the fuzz scratch directory");
}

/// `parse(keep.source = TRUE)` on random programs with comments, blank lines and tabs must give
/// GNU R's parse data (ids and parents included) and srcrefs exactly. Parsing happens before any
/// tier runs code, so tier 0 alone covers it.
#[test]
fn fuzz_parse_data_matches_gnu_r() {
    if !gnu_r_available() || !ry_runtime_available() {
        eprintln!("skipped: GNU R or ry's runtime is not available");
        return;
    }
    let gnu_r = ProcessEngine::gnu_r()
        .with_timeout(TIMEOUT)
        .with_memory_limit(MEMORY_LIMIT);
    let ry = ProcessEngine::ry_tier0()
        .with_timeout(TIMEOUT)
        .with_memory_limit(MEMORY_LIMIT);
    let directory = scratch_directory();
    for seed in fuzz_seeds(4) {
        let script = directory.join(format!("parse_data_{seed}.R"));
        std::fs::write(&script, parse_data_program(seed)).expect("write the fuzz program");
        let expected = gnu_r
            .run(&script)
            .unwrap_or_else(|error| panic!("seed {seed}: GNU R failed: {error}"));
        let actual = ry
            .run(&script)
            .unwrap_or_else(|error| panic!("seed {seed}: ry failed: {error}"));
        assert!(
            expected.errors.is_empty() && expected.stdout.lines().count() > 100,
            "seed {seed}: GNU R did not parse the program: {:?}",
            expected.errors
        );
        let differing = expected
            .stdout
            .lines()
            .zip(actual.stdout.lines())
            .position(|(left, right)| left != right);
        assert!(
            differing.is_none()
                && expected.stdout.lines().count() == actual.stdout.lines().count()
                && actual.errors.is_empty(),
            "seed {seed}: parse data differs from GNU R at line {differing:?} {:?}\nreplay with FUZZ_SEED={seed} cargo test -p oracle --test test_differential fuzz_parse_data",
            actual.errors
        );
    }
    std::fs::remove_dir_all(&directory).expect("remove the fuzz scratch directory");
}

/// Parser programs: fragments of every construct, literal and name, well formed and damaged,
/// each handed to `parse(text =)`. A fragment must give GNU R's tree (the type of every node, a
/// number's bits, a string's bytes and encoding mark) and warnings, or be rejected as GNU R
/// rejects it, and a string or number fragment must give GNU R's error message with its position
/// and quoted lines. Parsing happens before any tier runs code, so tier 0 alone covers it.
#[test]
fn fuzz_parser_matches_gnu_r() {
    if !gnu_r_available() || !ry_runtime_available() {
        eprintln!("skipped: GNU R or ry's runtime is not available");
        return;
    }
    let gnu_r = ProcessEngine::gnu_r()
        .with_timeout(TIMEOUT)
        .with_memory_limit(MEMORY_LIMIT);
    let ry = ProcessEngine::ry_tier0()
        .with_timeout(TIMEOUT)
        .with_memory_limit(MEMORY_LIMIT);
    let reports = run_kind(ProgramKind::Parser, &gnu_r, &[&ry], fuzz_iterations(12));
    // A prelude that failed would print nothing to compare.
    for report in &reports {
        assert!(
            report.reference.errors.is_empty() && report.reference.stdout.lines().count() >= 60,
            "seed {}: GNU R did not run the parser program: {:?}",
            report.seed,
            report.reference.errors
        );
    }
    assert_agree(&reports);
}

/// `format` of random doubles must match GNU R byte for byte: the digits GNU R keeps follow its
/// extended-precision scaling, not the correctly rounded decimal, and every argument and option
/// combination shares one width and notation across the vector.
#[test]
fn fuzz_format_numbers_matches_gnu_r() {
    if !gnu_r_available() || !ry_runtime_available() {
        eprintln!("skipped: GNU R or ry's runtime is not available");
        return;
    }
    let gnu_r = ProcessEngine::gnu_r()
        .with_timeout(TIMEOUT)
        .with_memory_limit(MEMORY_LIMIT);
    let ry = ProcessEngine::ry_tier0()
        .with_timeout(TIMEOUT)
        .with_memory_limit(MEMORY_LIMIT);
    let directory = scratch_directory();
    for seed in fuzz_seeds(4) {
        let script = directory.join(format!("format_numbers_{seed}.R"));
        std::fs::write(&script, format_numbers_program(seed)).expect("write the fuzz program");
        let expected = gnu_r
            .run(&script)
            .unwrap_or_else(|error| panic!("seed {seed}: GNU R failed: {error}"));
        let actual = ry
            .run(&script)
            .unwrap_or_else(|error| panic!("seed {seed}: ry failed: {error}"));
        assert!(
            expected.errors.is_empty() && expected.stdout.lines().count() == 400,
            "seed {seed}: GNU R did not run the program: {:?}",
            expected.errors
        );
        let differing = expected
            .stdout
            .lines()
            .zip(actual.stdout.lines())
            .find(|(left, right)| left != right);
        assert!(
            differing.is_none()
                && expected.stdout.lines().count() == actual.stdout.lines().count()
                && actual.errors.is_empty(),
            "seed {seed}: format differs from GNU R:\n{differing:?}\n{:?}\nreplay with FUZZ_SEED={seed} cargo test -p oracle --test test_differential fuzz_format_numbers",
            actual.errors
        );
    }
    std::fs::remove_dir_all(&directory).expect("remove the fuzz scratch directory");
}

/// `sprintf` on random format strings and arguments must match GNU R byte for byte, errors and
/// warnings included: every conversion, flag, width, precision, `*` and `n$` reference, NA in
/// each argument type, and recycling across vectors.
#[test]
fn fuzz_sprintf_matches_gnu_r() {
    if !gnu_r_available() || !ry_runtime_available() {
        eprintln!("skipped: GNU R or ry's runtime is not available");
        return;
    }
    let gnu_r = ProcessEngine::gnu_r()
        .with_timeout(TIMEOUT)
        .with_memory_limit(MEMORY_LIMIT);
    let ry = ProcessEngine::ry_tier0()
        .with_timeout(TIMEOUT)
        .with_memory_limit(MEMORY_LIMIT);
    let directory = scratch_directory();
    for seed in fuzz_seeds(4) {
        let script = directory.join(format!("sprintf_{seed}.R"));
        std::fs::write(&script, sprintf_program(seed)).expect("write the fuzz program");
        let expected = gnu_r
            .run(&script)
            .unwrap_or_else(|error| panic!("seed {seed}: GNU R failed: {error}"));
        let actual = ry
            .run(&script)
            .unwrap_or_else(|error| panic!("seed {seed}: ry failed: {error}"));
        assert!(
            expected.errors.is_empty() && expected.stdout.lines().count() == 300,
            "seed {seed}: GNU R did not run the program ({} lines): {:?}",
            expected.stdout.lines().count(),
            expected.errors
        );
        let differing = expected
            .stdout
            .lines()
            .zip(actual.stdout.lines())
            .find(|(left, right)| left != right);
        assert!(
            differing.is_none()
                && expected.stdout.lines().count() == actual.stdout.lines().count()
                && actual.errors.is_empty(),
            "seed {seed}: sprintf differs from GNU R:\n{differing:?}\n{:?}\nreplay with FUZZ_SEED={seed} cargo test -p oracle --test test_differential fuzz_sprintf",
            actual.errors
        );
    }
    std::fs::remove_dir_all(&directory).expect("remove the fuzz scratch directory");
}

/// No mutant of real R code (help examples, R's regression tests when downloaded, the oracle's
/// cases) may crash ry at tier 0, or run it until the harness kills it for its time or its output.
/// Every engine runs under [`MEMORY_LIMIT`], so a runaway allocation fails one program instead of
/// exhausting the machine. Which snippet a seed picks changes whenever a case is added, so
/// a mutant that merely differs from GNU R is printed for the long run to report
/// (`just fuzz-kind corpus`) and does not fail the default suite.
#[test]
fn fuzz_corpus_mutants_never_crash() {
    if !gnu_r_available() || !ry_runtime_available() {
        eprintln!("skipped: GNU R or ry's runtime is not available");
        return;
    }
    let corpus = load_corpus(false).expect("extract the fuzz corpus");
    let gnu_r = ProcessEngine::gnu_r()
        .with_timeout(REFERENCE_TIMEOUT)
        .with_memory_limit(MEMORY_LIMIT)
        .observing();
    let tier0 = ProcessEngine::ry_tier0()
        .with_timeout(TIMEOUT)
        .with_memory_limit(MEMORY_LIMIT)
        .observing();
    let regressions: Vec<(u64, Vec<Snippet>)> = CORPUS_REGRESSIONS
        .iter()
        .map(|&(case, index, seed)| {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("cases")
                .join(case);
            let text = std::fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
            let snippet = Snippet {
                name: format!("cases/{case}#{}", index + 1),
                text: split_snippets(&text)[index].clone(),
            };
            (seed, vec![snippet])
        })
        .collect();
    let runs = fuzz_seeds(12)
        .map(|seed| (seed, corpus.snippets.as_slice()))
        .chain(
            regressions
                .iter()
                .map(|(seed, snippets)| (*seed, snippets.as_slice())),
        );
    let directory = scratch_directory();
    let mut failures = Vec::new();
    for (seed, snippets) in runs {
        let report = check_corpus_seed(seed, snippets, &gnu_r, &[&tier0], &directory)
            .unwrap_or_else(|error| panic!("seed {seed}: GNU R failed: {error}"));
        // GNU R finished the program, so ry killed at its timeout or for its output ran away.
        if report.divergences.iter().any(|divergence| {
            divergence.crashed || divergence.detail.contains(" was killed after ")
        }) {
            failures.push(render_corpus_divergences(&report));
        } else if !report.divergences.is_empty() {
            eprintln!("{}", render_corpus_divergences(&report));
        }
    }
    std::fs::remove_dir_all(&directory).expect("remove the fuzz scratch directory");
    assert!(
        failures.is_empty(),
        "{} corpus mutants crashed ry or ran away:\n{}\nreplay with FUZZ_SEED=<seed> cargo test -p oracle --test test_differential fuzz_corpus",
        failures.len(),
        failures.join("\n")
    );
}
