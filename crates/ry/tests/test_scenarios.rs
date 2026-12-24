//! Scenario tests: scripted user journeys through the editor and the CLI.
//!
//! Each `tests/scenarios/*.scenario` file is one journey, written in the small line-based
//! language that `docs/src/content/docs/development/robustness.md` specifies. Editor steps
//! drive the real language server in-process through the deterministic simulator
//! (`ry::server::simulation`), settling after every step; CLI steps run the real `ry` binary in
//! the scenario's workspace. When a journey ends, its editor session is held against a server
//! started from scratch on the same disk and buffers.
//!
//! `SCENARIO=<name>` runs one scenario, and a name that matches none is an error.

#[cfg(unix)]
use std::os::unix::process::CommandExt;
use {
    async_lsp::lsp_types::{self, Url},
    ry::server::simulation::{
        ClientOptions, Notification, Outgoing, RequestKind, Simulation, position_of,
        verify_against_fresh_start,
    },
    semantics::native::COMPILED_STD,
    serde_json::{Value, json},
    std::{
        collections::{BTreeMap, VecDeque},
        fs,
        io::{BufRead, BufReader, Read},
        path::{Path, PathBuf},
        process::{Child, ChildStdin, Command, Stdio},
        sync::{
            Arc, Mutex, OnceLock, PoisonError, RwLock, RwLockReadGuard,
            mpsc::{self, Receiver},
        },
        time::{Duration, Instant},
    },
    syntax::testing::{SplitMix64, cargo_build, for_each_seed, in_parallel},
};

#[test]
fn scenarios_hold() {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/scenarios");
    let mut paths: Vec<PathBuf> = fs::read_dir(&directory)
        .expect("the scenario directory exists")
        .map(|entry| entry.expect("a scenario directory entry").path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "scenario")
        })
        .collect();
    paths.sort();
    assert!(
        !paths.is_empty(),
        "no scenarios found in {}",
        directory.display()
    );
    let scenarios: Vec<(String, PathBuf)> = paths
        .into_iter()
        .map(|path| {
            let name = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .expect("scenario names are UTF-8")
                .to_owned();
            (name, path)
        })
        .collect();
    let selected = std::env::var("SCENARIO")
        .ok()
        .filter(|only| !only.is_empty());
    let scenarios = select_scenarios(scenarios, selected.as_deref())
        .unwrap_or_else(|message| panic!("{message}"));
    corpus_library();
    let texts: Vec<Result<String, String>> = scenarios
        .iter()
        .map(|(_, path)| {
            fs::read_to_string(path).map_err(|error| format!("reading {}: {error}", path.display()))
        })
        .collect();
    // Building the single binary replaces `ry`, so it happens before any scenario runs one. A
    // failed build is cached, and the scenario that needs the binary reports it.
    let needs_single_ry = texts
        .iter()
        .flatten()
        .any(|text| text.lines().any(|line| line.starts_with("run single-ry")));
    if needs_single_ry && let Err(error) = single_ry() {
        eprintln!("building the single binary failed: {error}");
    }
    let _binary = ry_binary_in_use();
    // Each scenario works in its own directory under CARGO_TARGET_TMPDIR and its own processes,
    // so they run in parallel; the report follows the sorted order all the same.
    let work: Vec<(&String, &Result<String, String>)> =
        scenarios.iter().map(|(name, _)| name).zip(&texts).collect();
    let outcomes = in_parallel(&work, |(name, text)| {
        Result::clone(text).and_then(|text| run_scenario(name, &text))
    });
    let mut failures = Vec::new();
    let mut skips = Vec::new();
    let mut passed = 0;
    for ((name, _), outcome) in scenarios.iter().zip(outcomes) {
        let outcome = outcome.unwrap_or_else(|message| Err(format!("panicked: {message}")));
        match outcome {
            Ok(Outcome::Passed) => passed += 1,
            Ok(Outcome::Skipped(reason)) => {
                eprintln!("scenario {name}: skipped, {reason}");
                skips.push(format!("scenario {name}: skipped, {reason}"));
            }
            Err(failure) => failures.push(format!(
                "scenario {name}: {failure}\n    rerun: SCENARIO={name} cargo test -p ry-lang --test \
                 test_scenarios scenarios_hold"
            )),
        }
    }
    eprintln!(
        "{passed} of {} scenario(s) passed, {} failed",
        scenarios.len(),
        failures.len()
    );
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    // A scenario asked for by name that only skipped checked nothing, and a pass would hide that.
    if let Some(only) = selected {
        assert!(
            passed > 0,
            "SCENARIO={only} ran nothing:\n{}",
            skips.join("\n")
        );
    }
}

/// The scenarios `SCENARIO` selects. Unset or empty (`just scenarios` with no name) selects them
/// all; a name that matches none is an error listing the known names, so a misspelled name
/// cannot pass by running nothing.
fn select_scenarios<T>(
    scenarios: Vec<(String, T)>,
    only: Option<&str>,
) -> Result<Vec<(String, T)>, String> {
    let Some(only) = only.filter(|only| !only.is_empty()) else {
        return Ok(scenarios);
    };
    let known: Vec<&str> = scenarios.iter().map(|(name, _)| name.as_str()).collect();
    if !known.contains(&only) {
        return Err(format!(
            "SCENARIO={only} names no scenario; the known scenarios are: {}",
            known.join(", ")
        ));
    }
    Ok(scenarios
        .into_iter()
        .filter(|(name, _)| name == only)
        .collect())
}

#[test]
fn scenario_filter_rejects_unknown_names() {
    let scenarios = || {
        vec![
            ("check-fix".to_owned(), ()),
            ("edit-and-rename".to_owned(), ()),
        ]
    };
    let names = |selected: Vec<(String, ())>| -> Vec<String> {
        selected.into_iter().map(|(name, ())| name).collect()
    };
    assert_eq!(
        select_scenarios(scenarios(), None).map(names),
        Ok(vec!["check-fix".to_owned(), "edit-and-rename".to_owned()])
    );
    assert_eq!(
        select_scenarios(scenarios(), Some("")).map(names),
        Ok(vec!["check-fix".to_owned(), "edit-and-rename".to_owned()])
    );
    assert_eq!(
        select_scenarios(scenarios(), Some("check-fix")).map(names),
        Ok(vec!["check-fix".to_owned()])
    );
    assert_eq!(
        select_scenarios(scenarios(), Some("chek-fix")).map(names),
        Err(
            "SCENARIO=chek-fix names no scenario; the known scenarios are: check-fix, \
             edit-and-rename"
                .to_owned()
        )
    );
}

/// How a refusal that waits on the interpreter starts, as `typed::lower::AWAITING`
/// spells it.
const AWAITING: &str = "it waits on the interpreter to run `";

/// The harness's own typed functions, which read R's clock and so run in the interpreter.
const TYPED_HARNESS_INTERPRETED: [&str; 2] = ["measure", "clock"];

