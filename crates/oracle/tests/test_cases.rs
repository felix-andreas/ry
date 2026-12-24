//! Replays the recorded cases under GNU R, and under ry's tier-0 interpreter and JIT (or the
//! engines `ORACLE_ENGINE` lists). `RY_BLESS=1` re-records the expectations. GNU R's replay
//! passes without R installed, and skips when GNU R is another release than the one
//! `cases/gnu-r.txt` names. On other BLAS or LAPACK libraries it skips the cases marked
//! `# oracle: library-dependent`.
//!
//! When ry's runtime is built, a seeded subset of the cases also runs under each collection
//! stress (`ry-gctorture`, `ry-gctorture-young`, `ry-gctorture-seeded` and, twice in one
//! process, `ry-repeat-gctorture-seeded`) and must give what ry gives unstressed. `FUZZ_SEED`
//! picks the subset and `FUZZ_ITERS` its size; `ORACLE_ENGINE=ry-gctorture` runs every case
//! against the recordings.

use {
    oracle::{
        BUILD_FILE, BuildCheck, CaseRun, DEFAULT_ENGINES, Engine, EngineError, KNOWN_FAILURES_FILE,
        ProcessEngine, Verdict, build_workspace_ry, check_build, diff, engine_build,
        engine_packages, engines_named, expected_path, fails_run, find_cases, gnu_r_available,
        gnu_r_build, installed_packages, known_failure, known_failures,
        libraries_ahead_of_reference, library_dependent, parse, parse_known_failures, read_build,
        render, runnable_cases, ry_runtime_available, sets_collection_stress, target_directory,
        verdict, write_build,
    },
    std::{
        ffi::OsStr,
        path::{Path, PathBuf},
        process::Command,
        time::{Duration, Instant},
    },
    syntax::testing::{SplitMix64, fuzz_iterations, in_parallel},
};

fn case_directory() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("cases")
}

/// Cases that once read freed memory or lost a live object, run on every stress pass whatever
/// the seed picks. `apply__lapply_closure_results_stay_rooted` crashed only under collection
/// stress; `datetime__year_overflow` crashed unstressed in S3 dispatch from a slot builtin call;
/// the next two crashed now and then with the JIT forced; the two data.table cases moved young
/// elements through a pointer the write barrier did not see; and the last one wrote elements
/// through a long argument's copy that had no storage, into the next object, on a function's
/// second call.
const REGRESSION_CASES: &[&str] = &[
    "apply__lapply_closure_results_stay_rooted",
    "datetime__year_overflow",
    "assignment__dollar_in_place",
    "environments__unread_loop_variable",
    "datatable__setcolorder_young_columns",
    "datatable__setorder_young_strings",
    "assignment__long_argument_copy_element_stores",
];

fn cases() -> Vec<PathBuf> {
    runnable_cases(find_cases(&case_directory()), installed_packages).0
}

