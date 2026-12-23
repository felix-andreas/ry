#!/usr/bin/env python3
"""Compares ry builds with each other, and with GNU R, on the benchmark code bases, the numeric
suites and package test suites.

`bench.py` publishes one build's ratio to GNU R. This script answers whether build A is faster
than build B: every program runs on every build in turn, in alternating order, and each program
counts with its fastest run. It serves the layout tools, which build the same source with
different training profiles (`tools/layout/compare_training.sh`), so it marks the programs the
training runs (`tools/layout/train.py`) and reports the ones it never ran apart from them.

A build is `NAME=RY[,VARIABLE=VALUE...]`. The variables may name another runtime for the same `ry`
(`RY_LIBR`, `RY_BASE_R`). `gnu_r` is GNU R. The ratios are against the first build.

    python3 -I tools/bench/tooling/compare_builds.py --codebases .bench/prepared --suites codebases,kernels \\
        plain=target/release/ry optimized=target/x86_64-unknown-linux-gnu/release/ry gnu_r

`--codebases` holds the prepared package copies that `oracle bench --keep` leaves behind, one
directory per code base. `--files` picks a slice of their test files.
"""
import argparse, collections, json, math, os, pathlib, shutil, subprocess, sys, tempfile, time, types

here = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(here.parent))
sys.path.insert(0, str(here))
sys.path.insert(0, str(here.parent.parent / "layout"))
import bench, hot, train

DRIVER = bench.root / "crates/oracle/src/bench.R"
CODEBASES = ("finbench", "dsbench", "biobench")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("builds", nargs="+", metavar="NAME=RY[,VARIABLE=VALUE...]")
    parser.add_argument("--suites", default="codebases,kernels,applications,public,packages")
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--codebases", type=pathlib.Path, help="the directory of prepared code bases")
    parser.add_argument("--files", default="", help="a regular expression the code bases' test file names must match")
    parser.add_argument("--programs", default="", help="only these programs of the other suites, separated by commas")
    parser.add_argument("--rscript", default=shutil.which("Rscript"))
    parser.add_argument("--json", type=pathlib.Path, help="keep every run's time here")
    args = parser.parse_args()
    if not args.rscript:
        sys.exit("error: no Rscript on PATH")
    names, times, notes = [], collections.defaultdict(list), []
    for suite in args.suites.split(","):
        engines = [engine(text, suite, args) for text in args.builds]
        names = [name for name, _ in engines]
        if suite == "codebases":
            time_codebases(engines, args, times, notes)
        else:
            time_suite(suite, engines, args, times, notes)
    if args.json:
        rows = [{"group": group, "program": program, "build": build, "seconds": seconds}
                for (group, program, build), seconds in times.items()]
        args.json.write_text(json.dumps(rows, indent=1) + "\n")
    report(names, times)
    for note, count in collections.Counter(notes).items():
        print(f"note: {note}" + (f" ({count} runs)" if count > 1 else ""))


def engine(text, suite, args):
    """The build's name and the engine bench.py's runners take for it."""
    library = bench.codebase_library() if suite == "codebases" else bench.corpus.corpus / "library"
    env = dict(os.environ, LC_ALL="C.UTF-8", LANG="C.UTF-8", TZ="UTC")
    env.update(bench.library_environment(args.rscript, library))
    if text == "gnu_r":
        return text, bench.Engine(text, text, [args.rscript, "--vanilla"], env)
    name, binary, variables = hot.parse_configuration(text)
    return name, bench.Engine(name, name, [binary, "run", "--runtime", "ry"], dict(env, **variables))


def rounds(engines, count):
    """The builds of each round, reversed every second time so that no build always runs first."""
    return [engines[::-1] if number % 2 else engines for number in range(count)]


def time_suite(suite, engines, args, times, notes):
    manifest = bench.load_suite(suite, args.rscript)
    wanted = set(filter(None, args.programs.split(",")))
    runners = {"public": bench.PublicRunner, "packages": bench.PackageRunner}
    runner = runners.get(suite, bench.WorkloadRunner)(suite, types.SimpleNamespace())
    trained = {str(program.relative_to(bench.root)) for program in train.public_programs()[0]}
    try:
        for order in rounds(engines, args.rounds):
            for program in manifest["programs"]:
                if wanted and program["id"] not in wanted:
                    continue
                group = suite
                if suite == "public" and program["source"] not in trained:
                    group = "public, held out"
                if suite == "packages" and program["id"] not in train.PACKAGE_SUITES:
                    group = "packages, held out"
                for name, build in order:
                    result = runner.run(program, build)
                    if result.get("seconds") is None:
                        notes.append(f"{program['id']} on {name}: {result.get('reason')}")
                        continue
                    if result.get("network"):
                        notes.append(f"{program['id']} on {name} reached for the network")
                    times[group, program["id"], name].append(result["seconds"])
    finally:
        runner.close()