/// Every `<name>.typed.R` in `tools/bench/kernels` and `tools/bench/applications` runs natively,
/// and has to stay native: a refusal that sends the warm calls of a strict typed closure to the
/// interpreter fails nothing and shows only as time (500 times as much for `array_dot`). Each
/// program runs once with `RY_TYPED_LOG`, which names every typed function a call of falls back
/// to the interpreter, and why.
///
/// Each program then runs with `--aot`, which must give the same result and compile every typed
/// function before the program starts, so that none compiles during the run.
#[test]
fn typed_benchmarks_run_natively() {
    let _binary = ry_binary_in_use();
    if let Some(reason) =
        missing_requirement(&["ry-runtime".to_owned()], None).expect("a known requirement")
    {
        eprintln!("typed benchmarks: skipped, {reason}");
        return;
    }
    let bench = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/bench");
    let harness = fs::read_to_string(bench.join("harness.typed.R")).expect("read the harness");
    let mut programs: Vec<(String, PathBuf)> = ["kernels", "applications"]
        .iter()
        .flat_map(|suite| {
            fs::read_dir(bench.join(suite))
                .expect("the benchmark suite directory exists")
                .map(|entry| entry.expect("a benchmark directory entry").path())
        })
        .filter_map(|path| {
            let name = path
                .file_name()?
                .to_str()?
                .strip_suffix(".typed.R")?
                .to_owned();
            Some((name, path))
        })
        .collect();
    programs.sort();
    let directory = tempfile::tempdir().expect("temporary directory");
    // Strict mode, as the benchmark runner runs typed programs.
    fs::write(
        directory.path().join("ry.toml"),
        "[check]\ntyping = true\nstrict = true\n",
    )
    .expect("write ry.toml");
    let mut failures = Vec::new();
    for (name, path) in &programs {
        let program = fs::read_to_string(path)
            .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
        let script = directory.path().join(format!("{name}.R"));
        fs::write(&script, format!("{harness}\n{program}")).expect("write the script");
        let output = Command::new(env!("CARGO_BIN_EXE_ry"))
            .args(["run", "--runtime", "ry"])
            .arg(&script)
            .current_dir(directory.path())
            .env("RY_TYPED_LOG", "1")
            // One timed run after the first is enough to reach the warm calls.
            .env("RY_BENCH_REPEAT", "1")
            .env("XDG_CACHE_HOME", directory.path().join(".cache"))
            .output()
            .expect("run ry");
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !output.status.success() {
            failures.push(format!("{name} failed:\n{stderr}"));
            continue;
        }
        let fallbacks: Vec<String> = typed_fallbacks(&stderr)
            .into_iter()
            .filter(|(function, _)| !TYPED_HARNESS_INTERPRETED.contains(function))
            .map(|(function, reason)| format!("`{function}`: {reason}"))
            .collect();
        if !fallbacks.is_empty() {
            failures.push(format!("{name}:\n{}", fallbacks.join("\n")));
        }
        let ahead = Command::new(env!("CARGO_BIN_EXE_ry"))
            .args(["run", "--runtime", "ry", "--aot"])
            .arg(&script)
            .current_dir(directory.path())
            .env("RY_TYPED_LOG", "1")
            .env("RY_BENCH_REPEAT", "1")
            .env("XDG_CACHE_HOME", directory.path().join(".cache"))
            .output()
            .expect("run ry");
        let ahead_stderr = String::from_utf8_lossy(&ahead.stderr);
        // The harness prints the program's name and result, then the times.
        let result = |stdout: &[u8]| {
            String::from_utf8_lossy(stdout)
                .split_whitespace()
                .take(2)
                .collect::<Vec<_>>()
                .join(" ")
        };
        if !ahead.status.success() || result(&ahead.stdout) != result(&output.stdout) {
            failures.push(format!(
                "{name} compiled ahead of time gives `{}`, not `{}`:\n{ahead_stderr}",
                result(&ahead.stdout),
                result(&output.stdout)
            ));
            continue;
        }
        match ahead_stderr.split_once(" ahead of time in ") {
            Some((_, after)) if !after.contains("typed: compiled for") => {}
            _ => failures.push(format!(
                "{name} compiles during its run under `--aot`:\n{ahead_stderr}"
            )),
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// The typed functions `RY_TYPED_LOG` says ran in the interpreter, each with the reason the
/// native path declined. The first call of a function that converts what R returns, or calls
/// `pkg::name` before the namespace is loaded, runs in the interpreter, which records the type
/// or loads it, so those lines are left out.
fn typed_fallbacks(stderr: &str) -> Vec<(&str, &str)> {
    stderr
        .lines()
        .filter_map(|line| {
            line.strip_prefix("typed: `")?
                .split_once("` runs in the interpreter: ")
        })
        .filter(|(_, reason)| {
            !reason
                .split_once(": ")
                .is_some_and(|(_, why)| why.starts_with(AWAITING))
        })
        .collect()
}

/// One way [`typed_scripts_agree_however_they_compile`] runs a script.
struct Tiering {
    name: &'static str,
    environment: &'static [(&'static str, &'static str)],
    ahead: bool,
}

/// The interpreter alone, code compiled at each function's first call, code compiled before the
/// script starts, the same with every closure made ahead thrown away (so all of that code was
/// compiled for functions the script never binds, and every assumption it made about the script
/// fails), and compiling ahead with a tier 1 that compiles at once.
const TIERINGS: [Tiering; 5] = [
    Tiering {
        name: "interpreted",
        environment: &[("RY_JIT", "off")],
        ahead: false,
    },
    Tiering {
        name: "compiled at first call",
        environment: &[],
        ahead: false,
    },
    Tiering {
        name: "compiled ahead",
        environment: &[],
        ahead: true,
    },
    Tiering {
        name: "compiled ahead, closures discarded",
        environment: &[("RY_AHEAD_MISS", "1")],
        ahead: true,
    },
    Tiering {
        name: "compiled ahead, tier 1 forced",
        environment: &[("RY_JIT", "stress")],
        ahead: true,
    },
];

/// The ways [`typed_scripts_agree_however_they_compile`] runs a script that attaches the
/// installed package of its definitions: with the package's typed code file, and with every
/// attach from it failing, so that each version compiles in the session.
const PACKAGE_TIERINGS: [Tiering; 2] = [
    Tiering {
        name: "installed with its typed code file",
        environment: &[],
        ahead: false,
    },
    Tiering {
        name: "installed, every attach failing",
        environment: &[("RY_AHEAD_MISS", "1")],
        ahead: false,
    },
];

/// `ry run --aot` changes when typed functions compile and nothing a script can observe. Each seed
/// writes a script of typed functions and runs it every way [`TIERINGS`] lists and as an `ry build
/// --aot --exe` executable, and every run must end with the same exit code, stdout and stderr. A
/// script whose meaning does not rest on its annotations also runs with them erased, which must
/// print the same, and one whose definitions mean the same in a package also runs with them
/// installed and attached, and sourced.
///
/// The scripts are built from shapes where compiling ahead differs from compiling at a first call:
/// a call before its callee is defined, a name defined twice or rebound between calls, a definition
/// inside a block, alias-typed parameters, a conversion of what R returns (narrower than the
/// checker's type, empty, or changing type after an R call that printed), a literal that warns when
/// lowered, a statement that collects garbage between its arguments, a changed `keep.source`, and a
/// script that stops with an error partway.
#[test]
fn typed_scripts_agree_however_they_compile() {
    let _binary = ry_binary_in_use();
    if let Some(reason) =
        missing_requirement(&["ry-runtime".to_owned()], None).expect("a known requirement")
    {
        eprintln!("typed scripts: skipped, {reason}");
        return;
    }
    let directory = tempfile::tempdir().expect("temporary directory");
    let run = |script: &Path, tiering: &Tiering| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ry"));
        command.args(["run", "--runtime", "ry"]);
        if tiering.ahead {
            command.arg("--aot");
        }
        let output = command
            .arg(script)
            .current_dir(directory.path())
            .env("RY_TYPED_LOG", "1")
            .env_remove("RY_JIT")
            .env_remove("RY_AHEAD_MISS")
            .envs(tiering.environment.iter().copied())
            .env("XDG_CACHE_HOME", directory.path().join(".cache"))
            .output()
            .expect("run ry");
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        // The typed core's log says when each function compiled, which is what differs.
        let (log, errors): (Vec<&str>, Vec<&str>) =
            stderr.lines().partition(|line| line.starts_with("typed: "));
        (
            status_code(output.status),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            errors.join("\n"),
            log.join("\n"),
        )
    };
    let run_executable = |executable: &Path| {
        let output = Command::new(executable)
            .current_dir(directory.path())
            .env("RY_TYPED_LOG", "1")
            .env_remove("RY_JIT")
            .env_remove("RY_AHEAD_MISS")
            .env("XDG_CACHE_HOME", directory.path().join(".cache"))
            .output()
            .expect("run the executable");
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        let (log, errors): (Vec<&str>, Vec<&str>) =
            stderr.lines().partition(|line| line.starts_with("typed: "));
        (
            status_code(output.status),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            errors.join("\n"),
            log.join("\n"),
        )
    };
    let (mut scripts, mut ahead, mut nothing_late, mut packaged, mut attached) = (0, 0, 0, 0, 0);
    let (mut sourced_ahead, mut from_executable) = (0, 0);
    for_each_seed(16, |seed| {
        let (text, erasable) = typed_script(&mut SplitMix64(seed));
        let script = directory.path().join(format!("script_{seed}.R"));
        fs::write(&script, &text).expect("write the script");
        let (code, stdout, stderr, _) = run(&script, &TIERINGS[0]);
        for tiering in &TIERINGS[1..] {
            let (other_code, other_stdout, other_stderr, log) = run(&script, tiering);
            assert_eq!(
                (code, &stdout, &stderr),
                (other_code, &other_stdout, &other_stderr),
                "seed {seed}: {} differs from {}:\n{text}",
                tiering.name,
                TIERINGS[0].name
            );
            if tiering.name == "compiled ahead" {
                let (before, after) = log
                    .split_once(" ahead of time in ")
                    .unwrap_or_else(|| panic!("seed {seed}: nothing was compiled ahead:\n{log}"));
                ahead += usize::from(!before.ends_with("typed: compiled 0 functions"));
                nothing_late += usize::from(!after.contains("typed: compiled for"));
            }
        }
        // Built into an executable, the script attaches the code its build compiled.
        let executable = directory.path().join(format!("executable_{seed}"));
        let build = Command::new(env!("CARGO_BIN_EXE_ry"))
            .args(["build", "--aot", "--exe"])
            .arg(&script)
            .arg("-o")
            .arg(&executable)
            .current_dir(directory.path())
            .env_remove("RY_JIT")
            .env_remove("RY_AHEAD_MISS")
            .env("XDG_CACHE_HOME", directory.path().join(".cache"))
            .output()
            .expect("run ry build");
        assert!(
            build.status.success(),
            "seed {seed}: building the executable failed:\n{}\n{text}",
            String::from_utf8_lossy(&build.stderr)
        );
        let (exe_code, exe_stdout, exe_stderr, log) = run_executable(&executable);
        assert_eq!(
            (code, &stdout, &stderr),
            (exe_code, &exe_stdout, &exe_stderr),
            "seed {seed}: the executable differs from {}:\n{text}",
            TIERINGS[0].name
        );
        from_executable += usize::from(log.contains("from the executable's code file"));
        if let Some((definitions, rest)) = package_parts(&statements_of(&text)) {
            let name = format!("typedseed{seed}");
            let package = directory.path().join(&name);
            fs::create_dir_all(package.join("R")).expect("create the package");
            fs::write(
                package.join("DESCRIPTION"),
                format!(
                    "Package: {name}\nVersion: 1.0\nTitle: Seed\nDescription: A seed.\nLicense: MIT\n"
                ),
            )
            .expect("write DESCRIPTION");
            fs::write(package.join("NAMESPACE"), "exportPattern(\"^[^.]\")\n")
                .expect("write NAMESPACE");
            fs::write(
                package.join("R").join("program.R"),
                definitions.join("\n") + "\n",
            )
            .expect("write the definitions");
            let library = directory.path().join(format!("library_{seed}"));
            let install = Command::new(env!("CARGO_BIN_EXE_ry"))
                .arg("install")
                .arg(&package)
                .arg("-l")
                .arg(&library)
                .current_dir(directory.path())
                .env("XDG_CACHE_HOME", directory.path().join(".cache"))
                .output()
                .expect("run ry install");
            assert!(
                install.status.success(),
                "seed {seed}: installing the definitions failed:\n{}\n{text}",
                String::from_utf8_lossy(&install.stderr)
            );
            let user = directory.path().join(format!("use_{seed}.R"));
            fs::write(
                &user,
                format!(
                    "library({name}, lib.loc = {library:?})\n{}\n",
                    rest.join("\n")
                ),
            )
            .expect("write the script that uses the package");
            // The install wrote the package's typed code file, so the first run attaches its
            // code; the second makes every attach miss and compiles in the session instead.
            for tiering in [&PACKAGE_TIERINGS[0], &PACKAGE_TIERINGS[1]] {
                let (package_code, package_stdout, package_stderr, log) = run(&user, tiering);
                assert_eq!(
                    (code, &stdout, &stderr),
                    (package_code, &package_stdout, &package_stderr),
                    "seed {seed}: the definitions installed as a package print something else \
                     ({}):\n{text}",
                    tiering.name
                );
                if tiering.environment.is_empty() {
                    attached += usize::from(log.contains("from typedseed"));
                } else {
                    assert!(
                        !log.contains("typed: attached"),
                        "seed {seed}: {} attached code:\n{log}",
                        tiering.name
                    );
                }
            }
            packaged += 1;
            // The same definitions in a file the script sources compile ahead as `source()`
            // parses the file, before it evaluates any of it.
            let sourced = directory.path().join(format!("definitions_{seed}.R"));
            fs::write(&sourced, definitions.join("\n") + "\n").expect("write the definitions");
            let user = directory.path().join(format!("source_{seed}.R"));
            fs::write(&user, format!("source({sourced:?})\n{}\n", rest.join("\n")))
                .expect("write the script that sources the definitions");
            for tiering in [&TIERINGS[2], &TIERINGS[3]] {
                let (sourced_code, sourced_stdout, sourced_stderr, log) = run(&user, tiering);
                assert_eq!(
                    (code, &stdout, &stderr),
                    (sourced_code, &sourced_stdout, &sourced_stderr),
                    "seed {seed}: the definitions sourced from a file print something else \
                     ({}):\n{text}",
                    tiering.name
                );
                if tiering.environment.is_empty() {
                    sourced_ahead += usize::from(
                        log.lines()
                            .filter(|line| line.contains(" ahead of time in "))
                            .nth(1)
                            .is_some_and(|line| !line.starts_with("typed: compiled 0 functions")),
                    );
                }
            }
        }
        if erasable {
            let erased = directory.path().join(format!("erased_{seed}.R"));
            fs::write(&erased, &text).expect("write the script to erase");
            let status = Command::new(env!("CARGO_BIN_EXE_ry"))
                .args(["debug", "erase"])
                .arg(&erased)
                .current_dir(directory.path())
                .status()
                .expect("run ry debug erase");
            assert!(status.success(), "seed {seed}: erasing failed:\n{text}");
            let (erased_code, erased_stdout, ..) = run(&erased, &TIERINGS[1]);
            assert_eq!(
                (code, &stdout),
                (erased_code, &erased_stdout),
                "seed {seed}: the script prints something else with its annotations erased:\n{text}"
            );
        }
        scripts += 1;
    });
    // The harness is about code compiled before a script runs, so it must reach it. A script
    // that compiles nothing later is rarer, because several of the units compile at a first
    // call by design: a rebound name, a definition inside a block, a `Num.from_r`.
    assert!(
        scripts < 8
            || (ahead * 4 >= scripts * 3
                && nothing_late > 0
                && packaged > 0
                && attached > 0
                && sourced_ahead > 0
                && from_executable * 2 >= scripts),
        "of {scripts} scripts, {ahead} compiled functions ahead, {nothing_late} compiled \
         nothing later, {packaged} ran as an installed package, {attached} attached code \
         from its typed code file, {sourced_ahead} compiled a sourced file's functions ahead \
         and {from_executable} attached code from its executable"
    );
}

/// An installed package's typed code file is build output: writing it twice for one install
/// gives the same bytes, and a file damaged anywhere is refused, so the package's typed functions
/// compile in the session and the script prints what it prints with an intact file.
#[test]
fn fuzz_typed_code_file() {
    let _binary = ry_binary_in_use();
    if let Some(reason) =
        missing_requirement(&["ry-runtime".to_owned()], None).expect("a known requirement")
    {
        eprintln!("typed code file: skipped, {reason}");
        return;
    }
    let directory = tempfile::tempdir().expect("temporary directory");
    let root = directory.path();
    let package = root.join("pkg");
    fs::create_dir_all(package.join("R")).expect("create the package");
    fs::write(
        package.join("DESCRIPTION"),
        "Package: typedfile\nVersion: 1.0\nTitle: File\nDescription: A file.\nLicense: MIT\n",
    )
    .expect("write DESCRIPTION");
    fs::write(package.join("NAMESPACE"), "exportPattern(\"^[^.]\")\n").expect("write NAMESPACE");
    fs::write(
        package.join("R").join("typed.R"),
        "grow <- function(x: F64, rate: F64) -> F64 x + rate * x\n\
         total <- function(n: I64, rate: F64) -> F64 {\n  sum <- 0.0\n  \
         for (i in List.range(1, n)) {\n    sum <- grow(sum, rate) + Num.to_f64(i)\n  }\n  sum\n}\n\
         label <- function(name: Str, n: I64) -> Str Str.concat(name, Num.to_str(n))\n",
    )
    .expect("write the definitions");
    let ry = |arguments: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_ry"))
            .args(arguments)
            .current_dir(root)
            .env("RY_TYPED_LOG", "1")
            .env_remove("RY_AHEAD_MISS")
            .env("XDG_CACHE_HOME", root.join(".cache"))
            .output()
            .expect("run ry")
    };
    let installed = ry(&["install", "pkg", "-l", "first"]);
    assert!(
        installed.status.success(),
        "install failed:\n{}",
        String::from_utf8_lossy(&installed.stderr)
    );
    let typed_file = |library: &str| {
        fs::read_dir(root.join(library).join("typedfile/R"))
            .expect("the installed package's R directory")
            .map(|entry| entry.expect("a directory entry").path())
            .find(|path| path.extension().is_some_and(|extension| extension == "ryt"))
            .unwrap_or_else(|| panic!("{library} holds no typed code file"))
    };
    let original = fs::read(typed_file("first")).expect("read the typed code file");

    // A second write against the same install, with the database's stamp kept by `cp -a`.
    let copied = Command::new("cp")
        .args(["-a", "first", "second"])
        .current_dir(root)
        .status()
        .expect("run cp");
    assert!(copied.success());
    fs::write(
        root.join("write.R"),
        include_str!("../../rcmd/src/code-image.R"),
    )
    .expect("write the driver");
    let second = root.join("second").display().to_string();
    let rewritten = ry(&[
        "run",
        "--runtime",
        "ry",
        "write.R",
        "typedfile",
        &second,
        "pkg",
        "none",
        "no-image",
        "typed",
    ]);
    assert!(
        rewritten.status.success(),
        "rewriting failed:\n{}",
        String::from_utf8_lossy(&rewritten.stderr)
    );
    assert!(
        fs::read(typed_file("second")).expect("read the second file") == original,
        "two writes against one install give different bytes"
    );

    fs::write(
        root.join("use.R"),
        "library(typedfile, lib.loc = \"first\")\nprint(total(1000, 0.001))\nprint(label(\"a\", 3))\n",
    )
    .expect("write the script");
    let intact = ry(&["run", "--runtime", "ry", "use.R"]);
    let intact_stderr = String::from_utf8_lossy(&intact.stderr);
    assert!(
        intact.status.success() && intact_stderr.contains("typed: attached `total`"),
        "the intact file is not attached:\n{intact_stderr}"
    );
    let path = typed_file("first");
    for_each_seed(16, |seed| {
        let mut rng = SplitMix64(seed);
        let mut damaged = original.clone();
        // The bytes that mean something: the header and metadata (whose length is the header's
        // fifth word), and the code and data from the 64 KiB boundary on, not the padding.
        let word = |index: usize| {
            let start = 12 + 8 * index;
            u64::from_le_bytes(
                original[start..start + 8]
                    .try_into()
                    .expect("a header word"),
            )
        };
        let metadata_end = 116 + word(4);
        let code_offset = word(6);
        let at = if rng.next_u64() % 2 == 0 {
            rng.next_u64() % metadata_end
        } else {
            code_offset + rng.next_u64() % (original.len() as u64 - code_offset)
        } as usize;
        if rng.next_u64() % 4 == 0 {
            damaged.truncate(at);
        } else {
            damaged[at] ^= 1 << (rng.next_u64() % 8);
        }
        fs::write(&path, &damaged).expect("write the damaged file");
        let output = ry(&["run", "--runtime", "ry", "use.R"]);
        assert_eq!(
            (status_code(output.status), &output.stdout),
            (status_code(intact.status), &intact.stdout),
            "seed {seed}: a file damaged at byte {at} changes what the script prints:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    });
}

/// A generated script's top-level statements, each with the `#:` block above it.
fn statements_of(text: &str) -> Vec<String> {
    let mut statements: Vec<String> = Vec::new();
    let mut attached = false;
    for line in text.lines() {
        let continues = line.starts_with([' ', '}']);
        match statements.last_mut() {
            Some(last) if continues || attached => {
                last.push('\n');
                last.push_str(line);
            }
            _ => statements.push(line.to_owned()),
        }
        attached = line.starts_with("#:");
    }
    statements
}

/// The definitions of a script as a package holds them, and the statements left to the script
/// that attaches it, when the script means the same that way: each name is defined once, at the
/// top level, and the script never binds or removes one of them.
fn package_parts(statements: &[String]) -> Option<(Vec<String>, Vec<String>)> {
    let code_of = |statement: &str| {
        statement
            .lines()
            .find(|line| !line.starts_with("#:"))
            .unwrap_or_default()
            .to_owned()
    };
    let is_definition = |statement: &str| {
        let code = code_of(statement);
        code.starts_with("alias ")
            || code.starts_with("type ")
            || code.split_once(" <- ").is_some_and(|(name, value)| {
                name.chars()
                    .all(|character| character.is_alphanumeric() || character == '_')
                    && value.starts_with("function(")
            })
    };
    let (definitions, rest): (Vec<String>, Vec<String>) = statements
        .iter()
        .cloned()
        .partition(|statement| is_definition(statement));
    let mut names: Vec<String> = definitions
        .iter()
        .filter_map(|definition| {
            let code = code_of(definition);
            Some(code.split_once(" <- ")?.0.to_owned())
        })
        .collect();
    let defined = names.len();
    names.sort_unstable();
    names.dedup();
    let rebinds = rest
        .iter()
        .any(|statement| statement.contains(" <- ") || statement.starts_with("rm("));
    (names.len() == defined && !rebinds && !definitions.is_empty()).then_some((definitions, rest))
}

/// A session limits how many closures it compiles, because a running program can make closures
/// without end. A script's own definitions are not such closures: all of them compile before the
/// script starts, and the function the script then calls is among them.
#[test]
fn a_script_with_more_definitions_than_the_closure_limit_compiles_them_all_ahead() {
    let _binary = ry_binary_in_use();
    if let Some(reason) =
        missing_requirement(&["ry-runtime".to_owned()], None).expect("a known requirement")
    {
        eprintln!("many definitions: skipped, {reason}");
        return;
    }
    let directory = tempfile::tempdir().expect("temporary directory");
    let mut text = String::new();
    for index in 0..4200 {
        text.push_str(&format!(
            "f{index} <- function(x: F64) -> F64 x + {index}.5\n"
        ));
    }
    text.push_str("hot <- function(x: F64) -> F64 x * 2.5\nprint(hot(1))\nprint(f4199(1))\n");
    let script = directory.path().join("many.R");
    fs::write(&script, text).expect("write the script");
    let output = Command::new(env!("CARGO_BIN_EXE_ry"))
        .args(["run", "--runtime", "ry", "--aot"])
        .arg(&script)
        .current_dir(directory.path())
        .env("RY_TYPED_LOG", "1")
        .env_remove("RY_JIT")
        .env_remove("RY_AHEAD_MISS")
        .env("XDG_CACHE_HOME", directory.path().join(".cache"))
        .output()
        .expect("run ry");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "[1] 2.5\n[1] 4200.5\n",
        "{stderr}"
    );
    let (_, after) = stderr
        .split_once("typed: compiled 4201 functions ahead of time in ")
        .unwrap_or_else(|| {
            panic!(
                "not every definition compiled ahead:\n{}",
                last_lines(&stderr)
            )
        });
    assert!(
        !after.contains("typed: "),
        "the run compiled or refused later:\n{after}"
    );
}

fn last_lines(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(5)..].join("\n")
}

/// A script of typed functions and the calls that print what they give, and whether it means
/// the same with its annotations erased. Every number is printed as an `F64`, which prints the
/// same whether or not the checker made the literals behind it `I64`.
fn typed_script(rng: &mut SplitMix64) -> (String, bool) {
    let mut parts: Vec<Vec<String>> = Vec::new();
    let mut erasable = true;
    for index in 0..rng.below(4) + 2 {
        let n = rng.below(9) + 2;
        let mut lines = match rng.below(21) {
            0 => {
                let operator = ["+", "*", "-"][rng.below(3)];
                let mut definitions = vec![
                    format!(
                        "sum_{index} <- function(n: I64) -> I64 {{\n  total <- 0\n  for (i in \
                         List.range(1, n)) total <- total + square_{index}(i)\n  total\n}}"
                    ),
                    format!("square_{index} <- function(x: I64) -> I64 x {operator} x"),
                ];
                if rng.chance(1, 2) {
                    definitions.reverse();
                }
                definitions.push(format!("print(Num.to_f64(sum_{index}({n})))"));
                definitions
            }
            1 => vec![
                format!(
                    "mean_{index} <- function(xs: List<F64>) -> F64 List.sum(xs) / \
                     Num.to_f64(List.len(xs))"
                ),
                format!(
                    "spread_{index} <- function(n: I64) -> F64 mean_{index}([1.5, Num.to_f64(n), \
                     0.25])"
                ),
                format!("print(spread_{index}({n}))"),
                format!("print(mean_{index}([2.5, {n}.5]))"),
            ],
            2 => {
                let keyword = ["type", "alias"][rng.below(2)];
                vec![
                    format!("{keyword} Shape_{index} = :Circle(radius: F64) | :Square(side: F64)"),
                    format!(
                        "both_{index} <- function(size: F64) -> F64 area_{index}(:Circle(radius \
                         = size)) + area_{index}(:Square(side = size))"
                    ),
                    format!(
                        "area_{index} <- function(shape: Shape_{index}) -> F64 {{\n  match \
                         (shape) {{\n    :Circle(radius = r) => 3 * r * r\n    :Square(side = \
                         s) => s * s\n  }}\n}}"
                    ),
                    format!("print(both_{index}({n}.5))"),
                    format!("print(area_{index}(:Square(side = {n}.25)))"),
                ]
            }
            3 => vec![
                format!("step_{index} <- function(x: I64) -> I64 x + 1"),
                format!("twice_{index} <- function(x: I64) -> I64 step_{index}(step_{index}(x))"),
                format!("print(Num.to_f64(twice_{index}({n})))"),
                format!("step_{index} <- function(x: I64) -> I64 x + 100"),
                format!("print(Num.to_f64(twice_{index}({n})))"),
            ],
            4 => vec![
                format!("first_{index} <- function(x: F64) -> F64 x + 0.5"),
                format!("through_{index} <- function(x: F64) -> F64 first_{index}(x) * 2"),
                format!("print(through_{index}({n}))"),
                format!("kept_{index} <- first_{index}"),
                format!("first_{index} <- function(x: F64) -> F64 x - 0.5"),
                format!("print(through_{index}({n}))"),
                format!("print(kept_{index}({n}))"),
            ],
            5 => vec![
                format!("quarter_{index} <- function(x: F64) -> F64 half_{index}(half_{index}(x))"),
                format!("if (TRUE) {{\n  half_{index} <- function(x: F64) -> F64 x / 2\n}}"),
                format!("print(quarter_{index}({n}))"),
            ],
            6 => vec![
                format!(
                    "count_{index} <- function(n: I64) -> F64 {{\n  xs <- \
                     List.from_r(base::seq_len(Num.to_r(n)) * 0.5)\n  List.sum(xs)\n}}"
                ),
                format!("print(count_{index}({n}))"),
                format!("print(count_{index}({n} + 1))"),
            ],
            7 => vec![
                format!("alias Point_{index} = Record{{x: F64, y: F64}}"),
                format!("norm_{index} <- function(p: Point_{index}) -> F64 p$x * p$x + p$y * p$y"),
                format!(
                    "far_{index} <- function(scale: F64) -> F64 norm_{index}((x = scale, y = 2 * \
                     scale))"
                ),
                format!("print(far_{index}({n}.5))"),
            ],
            8 => vec![
                format!(
                    "shout_{index} <- function(s: Str, loud: Bool) -> Str if (loud) \
                     Str.concat(s, \"!\") else s"
                ),
                format!("print(shout_{index}(\"seed {n}\", TRUE))"),
                format!("print(shout_{index}(\"seed {n}\", FALSE))"),
            ],
            9 => vec![
                "options(keep.source = TRUE)".to_owned(),
                format!(
                    "fib_{index} <- function(n: I64) -> I64 if (n < 2) n else fib_{index}(n - 1) \
                     + fib_{index}(n - 2)"
                ),
                format!("print(Num.to_f64(fib_{index}({n})))"),
                "options(keep.source = FALSE)".to_owned(),
            ],
            10 => {
                let mut definitions = vec![
                    format!(
                        "even_{index} <- function(n: I64) -> Bool if (n == 0) TRUE else \
                         odd_{index}(n - 1)"
                    ),
                    format!(
                        "odd_{index} <- function(n: I64) -> Bool if (n == 0) FALSE else \
                         even_{index}(n - 1)"
                    ),
                ];
                if rng.chance(1, 2) {
                    definitions.reverse();
                }
                definitions.push(format!("print(even_{index}({n}))"));
                definitions
            }
            11 => vec![
                // Lowering the literal signals a warning, which must wait for the statement's
                // turn and for the handler the statement before it may have set.
                format!("near_{index} <- function(x: F64) -> F64 x + 0.25"),
                ["options(warn = 1)", "options(warn = 0)"][rng.below(2)].to_owned(),
                format!("print(near_{index}({n}.5L))"),
                "options(warn = 0)".to_owned(),
            ],
            12 => {
                // R code the checker types as `double` gives integers here, or no items at
                // all, and the conversion gives the checker's `List<F64>` in every tier.
                let vector = if rng.chance(1, 2) {
                    format!("abs(-{n}:{n})")
                } else {
                    format!("abs(-{n}:{n})[0]")
                };
                vec![
                    format!("whole_{index} <- function() {vector}"),
                    format!(
                        "width_{index} <- function(k: I64) -> F64 {{\n  xs <- \
                         List.from_r(whole_{index}())\n  Num.to_f64(List.sum(xs)) + \
                         Num.to_f64(k)\n}}"
                    ),
                    format!("print(width_{index}({n}))"),
                    format!("print(width_{index}({n} + 1))"),
                ]
            }
            13 => vec![
                // The collection runs in the middle of a statement, whose later arguments
                // must survive it although the script handed the statement out already.
                format!("part_{index} <- function(x: F64) -> F64 x / 2"),
                format!(
                    "churn_{index} <- function() {{\n  gc()\n  for (k in 1:2000) kept <- \
                     list(k, \"s\")\n  {n}\n}}"
                ),
                format!(
                    "str(list(first = part_{index}(churn_{index}()), second = \"text {n}\", \
                     third = c({n}.5, 2.5)))"
                ),
            ],
            14 => {
                // The checker cannot type what `get` finds, so the code compiles for the type
                // the conversion gave first, and gives up when it gives another after an R call
                // that printed. Printing an `I64` shows ry's suffix, which erased code lacks.
                erasable = false;
                vec![
                    format!("assign(\"rate_{index}\", {n}.5)"),
                    format!(
                        "read_{index} <- function() {{\n  cat(\"read {index}\\n\")\n  \
                         get(\"rate_{index}\")\n}}"
                    ),
                    format!(
                        "scaled_{index} <- function(k: I64) -> F64 {{\n  cat(\"before \
                         {index}\\n\")\n  y <- Num.from_r(read_{index}())\n  print(y)\n  \
                         Num.to_f64(k)\n}}"
                    ),
                    format!("print(scaled_{index}({n}))"),
                    format!("print(scaled_{index}({n}))"),
                    format!("assign(\"rate_{index}\", as.integer({n}))"),
                    format!("print(scaled_{index}({n}))"),
                    format!("assign(\"rate_{index}\", {n}.25)"),
                    format!("print(scaled_{index}({n}))"),
                ]
            }
            15 => {
                // Two functions too large to inline call each other, so whichever compiles first
                // calls the other while that one is still being compiled.
                let mut definitions: Vec<String> = [("a", "b", 3, 7), ("b", "a", 5, 11)]
                    .iter()
                    .map(|(own, other, factor, modulus)| {
                        format!(
                            "walk_{own}_{index} <- function(n: I64, acc: I64) -> I64 {{\n  if (n \
                             <= 0) return(acc)\n  x <- n * {factor}\n  y <- x %% {modulus}\n  \
                             z <- if (y > 3) x + y else x - y\n  w <- z * 2 + acc\n  \
                             walk_{other}_{index}(n - 1, w %% 1000)\n}}"
                        )
                    })
                    .collect();
                if rng.chance(1, 2) {
                    definitions.reverse();
                }
                definitions.push(format!("print(Num.to_f64(walk_a_{index}({n}, 0)))"));
                definitions.push(format!("print(Num.to_f64(walk_b_{index}({n}, 1)))"));
                definitions
            }
            16 => {
                // A recursion that takes a function compiles once per passed function, with the
                // value the literal reads from its caller passed along.
                let mut definitions = vec![
                    format!(
                        "fold_{index} <- function(n: I64, f: fn(k: I64) -> I64) -> I64 if (n <= \
                         0) 0 else f(n) + fold_{index}(n - 1, f)"
                    ),
                    format!(
                        "times_{index} <- function(n: I64, by: I64) -> I64 fold_{index}(n, \\(k) \
                         k * by)"
                    ),
                ];
                if rng.chance(1, 2) {
                    definitions.reverse();
                }
                definitions.push(format!("print(Num.to_f64(times_{index}({n}, 3)))"));
                definitions.push(format!("print(Num.to_f64(times_{index}({n} + 1, 2)))"));
                definitions
            }
            17 => {
                // A call R returns invisibly shows nothing at the top level, however it compiles,
                // also through a function that ends in calling it.
                let ending = match rng.below(3) {
                    0 => format!("y <- x * {n}"),
                    1 => "for (i in List.range(1, 2)) cat(Num.to_r(x), \"\\n\")".to_owned(),
                    _ => format!("if (x > {n}) stop(\"big\")\n  y <- x + 1"),
                };
                let result = if ending.starts_with("for") {
                    "NULL"
                } else {
                    "F64"
                };
                vec![
                    format!("quiet_{index} <- function(x: F64) -> {result} {{\n  {ending}\n}}"),
                    format!("via_{index} <- function(x: F64) -> {result} quiet_{index}(x)"),
                    format!("quiet_{index}({n})"),
                    format!("via_{index}({n})"),
                    format!("print(via_{index}({n}))"),
                ]
            }
            18 => {
                // A self tail call runs without a new frame in every tier, so a depth past R's
                // `expressions` limit works, with counted parameters too. Erased code is plain
                // R, whose recursion stops at that limit.
                erasable = false;
                let depth = 6000 + n;
                let (parameter, start, step, measure) = match rng.below(3) {
                    0 => (
                        "I64",
                        "0i64".to_owned(),
                        format!("total + n %% {n}i64"),
                        "total",
                    ),
                    1 => (
                        "Str",
                        "\"\"".to_owned(),
                        "if (n %% 3i64 == 0i64) Str.concat(total, \"a\") else total".to_owned(),
                        "Str.count_utf8_bytes(total)",
                    ),
                    _ => (
                        "List<I64>",
                        "List.with_capacity(1i64)".to_owned(),
                        "List.append(total, n)".to_owned(),
                        "List.len(total)",
                    ),
                };
                let body = if rng.chance(1, 2) {
                    format!("if (n == 0i64) {measure} else tail_{index}(n - 1i64, {step})")
                } else {
                    format!(
                        "{{\n  if (n == 0i64) return({measure})\n  tail_{index}(n - 1i64, {step})\n}}"
                    )
                };
                vec![
                    format!("tail_{index} <- function(n: I64, total: {parameter}) -> I64 {body}"),
                    format!("start_{index} <- {start}"),
                    format!("print(tail_{index}({depth}i64, start_{index}))"),
                ]
            }
            19 => {
                // An argument written in ry is computed at the call, in the order the call writes
                // it, also when the body never reads it. Erased code is lazy.
                erasable = false;
                let read = ["List.sum(xs) + y", "y", "y + List.sum(xs)"][rng.below(3)];
                let mut arguments = [
                    format!("xs = List.from_r(told_{index}(\"xs\", c({n}.5, 2)))"),
                    format!("y = Num.from_r(told_{index}(\"y\", {n}.25))"),
                ];
                if rng.chance(1, 2) {
                    arguments.reverse();
                }
                let call = format!("taken_{index}({})", arguments.join(", "));
                vec![
                    format!(
                        "told_{index} <- function(name, value) {{\n  cat(name, \"\\n\")\n  \
                         value\n}}"
                    ),
                    format!(
                        "taken_{index} <- function(xs: List<F64>, y: F64) -> F64 {{\n  \
                         cat(\"body {index}\\n\")\n  {read}\n}}"
                    ),
                    format!("print({call})"),
                    format!("plainly_{index} <- function() {call}"),
                    format!("for (k in 1:3) print(plainly_{index}())"),
                ]
            }
            _ => vec![
                format!("plain_{index} <- function(x) x + 1"),
                format!(
                    "#: fn(x: F64) -> F64\nvia_r_{index} <- function(x) \
                     Num.from_r(plain_{index}(Num.to_r(x)))"
                ),
                format!("print(via_r_{index}({n}))"),
                format!("print(via_r_{index}({n}.5))"),
            ],
        };
        if index == 0 && rng.chance(1, 3) {
            lines.push("print(\"between\")".to_owned());
        }
        parts.push(lines);
    }
    // Statements of different parts mix, each part keeping its own order, so a definition
    // often comes after calls of other functions have run.
    let mut statements = Vec::new();
    while !parts.is_empty() {
        let part = rng.below(parts.len());
        statements.push(parts[part].remove(0));
        if parts[part].is_empty() {
            parts.swap_remove(part);
        }
    }
    match rng.below(8) {
        0 => {
            // The argument check of a typed function fails, which erased code has none of.
            erasable = false;
            statements.push("strict_end <- function(x: I64) -> I64 x * x".to_owned());
            statements.push("print(Num.to_f64(strict_end(\"a\")))".to_owned());
            statements.push("print(\"not reached\")".to_owned());
        }
        1 => {
            statements.push("gone_end <- function(x: F64) -> F64 x + 1".to_owned());
            statements.push("uses_end <- function(x: F64) -> F64 gone_end(x)".to_owned());
            statements.push("print(uses_end(1))".to_owned());
            statements.push("rm(gone_end)".to_owned());
            statements.push("print(uses_end(2))".to_owned());
            statements.push("print(\"not reached\")".to_owned());
        }
        2 => {
            statements.push("stop(\"the script ends here\")".to_owned());
            statements.push("after_end <- function(x: F64) -> F64 x".to_owned());
        }
        _ => {}
    }
    (statements.join("\n") + "\n", erasable)
}

/// Functions `ry check` passes as native that the typed core still runs in the interpreter: the
/// program, the top-level function, and a part of the typed core's reason. Each is a gap in the
/// typed core, because the `native` rule accepts what the function does. An entry that stops
/// falling back fails the test, so the list only shrinks.
const NATIVE_CHECK_EXCEPTIONS: [(&str, &str, &str); 0] = [];

/// How the typed core says that a function it calls is the one it could not compile, or that
/// the call leaves out a parameter whose default the callee's finding is about.
const CALLEE_REFUSED: [&str; 2] = [
    "a typed function it calls does not compile",
    "is not made of constants, operators, the standard library",
];

/// One strict typed program of the corpus `native_diagnostics_agree_with_the_typed_core` runs.
struct NativeProgram {
    name: String,
    source: String,
    /// Files the program reads from its working directory when it runs.
    siblings: Vec<PathBuf>,
    /// Whether the program is written for strict mode, so it must report no error but the `native`
    /// and `interpreted` findings of the functions its `# blocked:` header names. A program that is
    /// not is left out when strict mode finds another error in it.
    stated: bool,
}

/// `ry check` and the typed core must agree on which functions run natively. In strict mode a
/// function with a signature in ry types gets a finding for whatever keeps it off native code (a
/// `native` error for an R value, an `interpreted` warning for ry the typed core does not compile
/// yet), and one without a finding must not fall back to the interpreter. Each program is checked
/// in strict mode and run with `RY_TYPED_LOG`, and every fallback must belong to a function with a
/// finding, a declared boundary function, or one `NATIVE_CHECK_EXCEPTIONS` pins.
///
/// A program under `tests/native` states in its header `# blocked: f, g` (the top-level functions
/// that must get a finding) and `# boundary: h` (those with an R type in their signature, which the
/// interpreter runs). It runs
/// without strict mode, which refuses to run a program with an error, and the typed core compiles
/// the same either way.
#[test]
fn native_diagnostics_agree_with_the_typed_core() {
    let _binary = ry_binary_in_use();
    if let Some(reason) =
        missing_requirement(&["ry-runtime".to_owned()], None).expect("a known requirement")
    {
        eprintln!("native diagnostics: skipped, {reason}");
        return;
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let files = |directory: PathBuf, suffix: &str| -> Vec<(String, PathBuf)> {
        let mut found: Vec<(String, PathBuf)> = fs::read_dir(&directory)
            .unwrap_or_else(|error| panic!("read {}: {error}", directory.display()))
            .map(|entry| entry.expect("a directory entry").path())
            .filter_map(|path| {
                let name = path.file_name()?.to_str()?.strip_suffix(suffix)?.to_owned();
                Some((name, path))
            })
            .collect();
        found.sort();
        found
    };
    let read = |path: &Path| {
        fs::read_to_string(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
    };
    let mut programs = Vec::new();
    let bench = root.join("tools/bench");
    let harness = read(&bench.join("harness.typed.R"));
    for suite in ["kernels", "applications"] {
        for (name, path) in files(bench.join(suite), ".typed.R") {
            programs.push(NativeProgram {
                name,
                source: format!("# boundary: measure\n{harness}\n{}", read(&path)),
                siblings: Vec::new(),
                stated: true,
            });
        }
    }
    for suite in ["awfy", "rcp", "shootout"] {
        let directory = bench.join("public").join(suite);
        for (name, path) in files(directory.clone(), ".typed.R") {
            let source = read(&path);
            // A program that reads another benchmark's output runs that benchmark first.
            let siblings = source
                .split("sys.source(\"")
                .skip(1)
                .filter_map(|rest| Some(directory.join(rest.split_once('"')?.0)))
                .collect();
            programs.push(NativeProgram {
                name: format!("{suite}-{name}"),
                source,
                siblings,
                stated: true,
            });
        }
    }
    for (name, path) in files(root.join("tools/climb/friendly"), ".R") {
        let source = read(&path);
        if source.starts_with("# expect: ok") {
            programs.push(NativeProgram {
                name: format!("friendly-{name}"),
                source,
                siblings: Vec::new(),
                stated: false,
            });
        }
    }
    for (name, path) in files(root.join("crates/ry/tests/native"), ".R") {
        programs.push(NativeProgram {
            name,
            source: read(&path),
            siblings: Vec::new(),
            stated: true,
        });
    }

    let directory = tempfile::tempdir().expect("temporary directory");
    let mut failures = Vec::new();
    let mut pinned = vec![false; NATIVE_CHECK_EXCEPTIONS.len()];
    // The standard library functions a function of the corpus calls and then runs natively.
    let mut exercised = vec![false; COMPILED_STD.len()];
    // Each program checks and runs in its own projects, so the processes run in parallel and the
    // findings are read in program order afterwards.
    let outputs = in_parallel(&programs, |program| {
        let project = |strict: bool| {
            let project = directory
                .path()
                .join(if strict { "check" } else { "run" })
                .join(&program.name);
            fs::create_dir_all(&project).expect("create the project");
            fs::write(
                project.join("ry.toml"),
                format!("[check]\ntyping = true\nstrict = {strict}\n"),
            )
            .expect("write ry.toml");
            fs::write(project.join("main.R"), &program.source).expect("write the program");
            project
        };
        let check = Command::new(env!("CARGO_BIN_EXE_ry"))
            .args(["check", "--output", "json", "main.R"])
            .current_dir(project(true))
            .env("XDG_CACHE_HOME", directory.path().join(".cache"))
            .output()
            .expect("run ry check");
        let run_project = project(false);
        for sibling in &program.siblings {
            let file_name = sibling.file_name().expect("a sibling file name");
            fs::copy(sibling, run_project.join(file_name)).expect("copy the sibling");
        }
        let run = Command::new(env!("CARGO_BIN_EXE_ry"))
            .args(["run", "--runtime", "ry", "main.R"])
            .current_dir(run_project)
            .env("RY_TYPED_LOG", "1")
            .env("RY_BENCH_REPEAT", "1")
            .env("XDG_CACHE_HOME", directory.path().join(".cache"))
            .output()
            .expect("run ry");
        (check, run)
    });
    for (program, outputs) in programs.iter().zip(outputs) {
        let name = &program.name;
        let (check, run) = match outputs {
            Ok(outputs) => outputs,
            Err(message) => {
                failures.push(format!("{name}: panicked: {message}"));
                continue;
            }
        };
        let lines: Vec<&str> = program.source.lines().collect();
        // A definition at the start of a line owns the lines up to the next top-level statement.
        let mut owner = None;
        let owners: Vec<Option<&str>> = lines
            .iter()
            .map(|line| {
                if line.starts_with(|first: char| first.is_alphabetic() || first == '.') {
                    // The name may carry the function's type, as in `f: fn(x: I64) -> I64`.
                    owner = line
                        .split_once(" <- function")
                        .map(|(defined, _)| {
                            defined.split_once(": ").map_or(defined, |(name, _)| name)
                        })
                        .filter(|defined| !defined.contains(' '));
                }
                owner
            })
            .collect();
        let listed = |header: &str| -> Vec<&str> {
            lines
                .iter()
                .filter_map(|line| line.strip_prefix(header))
                .flat_map(|names| names.split(',').map(str::trim))
                .collect()
        };
        let boundary = listed("# boundary:");
        let stated_blocked = listed("# blocked:");

        let mut blocked: Vec<&str> = Vec::new();
        let mut other_errors = Vec::new();
        for line in String::from_utf8_lossy(&check.stdout).lines() {
            let finding: Value = serde_json::from_str(line)
                .unwrap_or_else(|error| panic!("{name}: `{line}` is not a finding: {error}"));
            let code = finding["code"].as_str().unwrap_or_default();
            if code != "native" && code != "interpreted" {
                if finding["severity"] == "error" {
                    other_errors.push(format!(
                        "{name}: an error other than `native`, [{code}] {}",
                        finding["message"]
                    ));
                }
                continue;
            }
            let line = finding["line"].as_u64().unwrap_or_default() as usize;
            let function = line
                .checked_sub(1)
                .and_then(|index| owners.get(index).copied().flatten())
                .unwrap_or("the top level");
            if !blocked.contains(&function) {
                blocked.push(function);
            }
        }
        if !other_errors.is_empty() {
            if program.stated {
                failures.append(&mut other_errors);
            }
            continue;
        }
        if program.stated {
            for function in &stated_blocked {
                if !blocked.contains(function) {
                    failures.push(format!(
                        "{name}: `{function}` is stated as blocked and has no `native` finding"
                    ));
                }
            }
            for function in &blocked {
                if !stated_blocked.contains(function) {
                    failures.push(format!(
                        "{name}: `{function}` has a `native` finding the program does not state"
                    ));
                }
            }
        }

        let stderr = String::from_utf8_lossy(&run.stderr);
        if !run.status.success() {
            failures.push(format!("{name} failed:\n{stderr}"));
            continue;
        }
        // Every fallback of a function with no finding fails below, so a call in such a
        // function ran natively.
        for (line, owner) in lines.iter().zip(&owners) {
            let Some(owner) = owner else { continue };
            if boundary.contains(owner) || blocked.contains(owner) {
                continue;
            }
            for (function, exercised) in COMPILED_STD.iter().zip(&mut exercised) {
                *exercised |= line.match_indices(function).any(|(at, _)| {
                    line[at + function.len()..].starts_with('(')
                        && !line[..at].ends_with(|before: char| {
                            before.is_alphanumeric() || before == '_' || before == '.'
                        })
                });
            }
        }
        for (function, reason) in typed_fallbacks(&stderr) {
            // A fallback names the function that ran, which may be a local one.
            let function = lines
                .iter()
                .zip(&owners)
                .find(|(line, _)| {
                    line.trim_start()
                        .strip_prefix(function)
                        .is_some_and(|rest| rest.starts_with(" <- "))
                })
                .and_then(|(_, owner)| *owner)
                .unwrap_or(function);
            // A function falls back with its callee, which is the one that has the finding.
            let calls_blocked = CALLEE_REFUSED
                .iter()
                .any(|refused| reason.contains(refused))
                && lines.iter().zip(&owners).any(|(line, owner)| {
                    *owner == Some(function)
                        && blocked.iter().any(|callee| {
                            *callee != function && line.contains(&format!("{callee}("))
                        })
                });
            if boundary.contains(&function) || blocked.contains(&function) || calls_blocked {
                continue;
            }
            let exception = NATIVE_CHECK_EXCEPTIONS
                .iter()
                .position(|(listed, pinned, why)| {
                    listed == name && *pinned == function && reason.contains(why)
                });
            match exception {
                Some(exception) => pinned[exception] = true,
                None => failures.push(format!(
                    "{name}: `ry check` reports nothing that keeps `{function}` off native code, \
                     and it runs in the interpreter: {reason}"
                )),
            }
        }
    }
    for ((program, function, _), pinned) in NATIVE_CHECK_EXCEPTIONS.iter().zip(pinned) {
        if !pinned {
            failures.push(format!(
                "{program}: `{function}` is pinned as an exception and no longer falls back; \
                 remove it from `NATIVE_CHECK_EXCEPTIONS`"
            ));
        }
    }
    for (function, exercised) in COMPILED_STD.iter().zip(exercised) {
        if !exercised {
            failures.push(format!(
                "`{function}` is listed in `semantics::native::COMPILED_STD`, and no function of \
                 the corpus that runs natively calls it; add a program under `tests/native`"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// Compiled code rebuilds the frame of an inlined call while the profile summary counts. A call
/// that starts under the summary runs whole on the general path, which a half-run call cannot,
/// so the rebuilt frame is pushed. The last ten calls of `inner` take a branch that never ran
/// while tier 0 recorded, which leaves compiled code inside the inlined call and returns a value.
#[test]
fn inlined_frames_rebuild_under_the_profile_summary() {
    let script = "inner <- function(x) if (x > 19990) nchar(\"late\") else x + 1\n\
                  outer <- function(x) inner(x) + 1\n\
                  total <- 0\n\
                  for (i in seq_len(20000)) total <- total + outer(i)\n\
                  cat(total, \"\\n\")\n";
    let Some((summary, stdout)) = profile_summary(&[("frames.R", script)]) else {
        return;
    };
    assert_eq!(stdout, "199850075 \n");
    let exits = summary_count(&summary, "JIT deoptimizations");
    assert!(
        exits > 0,
        "compiled code never left an inlined call, so no frame was rebuilt"
    );
}

/// A typed call the typed core declines still reads its arguments first. When an argument is a
/// call made in a slot frame, finding that call's function must not give the frame an
/// environment, which a lookup in its pending environment would, on every call.
#[test]
fn declined_typed_calls_keep_slot_frames() {
    const CALLS: u64 = 20_000;
    let script = format!(
        "alias Region = :North | :South\n\
         alias Order = Record{{net: F64, region: Region}}\n\
         tax_rate <- function(region: Region) -> F64 {{\n\
         \x20 match (region) {{\n\
         \x20   :North => 0.2\n\
         \x20   :South => 0.1\n\
         \x20 }}\n\
         }}\n\
         alias Taxed = Record{{net: F64, tax: F64}}\n\
         taxed <- function(order: Order) -> Taxed {{\n\
         \x20 tax <- order$net * tax_rate(order$region)\n\
         \x20 (net = order$net, tax = tax)\n\
         }}\n\
         total: F64 <- 0\n\
         for (i in List.range(1, {CALLS})) total <- total + taxed((net = 1.0, region = :North))$tax\n\
         print(total)\n"
    );
    let manifest = "[check]\ntyping = true\nstrict = true\n";
    let Some((summary, stdout)) = profile_summary(&[("ry.toml", manifest), ("taxed.R", &script)])
    else {
        return;
    };
    assert_eq!(stdout, "[1] 4000\n");
    let reified = summary_count(
        &summary,
        "slot frames that switched to reading their variables by name",
    );
    assert!(
        reified < CALLS / 10,
        "{reified} slot frames read their variables by name in {CALLS} calls of `taxed`"
    );
}

/// A strict typed function that runs natively reads its arguments from the caller's slots
/// without forcing them, and settles each promise it reads as forcing would. A wrapper that runs
/// in a slot frame then returns with no promise left unforced, so it keeps its slots: one that
/// still counted a settled promise would get an environment on every call. `both` reads the
/// same promise twice, which settles it once.
#[test]
fn native_typed_calls_keep_slot_frames() {
    const CALLS: u64 = 20_000;
    let script = format!(
        "twice <- function(v: F64) -> F64 v * 2.0\n\
         add <- function(a: F64, b: F64) -> F64 a + b\n\
         doubled <- function(v) twice(v)\n\
         both <- function(v) add(v, v)\n\
         x: F64 <- 0\n\
         total: F64 <- 0\n\
         for (k in List.range(1, {CALLS})) {{\n\
         \x20 x <- x + 1.0\n\
         \x20 total <- total + doubled(x + 0.5) + both(x + 0.5)\n\
         }}\n\
         print(total)\n"
    );
    let manifest = "[check]\ntyping = true\nstrict = true\n";
    let Some((summary, stdout)) = profile_summary(&[("ry.toml", manifest), ("wrapped.R", &script)])
    else {
        return;
    };
    // Each iteration adds 4 * (k + 0.5).
    assert_eq!(stdout, "[1] 800080000\n");
    let reified = summary_count(
        &summary,
        "slot frames that switched to reading their variables by name",
    );
    assert!(
        reified < CALLS / 10,
        "{reified} slot frames read their variables by name in {CALLS} calls of each wrapper"
    );
}

/// A promise made over a slot frame's pending environment counts as unforced however it is
/// made. Here `do.call` evaluates a call in the frame `parent.frame()` names, which makes the
/// promise of `x` over the pending environment outside the slot frame's own call setup; a frame
/// that missed it would count one promise too few when it is forced, and could return without
/// the environment a promise still needs.
#[test]
fn promises_over_slot_frames_are_counted() {
    let script = "show <- function() do.call(print, list(quote(x)), envir = parent.frame())\n\
                  f <- function(x) { show(); NULL }\n\
                  for (i in 1:3) f(i)\n\
                  later <- function() do.call(function(y) function() y, list(quote(x)), envir = parent.frame())\n\
                  g <- function(x) later()\n\
                  k <- g(3)\n\
                  print(k())\n";
    if let Some((_, stdout)) = profile_summary(&[("counted.R", script)]) {
        assert_eq!(stdout, "[1] 1\n[1] 2\n[1] 3\n[1] 3\n");
    }
}

/// Native code reads a promise over a slot frame only when forcing it could give nothing but
/// that value. A slot holding a missing argument is not such a promise: the call goes to the
/// interpreter, which raises R's error for it.
#[test]
fn native_reads_leave_missing_arguments_to_the_interpreter() {
    let script = "twice <- function(v: F64) -> F64 v * 2.0\n\
                  f <- function(a) twice(a)\n\
                  x: F64 <- 0\n\
                  for (k in List.range(1, 3)) {\n\
                  \x20 x <- x + 1.0\n\
                  \x20 print(f(x + 0.5))\n\
                  }\n\
                  tryCatch(do.call(f, list()), error = function(e) cat(conditionMessage(e), \"\\n\"))\n";
    let manifest = "[check]\ntyping = true\nstrict = true\n";
    if let Some((_, stdout)) = profile_summary(&[("ry.toml", manifest), ("missing.R", script)]) {
        assert_eq!(
            stdout,
            "[1] 3\n[1] 5\n[1] 7\nargument \"a\" is missing, with no default \n"
        );
    }
}

/// Two runs of the same program make the same collections: the trigger reads only the bytes the
/// program allocated, never wall time, RSS or an address-dependent hash. Instruction counts
/// compared between builds rely on this, and so does comparing two processes' `RY_GC_LOG`. The
/// workload grows a kept list, fills hashed environments, interns fresh strings and builds
/// closures.
///
/// A minor collection escalates only when old small objects fill the node limit to within a fifth
/// of its minimum, about 25.6 MiB after start-up, so the last eight rounds' tables are held
/// together with 10,000 small vectors each, so they outlive several minor collections and are
/// promoted before they die. The old generation then crosses that line about a third of the way
/// through the loop, leaving room for base R's start-up heap to change size. No `gc()` runs inside
/// the loop, because a major collection would empty the old generation; the final one guarantees a
/// major collection.
#[test]
fn identical_runs_make_identical_collections() {
    let _binary = ry_binary_in_use();
    if let Some(reason) =
        missing_requirement(&["ry-runtime".to_owned()], None).expect("a known requirement")
    {
        eprintln!("collection determinism: skipped, {reason}");
        return;
    }
    let script = "kept <- list()\n\
                  recent <- vector(\"list\", 8)\n\
                  for (round in 1:40) {\n\
                  \x20 table <- new.env(hash = TRUE)\n\
                  \x20 for (i in 1:2000) assign(paste0(\"key\", round, \"_\", i), list(i, as.character(i)), envir = table)\n\
                  \x20 kept[[round]] <- mget(ls(table)[1:50], envir = table)\n\
                  \x20 recent[[round %% 8 + 1]] <- list(table, as.list(seq_len(10000) + round))\n\
                  \x20 adders <- lapply(1:500, function(i) function(x) x + i)\n\
                  \x20 total <- sum(vapply(adders, function(f) f(1), 0))\n\
                  }\n\
                  invisible(gc())\n\
                  cat(length(kept), total, \"\\n\")\n";
    let directory = tempfile::tempdir().expect("temporary directory");
    fs::write(directory.path().join("work.R"), script).expect("write the workload");
    let collections = |run: &str| {
        let log = directory.path().join(format!("{run}.log"));
        let output = Command::new(env!("CARGO_BIN_EXE_ry"))
            .args(["run", "--runtime", "ry", "work.R"])
            .current_dir(directory.path())
            .env("XDG_CACHE_HOME", directory.path().join(".cache"))
            .env("RY_GC_LOG", &log)
            .output()
            .expect("run ry");
        assert!(
            output.status.success(),
            "the workload failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout), "40 125750 \n");
        // Each line is `kind nanoseconds young_bytes young_large_bytes old_bytes pid`; the
        // elapsed time and the process id differ between runs by nature.
        fs::read_to_string(&log)
            .expect("read the collection log")
            .lines()
            .map(|line| {
                let fields: Vec<&str> = line.split(' ').collect();
                assert_eq!(
                    fields.len(),
                    6,
                    "a collection log line has six fields: {line}"
                );
                [fields[0], fields[2], fields[3], fields[4]].join(" ")
            })
            .collect::<Vec<String>>()
    };
    let first = collections("first");
    let second = collections("second");
    for kind in ["minor", "intermediate", "major"] {
        assert!(
            first.iter().any(|line| line.starts_with(kind)),
            "the workload made no {kind} collection:\n{}",
            first.join("\n")
        );
    }
    assert_eq!(
        first, second,
        "two identical runs made different collections"
    );
}

/// Runs the last of `files` with `--profile-summary` in a directory holding all of them, and
/// gives the summary and what the script printed; `None` when ry's runtime is missing.
fn profile_summary(files: &[(&str, &str)]) -> Option<(String, String)> {
    if let Some(reason) =
        missing_requirement(&["ry-runtime".to_owned()], None).expect("a known requirement")
    {
        eprintln!("profile summary: skipped, {reason}");
        return None;
    }
    let _binary = ry_binary_in_use();
    let directory = tempfile::tempdir().expect("temporary directory");
    for (name, text) in files {
        fs::write(directory.path().join(name), text).expect("write a file");
    }
    let (script, _) = files.last().expect("a script to run");
    let summary = directory.path().join("summary.md");
    let output = Command::new(env!("CARGO_BIN_EXE_ry"))
        .args(["run", "--runtime", "ry", "--profile-summary"])
        .arg(&summary)
        .arg(script)
        .current_dir(directory.path())
        .env("XDG_CACHE_HOME", directory.path().join(".cache"))
        .output()
        .expect("run ry");
    assert!(
        output.status.success(),
        "{script} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Some((
        fs::read_to_string(&summary).expect("read the profile summary"),
        String::from_utf8_lossy(&output.stdout).into_owned(),
    ))
}

/// The count in the row of the summary's events table that `event` names.
fn summary_count(summary: &str, event: &str) -> u64 {
    summary
        .lines()
        .find_map(|line| {
            line.strip_prefix(&format!("| {event} | "))?
                .strip_suffix(" |")?
                .parse()
                .ok()
        })
        .unwrap_or_else(|| panic!("the summary has no row `{event}`:\n{summary}"))
}

enum Outcome {
    Passed,
    Skipped(String),
}

struct Step {
    line: usize,
    words: Vec<String>,
    body: Option<String>,
}

fn run_scenario(name: &str, text: &str) -> Result<Outcome, String> {
    let steps = parse(text)?;
    let requirements: Vec<String> = steps
        .iter()
        .filter(|step| step.words[0] == "requires")
        .flat_map(|step| step.words[1..].iter().cloned())
        .collect();
    let library = scenario_library(&requirements);
    if let Some(reason) = missing_requirement(&requirements, library)? {
        return Ok(Outcome::Skipped(reason));
    }
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("scenarios")
        .join(name);
    if root.exists() {
        fs::remove_dir_all(&root)
            .map_err(|error| format!("clearing {}: {error}", root.display()))?;
    }
    fs::create_dir_all(&root).map_err(|error| format!("creating {}: {error}", root.display()))?;
    let mut journey = Journey {
        root,
        options: ClientOptions {
            pull_diagnostics: false,
            utf8: false,
            cold: false,
        },
        editor: None,
        open: BTreeMap::new(),
        last_run: None,
        debugger: None,
        spawned: None,
        hide_gnu_r: false,
        ignore_sigint: false,
        standard_input: None,
        environment: BTreeMap::new(),
        library,
    };
    for step in &steps {
        journey.run(step).map_err(|problem| {
            format!("line {}: `{}`: {problem}", step.line, step.words.join(" "))
        })?;
    }
    if let Some(editor) = journey.editor.as_mut() {
        if journey.options.pull_diagnostics {
            for message in editor.outgoing() {
                if let Outgoing::PublishDiagnostics(params) = message
                    && !ry::config::CONFIG_FILE_NAMES
                        .iter()
                        .any(|name| params.uri.path().ends_with(&format!("/{name}")))
                {
                    return Err(format!(
                        "pull-diagnostics client received push diagnostics for {}: {:?}",
                        params.uri, params.diagnostics
                    ));
                }
            }
        }
        verify_against_fresh_start(editor, &journey.root, journey.options, &journey.open)
            .map_err(|problem| format!("at the end of the journey: {problem}"))?;
    }
    Ok(Outcome::Passed)
}

/// Splits the scenario into steps: one command per line, `#` comments, and `|` lines that
/// form the body of the command above them.
fn parse(text: &str) -> Result<Vec<Step>, String> {
    let mut steps: Vec<Step> = Vec::new();
    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim_start();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(content) = line.strip_prefix('|') {
            let content = content.strip_prefix(' ').unwrap_or(content);
            let Some(step) = steps.last_mut() else {
                return Err(format!(
                    "line {}: a `|` body line without a command",
                    index + 1
                ));
            };
            let body = step.body.get_or_insert_with(String::new);
            body.push_str(content);
            body.push('\n');
            continue;
        }
        steps.push(Step {
            line: index + 1,
            words: split_words(line).map_err(|problem| format!("line {}: {problem}", index + 1))?,
            body: None,
        });
    }
    Ok(steps)
}

/// Whitespace-separated words, where a double-quoted word may hold spaces and the escapes
/// `\n`, `\t`, `\"` and `\\`.
fn split_words(line: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut characters = line.chars().peekable();
    while let Some(&character) = characters.peek() {
        if character.is_whitespace() {
            characters.next();
            continue;
        }
        let mut word = String::new();
        if character == '"' {
            characters.next();
            loop {
                match characters.next() {
                    None => return Err("an unterminated string".to_owned()),
                    Some('"') => break,
                    Some('\\') => match characters.next() {
                        Some('n') => word.push('\n'),
                        Some('t') => word.push('\t'),
                        Some(other) => word.push(other),
                        None => return Err("a dangling `\\`".to_owned()),
                    },
                    Some(other) => word.push(other),
                }
            }
        } else {
            while let Some(&next) = characters.peek() {
                if next.is_whitespace() {
                    break;
                }
                word.push(next);
                characters.next();
            }
        }
        words.push(word);
    }
    Ok(words)
}

/// Why the scenario cannot run here, or an error for a requirement the scenario misspells: a typo
/// must fail rather than skip the scenario forever. Every requirement is parsed before any is
/// probed, so a typo fails even on a machine that would skip the scenario for another reason, and
/// the runtimes are checked before a package probe runs in them.
fn missing_requirement(
    requirements: &[String],
    library: Option<&Path>,
) -> Result<Option<String>, String> {
    let mut packages = Vec::new();
    for requirement in requirements {
        match requirement.as_str() {
            "gnu-r" | "ry-runtime" | "unix" => {}
            other => {
                let Some(package) = other.strip_prefix("r-package:") else {
                    return Err(format!("unknown requirement `{other}`"));
                };
                let (name, minimum) = match package.split_once(">=") {
                    Some((name, minimum)) => (name, Some(minimum)),
                    None => (package, None),
                };
                if !is_package_name(name) || minimum.is_some_and(|minimum| !is_version(minimum)) {
                    return Err(format!(
                        "`{other}` is not an R package name with an optional `>=VERSION`"
                    ));
                }
                packages.push((name, minimum));
            }
        }
    }
    let requires = |name: &str| requirements.iter().any(|requirement| requirement == name);
    if let Some((name, _)) = packages.first()
        && !requires("ry-runtime")
        && !requires("gnu-r")
    {
        return Err(format!(
            "`r-package:{name}` needs `ry-runtime` or `gnu-r` to say which R it loads in"
        ));
    }
    if requires("unix") && !cfg!(unix) {
        return Ok(Some("the scenario needs a Unix system".to_owned()));
    }
    if requires("gnu-r") {
        let gnu_r = match gnu_r() {
            Ok(gnu_r) => gnu_r,
            Err(reason) => return Ok(Some(reason.clone())),
        };
        // `--runtime gnu-r` embeds GNU R through its shared library.
        if !gnu_r.home.join("lib").join("libR.so").is_file()
            && !gnu_r.home.join("lib").join("libR.dylib").is_file()
        {
            return Ok(Some(format!(
                "GNU R at {} has no shared library; it was built without `--enable-R-shlib`",
                gnu_r.home.display()
            )));
        }
    }
    if requires("ry-runtime") {
        if ry_base().is_none() {
            return Ok(Some(
                "ry's base R is not built; build it with `just base-r`".to_owned(),
            ));
        }
        if let Err(error) = libr_path() {
            return Ok(Some(format!("ry's runtime is missing: {error}")));
        }
    }
    for (name, minimum) in packages {
        if let Some(reason) = missing_package(name, minimum, requirements, library)? {
            return Ok(Some(reason));
        }
    }
    Ok(None)
}

/// R's rule for a package name: ASCII letters, digits and dots, at least two characters, starting
/// with a letter and not ending with a dot.
fn is_package_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[bytes.len() - 1] != b'.'
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'.')
}

/// A version R's `numeric_version` reads: runs of digits separated by single dots or dashes.
fn is_version(version: &str) -> bool {
    version
        .split(['.', '-'])
        .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Why `package` cannot load in a runtime the scenario runs on, or loads older than `minimum`,
/// checked with that runtime itself: ry's for `ry-runtime`, and for `gnu-r` the GNU R that
/// `--runtime gnu-r` picks. A library built by one R version may not load in another, so asking
/// any other R could pass a package the scenario then fails to load, or skip one it can.
///
/// Scenarios run in parallel and many need the same package, so each distinct probe runs once and
/// the others wait for its answer, and each writes its script to a directory of its own.
fn missing_package(
    package: &str,
    minimum: Option<&str>,
    requirements: &[String],
    library: Option<&Path>,
) -> Result<Option<String>, String> {
    type Probe = Arc<OnceLock<Result<Option<String>, String>>>;
    static PROBES: Mutex<BTreeMap<ProbeKey, (usize, Probe)>> = Mutex::new(BTreeMap::new());
    let requires = |runtime: &str| {
        requirements
            .iter()
            .any(|requirement| requirement == runtime)
    };
    let key = ProbeKey {
        package: package.to_owned(),
        minimum: minimum.map(str::to_owned),
        ry_runtime: requires("ry-runtime"),
        gnu_r: requires("gnu-r"),
        library: library.map(Path::to_path_buf),
    };
    let (index, probe) = {
        let mut probes = PROBES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let next = probes.len();
        probes
            .entry(key)
            .or_insert_with(|| (next, Arc::default()))
            .clone()
    };
    probe
        .get_or_init(|| {
            let directory = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
                .join("package-probe")
                .join(index.to_string());
            probe_package(package, minimum, requirements, library, &directory)
        })
        .clone()
}

/// What makes two package probes the same probe.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct ProbeKey {
    package: String,
    minimum: Option<String>,
    ry_runtime: bool,
    gnu_r: bool,
    library: Option<PathBuf>,
}

fn probe_package(
    package: &str,
    minimum: Option<&str>,
    requirements: &[String],
    library: Option<&Path>,
    directory: &Path,
) -> Result<Option<String>, String> {
    // A package older than `minimum` prints a marker line with its version and exits cleanly, so
    // the probe cannot mistake a failing `ry run` or `Rscript`, whatever its exit status, for an
    // old package.
    let mut probe =
        format!("if (!requireNamespace('{package}', quietly = TRUE)) quit(status = 1)\n");
    if let Some(minimum) = minimum {
        probe.push_str(&format!(
            "if (packageVersion('{package}') < '{minimum}') cat('{OLD_PACKAGE}', format(packageVersion('{package}')), '\\n')\n"
        ));
    }
    let mut runtimes = Vec::new();
    if requirements
        .iter()
        .any(|requirement| requirement == "ry-runtime")
    {
        let script = directory.join("probe.R");
        if let Err(error) = fs::create_dir_all(directory).and_then(|()| fs::write(&script, &probe))
        {
            return Err(format!(
                "writing the package probe {}: {error}",
                script.display()
            ));
        }
        let mut command = Command::new(env!("CARGO_BIN_EXE_ry"));
        command
            .args(["run", "--runtime", "ry"])
            .arg(&script)
            .current_dir(directory)
            .env("XDG_CACHE_HOME", directory.join(".cache"))
            .env_remove("RY_LIBR")
            .env_remove("RY_IMAGE")
            .envs(library_variables(library));
        runtimes.push(("ry's runtime".to_owned(), command));
    }
    if requirements
        .iter()
        .any(|requirement| requirement == "gnu-r")
    {
        let Some(rscript) = gnu_rscript() else {
            return Ok(Some("GNU R is not installed".to_owned()));
        };
        let mut command = Command::new(&rscript);
        command
            .args(["-e", &probe])
            .envs(library_variables(library));
        runtimes.push((format!("GNU R at {}", rscript.display()), command));
    }
    for (runtime, mut command) in runtimes {
        let output = match command.output() {
            Ok(output) => output,
            Err(error) => return Err(format!("checking for {package} with {runtime}: {error}")),
        };
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.lines().rev().find(|line| !line.trim().is_empty());
            return Ok(Some(match detail {
                Some(detail) => {
                    format!(
                        "the R package {package} does not load in {runtime}: {}",
                        detail.trim()
                    )
                }
                None => format!("the R package {package} is not installed for {runtime}"),
            }));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let installed = stdout
            .lines()
            .find_map(|line| line.trim().strip_prefix(OLD_PACKAGE));
        if let (Some(installed), Some(minimum)) = (installed, minimum) {
            return Ok(Some(format!(
                "{package} {} in {runtime}, scenario needs >= {minimum}",
                installed.trim()
            )));
        }
    }
    Ok(None)
}

/// The marker the package probe prints before the version of a package that is too old.
const OLD_PACKAGE: &str = "scenario-probe-old-package";

/// The package library a scenario's R processes search: the corpus library ([`corpus_library`])
/// for a scenario that requires an R package, when every runtime it requires matches the R
/// release that built the library. Other scenarios see the caller's variables untouched, so the
/// ones about library defaults test the defaults.
fn scenario_library(requirements: &[String]) -> Option<&'static Path> {
    if !requirements
        .iter()
        .any(|requirement| requirement.starts_with("r-package:"))
    {
        return None;
    }
    let (library, release) = corpus_library()?;
    if requirements
        .iter()
        .any(|requirement| requirement == "gnu-r")
        && gnu_r().ok().map(|gnu_r| gnu_r.release.as_str()) != Some(release.as_str())
    {
        return None;
    }
    Some(library.as_path())
}

fn library_variables(library: Option<&Path>) -> impl Iterator<Item = (&'static str, &Path)> {
    library
        .into_iter()
        .flat_map(|library| [("R_LIBS", library), ("R_LIBS_USER", library)])
}

/// The corpus library (`just corpus`, in `$RY_CORPUS_DIR/library`, else `.corpus/library`) and
/// the R release that built it, when the caller set no `R_LIBS` and every package in it was built
/// by the R release ry's runtime presents. A library built by another release would make
/// `library()` warn, so it is not used. Setting `R_LIBS`, even to an empty value, turns it off.
fn corpus_library() -> Option<&'static (PathBuf, String)> {
    static LIBRARY: OnceLock<Option<(PathBuf, String)>> = OnceLock::new();
    LIBRARY
        .get_or_init(|| {
            if let Some(libraries) = std::env::var_os("R_LIBS") {
                if libraries.is_empty() {
                    eprintln!("scenarios: R_LIBS is empty, so no default package library");
                } else {
                    eprintln!("scenarios: R packages load from R_LIBS={}", libraries.to_string_lossy());
                }
                return None;
            }
            let corpus = std::env::var_os("RY_CORPUS_DIR")
                .filter(|directory| !directory.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.corpus"));
            // Absolute, because the scenario's processes run in other directories.
            let Ok(library) = fs::canonicalize(corpus.join("library")) else {
                return None;
            };
            if !library.is_dir() {
                return None;
            }
            let field = |path: &Path, name: &str| -> Option<String> {
                let text = fs::read_to_string(path).ok()?;
                let line = text.lines().find(|line| line.starts_with(name))?;
                Some(line[name.len()..].trim().to_owned())
            };
            let presented = base_r()
                .and_then(|base| field(&base.join("library/base/DESCRIPTION"), "Version:"));
            let Some(presented) = presented else {
                eprintln!(
                    "scenarios: not using {}: ry's base R is not built, so its R release is unknown",
                    library.display()
                );
                return None;
            };
            let built_by = |description: &Path| -> Option<String> {
                let built = field(description, "Built:")?;
                let release = built.strip_prefix("R ")?.split(';').next()?;
                Some(release.trim().to_owned())
            };
            let entries = match fs::read_dir(&library)
                .and_then(|entries| entries.collect::<Result<Vec<_>, _>>())
            {
                Ok(entries) => entries,
                Err(error) => {
                    eprintln!("scenarios: not using {}: {error}", library.display());
                    return None;
                }
            };
            let mismatch = entries.iter().find_map(|entry| {
                let description = entry.path().join("DESCRIPTION");
                if !description.is_file() {
                    return None;
                }
                match built_by(&description) {
                    Some(release) if release == presented => None,
                    release => Some((entry.file_name(), release)),
                }
            });
            if let Some((package, release)) = mismatch {
                eprintln!(
                    "scenarios: not using {}: {} was built by R {}, not by R {presented}",
                    library.display(),
                    package.to_string_lossy(),
                    release.as_deref().unwrap_or("of an unknown release")
                );
                return None;
            }
            eprintln!(
                "scenarios: R packages load from {} (built by R {presented})",
                library.display()
            );
            Some((library, presented))
        })
        .as_ref()
}

/// The `Rscript` of the GNU R that `gnu-r` scenarios run: `R_HOME`'s, else the one on `PATH`.
fn gnu_rscript() -> Option<PathBuf> {
    std::env::var_os("R_HOME")
        .filter(|home| !home.is_empty())
        .map(|home| PathBuf::from(home).join("bin").join("Rscript"))
        .or_else(|| which("Rscript"))
}

/// The GNU R that `gnu-r` scenarios run ([`gnu_rscript`]): its R home and release.
struct GnuR {
    home: PathBuf,
    release: String,
}

/// The GNU R `gnu-r` scenarios run, or why there is none usable. `--vanilla` keeps a site profile
/// that prints from shifting the lines this reads.
fn gnu_r() -> Result<&'static GnuR, &'static String> {
    static GNU_R: OnceLock<Result<GnuR, String>> = OnceLock::new();
    GNU_R
        .get_or_init(|| {
            let rscript = gnu_rscript().ok_or("GNU R is not installed")?;
            let output = Command::new(&rscript)
                .args([
                    "--vanilla",
                    "-e",
                    "cat(R.home(), format(getRversion()), sep = '\\n')",
                ])
                .output()
                .map_err(|error| format!("running {}: {error}", rscript.display()))?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            let mut lines = stdout.lines().map(str::trim);
            match (output.status.success(), lines.next(), lines.next()) {
                (true, Some(home), Some(release)) => Ok(GnuR {
                    home: PathBuf::from(home),
                    release: release.to_owned(),
                }),
                _ => Err(format!(
                    "{} does not report its R home and release: {}",
                    rscript.display(),
                    String::from_utf8_lossy(&output.stderr).trim()
                )),
            }
        })
        .as_ref()
}

/// The base R tree ry's runtime loads in scenarios: the one `R_HOME` names, which emulates that
/// GNU R, else ry's own ([`ry_base`]).
fn base_r() -> Option<PathBuf> {
    std::env::var_os("R_HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(ry_base)
}

/// ry's own base R tree (`just base-r`) where the `ry` under test finds it, which scenarios that
/// hide GNU R or embed the tree need even when `R_HOME` names a GNU R. Cargo puts test binaries
/// in a different directory from `ry`, so the lookup starts from `ry`'s.
fn ry_base() -> Option<PathBuf> {
    if let Some(base) = std::env::var_os("RY_BASE_R").filter(|base| !base.is_empty()) {
        return Some(PathBuf::from(base)).filter(|base| rcmd::base::holds_base_r(base));
    }
    let directory = Path::new(env!("CARGO_BIN_EXE_ry")).parent()?;
    [directory.join("base-r"), directory.join("../base-r")]
        .into_iter()
        .find(|candidate| rcmd::base::is_complete(candidate))
}

/// `PATH` with GNU R's `R` and `Rscript` hidden, for `hide gnu-r`. A directory that holds either
/// is replaced by a mirror of symbolic links to everything else in it, because dropping the
/// directory would also drop whatever lives beside R there (`/usr/bin` holds `sh`).
fn path_without_gnu_r() -> Result<&'static std::ffi::OsString, String> {
    static PATH: OnceLock<Result<std::ffi::OsString, String>> = OnceLock::new();
    PATH.get_or_init(|| {
        let mirrors = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("path-without-gnu-r");
        if mirrors.exists() {
            fs::remove_dir_all(&mirrors)
                .map_err(|error| format!("clearing {}: {error}", mirrors.display()))?;
        }
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut kept = Vec::new();
        for (index, directory) in std::env::split_paths(&path).enumerate() {
            if !directory.join("R").is_file() && !directory.join("Rscript").is_file() {
                kept.push(directory);
                continue;
            }
            let mirror = mirrors.join(index.to_string());
            mirror_without_gnu_r(&directory, &mirror)?;
            kept.push(mirror);
        }
        std::env::join_paths(kept).map_err(|error| format!("joining PATH: {error}"))
    })
    .as_ref()
    .map_err(Clone::clone)
}

fn mirror_without_gnu_r(directory: &Path, mirror: &Path) -> Result<(), String> {
    fs::create_dir_all(mirror)
        .map_err(|error| format!("creating {}: {error}", mirror.display()))?;
    let entries = fs::read_dir(directory)
        .map_err(|error| format!("reading {}: {error}", directory.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("reading {}: {error}", directory.display()))?;
        let name = entry.file_name();
        if name == "R" || name == "Rscript" {
            continue;
        }
        let link = mirror.join(&name);
        #[cfg(unix)]
        std::os::unix::fs::symlink(entry.path(), &link)
            .map_err(|error| format!("linking {}: {error}", link.display()))?;
        #[cfg(not(unix))]
        fs::copy(entry.path(), &link)
            .map_err(|error| format!("copying to {}: {error}", link.display()))?;
    }
    Ok(())
}

fn which(program: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|directory| directory.join(program))
        .find(|path| path.is_file())
}

/// The directory of the `ry` under test, which the helper binaries are built beside.
fn profile_directory() -> Result<&'static Path, String> {
    Path::new(env!("CARGO_BIN_EXE_ry"))
        .parent()
        .ok_or_else(|| "the ry binary has no directory".to_owned())
}

/// ry's `libR.so`, built first: `cargo test` of this package does not build libr, and `ry run`
/// loads the copy beside the binary, which only `cargo build` refreshes.
fn libr_path() -> Result<&'static PathBuf, String> {
    static LIBR: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    LIBR.get_or_init(|| {
        let profile_directory = profile_directory()?;
        let status = cargo_build(profile_directory)
            .args(["-p", "libr"])
            .status()
            .map_err(|error| format!("building libr: {error}"))?;
        if !status.success() {
            return Err("building libr failed".to_owned());
        }
        Ok(profile_directory.join("libR.so"))
    })
    .as_ref()
    .map_err(Clone::clone)
}

/// ry's R home, assembled once per test run from this build's `libR` and headers, whose
/// `bin/R CMD INSTALL` is the front end a user installs packages through.
fn r_home() -> Result<&'static PathBuf, String> {
    static HOME: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    HOME.get_or_init(|| {
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("scenario-r-home");
        let profile_directory = profile_directory()?;
        // `ry-rcmd` is another package's binary, so cargo test does not build it.
        let status = cargo_build(profile_directory)
            .args(["-p", "rcmd", "--bin", "ry-rcmd"])
            .status()
            .map_err(|error| format!("building ry-rcmd: {error}"))?;
        if !status.success() {
            return Err("building ry-rcmd failed".to_owned());
        }
        let base = base_r().ok_or("ry's base R is not built; build it with `just base-r`")?;
        rcmd::assemble(
            &root,
            &rcmd::HomeSources {
                include: &Path::new(env!("CARGO_MANIFEST_DIR")).join("../libr/include"),
                libr: libr_path()?,
                rcmd: &profile_directory.join("ry-rcmd"),
                base: &base,
                toolchain: rcmd::Toolchain::for_base(&base).map_err(|error| {
                    format!("reading the toolchain of {}: {error}", base.display())
                })?,
            },
        )
        .map_err(|error| format!("assembling ry's R home: {error}"))?;
        Ok(root)
    })
    .as_ref()
    .map_err(Clone::clone)
}

/// Every test that runs the `ry` under test holds this for reading, and [`single_ry`] holds it
/// for writing while it rebuilds that binary in place. A process that starts during the swap
/// runs the embedding build, and one that copies itself (`ry build --exe`) finds its
/// executable deleted.
static RY_BINARY: RwLock<()> = RwLock::new(());

fn ry_binary_in_use() -> RwLockReadGuard<'static, ()> {
    RY_BINARY.read().unwrap_or_else(PoisonError::into_inner)
}

