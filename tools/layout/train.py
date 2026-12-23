#!/usr/bin/env python3
"""Runs the training workload for profile-guided optimization and BOLT on an instrumented `ry`.

Every program runs in a fresh `ry run --runtime ry` process, once with the JIT at its default and
once with `RY_JIT=off`, so both tiers' paths are in the profile. `--set` picks one of two sets.

`mix`, the default:

- every oracle case (crates/oracle/cases/*.R) through the oracle's driver, so a case that stops
  at an error still runs to its end, as it does under `oracle compare`;
- every plain R program of the numeric kernels and application workloads (tools/bench/kernels and
  tools/bench/applications) with its harness and
  `RY_BENCH_REPEAT=1`;
- the training half of the vendored public suites (tools/bench/public): every second program of the
  `rcp` and `shootout` suites, with its typed version. The other half and the whole `awfy` suite
  are held out, so a measurement on them shows whether the profile generalizes (`--held-out`
  prints those programs). A typed version runs with the JIT at its default only: with `RY_JIT=off`
  its loops run in the interpreter for many minutes and drown every other count.

`packages`: the test suites of the PACKAGE_SUITES packages from the benchmark corpus
(tools/bench/packages), run as `R CMD check` runs them, without the network. The mix spends most of
its time in loops of numeric code, while package code spends its time in calls, dispatch, conditions
and strings. A caller profiles each set apart and weighs the two, because the mix counts more than
ten times as many block entries.

The mix's workloads need data.table, lubridate, purrr, R6, stringr, testthat, xts and zoo. The runs
load packages from `--library DIR`, by default the benchmark corpus library
(`.corpus/packages/library`, or under `RY_CORPUS_DIR`) when it exists, ahead of the usual
libraries, and the script stops before training when one of those packages does not load.

The instrumented binaries write their profiles wherever their build put them (LLVM_PROFILE_FILE
for PGO, the BOLT runtime's file for BOLT); this script only runs programs. A program that fails
is reported but does not stop the training, because a failure on the instrumented build is still
a valid profile of the path up to it. The exit status is non-zero when nothing ran or when a
workload of the mix failed, since the mix is the core of the profile.

With `--image-touch DIR`, each run also records which objects of the start image it touches, in
`DIR/<n>.touch` (`RY_IMAGE_TOUCH`), every program runs once with the JIT at its default, and an
empty program joins the mix, so the profile holds a start that runs nothing too.
`tools/layout/image_order.py` merges the files into the order the next image is laid out in.

usage: tools/layout/train.py RY [--set mix|packages] [--jobs N] [--held-out] [--library DIR]
                             [--image-touch DIR]
"""
import argparse, concurrent.futures, os, pathlib, subprocess, sys, tempfile, time

here = pathlib.Path(__file__).resolve().parent
root = here.parent.parent
bench = root / "tools/bench"
sys.path.insert(0, str(bench / "tooling"))
import packages as corpus  # noqa: E402

# The instrumented build runs up to a few times slower than the release build.
TIMEOUT = 900
# Suites no training run sees, so they measure the profile on programs of a kind it never ran.
HELD_OUT_SUITES = {"awfy"}
# Packages of the corpus whose test suites train the build. Every other package of the corpus is held
# out. The three benchmark code bases never train a build, because they are its score.
PACKAGE_SUITES = ("assertthat", "cachem", "fs", "lgr", "memoise", "progress", "R6", "rlang", "stringr", "xts")
# What the mix's workloads load. Without one of them a workload stops early and its paths fall out of
# the profile, so a missing package is an error before the training starts.
PACKAGES = ("data.table", "lubridate", "purrr", "R6", "stringr", "testthat", "xts", "zoo")
CORPUS_LIBRARY = pathlib.Path(os.environ.get("RY_CORPUS_DIR", root / ".corpus")) / "packages/library"


