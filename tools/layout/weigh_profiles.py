#!/usr/bin/env python3
"""Merges the profiles of several training sets so that each set counts the same.

LLVM calls a block hot when it belongs to the most frequent blocks that make up 99% of the profile's
counts, and BOLT orders code by the same counts. A set of numeric loops counts more than ten times
as much as a set of package test suites that runs as many programs, so a plain merge leaves nearly
all code that only the packages run below the hot threshold. The smaller sets are therefore
multiplied up to the total of the largest.

usage: tools/layout/weigh_profiles.py pgo LLVM_PROFDATA OUTPUT PROFILE...
       tools/layout/weigh_profiles.py bolt MERGE_FDATA OUTPUT DIRECTORY...

`pgo` takes one merged profile per set, and `bolt` one directory of `*.fdata` files per set.
"""
import pathlib, re, subprocess, sys


def main():
    kind, tool, output, *inputs = sys.argv[1:]
    {"pgo": weigh_pgo, "bolt": weigh_bolt}[kind](tool, output, inputs)


def weigh_pgo(profdata, output, profiles):
    totals = {}
    for profile in profiles:
        shown = subprocess.run([profdata, "show", "--detailed-summary", profile],
                               capture_output=True, text=True, check=True).stdout
        found = re.search(r"^Total count: (\d+)$", shown, re.M)
        if not found or int(found[1]) == 0:
            sys.exit(f"weigh_profiles: {profile} counts nothing")
        totals[profile] = int(found[1])
    weighted = [f"--weighted-input={weight},{profile}" for profile, weight in weights(totals).items()]
    subprocess.run([profdata, "merge", *weighted, "-o", output], check=True)


def weigh_bolt(merge_fdata, output, directories):
    merged, totals = {}, {}
    for directory in directories:
        files = sorted(map(str, pathlib.Path(directory).glob("*.fdata")))
        if not files:
            sys.exit(f"weigh_profiles: no *.fdata in {directory}")
        path = pathlib.Path(directory) / "merged.tmp"
        with open(path, "w") as sink:
            subprocess.run([merge_fdata, *files], stdout=sink, check=True)
        merged[directory] = branches(path.read_text())
        totals[directory] = sum(int(line.rsplit(" ", 1)[1]) for line in merged[directory])
        if totals[directory] == 0:
            sys.exit(f"weigh_profiles: {directory} counts nothing")
    scaled = []
    for directory, weight in weights(totals).items():
        path = pathlib.Path(directory) / "weighted.tmp"
        with open(path, "w") as sink:
            for line in merged[directory]:
                # A branch ends in its misprediction count and its execution count.
                head, count = line.rsplit(" ", 1)
                sink.write(f"{head} {int(count) * weight}\n")
        scaled.append(str(path))
    with open(output, "w") as sink:
        subprocess.run([merge_fdata, *scaled], stdout=sink, check=True)


def branches(text):
    return [line for line in text.splitlines() if re.search(r" \d+ \d+$", line)]


def weights(totals):
    largest = max(totals.values())
    chosen = {name: max(1, round(largest / total)) for name, total in totals.items()}
    for name, total in totals.items():
        print(f"weigh_profiles: {name}: {total} counts, weight {chosen[name]}", file=sys.stderr)
    return chosen


if __name__ == "__main__":
    main()