/// A `ry` with the runtime and base R embedded, as a release ships it, alone in a directory of
/// its own. It is built with `RY_EMBED_RUNTIME` and `RY_EMBED_BASE` (`crates/repl/build.rs`) and
/// copied away, and then `ry` is built again without it, so the binary the other tests run is
/// the usual one and the next `cargo test` has nothing to rebuild. The swap holds [`RY_BINARY`]
/// for writing, so a caller must not hold it for reading.
fn single_ry() -> Result<&'static PathBuf, String> {
    static SINGLE: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    SINGLE
        .get_or_init(|| {
            let _swap = RY_BINARY.write().unwrap_or_else(PoisonError::into_inner);
            let libr = libr_path()?;
            let base = ry_base().ok_or("ry's base R is not built; build it with `just base-r`")?;
            let build = |embed: Option<(&Path, &Path)>| -> Result<(), String> {
                let mut command = cargo_build(profile_directory()?);
                command.args(["-p", "ry-lang", "--bin", "ry"]);
                match embed {
                    Some((library, base)) => command
                        .env("RY_EMBED_RUNTIME", library)
                        .env("RY_EMBED_BASE", base),
                    None => command
                        .env_remove("RY_EMBED_RUNTIME")
                        .env_remove("RY_EMBED_BASE"),
                };
                let status = command
                    .status()
                    .map_err(|error| format!("building ry: {error}"))?;
                if status.success() {
                    Ok(())
                } else {
                    Err("building ry failed".to_owned())
                }
            };
            build(Some((libr, &base)))?;
            // Two levels below `single-ry`, so that no `base-r` of the checkout is where `ry`
            // looks beside itself (`rcmd::base::installed`).
            let directory =
                PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("single-ry/bin/release");
            fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
            let single = directory.join("ry");
            let copied = fs::copy(env!("CARGO_BIN_EXE_ry"), &single)
                .map(|_| ())
                .map_err(|error| format!("copying ry: {error}"));
            build(None)?;
            copied?;
            Ok(single)
        })
        .as_ref()
        .map_err(Clone::clone)
}