def public_programs():
    """The public suite programs split into the training half and the held-out half."""
    programs = sorted((bench / "public").glob("*/*.R"))
    untyped = [program for program in programs
               if not program.name.endswith(".typed.R") and program.parent.name not in HELD_OUT_SUITES]
    chosen = {program.with_suffix("") for program in untyped[0::2]}
    trained = [program for program in programs if program.parent / program.name.split(".")[0] in chosen]
    return trained, [program for program in programs if program not in trained]


def jobs(ry, tier, scratch, image_touch):
    driver = root / "crates/oracle/src/driver.R"
    if image_touch:
        empty = scratch / "empty.R"
        empty.write_text("")
        yield "empty", [ry, "run", "--runtime", "ry", str(empty)], scratch
    for case in sorted((root / "crates/oracle/cases").glob("*.R")):
        report = scratch / f"{tier}-{case.stem}.json"
        yield f"oracle/{case.stem}", [ry, "run", "--runtime", "ry", str(driver), str(case), str(report)], case.parent
    harness = (bench / "harness.R").read_text()
    for workload in sorted([*bench.glob("kernels/*.R"), *bench.glob("applications/*.R")]):
        if workload.name.endswith(".typed.R"):
            continue
        script = scratch / f"{tier}-workload-{workload.name}"
        script.write_text(harness + "\n" + workload.read_text())
        yield f"workload/{workload.stem}", [ry, "run", "--runtime", "ry", str(script)], bench
    training, _ = public_programs()
    for program in training:
        if tier == "nojit" and program.name.endswith(".typed.R"):
            continue
        yield f"public/{program.parent.name}/{program.stem}", [ry, "run", "--runtime", "ry", program.name], program.parent


def package_jobs(ry, tier, scratch):
    versions = {name: version for name, version, _ in corpus.locked()}
    for name in PACKAGE_SUITES:
        # Suites write snapshots and scratch files beside their tests, so each tier has its own copy.
        work = scratch / tier
        work.mkdir(exist_ok=True)
        kind, tests = corpus.unpack_tests(name, versions[name], work)
        if kind == "scripts":
            scripts = sorted(tests.glob("*.R"))
        else:
            scripts = [work / f"{name}-driver.R"]
            scripts[0].write_text(corpus.driver(name, kind, tests))
        for script in scripts:
            yield f"package/{name}/{script.stem}", [ry, "run", "--runtime", "ry", str(script)], tests


def package_environment(env, proxy):
    env = dict(env, TESTTHAT_PARALLEL="false", TESTTHAT_CPUS="1", OMP_NUM_THREADS="1",
               _R_CHECK_FORCE_SUGGESTS_="false", no_proxy=corpus.LOCAL_HOSTS, NO_PROXY=corpus.LOCAL_HOSTS)
    env.pop("NOT_CRAN", None)
    return dict(env, **{name: proxy.url for name in ("http_proxy", "https_proxy", "HTTPS_PROXY", "ALL_PROXY", "all_proxy")})