#[test]
fn recorded_outcomes_match_gnu_r() {
    if !gnu_r_available() {
        eprintln!("skipped: GNU R is not installed");
        return;
    }
    // A case that hangs GNU R fails by name instead of holding the job to its limit. The slowest
    // case runs for minutes under `gctorture(TRUE)`.
    let gnu_r = ProcessEngine::gnu_r().with_timeout(Duration::from_secs(900));
    let bless = std::env::var_os("RY_BLESS").is_some();
    let build = gnu_r_build().unwrap_or_else(|error| panic!("{error}"));
    eprintln!("GNU R {build}");
    let mut other_libraries = false;
    match check_build(&case_directory(), &build).unwrap_or_else(|error| panic!("{error}")) {
        BuildCheck::Same => {}
        BuildCheck::LibrariesDiffer(message) => {
            eprintln!("warning: {message}");
            other_libraries = true;
        }
        BuildCheck::ReleaseDiffers(message) if bless => panic!(
            "refusing to bless: {message}; to move the suite to another release, delete \
             cases/{BUILD_FILE} and bless again"
        ),
        BuildCheck::ReleaseDiffers(message) => {
            eprintln!("skipped: {message}");
            return;
        }
        BuildCheck::Unrecorded if bless => {
            write_build(&case_directory().join(BUILD_FILE), &build).expect("write the build file")
        }
        BuildCheck::Unrecorded => panic!("cases/{BUILD_FILE} is missing; bless to write it"),
    }
    let all = cases();
    assert!(!all.is_empty(), "no oracle cases found");
    let mut chosen = Vec::new();
    for case in all {
        // A bless records them all the same, as `oracle record` does on other libraries.
        if other_libraries && !bless && library_dependent(&case) {
            eprintln!(
                "skipped {}: its digits follow the numerical libraries, and this GNU R's differ \
                 from the recorded build's",
                case.display()
            );
            continue;
        }
        chosen.push(case);
    }
    let runs = in_parallel(&chosen, |case| gnu_r.run(case));
    let mut failures = Vec::new();
    for (case, run) in chosen.iter().zip(runs) {
        let run = match run {
            Ok(run) => run,
            Err(message) => {
                failures.push(format!("{} panicked: {message}", case.display()));
                continue;
            }
        };
        let actual = match run {
            Ok(actual) => actual,
            Err(EngineError::Crashed(error)) => {
                eprintln!("skipped {}: this GNU R crashed: {error}", case.display());
                continue;
            }
            Err(error) => panic!("{}: {error}", case.display()),
        };
        if bless {
            std::fs::write(expected_path(case), render(&actual)).expect("write expectation");
            continue;
        }
        let expected = std::fs::read_to_string(expected_path(case))
            .ok()
            .and_then(|text| parse(&text));
        match expected {
            None => failures.push(format!("{}: no readable expectation", case.display())),
            Some(expected) => {
                if let Some(difference) = diff("expected", &expected, "GNU R", &actual) {
                    failures.push(format!("{}\n{difference}", case.display()));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Every case gives its recorded outcome under ry's tier-0 interpreter and under its JIT (or under
/// the engines `ORACLE_ENGINE` lists), sorted against the known failures. The recordings stand in
/// for GNU R, which [`recorded_outcomes_match_gnu_r`] checks them against wherever it is
/// installed, so this test needs only ry. Unless `ORACLE_RY` names a binary, it first builds the
/// workspace's `ry` and `libR.so`, so it never runs a stale runtime. A runtime that loads another
/// release of base R than the recordings' skips, and on other BLAS or LAPACK libraries a
/// difference in a library-dependent case is a warning.
#[test]
fn ry_matches_recorded_outcomes() {
    let explicit = std::env::var("ORACLE_ENGINE")
        .ok()
        .filter(|names| !names.trim().is_empty());
    let names = explicit.as_deref().unwrap_or(DEFAULT_ENGINES);
    if names.split(',').any(|name| name.trim().starts_with("ry")) {
        if !workspace_ry_has_base_r() {
            let message = "the workspace ry has no base R, so no case ran under it. Build one \
                           with `cargo build -p libr -p rcmd && tools/base-r/build.sh target/base-r \
                           target/debug/ry-rcmd target/debug/libR.so` (about 7 minutes, needs \
                           gfortran), or set R_HOME to a GNU R installation";
            match explicit {
                Some(_) => panic!("{message}"),
                None => {
                    eprintln!("skipped: {message}");
                    return;
                }
            }
        }
        build_workspace_ry().unwrap_or_else(|error| panic!("{error}"));
    }
    let timeout = Duration::from_secs(600);
    let recorded =
        read_build(&case_directory().join(BUILD_FILE)).unwrap_or_else(|error| panic!("{error}"));
    // Each engine pairs with whether its BLAS or LAPACK differ from the recordings'.
    let mut engines: Vec<(ProcessEngine, bool)> = Vec::new();
    for engine in engines_named(Some(names)).unwrap_or_else(|error| panic!("{error}")) {
        let engine = engine.with_timeout(timeout).with_own_base_r();
        let name = engine.name();
        let build = engine_build(&engine).unwrap_or_else(|error| panic!("{error}"));
        if build.release != recorded.release {
            let message = format!(
                "the cases were recorded with GNU R {recorded}, but {name} loads base R {}; set \
                 R_HOME or RY_BASE_R to an R {} base",
                build.release, recorded.release
            );
            match explicit {
                Some(_) => panic!("{message}"),
                None => {
                    eprintln!("skipped: {message}");
                    return;
                }
            }
        }
        let other_libraries = build != recorded;
        if other_libraries {
            eprintln!(
                "warning: the cases were recorded with GNU R {recorded}, but {name} runs on \
                 {build}, so a difference in a library-dependent case is only a warning"
            );
        }
        engines.push((engine, other_libraries));
    }
    let first = &engines
        .first()
        .expect("engines_named returns at least one engine")
        .0;
    let known = known_failures().unwrap_or_else(|error| panic!("{error}"));
    let (cases, missing) = runnable_cases(find_cases(&case_directory()), || engine_packages(first));
    for (case, needs) in &missing {
        eprintln!("skipped {}: needs {}", case.display(), needs.join(", "));
    }
    assert!(!cases.is_empty(), "no oracle cases to run");
    let started = Instant::now();
    let runs = in_parallel(&cases, |case| {
        let expected = std::fs::read_to_string(expected_path(case))
            .ok()
            .and_then(|text| parse(&text));
        let Some(expected) = expected else {
            return vec![format!("{}: no readable expectation", case.display())];
        };
        let mut found = Vec::new();
        for (engine, other_libraries) in &engines {
            let name = engine.name();
            // Only a difference in the output follows the libraries; a timeout or an engine
            // error fails whatever the libraries are.
            let (run, failure, differs) = match engine.run(case) {
                Ok(actual) => match diff("recorded", &expected, &name, &actual) {
                    Some(difference) => (
                        CaseRun::Failed,
                        format!("{} [{name}]\n{difference}", case.display()),
                        true,
                    ),
                    None => (CaseRun::Passed, String::new(), false),
                },
                Err(EngineError::Unavailable(error)) => panic!("{name} is unavailable: {error}"),
                Err(EngineError::Crashed(error)) => (
                    CaseRun::Crashed,
                    format!("{} [{name}] crashed: {error}", case.display()),
                    false,
                ),
                Err(error) => (
                    CaseRun::Failed,
                    format!("{} [{name}]: {error}", case.display()),
                    false,
                ),
            };
            if differs && *other_libraries && library_dependent(case) {
                eprintln!("warning: {failure}");
                continue;
            }
            let entry = known_failure(&known, case, &name);
            match verdict(run, entry) {
                Verdict::Passed => {}
                Verdict::Known => {
                    if let Some(entry) = entry {
                        eprintln!("known {} [{name}]: {}", case.display(), entry.reason);
                    }
                }
                Verdict::New => found.push(failure),
                Verdict::ListedButPassing => found.push(format!(
                    "{} passes under {name}, so delete its entry from {KNOWN_FAILURES_FILE}",
                    case.display()
                )),
            }
        }
        found
    });
    let failures: Vec<String> = cases
        .iter()
        .zip(runs)
        .flat_map(|(case, run)| {
            run.unwrap_or_else(|message| vec![format!("{} panicked: {message}", case.display())])
        })
        .collect();
    eprintln!(
        "{} case(s) under {names} in {:.1} s, {} skipped",
        cases.len(),
        started.elapsed().as_secs_f64(),
        missing.len()
    );
    assert!(
        failures.is_empty(),
        "{} failure(s) against the recorded outcomes; rerun one with `cargo run -p oracle -- \
         compare --engine <engine> <case>`:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// Whether the `ry` the oracle runs finds a base R, looked up as `ry` does: `R_HOME`, then
/// `RY_BASE_R`, then a `base-r` tree beside the binary or one directory up. Checked before
/// building, so a checkout without one (CI's fast job) skips instead of building libR for nothing.
/// A binary `ORACLE_RY` names may embed its base R, so it is trusted.
fn workspace_ry_has_base_r() -> bool {
    let set = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    if set("ORACLE_RY").is_some() || set("R_HOME").is_some() {
        return true;
    }
    if let Some(base) = set("RY_BASE_R") {
        return rcmd::base::holds_base_r(Path::new(&base));
    }
    let target = target_directory();
    [target.join("debug/base-r"), target.join("base-r")]
        .iter()
        .any(|candidate| rcmd::base::is_complete(candidate))
}

/// Every entry in `known_failures.toml` names an existing case and engine, once.
#[test]
fn known_failures_are_valid() {
    if let Err(error) = known_failures() {
        panic!("{error}");
    }
}

/// A listed case that passes fails the run, so its fix deletes its entry. A listed case that
/// crashes fails it too, and no mark turns either into a pass.
#[test]
fn a_listed_case_fails_the_run_when_it_passes_or_crashes() {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR"));
    let entry = "[[failure]]\ncase = \"base__match_arg_native\"\nengine = \"ry-jit-gctorture\"\n\
                 area = \"jit\"\nreason = \"prints one warning GNU R does not\"\n";
    let known = parse_known_failures(entry, directory).unwrap_or_else(|error| panic!("{error}"));
    let case = case_directory().join("base__match_arg_native.R");
    let listed = known_failure(&known, &case, "ry-jit-gctorture");
    assert!(listed.is_some());

    assert_eq!(verdict(CaseRun::Passed, listed), Verdict::ListedButPassing);
    assert!(fails_run(verdict(CaseRun::Passed, listed)));
    assert_eq!(verdict(CaseRun::Failed, listed), Verdict::Known);
    assert!(!fails_run(verdict(CaseRun::Failed, listed)));
    assert_eq!(verdict(CaseRun::Crashed, listed), Verdict::New);
    assert!(fails_run(verdict(CaseRun::Crashed, listed)));

    assert!(fails_run(verdict(CaseRun::Failed, None)));
    assert!(fails_run(verdict(CaseRun::Crashed, None)));
    assert!(!fails_run(verdict(CaseRun::Passed, None)));

    match parse_known_failures(&format!("{entry}intermittent = true\n"), directory) {
        Ok(_) => panic!("an entry marked intermittent must be refused"),
        Err(error) => assert!(error.contains("intermittent"), "{error}"),
    }
}

/// An entry that names an unknown engine, a case that does not exist, or the same case and engine
/// twice is refused.
#[test]
fn a_mistyped_or_repeated_known_failure_is_refused() {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR"));
    let entry = |case: &str, engine: &str| {
        format!(
            "[[failure]]\ncase = \"{case}\"\nengine = \"{engine}\"\narea = \"jit\"\n\
             reason = \"differs\"\n"
        )
    };
    let valid = entry("base__match_arg_native", "ry-jit");
    assert!(parse_known_failures(&valid, directory).is_ok());
    for refused in [
        entry("base__match_arg_native", "ry-turbo"),
        entry("base__no_such_case", "ry-jit"),
        format!("{valid}{valid}"),
    ] {
        assert!(
            parse_known_failures(&refused, directory).is_err(),
            "{refused}"
        );
    }
}

/// An explicit `R_LIBS` comes before the corpus library, the corpus library fills in when
/// `R_LIBS` is unset, and an empty `R_LIBS` turns it off.
#[test]
fn corpus_library_follows_an_explicit_r_libs() {
    let corpus = Path::new("/work/.corpus/library");
    let found = |explicit: Option<&str>| {
        libraries_ahead_of_reference(explicit.map(OsStr::new), Some(corpus))
            .map(|libraries| libraries.to_string_lossy().into_owned())
    };
    assert_eq!(found(None).as_deref(), Some("/work/.corpus/library"));
    assert_eq!(
        found(Some("/mine:/other")).as_deref(),
        Some("/mine:/other:/work/.corpus/library")
    );
    assert_eq!(
        found(Some("/work/.corpus/library:/mine")).as_deref(),
        Some("/work/.corpus/library:/mine")
    );
    assert_eq!(found(Some("")), None);
    assert_eq!(libraries_ahead_of_reference(None, None), None);
}

/// A case that needs a locale this machine lacks is left out before anything asks GNU R for its
/// packages, and a case whose locale loads runs.
#[test]
fn a_case_needing_a_locale_runs_only_where_the_locale_loads() {
    let directory = std::env::temp_dir().join(format!("oracle-locales-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap_or_else(|error| panic!("{error}"));
    let case = |name: &str, locale: &str| {
        let path = directory.join(name);
        std::fs::write(
            &path,
            format!("# oracle: requires locale {locale}\ncat(1)\n"),
        )
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        path
    };
    let present = case("present.R", "C.UTF-8");
    let absent = case("absent.R", "xx_XX.NO-SUCH-CODESET");
    let (runnable, missing) = runnable_cases(vec![present.clone(), absent.clone()], || {
        panic!("a locale requirement must not ask GNU R for its packages")
    });
    assert_eq!(runnable, vec![present]);
    assert_eq!(
        missing,
        vec![(absent, vec!["locale xx_XX.NO-SUCH-CODESET".to_string()])]
    );
    std::fs::remove_dir_all(&directory).unwrap_or_else(|error| panic!("{error}"));
}

/// A case that needs a package the engine lacks fails `oracle compare` before anything runs,
/// and `--allow-skips` runs the rest and marks every summary line PARTIAL. Without GNU R the
/// oracle compares with the recorded outcomes and asks the engine which packages it has, so a
/// shell script stands in for both and the test needs no R.
#[test]
fn compare_fails_on_a_missing_package_unless_skips_are_allowed() {
    let directory = std::env::temp_dir().join(format!("oracle-skips-{}", std::process::id()));
    let cases = directory.join("cases");
    std::fs::create_dir_all(&cases).unwrap_or_else(|error| panic!("{error}"));
    let engine = directory.join("engine.sh");
    let write = |path: &Path, text: &str| {
        std::fs::write(path, text).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
    };
    // The package probe sees `stats` only; every other script prints `hello`.
    write(
        &engine,
        "case \"$1\" in *packages.R) echo stats ;; *) echo hello ;; esac\n\
         printf '{\"messages\":[],\"warnings\":[],\"errors\":[],\"value\":null}' > \"$2\"\n",
    );
    let engine = format!("sh {}", engine.display());
    let plain = cases.join("plain.R");
    write(&plain, "cat('hello\\n')\n");
    write(
        &cases.join("needs.R"),
        "# oracle: requires nosuchpackage\ncat('hello\\n')\n",
    );
    let outcome = ProcessEngine::from_command(&engine)
        .and_then(|engine| engine.run(&plain).ok())
        .unwrap_or_else(|| panic!("`{engine}` did not run"));
    write(&expected_path(&plain), &render(&outcome));

    let compare = |extra: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_oracle"))
            .args(["compare", "--engine", &engine])
            .args(extra)
            .arg(&cases)
            .env("ORACLE_R", directory.join("no-r"))
            .output()
            .unwrap_or_else(|error| panic!("oracle: {error}"));
        let text = String::from_utf8_lossy(&output.stdout).into_owned()
            + &String::from_utf8_lossy(&output.stderr);
        (output.status.code(), text)
    };
    let (status, text) = compare(&[]);
    assert_eq!(status, Some(1), "{text}");
    assert!(text.contains("needs.R: needs nosuchpackage"), "{text}");
    assert!(
        text.contains("pass --allow-skips for a partial run"),
        "{text}"
    );
    assert!(
        !text.contains("ok "),
        "a refused run must not run any case:\n{text}"
    );

    let (status, text) = compare(&["--allow-skips"]);
    assert_eq!(status, Some(0), "{text}");
    assert!(
        text.contains(&format!(
            "PARTIAL {engine}: 1 passed, 0 failed (0 known, 0 new), 1 skipped (1 missing a package or locale)"
        )),
        "{text}"
    );
    assert!(
        text.contains("PARTIAL: --allow-skips left out 1 case"),
        "{text}"
    );

    std::fs::remove_dir_all(&directory).unwrap_or_else(|error| panic!("{error}"));
}

/// A shell starts a background job (`&`) with SIGINT and SIGQUIT ignored, and GNU R keeps an
/// ignored SIGINT, so an oracle run started that way must hand its engines the default
/// dispositions, or a case that interrupts itself sees no interrupt.
#[test]
fn a_case_can_interrupt_itself_when_the_oracle_inherits_an_ignored_sigint() {
    if !gnu_r_available() {
        eprintln!("skipped: GNU R is not installed");
        return;
    }
    let case = case_directory().join("conditions__suspended_interrupts.R");
    let output = Command::new("sh")
        .arg("-c")
        .arg("trap '' INT QUIT; exec \"$0\" verify \"$1\"")
        .arg(env!("CARGO_BIN_EXE_oracle"))
        .arg(&case)
        .output()
        .unwrap_or_else(|error| panic!("sh: {error}"));
    let text = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{text}");
    assert!(text.contains("1 of 1 passed"), "{text}");
}

#[test]
fn cases_survive_gc_torture() {
    cases_survive(|_| ProcessEngine::ry_gc_torture(), &[], 0, 1);
}

#[test]
fn cases_survive_young_gc_torture() {
    cases_survive(|_| ProcessEngine::ry_gc_torture_young(), &[], 0, 1);
}

/// Each case evaluated twice in one process, under seeded stress with the heap's invariants
/// checked. The first pass must give what ry gives unstressed, and the second must finish: it
/// calls every function again through the code, plans and frames the first pass left, which is
/// where a pointer kept from the first call is used.
#[test]
fn cases_survive_a_second_pass_under_seeded_gc_torture() {
    cases_survive(ProcessEngine::ry_repeat_gc_torture_seeded, &[], 0, 12);
}

/// The groups whose cases run the most native code through the C API, where a pointer handed
/// out to package code can bypass the write barrier.
const NATIVE_GROUPS: &[&str] = &["datatable", "packages", "altrep", "serialize"];

/// Seeded stress with the barrier check on, over the cases that run the most native code: a
/// store that skips the write barrier fails the check at the next collection, which comes at a
/// random gap so the objects involved are often still young.
#[test]
fn native_cases_keep_the_write_barrier_under_seeded_gc_torture() {
    cases_survive(ProcessEngine::ry_gc_torture_seeded, NATIVE_GROUPS, 3, 1);
}

/// A seeded subset of the cases under the stressed engine `torture` makes for the seed gives
/// what ry gives unstressed: every regression case, `focused` cases from the `focus` groups,
/// and `sampled` more from anywhere.
fn cases_survive(
    torture: fn(u64) -> ProcessEngine,
    focus: &[&str],
    focused: usize,
    sampled: usize,
) {
    if !ry_runtime_available() {
        eprintln!("skipped: ry's runtime is not built; run `cargo build -p ry-lang -p libr`");
        return;
    }
    let seed: u64 = std::env::var("FUZZ_SEED")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    // The slowest cases take about seven minutes a pass under seeded stress with the heap
    // checked, in a debug build on four busy cores.
    let timeout = Duration::from_secs(900);
    let ry = ProcessEngine::ry().with_timeout(timeout);
    let torture = torture(seed).with_timeout(timeout);
    // Both engines are ry, so a case runs when ry's library holds the packages it requires.
    // Without them it fails in a way that names a random temporary path, which two processes
    // never share.
    let (runnable, _) = runnable_cases(find_cases(&case_directory()), || engine_packages(&ry));
    let stressable = runnable
        .into_iter()
        .filter(|case| !sets_collection_stress(case));
    let (mut chosen, rest): (Vec<PathBuf>, Vec<PathBuf>) = stressable.partition(|case| {
        case.file_stem()
            .is_some_and(|stem| REGRESSION_CASES.iter().any(|name| stem == *name))
    });
    let (mut focused_cases, mut all): (Vec<PathBuf>, Vec<PathBuf>) =
        rest.into_iter().partition(|case| {
            case.file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(|stem| stem.split_once("__"))
                .is_some_and(|(group, _)| focus.contains(&group))
        });
    let mut rng = SplitMix64(seed);
    for _ in 0..fuzz_iterations(focused).min(focused_cases.len()) {
        chosen.push(focused_cases.swap_remove(rng.below(focused_cases.len())));
    }
    all.extend(focused_cases);
    for _ in 0..fuzz_iterations(sampled).min(all.len()) {
        chosen.push(all.swap_remove(rng.below(all.len())));
    }
    let started = Instant::now();
    // Each case is two independent processes, so the cases run in parallel; the failures are
    // reported in the order the seed chose the cases.
    let failures: Vec<String> = in_parallel(&chosen, |case| {
        let unstressed = match ry.run(case) {
            Ok(outcome) => outcome,
            // A case ry cannot run at all is the plain oracle's finding, not torture's.
            Err(error) => {
                eprintln!("{}: ry: {error}", case.display());
                return None;
            }
        };
        let stressed = Instant::now();
        let outcome = torture.run(case);
        // The cases that set a full pass's length, for whoever has to shorten one.
        if stressed.elapsed() > Duration::from_secs(60) {
            eprintln!(
                "{}: {:.0} s under {}",
                case.display(),
                stressed.elapsed().as_secs_f64(),
                torture.name()
            );
        }
        match outcome {
            Ok(stressed) => diff("ry", &unstressed, &torture.name(), &stressed)
                .map(|difference| format!("{}\n{difference}", case.display())),
            Err(error) => Some(format!("{}: {error}", case.display())),
        }
    })
    .into_iter()
    .zip(&chosen)
    .filter_map(|(outcome, case)| {
        outcome.unwrap_or_else(|message| Some(format!("{} panicked: {message}", case.display())))
    })
    .collect();
    eprintln!(
        "{} case(s) from seed {seed} under {} in {:.1} s",
        chosen.len(),
        torture.name(),
        started.elapsed().as_secs_f64()
    );
    assert!(
        failures.is_empty(),
        "collection stress changed {} case(s); rerun with FUZZ_SEED={seed}:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn rendering_round_trips() {
    let outcome = oracle::Outcome {
        stdout: "a\n\nb".to_string(),
        messages: vec!["multi\nline \\ text".to_string()],
        warnings: vec!["w".to_string()],
        errors: vec![],
        value: Some(oracle::Value {
            kind: "double".to_string(),
            deparsed: "c(1,\n2)".to_string(),
        }),
        libraries: None,
        duration: std::time::Duration::ZERO,
        observed: vec![
            "visible double[2] 1 2\n  @\"names\": character[2] -\"a\" -\"b\"".to_string(),
            "warning <simpleWarning/warning/condition>".to_string(),
        ],
    };
    assert_eq!(parse(&render(&outcome)), Some(outcome));
}

/// A run against a live GNU R never reads the recorded outcomes, so a malformed one surfaces only
/// in `oracle verify` or a run without R. This reads every case's file without running R.
#[test]
fn every_case_has_a_readable_expectation() {
    let cases = find_cases(&case_directory());
    assert!(!cases.is_empty(), "no oracle cases found");
    let mut failures = Vec::new();
    for case in &cases {
        let path = expected_path(case);
        let Ok(text) = std::fs::read_to_string(&path) else {
            failures.push(format!("{}: no expectation file", path.display()));
            continue;
        };
        match parse(&text) {
            None => failures.push(format!(
                "{}: not in the expectation format; record it with `oracle record {}`",
                path.display(),
                case.display()
            )),
            Some(outcome) if render(&outcome) != text => failures.push(format!(
                "{}: reads, but does not match what `oracle record` writes",
                path.display()
            )),
            Some(_) => {}
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} expectations are unreadable:\n{}",
        failures.len(),
        cases.len(),
        failures.join("\n")
    );
}