struct Run {
    /// The exit code, or the negated signal number of a process a signal ended, as Python
    /// reports it: `expect exit -11` means SIGSEGV.
    code: i32,
    stdout: String,
    stderr: String,
}

fn status_code(status: std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return -signal;
    }
    status.code().unwrap_or(-1)
}

struct Journey {
    root: PathBuf,
    options: ClientOptions,
    editor: Option<Simulation>,
    /// The editor's open buffers by URI: version and text.
    open: BTreeMap<String, (i32, String)>,
    last_run: Option<Run>,
    debugger: Option<DebugSession>,
    spawned: Option<Spawned>,
    /// Set by `hide gnu-r`: later runs see no GNU R on `PATH` and no `R_HOME`.
    hide_gnu_r: bool,
    /// Set by `ignore SIGINT`: later runs start with SIGINT ignored, as a background job of a
    /// non-interactive shell does.
    ignore_sigint: bool,
    /// Set by `stdin`: the file the next `run` reads as its standard input.
    standard_input: Option<PathBuf>,
    /// Variables `env` sets (`Some`) and `unset` removes (`None`) for later `run` steps.
    environment: BTreeMap<String, Option<String>>,
    /// The package library this scenario's R processes search ([`scenario_library`]).
    library: Option<&'static Path>,
}