def time_codebases(engines, args, times, notes):
    """Each test block of the code bases is a program, and the whole process another, since a user
    waits for the load and the exit too."""
    if args.codebases is None:
        sys.exit("error: the codebases suite needs --codebases")
    # `ry load --runtime gnu-r` loads GNU R's libR itself, so a ry has to start it.
    loader = next((build.command[0] for name, build in engines if name != "gnu_r"), None)
    if loader is None:
        sys.exit("error: the codebases suite needs a ry build beside gnu_r")
    present = [name for name in CODEBASES if (args.codebases / name).is_dir()]
    if not present:
        sys.exit(f"error: no prepared code base in {args.codebases}")
    native = bench.codebase_environment(args.rscript)
    with tempfile.TemporaryDirectory(prefix="ry-compare-builds-") as scratch:
        report_file = pathlib.Path(scratch) / "report.jsonl"
        for order in rounds(engines, args.rounds):
            for codebase in present:
                package = args.codebases.resolve() / codebase
                for name, build in order:
                    env = dict(build.env, RY_BENCH_PACKAGE=codebase, RY_BENCH_TESTS=str(package / "tests/testthat"),
                               RY_BENCH_REPORT=str(report_file), RY_BENCH_FILTER=args.files, NOT_CRAN="true",
                               TESTTHAT_CPUS="1")
                    env["LD_LIBRARY_PATH"] = os.pathsep.join(filter(None, [native["LD_LIBRARY_PATH"], env.get("LD_LIBRARY_PATH")]))
                    runtime = "gnu-r" if name == "gnu_r" else "ry"
                    command = [loader if name == "gnu_r" else build.command[0], "load", str(package),
                               "--runtime", runtime, "--file", str(DRIVER)]
                    started = time.monotonic()
                    child = subprocess.run(command, env=env, cwd=package, stdout=subprocess.DEVNULL,
                                           stderr=subprocess.PIPE, text=True, errors="replace")
                    wall = time.monotonic() - started
                    if child.returncode != 0 or not report_file.exists():
                        notes.append(f"{codebase} on {name}: exit {child.returncode}: {child.stderr[-300:]}")
                        continue
                    seen, failed = collections.Counter(), 0
                    for line in report_file.read_text().splitlines():
                        row = json.loads(line)
                        if row["file"].startswith("<") or row["test"].startswith("<"):
                            continue
                        seen[row["file"], row["test"]] += 1
                        if row["status"] != "pass":
                            failed += 1
                            continue
                        key = f"{row['file']}|{row['test']}|{seen[row['file'], row['test']]}"
                        times[codebase, key, name].append(row["seconds"])
                    report_file.unlink()
                    times[f"{codebase}, whole process", codebase, name].append(wall)
                    if failed:
                        notes.append(f"{codebase} on {name}: {failed} blocks do not pass")


def report(names, times):
    print(f"\n{'suite':28}{'build':14}{'programs':>9}{'sum':>10}{'sum ratio':>11}{'geomean':>9}  slowest and fastest against {names[0]}")
    for group in dict.fromkeys(group for group, _, _ in times):
        programs = dict.fromkeys(program for found, program, _ in times if found == group)
        programs = [program for program in programs if all(times.get((group, program, name)) for name in names)]
        if not programs:
            print(f"{group:28}no program ran on every build")
            continue
        first = {program: min(times[group, program, names[0]]) for program in programs}
        for name in names:
            best = {program: min(times[group, program, name]) for program in programs}
            # A block or program under 1 ms is mostly clock resolution, so it counts in the sum only.
            ratios = {program: best[program] / first[program] for program in programs if first[program] >= 1e-3 and best[program] > 0}
            mean = math.exp(sum(map(math.log, ratios.values())) / len(ratios)) if ratios else math.nan
            ranked = sorted(ratios, key=ratios.get, reverse=True) if len(ratios) <= 100 else []
            shown = " ".join(f"{program}={ratios[program]:.2f}" for program in dict.fromkeys(ranked[:3] + ranked[-2:]))
            print(f"{group:28}{name:14}{len(programs):9}{sum(best.values()):9.2f}s{sum(best.values()) / sum(first.values()):11.3f}{mean:9.3f}  {shown}")


if __name__ == "__main__":
    main()