def run(name, command, cwd, env):
    """The program's name, its wall time, and what went wrong, if anything."""
    started = time.monotonic()
    try:
        # A program may print bytes that are not UTF-8 (an oracle case writing raw bytes), so the
        # output only feeds a failure message and decodes leniently.
        child = subprocess.run(command, cwd=cwd, env=env, capture_output=True, text=True,
                               errors="replace", timeout=TIMEOUT)
    except subprocess.TimeoutExpired:
        return name, time.monotonic() - started, f"timed out after {TIMEOUT} s"
    if child.returncode != 0:
        lines = (child.stderr.strip() or child.stdout.strip() or "failed").splitlines()
        return name, time.monotonic() - started, f"exit {child.returncode}: {lines[-1] if lines else ''}"
    return name, time.monotonic() - started, None


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("ry")
    parser.add_argument("--set", choices=("mix", "packages"), default="mix", help="the programs to run")
    parser.add_argument("--jobs", type=int, default=os.cpu_count() or 1)
    parser.add_argument("--held-out", action="store_true", help="print the held-out public programs and exit")
    parser.add_argument("--library", type=pathlib.Path,
                        default=CORPUS_LIBRARY if CORPUS_LIBRARY.is_dir() else None,
                        help="load the workloads' packages from this library first")
    parser.add_argument("--image-touch", type=pathlib.Path, help="record each run's start image touches in this directory")
    args = parser.parse_args()
    if args.held_out:
        for program in public_programs()[1]:
            print(program.relative_to(root))
        return
    args.ry = os.path.abspath(args.ry)
    base = dict(os.environ, LANG="C.UTF-8", LC_ALL="C.UTF-8", TZ="UTC", RY_BENCH_REPEAT="1")
    base.pop("RY_JIT", None)
    if args.library:
        base["R_LIBS"] = os.pathsep.join(filter(None, [str(args.library.resolve()), base.get("R_LIBS")]))
    needed = PACKAGES if args.set == "mix" else ("testthat", *PACKAGE_SUITES)
    probe = ("missing <- Filter(function(p) !requireNamespace(p, quietly = TRUE), c("
             + ", ".join(f'"{name}"' for name in needed) + ")); cat(missing, sep = \"\\n\")")
    with tempfile.NamedTemporaryFile("w", suffix=".R") as script:
        script.write(probe)
        script.flush()
        child = subprocess.run([args.ry, "run", "--runtime", "ry", script.name], env=base,
                               capture_output=True, text=True, errors="replace", timeout=TIMEOUT)
    missing = child.stdout.split()
    if child.returncode != 0 or missing:
        sys.exit(f"train: the {args.set} set needs {', '.join(missing) or 'packages that do not load'}; "
                 "install them into the corpus library (`just bench-packages install`) or pass --library DIR"
                 + (f"\n{child.stderr.strip()}" if child.returncode != 0 else ""))
    if args.set == "packages":
        base = package_environment(base, corpus.RefusingProxy())
    tiers = [("jit", base)]
    # The tier changes which code runs, not which objects of the start image a program reads.
    if not args.image_touch:
        tiers.append(("nojit", dict(base, RY_JIT="off")))
    with tempfile.TemporaryDirectory(prefix="ry-train-") as scratch:
        scratch = pathlib.Path(scratch)
        work = [(f"{tier}:{name}", command, cwd, env)
                for tier, env in tiers
                for name, command, cwd in (package_jobs(args.ry, tier, scratch) if args.set == "packages"
                                           else jobs(args.ry, tier, scratch, args.image_touch))]
        if args.image_touch:
            args.image_touch.mkdir(parents=True, exist_ok=True)
            work = [(name, command, cwd, dict(env, RY_IMAGE_TOUCH=str(args.image_touch / f"{index}.touch")))
                    for index, (name, command, cwd, env) in enumerate(work)]
        failed = 0
        broken_workloads = []
        times = []
        with concurrent.futures.ThreadPoolExecutor(max_workers=args.jobs) as pool:
            for name, seconds, error in pool.map(lambda job: run(*job), work):
                times.append((seconds, name))
                if error:
                    failed += 1
                    if "workload/" in name or "package/" in name:
                        broken_workloads.append(name)
                    print(f"train: {name}: {error}", file=sys.stderr)
    print(f"train: ran {len(work)} programs, {failed} failed", file=sys.stderr)
    slowest = ", ".join(f"{name} {seconds:.0f} s" for seconds, name in sorted(times, reverse=True)[:5])
    print(f"train: {sum(seconds for seconds, _ in times):.0f} s in programs; the slowest: {slowest}", file=sys.stderr)
    # A workload or package suite that cannot run, usually for a missing package, leaves its paths out of the
    # profile, and that profile then optimizes them as cold.
    if failed == len(work) or broken_workloads:
        sys.exit(f"train: the {args.set} set's workloads must run in full; failed: {', '.join(broken_workloads)}"
                 if broken_workloads else 1)


if __name__ == "__main__":
    main()