/// A `ry` process the journey started with `spawn` and has not stopped yet, such as a watcher.
/// Threads forward its output as it arrives, and `await` reads it up to the line it waits for.
struct Spawned {
    child: Child,
    /// Whether `stop` already killed the group and waited for the child.
    reaped: bool,
    lines: Receiver<(Stream, String)>,
    /// What each stream printed so far, which `stop` keeps as the last run's output.
    stdout: String,
    stderr: String,
}

#[derive(Clone, Copy, PartialEq)]
enum Stream {
    Stdout,
    Stderr,
}

/// How long `await` waits for a line before the journey fails. It only bounds a hang: a line
/// that arrives sooner is seen at once.
const AWAIT_LIMIT: Duration = Duration::from_secs(120);

impl Journey {
    fn run(&mut self, step: &Step) -> Result<(), String> {
        let words: Vec<&str> = step.words.iter().map(String::as_str).collect();
        match words.as_slice() {
            ["requires", ..] => Ok(()),
            ["hide", "gnu-r"] => {
                self.hide_gnu_r = true;
                Ok(())
            }
            ["ignore", "SIGINT"] => {
                self.ignore_sigint = true;
                Ok(())
            }
            ["client", options @ ..] => {
                if self.editor.is_some() {
                    return Err(
                        "the client's options must come before the first editor step".to_owned(),
                    );
                }
                for option in options {
                    match *option {
                        "pull" => self.options.pull_diagnostics = true,
                        "utf8" => self.options.utf8 = true,
                        "cold" => self.options.cold = true,
                        other => return Err(format!("unknown client option `{other}`")),
                    }
                }
                Ok(())
            }
            ["file", path] => {
                let body = step.body.clone().ok_or("`file` needs a `|` body")?;
                let body = body.replace("$ROOT", &self.root.to_string_lossy());
                let existed = self.root.join(path).exists();
                self.write(path, &body)?;
                self.watched(
                    path,
                    if existed {
                        lsp_types::FileChangeType::CHANGED
                    } else {
                        lsp_types::FileChangeType::CREATED
                    },
                );
                Ok(())
            }
            ["stdin", path] => {
                self.standard_input = Some(self.root.join(path));
                Ok(())
            }
            ["env", name, value] => {
                self.environment.insert(
                    (*name).to_owned(),
                    Some(value.replace("$ROOT", &self.root.to_string_lossy())),
                );
                Ok(())
            }
            ["unset", name] => {
                self.environment.insert((*name).to_owned(), None);
                Ok(())
            }
            ["remove", path] => {
                fs::remove_file(self.root.join(path)).map_err(|error| error.to_string())?;
                self.watched(path, lsp_types::FileChangeType::DELETED);
                Ok(())
            }
            ["open", path] => {
                let text = fs::read_to_string(self.root.join(path))
                    .map_err(|error| format!("reading {path}: {error}"))?;
                let uri = self.uri(path);
                self.open.insert(uri.to_string(), (0, text.clone()));
                self.editor().notify(Notification::DidOpen(
                    lsp_types::DidOpenTextDocumentParams {
                        text_document: lsp_types::TextDocumentItem::new(
                            uri,
                            "r".to_owned(),
                            0,
                            text,
                        ),
                    },
                ));
                self.settle();
                Ok(())
            }
            ["close", path] => {
                let uri = self.uri(path);
                self.open
                    .remove(uri.as_str())
                    .ok_or(format!("{path} is not open"))?;
                self.editor().notify(Notification::DidClose(
                    lsp_types::DidCloseTextDocumentParams {
                        text_document: lsp_types::TextDocumentIdentifier::new(uri),
                    },
                ));
                self.settle();
                Ok(())
            }
            ["save", path] => {
                let uri = self.uri(path);
                let text = self.buffer(path)?.to_owned();
                self.write(path, &text)?;
                self.editor().notify(Notification::DidSave(
                    lsp_types::DidSaveTextDocumentParams {
                        text_document: lsp_types::TextDocumentIdentifier::new(uri),
                        text: None,
                    },
                ));
                self.watched(path, lsp_types::FileChangeType::CHANGED);
                Ok(())
            }
            ["type", path, "after", anchor, text] => {
                let offset = self.find(path, anchor)? + anchor.len();
                self.type_text(path, offset, text)
            }
            ["type", path, "at", "end", text] => {
                let offset = self.buffer(path)?.len();
                self.type_text(path, offset, text)
            }
            ["replace", path, old, new] => {
                let start = self.find(path, old)?;
                self.change(path, start, start + old.len(), new);
                self.settle();
                Ok(())
            }
            ["rewrite", path] => {
                let body = step.body.clone().ok_or("`rewrite` needs a `|` body")?;
                self.rewrite(path, &body)?;
                self.settle();
                Ok(())
            }
            ["erase", path, old] => {
                let start = self.find(path, old)?;
                self.change(path, start, start + old.len(), "");
                self.settle();
                Ok(())
            }
            ["rename", path, anchor, new_name] => {
                let response = self.request_at(RequestKind::Rename, path, anchor, new_name)?;
                self.apply_workspace_edit(&response)
            }
            ["format", path] => {
                let response = self.request_at(RequestKind::Formatting, path, "", "")?;
                let uri = self.uri(path).to_string();
                self.apply_text_edits(&uri, response.as_array().cloned().unwrap_or_default())
            }
            ["expect", "diagnostics", path, "none"] => {
                let diagnostics = self.diagnostics(path)?;
                if diagnostics.is_empty() {
                    Ok(())
                } else {
                    Err(format!(
                        "expected no diagnostics, found:\n{}",
                        diagnostics.join("\n")
                    ))
                }
            }
            ["expect", "diagnostics", path, needle] => {
                let diagnostics = self.diagnostics(path)?;
                if diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.contains(needle))
                {
                    Ok(())
                } else {
                    Err(format!(
                        "no diagnostic mentions `{needle}`; found:\n{}",
                        diagnostics.join("\n")
                    ))
                }
            }
            ["expect", "early", "diagnostics", path, needle] => {
                let diagnostics = self.early_diagnostics(path)?;
                if diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.contains(needle))
                {
                    Ok(())
                } else {
                    Err(format!(
                        "the first publish mentions no `{needle}`; it held:\n{}",
                        diagnostics.join("\n")
                    ))
                }
            }
            ["expect", "no", "early", "diagnostic", path, needle] => {
                let diagnostics = self.early_diagnostics(path)?;
                match diagnostics
                    .iter()
                    .find(|diagnostic| diagnostic.contains(needle))
                {
                    None => Ok(()),
                    Some(found) => Err(format!("unexpected early diagnostic: {found}")),
                }
            }
            ["expect", "no", "diagnostic", path, needle] => {
                let diagnostics = self.diagnostics(path)?;
                match diagnostics
                    .iter()
                    .find(|diagnostic| diagnostic.contains(needle))
                {
                    None => Ok(()),
                    Some(found) => Err(format!("unexpected diagnostic: {found}")),
                }
            }
            ["expect", "hover", path, anchor, needle] => {
                let hover = self.request_at(RequestKind::Hover, path, anchor, "")?;
                let rendered = hover.to_string();
                if rendered.contains(needle) {
                    Ok(())
                } else {
                    Err(format!("the hover lacks `{needle}`: {rendered}"))
                }
            }
            ["expect", "definition", path, anchor, target_path, target] => {
                let response = self.request_at(RequestKind::Definition, path, anchor, "")?;
                let location = match &response {
                    Value::Array(locations) => locations.first().cloned(),
                    Value::Object(_) => Some(response.clone()),
                    _ => None,
                }
                .ok_or(format!("no definition: {response}"))?;
                let uri = location["uri"].as_str().unwrap_or_default();
                if uri != self.uri(target_path).as_str() {
                    return Err(format!("the definition is in {uri}, not {target_path}"));
                }
                let target_text = self.text_of(target_path)?;
                let start: lsp_types::Position =
                    serde_json::from_value(location["range"]["start"].clone())
                        .map_err(|error| error.to_string())?;
                let expected = target_text
                    .find(target)
                    .ok_or(format!("`{target}` is not in {target_path}"))?;
                if position_of(&target_text, expected, self.options.utf8) == start {
                    Ok(())
                } else {
                    Err(format!(
                        "the definition starts at {start:?}, not at `{target}`"
                    ))
                }
            }
            ["expect", "completion", path, "after", anchor, label] => {
                let offset = self.find(path, anchor)? + anchor.len();
                let response = self.request_offset(RequestKind::Completion, path, offset, "")?;
                let items = match &response {
                    Value::Array(items) => items.clone(),
                    Value::Object(list) => list
                        .get("items")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default(),
                    _ => Vec::new(),
                };
                if items
                    .iter()
                    .any(|item| item["label"].as_str() == Some(label))
                {
                    Ok(())
                } else {
                    Err(format!(
                        "no completion labelled `{label}` among {} items",
                        items.len()
                    ))
                }
            }
            ["expect", "signature", path, "after", anchor, needle] => {
                let offset = self.find(path, anchor)? + anchor.len();
                let help = self.request_offset(RequestKind::SignatureHelp, path, offset, "")?;
                let active = help["activeSignature"].as_u64().unwrap_or_default() as usize;
                let signature = &help["signatures"][active];
                let label = signature["label"].as_str().unwrap_or_default();
                // A parameter label is its text, or offsets into the signature's label when the
                // client supports them.
                let parameter = help["activeParameter"]
                    .as_u64()
                    .map(|index| &signature["parameters"][index as usize]["label"])
                    .and_then(|parameter| match parameter {
                        Value::String(text) => Some(text.as_str()),
                        Value::Array(span) => {
                            let start = span.first()?.as_u64()? as usize;
                            let end = span.get(1)?.as_u64()? as usize;
                            label.get(start..end)
                        }
                        _ => None,
                    })
                    .unwrap_or_default();
                // The active parameter renders in brackets, as an editor highlights it.
                let rendered = label.replacen(parameter, &format!("[{parameter}]"), 1);
                if !parameter.is_empty() && rendered.contains(needle) {
                    Ok(())
                } else {
                    Err(format!(
                        "the signature help reads `{rendered}`, not `{needle}`"
                    ))
                }
            }
            ["expect", "symbol", path, name] => {
                let symbols = self.request_at(RequestKind::DocumentSymbol, path, "", "")?;
                let mut outline = Vec::new();
                flatten_symbols(&symbols, "", &mut outline);
                if outline.iter().any(|entry| entry == name) {
                    Ok(())
                } else {
                    Err(format!("the outline lacks `{name}`: {outline:?}"))
                }
            }
            ["expect", "workspace-symbol", query, path, name] => {
                let opened = self.uri(path).to_string();
                let symbols = self.request_offset(RequestKind::WorkspaceSymbol, path, 0, query)?;
                let found = symbols.as_array().into_iter().flatten().any(|symbol| {
                    symbol["name"].as_str() == Some(name)
                        && symbol["location"]["uri"].as_str() == Some(opened.as_str())
                });
                if found {
                    Ok(())
                } else {
                    Err(format!(
                        "searching `{query}` finds no `{name}` in {path}: {symbols}"
                    ))
                }
            }
            ["fix", path, anchor, title] => {
                let response = self.request_at(RequestKind::CodeAction, path, anchor, "")?;
                let action = response
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|action| action["title"].as_str() == Some(title))
                    .ok_or(format!("no code action titled `{title}`: {response}"))?;
                self.apply_workspace_edit(&action["edit"])
            }
            ["refactor", path, selection, title] => {
                let actions = self.code_actions(path, selection, "all")?;
                let action = actions
                    .iter()
                    .find(|action| action["title"].as_str() == Some(title))
                    .ok_or(format!(
                        "no refactoring titled `{title}` over `{selection}`: {actions:?}"
                    ))?;
                self.apply_workspace_edit(&action["edit"])
            }
            ["expect", "action", path, selection, only, title] => {
                let actions = self.code_actions(path, selection, only)?;
                match actions
                    .iter()
                    .any(|action| action["title"].as_str() == Some(title))
                {
                    true => Ok(()),
                    false => Err(format!(
                        "asking for `{only}` over `{selection}` offers no `{title}`: {actions:?}"
                    )),
                }
            }
            ["expect", "no", "action", path, selection, only, title] => {
                let actions = self.code_actions(path, selection, only)?;
                match actions
                    .iter()
                    .find(|action| action["title"].as_str() == Some(title))
                {
                    None => Ok(()),
                    Some(action) => Err(format!(
                        "asking for `{only}` over `{selection}` still offers {action}"
                    )),
                }
            }
            ["expect", "fold", path, from, to] => {
                let folds = self.request_at(RequestKind::FoldingRange, path, "", "")?;
                let text = self.text_of(path)?;
                let line_of = |needle: &str| {
                    text.find(needle)
                        .map(|at| text[..at].matches('\n').count() as u64)
                        .ok_or(format!("`{needle}` is not in {path}"))
                };
                let (start, end) = (line_of(from)?, line_of(to)?);
                let found = folds.as_array().into_iter().flatten().any(|fold| {
                    fold["startLine"].as_u64() == Some(start)
                        && fold["endLine"].as_u64() == Some(end)
                });
                if found {
                    Ok(())
                } else {
                    Err(format!("no fold from `{from}` to `{to}`: {folds}"))
                }
            }
            ["expect", "lens", path, anchor, title] => {
                let lenses = self.request_at(RequestKind::CodeLens, path, "", "")?;
                let text = self.text_of(path)?;
                let line = text[..self.find(path, anchor)?].matches('\n').count() as u32;
                let mut titles = Vec::new();
                for lens in lenses.as_array().into_iter().flatten() {
                    let start: lsp_types::Position =
                        serde_json::from_value(lens["range"]["start"].clone())
                            .map_err(|error| error.to_string())?;
                    if start.line != line {
                        continue;
                    }
                    let lens = match lens.get("command") {
                        Some(command) if !command.is_null() => lens.clone(),
                        _ => {
                            let offset = offset_of(&text, start, self.options.utf8);
                            self.request_offset(RequestKind::CodeLensResolve, path, offset, "")?
                        }
                    };
                    titles.push(
                        lens["command"]["title"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned(),
                    );
                }
                if titles.iter().any(|candidate| candidate == title) {
                    Ok(())
                } else {
                    Err(format!(
                        "no lens titled `{title}` on line {}: {titles:?}",
                        line + 1
                    ))
                }
            }
            // `class` is the token type, then its modifiers, as `function` or
            // `function+defaultLibrary`.
            ["expect", "token", path, anchor, class] => {
                const TYPES: [&str; 9] = [
                    "type",
                    "typeParameter",
                    "parameter",
                    "operator",
                    "decorator",
                    "keyword",
                    "enumMember",
                    "function",
                    "namespace",
                ];
                let response = self.request_at(RequestKind::SemanticTokens, path, "", "")?;
                let text = self.text_of(path)?;
                let target = self.find(path, anchor)?;
                let data: Vec<u64> = response["data"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_u64)
                    .collect();
                let (mut line, mut column) = (0u64, 0u64);
                for token in data.as_chunks::<5>().0 {
                    if token[0] > 0 {
                        column = 0;
                    }
                    line += token[0];
                    column += token[1];
                    let position = lsp_types::Position::new(line as u32, column as u32);
                    if offset_of(&text, position, self.options.utf8) != target {
                        continue;
                    }
                    let mut found = TYPES
                        .get(token[3] as usize)
                        .copied()
                        .unwrap_or("unknown")
                        .to_owned();
                    if token[4] & 1 != 0 {
                        found.push_str("+defaultLibrary");
                    }
                    return match found == *class {
                        true => Ok(()),
                        false => Err(format!("`{anchor}` is a {found} token, not {class}")),
                    };
                }
                Err(format!("no semantic token starts at `{anchor}`"))
            }
            ["expect", "selection", path, anchor, expected] => {
                let response = self.request_at(RequestKind::SelectionRange, path, anchor, "")?;
                let text = self.text_of(path)?;
                let mut steps = Vec::new();
                let mut selection = response.get(0);
                while let Some(current) = selection {
                    let range: lsp_types::Range = serde_json::from_value(current["range"].clone())
                        .map_err(|error| error.to_string())?;
                    let start = offset_of(&text, range.start, self.options.utf8);
                    let end = offset_of(&text, range.end, self.options.utf8);
                    steps.push(text.get(start..end).unwrap_or_default().to_owned());
                    selection = current.get("parent");
                }
                if steps.iter().any(|step| step == expected) {
                    Ok(())
                } else {
                    Err(format!("no selection step covers `{expected}`: {steps:?}"))
                }
            }
            ["expect", "buffer", path, "lacks", needle] => {
                let buffer = self.buffer(path)?;
                if buffer.contains(needle) {
                    Err(format!("the buffer still contains `{needle}`:\n{buffer}"))
                } else {
                    Ok(())
                }
            }
            ["expect", "buffer", path, needle] => {
                let buffer = self.buffer(path)?;
                if buffer.contains(needle) {
                    Ok(())
                } else {
                    Err(format!("the buffer lacks `{needle}`:\n{buffer}"))
                }
            }
            ["expect", "file", path, "lacks", needle] => {
                let text =
                    fs::read_to_string(self.root.join(path)).map_err(|error| error.to_string())?;
                if text.contains(needle) {
                    Err(format!("{path} contains `{needle}`:\n{text}"))
                } else {
                    Ok(())
                }
            }
            ["expect", "file", path, needle] => {
                let text =
                    fs::read_to_string(self.root.join(path)).map_err(|error| error.to_string())?;
                if text.contains(needle) {
                    Ok(())
                } else {
                    Err(format!("{path} lacks `{needle}`:\n{text}"))
                }
            }
            ["run", program, arguments @ ..]
                if matches!(*program, "ry" | "single-ry") || program.starts_with("./") =>
            {
                let executable = if *program == "single-ry" {
                    single_ry()?.clone()
                } else if program.starts_with("./") {
                    // An executable the scenario built, such as `ry build --aot --exe` writes.
                    self.root.join(program)
                } else {
                    // `ry build` and `ry install` find `ry-rcmd` beside libR, and cargo test
                    // only builds it for the scenario's R home.
                    if matches!(arguments.first(), Some(&("build" | "install"))) {
                        r_home()?;
                    }
                    PathBuf::from(env!("CARGO_BIN_EXE_ry"))
                };
                // A private cache keeps verdicts ry remembers between runs inside the scenario.
                // An ignored signal stays ignored across `exec`, so the shell hands it on.
                let mut command = if self.ignore_sigint {
                    let mut shell = Command::new("sh");
                    shell
                        .args(["-c", "trap '' INT; exec \"$0\" \"$@\""])
                        .arg(executable);
                    shell
                } else {
                    Command::new(executable)
                };
                command
                    .args(arguments)
                    .current_dir(&self.root)
                    .env("XDG_CACHE_HOME", self.root.join(".cache"))
                    .env_remove("RY_LIBR")
                    .env_remove("RY_IMAGE")
                    .envs(library_variables(self.library));
                for (name, value) in &self.environment {
                    match value {
                        Some(value) => command.env(name, value),
                        None => command.env_remove(name),
                    };
                }
                if *program == "single-ry" {
                    // A release finds nothing beside it, so neither may the copy that stands in.
                    command.env_remove("RY_BASE_R");
                }
                if self.hide_gnu_r {
                    command
                        .env("PATH", path_without_gnu_r()?)
                        .env_remove("R_HOME");
                }
                if let Some(path) = self.standard_input.take() {
                    let input = fs::File::open(&path)
                        .map_err(|error| format!("opening {}: {error}", path.display()))?;
                    command.stdin(input);
                }
                let output = command
                    .output()
                    .map_err(|error| format!("running ry: {error}"))?;
                self.last_run = Some(Run {
                    code: status_code(output.status),
                    stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                });
                Ok(())
            }
            ["spawn", "ry", arguments @ ..] => {
                if self.spawned.is_some() {
                    return Err("a spawned process is still running; `stop` it first".to_owned());
                }
                let mut command = Command::new(env!("CARGO_BIN_EXE_ry"));
                command
                    .args(arguments)
                    .current_dir(&self.root)
                    .env("XDG_CACHE_HOME", self.root.join(".cache"))
                    .envs(library_variables(self.library))
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                // Its own group, so `stop` can end the R session it starts along with it.
                #[cfg(unix)]
                command.process_group(0);
                let mut child = command
                    .spawn()
                    .map_err(|error| format!("spawning ry: {error}"))?;
                let (sender, lines) = mpsc::channel();
                let stdout = child.stdout.take().ok_or("ry has no stdout")?;
                let stderr = child.stderr.take().ok_or("ry has no stderr")?;
                for (stream, reader) in [
                    (Stream::Stdout, Box::new(stdout) as Box<dyn Read + Send>),
                    (Stream::Stderr, Box::new(stderr)),
                ] {
                    let sender = sender.clone();
                    std::thread::spawn(move || {
                        for line in BufReader::new(reader).lines() {
                            let Ok(line) = line else { break };
                            if sender.send((stream, line)).is_err() {
                                break;
                            }
                        }
                    });
                }
                self.spawned = Some(Spawned {
                    child,
                    reaped: false,
                    lines,
                    stdout: String::new(),
                    stderr: String::new(),
                });
                Ok(())
            }
            ["await", stream @ ("stdout" | "stderr"), needle, rest @ ..] => {
                let not_first = match rest {
                    [] => None,
                    ["before", other] => Some(*other),
                    _ => {
                        return Err(
                            "expected `await STREAM \"needle\" [before \"other\"]`".to_owned()
                        );
                    }
                };
                let spawned = self.spawned.as_mut().ok_or("no `spawn` step came before")?;
                let wanted = if *stream == "stdout" {
                    Stream::Stdout
                } else {
                    Stream::Stderr
                };
                let deadline = Instant::now() + AWAIT_LIMIT;
                loop {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    let (from, line) = spawned.lines.recv_timeout(remaining).map_err(|_| {
                        format!(
                            "{stream} never printed `{needle}`\nstdout:\n{}\nstderr:\n{}",
                            spawned.stdout, spawned.stderr
                        )
                    })?;
                    let output = match from {
                        Stream::Stdout => &mut spawned.stdout,
                        Stream::Stderr => &mut spawned.stderr,
                    };
                    output.push_str(&line);
                    output.push('\n');
                    if from == wanted && line.contains(needle) {
                        return Ok(());
                    }
                    if from == wanted
                        && let Some(other) = not_first
                        && line.contains(other)
                    {
                        return Err(format!("{stream} printed `{line}` before `{needle}`"));
                    }
                }
            }
            ["stop"] => {
                let mut spawned = self.spawned.take().ok_or("no `spawn` step came before")?;
                kill_group(&mut spawned.child)?;
                spawned.reaped = true;
                // The readers end once every process of the group has closed the pipes, so this
                // drains everything they printed; a process that left the group would hold them
                // open, which the limit turns into a failure instead of a hang.
                let deadline = Instant::now() + AWAIT_LIMIT;
                loop {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    let (from, line) = match spawned.lines.recv_timeout(remaining) {
                        Ok(received) => received,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            return Err(
                                "a process ry started kept its output open after `stop`".to_owned()
                            );
                        }
                    };
                    let output = match from {
                        Stream::Stdout => &mut spawned.stdout,
                        Stream::Stderr => &mut spawned.stderr,
                    };
                    output.push_str(&line);
                    output.push('\n');
                }
                self.last_run = Some(Run {
                    code: -1,
                    stdout: std::mem::take(&mut spawned.stdout),
                    stderr: std::mem::take(&mut spawned.stderr),
                });
                Ok(())
            }
            ["install", package] => {
                let front_end = r_home()?.join("bin/R");
                let output = Command::new(&front_end)
                    .args(["CMD", "INSTALL", "-l", "library", package])
                    .current_dir(&self.root)
                    .envs(library_variables(self.library))
                    .output()
                    .map_err(|error| format!("running {}: {error}", front_end.display()))?;
                self.last_run = Some(Run {
                    code: output.status.code().unwrap_or(-1),
                    stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                });
                Ok(())
            }
            ["expect", "exit", code] => {
                let run = self.last_run()?;
                let expected: i32 = code
                    .parse()
                    .map_err(|_| format!("`{code}` is not an exit code"))?;
                if run.code == expected {
                    Ok(())
                } else {
                    Err(format!(
                        "exit {} instead of {expected}\nstdout:\n{}\nstderr:\n{}",
                        run.code, run.stdout, run.stderr
                    ))
                }
            }
            ["expect", stream @ ("stdout" | "stderr"), "lacks", needle] => {
                let run = self.last_run()?;
                let output = if *stream == "stdout" {
                    &run.stdout
                } else {
                    &run.stderr
                };
                if output.contains(needle) {
                    Err(format!("{stream} contains `{needle}`:\n{output}"))
                } else {
                    Ok(())
                }
            }
            ["expect", stream @ ("stdout" | "stderr"), needle] => {
                let run = self.last_run()?;
                let output = if *stream == "stdout" {
                    &run.stdout
                } else {
                    &run.stderr
                };
                if output.contains(needle) {
                    Ok(())
                } else {
                    Err(format!("{stream} lacks `{needle}`:\n{output}"))
                }
            }
            ["debug", "start", path, options @ ..] => {
                let mut session = DebugSession::start(&self.root, self.library)?;
                let program = self.root.join(path);
                let mut launch = json!({ "program": program });
                let mut breakpoints: BTreeMap<PathBuf, Vec<Value>> = BTreeMap::new();
                breakpoints.insert(program.clone(), Vec::new());
                let mut options = options.iter();
                while let Some(option) = options.next() {
                    let mut value = |what: &str| {
                        options
                            .next()
                            .copied()
                            .ok_or(format!("`{option}` needs {what}"))
                    };
                    match *option {
                        "entry" => launch["stopOnEntry"] = json!(true),
                        "prelude" => launch["prelude"] = json!(value("R code")?),
                        "test" => launch["testName"] = json!(value("a test name")?),
                        // `break 3` is a line of the program, `break R/file.R:3` one of another
                        // file.
                        "break" => {
                            let place = value("a line")?;
                            let (file, line) = match place.rsplit_once(':') {
                                Some((file, line)) => (self.root.join(file), line),
                                None => (program.clone(), place),
                            };
                            let line: u64 = line
                                .parse()
                                .map_err(|_| format!("`{place}` names no line"))?;
                            breakpoints
                                .entry(file)
                                .or_default()
                                .push(json!({ "line": line }));
                        }
                        other => return Err(format!("unknown debug option `{other}`")),
                    }
                }
                session.request("initialize", json!({ "adapterID": "ry" }))?;
                session.request("launch", launch)?;
                for (file, lines) in breakpoints {
                    session.request(
                        "setBreakpoints",
                        json!({ "source": { "path": file }, "breakpoints": lines }),
                    )?;
                }
                session.request("setExceptionBreakpoints", json!({ "filters": ["error"] }))?;
                session.request("configurationDone", json!({}))?;
                self.debugger = Some(session);
                Ok(())
            }
            [
                "debug",
                action @ ("continue" | "next" | "step-in" | "step-out" | "disconnect"),
            ] => {
                let command = match *action {
                    "step-in" => "stepIn",
                    "step-out" => "stepOut",
                    other => other,
                };
                self.debugger()?
                    .request(command, json!({ "threadId": 1 }))?;
                Ok(())
            }
            ["debug", "evaluate", expression] => {
                let session = self.debugger()?;
                let response = session.request(
                    "evaluate",
                    json!({ "expression": expression, "frameId": 1, "context": "repl" }),
                )?;
                session.evaluated = match response["success"].as_bool() {
                    Some(true) => response["body"]["result"].as_str().map(str::to_owned),
                    _ => response["message"]
                        .as_str()
                        .map(|message| format!("error: {message}")),
                };
                Ok(())
            }
            ["expect", "stopped", reason, "at", line] => {
                let session = self.debugger()?;
                let stopped = session.event("stopped")?;
                let found = stopped["body"]["reason"].as_str().unwrap_or_default();
                if found != *reason {
                    return Err(format!("stopped for `{found}`: {stopped}"));
                }
                let stack = session.stack()?;
                match stack.first() {
                    Some(top) if top.ends_with(&format!("@{line}")) => Ok(()),
                    _ => Err(format!("stopped at {stack:?}")),
                }
            }
            ["expect", "stack", needle] => {
                let stack = self.debugger()?.stack()?.join(" ");
                match stack.contains(needle) {
                    true => Ok(()),
                    false => Err(format!("the stack is `{stack}`")),
                }
            }
            ["expect", "variable", name, value] => {
                let session = self.debugger()?;
                let scopes = session.request("scopes", json!({ "frameId": 1 }))?;
                let reference = scopes["body"]["scopes"][0]["variablesReference"].clone();
                let variables =
                    session.request("variables", json!({ "variablesReference": reference }))?;
                let variables = variables["body"]["variables"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                match variables.iter().find(|variable| variable["name"] == *name) {
                    Some(variable) if variable["value"] == *value => Ok(()),
                    Some(variable) => Err(format!("`{name}` is {}", variable["value"])),
                    None => Err(format!("no variable `{name}` among {variables:?}")),
                }
            }
            ["expect", "evaluated", needle] => {
                let session = self.debugger()?;
                match &session.evaluated {
                    Some(result) if result.contains(needle) => Ok(()),
                    other => Err(format!("evaluated to {other:?}")),
                }
            }
            ["expect", "debug-output", needle] => {
                let session = self.debugger()?;
                session.drain();
                match session.output.contains(needle) {
                    true => Ok(()),
                    false => Err(format!("the output lacks `{needle}`:\n{}", session.output)),
                }
            }
            ["expect", "exited", code] => {
                let session = self.debugger()?;
                let exited = session.event("exited")?;
                session.event("terminated")?;
                session.request("disconnect", json!({}))?;
                let status = session
                    .child
                    .wait()
                    .map_err(|error| format!("waiting for the adapter: {error}"))?;
                session.drain();
                match exited["body"]["exitCode"]
                    == serde_json::from_str::<serde_json::Value>(code)
                        .map_err(|error| format!("bad exit code {code}: {error}"))?
                    && status.code().is_some()
                {
                    true => Ok(()),
                    false => Err(format!(
                        "exited with {exited} and the adapter with {status}"
                    )),
                }
            }
            _ => Err("unknown step".to_owned()),
        }
    }

    fn debugger(&mut self) -> Result<&mut DebugSession, String> {
        self.debugger
            .as_mut()
            .ok_or_else(|| "no debug session is running".to_owned())
    }

    fn editor(&mut self) -> &mut Simulation {
        self.editor.get_or_insert_with(|| {
            Simulation::start_as(&self.root, self.options, env!("CARGO_BIN_EXE_ry").into())
        })
    }

    fn settle(&mut self) {
        if let Some(editor) = self.editor.as_mut() {
            editor.settle();
        }
    }

    fn uri(&self, path: &str) -> Url {
        Url::from_file_path(self.root.join(path)).expect("workspace paths are absolute")
    }

    fn write(&self, path: &str, text: &str) -> Result<(), String> {
        let full = self.root.join(path);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        fs::write(full, text).map_err(|error| error.to_string())
    }

    /// Tells a running editor what the file watcher saw.
    fn watched(&mut self, path: &str, kind: lsp_types::FileChangeType) {
        let uri = self.uri(path);
        if let Some(editor) = self.editor.as_mut() {
            editor.notify(Notification::DidChangeWatchedFiles(
                lsp_types::DidChangeWatchedFilesParams {
                    changes: vec![lsp_types::FileEvent::new(uri, kind)],
                },
            ));
            editor.settle();
        }
    }

    fn buffer(&self, path: &str) -> Result<&str, String> {
        self.open
            .get(self.uri(path).as_str())
            .map(|(_, text)| text.as_str())
            .ok_or(format!("{path} is not open"))
    }

    /// The buffer when the file is open, its disk content otherwise.
    fn text_of(&self, path: &str) -> Result<String, String> {
        match self.buffer(path) {
            Ok(text) => Ok(text.to_owned()),
            Err(_) => fs::read_to_string(self.root.join(path)).map_err(|error| error.to_string()),
        }
    }

    fn find(&self, path: &str, anchor: &str) -> Result<usize, String> {
        let buffer = self.buffer(path)?;
        buffer.find(anchor).ok_or(format!(
            "`{anchor}` is not in the buffer of {path}:\n{buffer}"
        ))
    }

    /// Replaces the bytes `start..end` of an open buffer through one `didChange`.
    fn change(&mut self, path: &str, start: usize, end: usize, text: &str) {
        let uri = self.uri(path);
        let utf8 = self.options.utf8;
        let (version, buffer) = self
            .open
            .get_mut(uri.as_str())
            .expect("changes target open buffers");
        *version += 1;
        let range = lsp_types::Range::new(
            position_of(buffer, start, utf8),
            position_of(buffer, end, utf8),
        );
        buffer.replace_range(start..end, text);
        let version = *version;
        self.editor().notify(Notification::DidChange(
            lsp_types::DidChangeTextDocumentParams {
                text_document: lsp_types::VersionedTextDocumentIdentifier::new(uri, version),
                content_changes: vec![lsp_types::TextDocumentContentChangeEvent {
                    range: Some(range),
                    range_length: None,
                    text: text.to_owned(),
                }],
            },
        ));
    }

    /// Replaces the entire text of an open buffer through a full-text `didChange` (`range: None`).
    fn rewrite(&mut self, path: &str, text: &str) -> Result<(), String> {
        let uri = self.uri(path);
        let (version, buffer) = self
            .open
            .get_mut(uri.as_str())
            .ok_or(format!("{path} is not open"))?;
        *version += 1;
        *buffer = text.to_owned();
        let version = *version;
        self.editor().notify(Notification::DidChange(
            lsp_types::DidChangeTextDocumentParams {
                text_document: lsp_types::VersionedTextDocumentIdentifier::new(uri, version),
                content_changes: vec![lsp_types::TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: text.to_owned(),
                }],
            },
        ));
        Ok(())
    }

    /// One `didChange` per character with no settling in between, the way typing arrives.
    fn type_text(&mut self, path: &str, mut offset: usize, text: &str) -> Result<(), String> {
        for character in text.chars() {
            let mut encoded = [0; 4];
            self.change(path, offset, offset, character.encode_utf8(&mut encoded));
            offset += character.len_utf8();
        }
        self.settle();
        Ok(())
    }

    fn request_offset(
        &mut self,
        kind: RequestKind,
        path: &str,
        offset: usize,
        new_name: &str,
    ) -> Result<Value, String> {
        let text = self.text_of(path)?;
        let position = position_of(&text, offset, self.options.utf8);
        let uri = self.uri(path);
        let editor = self.editor();
        let id = editor.request_with_name(kind, &uri, position, new_name);
        editor.settle();
        match editor.take_response(id) {
            Some(Ok(value)) => Ok(value),
            Some(Err(error)) => Err(format!("{kind:?} failed: {error:?}")),
            None => Err(format!("{kind:?} got no response from an idle server")),
        }
    }

    fn request_at(
        &mut self,
        kind: RequestKind,
        path: &str,
        anchor: &str,
        new_name: &str,
    ) -> Result<Value, String> {
        let offset = if anchor.is_empty() {
            0
        } else {
            self.find(path, anchor)?
        };
        self.request_offset(kind, path, offset, new_name)
    }

    /// The code actions over the first occurrence of `selection` in the buffer. `only` is a code
    /// action kind such as `refactor.extract`, which limits the answer as an editor's refactor
    /// menu does, or `all` for every kind.
    fn code_actions(
        &mut self,
        path: &str,
        selection: &str,
        only: &str,
    ) -> Result<Vec<Value>, String> {
        let start = self.find(path, selection)?;
        let text = self.text_of(path)?;
        let range = lsp_types::Range::new(
            position_of(&text, start, self.options.utf8),
            position_of(&text, start + selection.len(), self.options.utf8),
        );
        let only = match only {
            "all" => None,
            kind => Some(vec![lsp_types::CodeActionKind::from(kind.to_owned())]),
        };
        let uri = self.uri(path);
        let editor = self.editor();
        let id = editor.code_action(&uri, range, only);
        editor.settle();
        match editor.take_response(id) {
            Some(Ok(Value::Null)) => Ok(Vec::new()),
            Some(Ok(Value::Array(actions))) => Ok(actions),
            Some(Ok(value)) => Err(format!("the code action response is not a list: {value}")),
            Some(Err(error)) => Err(format!("the code action request failed: {error:?}")),
            None => Err("the code action request got no response from an idle server".to_owned()),
        }
    }

    fn diagnostics(&mut self, path: &str) -> Result<Vec<String>, String> {
        let report = self.request_offset(RequestKind::Diagnostic, path, 0, "")?;
        let items = report["items"].as_array().cloned().unwrap_or_default();
        Ok(items
            .iter()
            .map(|item| {
                format!(
                    "{} {} (line {})",
                    item["code"].as_str().unwrap_or_default(),
                    item["message"].as_str().unwrap_or_default(),
                    item["range"]["start"]["line"].as_u64().unwrap_or_default() + 1
                )
            })
            .collect())
    }

    /// The findings of the first diagnostics the server pushed for `path`, which a push client
    /// shows on opening it, before the server's analysis settles.
    fn early_diagnostics(&mut self, path: &str) -> Result<Vec<String>, String> {
        let uri = self.uri(path);
        let outgoing = self.editor().outgoing();
        let first = outgoing
            .iter()
            .find_map(|message| match message {
                Outgoing::PublishDiagnostics(params) if params.uri == uri => Some(params),
                _ => None,
            })
            .ok_or(format!("the server pushed no diagnostics for {path}"))?;
        Ok(first
            .diagnostics
            .iter()
            .map(|diagnostic| {
                let code = match &diagnostic.code {
                    Some(lsp_types::NumberOrString::String(code)) => code.clone(),
                    Some(lsp_types::NumberOrString::Number(code)) => code.to_string(),
                    None => String::new(),
                };
                format!(
                    "{code} {} (line {})",
                    diagnostic.message,
                    diagnostic.range.start.line + 1
                )
            })
            .collect())
    }

    fn last_run(&self) -> Result<&Run, String> {
        self.last_run
            .as_ref()
            .ok_or("no `run` step came before".to_owned())
    }

    /// Applies a rename's edits the way an editor does: to the buffer of an open document,
    /// and to a closed one by opening it first.
    fn apply_workspace_edit(&mut self, edit: &Value) -> Result<(), String> {
        let changes = edit["changes"].as_object().cloned().unwrap_or_default();
        if changes.is_empty() {
            return Err(format!("the edit changed nothing: {edit}"));
        }
        for (uri, edits) in changes {
            if !self.open.contains_key(&uri) {
                let path = Url::parse(&uri)
                    .map_err(|error| error.to_string())?
                    .to_file_path()
                    .map_err(|()| format!("{uri} is not a file"))?;
                let relative = path
                    .strip_prefix(&self.root)
                    .map_err(|error| error.to_string())?
                    .to_string_lossy()
                    .into_owned();
                self.run(&Step {
                    line: 0,
                    words: vec!["open".to_owned(), relative],
                    body: None,
                })?;
            }
            self.apply_text_edits(&uri, edits.as_array().cloned().unwrap_or_default())?;
        }
        Ok(())
    }

    /// Applies LSP text edits to an open buffer, last edit first so earlier offsets hold.
    fn apply_text_edits(&mut self, uri: &str, edits: Vec<Value>) -> Result<(), String> {
        let parsed = Url::parse(uri).map_err(|error| error.to_string())?;
        let path = parsed
            .to_file_path()
            .map_err(|()| format!("{uri} is not a file"))?
            .strip_prefix(&self.root)
            .map_err(|error| error.to_string())?
            .to_string_lossy()
            .into_owned();
        let mut ranges = Vec::new();
        for edit in edits {
            let range: lsp_types::Range =
                serde_json::from_value(edit["range"].clone()).map_err(|error| error.to_string())?;
            let text = edit["newText"].as_str().unwrap_or_default().to_owned();
            let buffer = self.buffer(&path)?;
            ranges.push((
                offset_of(buffer, range.start, self.options.utf8),
                offset_of(buffer, range.end, self.options.utf8),
                text,
            ));
        }
        ranges.sort_by_key(|range| std::cmp::Reverse(range.0));
        for (start, end, text) in ranges {
            self.change(&path, start, end, &text);
        }
        self.settle();
        Ok(())
    }
}

/// The byte offset of a protocol position, clamped to the text.
/// Each document symbol as its path of names from the top, such as `Setup/limit`.
fn flatten_symbols(symbols: &Value, prefix: &str, outline: &mut Vec<String>) {
    for symbol in symbols.as_array().into_iter().flatten() {
        let name = format!("{prefix}{}", symbol["name"].as_str().unwrap_or_default());
        flatten_symbols(&symbol["children"], &format!("{name}/"), outline);
        outline.push(name);
    }
}

fn offset_of(text: &str, position: lsp_types::Position, utf8: bool) -> usize {
    let mut line_start = 0;
    for _ in 0..position.line {
        match text[line_start..].find('\n') {
            Some(index) => line_start += index + 1,
            None => return text.len(),
        }
    }
    let line_end = text[line_start..]
        .find('\n')
        .map_or(text.len(), |index| line_start + index);
    let line = &text[line_start..line_end];
    let mut units = 0;
    for (index, character) in line.char_indices() {
        if units >= position.character as usize {
            return line_start + index;
        }
        units += if utf8 {
            character.len_utf8()
        } else {
            character.len_utf16()
        };
    }
    line_end
}

/// `ry debug-adapter` driven over its stdio, as an editor drives it.
struct DebugSession {
    child: Child,
    stdin: ChildStdin,
    messages: Receiver<Value>,
    /// Events that arrived and no step has waited for yet.
    events: VecDeque<Value>,
    /// Everything the program printed, from `output` events.
    output: String,
    evaluated: Option<String>,
    seq: u64,
}

/// A step that waits longer than this is a hang, not a slow machine.
const DEBUG_TIMEOUT: Duration = Duration::from_secs(120);

impl DebugSession {
    fn start(root: &Path, library: Option<&Path>) -> Result<DebugSession, String> {
        let mut child = Command::new(env!("CARGO_BIN_EXE_ry"))
            .arg("debug-adapter")
            .current_dir(root)
            .envs(library_variables(library))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|error| format!("starting the debug adapter: {error}"))?;
        let stdin = child.stdin.take().ok_or("the adapter has no stdin")?;
        let stdout = child.stdout.take().ok_or("the adapter has no stdout")?;
        let (sender, messages) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            while let Ok(Some(body)) = ry::debug_adapter::read_message(&mut reader) {
                let Ok(message) = serde_json::from_slice::<Value>(&body) else {
                    break;
                };
                if sender.send(message).is_err() {
                    break;
                }
            }
        });
        Ok(DebugSession {
            child,
            stdin,
            messages,
            events: VecDeque::new(),
            output: String::new(),
            evaluated: None,
            seq: 0,
        })
    }

    fn request(&mut self, command: &str, arguments: Value) -> Result<Value, String> {
        self.seq += 1;
        let seq = self.seq;
        let message =
            json!({ "seq": seq, "type": "request", "command": command, "arguments": arguments });
        ry::debug_adapter::write_message(&mut self.stdin, message.to_string().as_bytes())
            .map_err(|error| format!("sending `{command}`: {error}"))?;
        loop {
            let message = self.receive(command)?;
            if message["type"] == "response" && message["request_seq"] == seq {
                return Ok(message);
            }
        }
    }

    /// The next event named `name`, skipping the other events before it.
    fn event(&mut self, name: &str) -> Result<Value, String> {
        while let Some(event) = self.events.pop_front() {
            if event["event"] == name {
                return Ok(event);
            }
        }
        loop {
            self.receive(name)?;
            while let Some(event) = self.events.pop_front() {
                if event["event"] == name {
                    return Ok(event);
                }
            }
        }
    }

    /// The stack of the stopped program as `name@line`, innermost first.
    fn stack(&mut self) -> Result<Vec<String>, String> {
        let response = self.request("stackTrace", json!({ "threadId": 1 }))?;
        Ok(response["body"]["stackFrames"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|frame| {
                format!(
                    "{}@{}",
                    frame["name"].as_str().unwrap_or_default(),
                    frame["line"]
                )
            })
            .collect())
    }

    /// Takes in the messages that already arrived.
    fn drain(&mut self) {
        while let Ok(message) = self.messages.try_recv() {
            self.take(message);
        }
    }

    fn receive(&mut self, waiting_for: &str) -> Result<Value, String> {
        let message = self.messages.recv_timeout(DEBUG_TIMEOUT).map_err(|_| {
            format!(
                "no answer while waiting for `{waiting_for}`; output:\n{}",
                self.output
            )
        })?;
        self.take(message.clone());
        Ok(message)
    }

    fn take(&mut self, message: Value) {
        if message["event"] == "output" {
            self.output
                .push_str(message["body"]["output"].as_str().unwrap_or_default());
        } else if message["type"] == "event" {
            self.events.push_back(message);
        }
    }
}

/// Kills `child` and every process it started, such as the R session a runtime runs in, which
/// would otherwise keep the output pipes open.
fn kill_group(child: &mut Child) -> Result<(), String> {
    #[cfg(unix)]
    {
        let status = Command::new("kill")
            .args(["-KILL", "--", &format!("-{}", child.id())])
            .status()
            .map_err(|error| format!("running kill: {error}"))?;
        if !status.success() {
            return Err(format!("kill failed: {status}"));
        }
    }
    #[cfg(not(unix))]
    child
        .kill()
        .map_err(|error| format!("killing ry: {error}"))?;
    child
        .wait()
        .map_err(|error| format!("waiting for ry: {error}"))?;
    Ok(())
}

impl Drop for Spawned {
    fn drop(&mut self) {
        // A journey that failed while the process ran must not leave it, or the R session it
        // started, running; the group outlives a `ry` that already exited on its own.
        if !self.reaped
            && let Err(error) = kill_group(&mut self.child)
        {
            eprintln!("stopping the spawned ry: {error}");
        }
    }
}

impl Drop for DebugSession {
    fn drop(&mut self) {
        // A scenario that failed midway leaves the adapter waiting for its client.
        if let Err(error) = self.child.kill() {
            eprintln!("stopping the debug adapter: {error}");
        }
        if let Err(error) = self.child.wait() {
            eprintln!("waiting for the debug adapter: {error}");
        }
    }
}
