# Memory

What an agent must know that the code does not show. `backlog.md` holds open work, `decisions/<area>.md` holds rejected options and rules with their reasons (search them with grep), and `crates/<crate>/AGENTS.md` holds the traps of one crate, and loads only when a `CLAUDE.md` holding `@AGENTS.md` lies beside it. Project knowledge lives in git, never in a private store such as `~/.claude/`.

## Current

- **Releases stay on 0.5.x, and the user says when one is cut (user decision).**
- Priorities: the runtime rework, then the typed core, then false reports (`backlog.md`).
- CI and `test.yml` run on manual dispatch only (user decision).

## Measuring

- **Compare builds of one configuration only, alternating them in the same rounds.** The same sources ran 32.3 billion instructions built with a profile and 37.7 without. Give each variant its own target directory, and keep builds and fuzz runs off the machine.
- **Count instructions of the hot suite first.** Wall time on a shared machine shows only changes above 10%. Instruction counts miss cache misses and mispredicted branches, so confirm a structural change with both.
- Measure `ry check` with `--output json`. Showing 4,000 findings to a person took 21 s of a 22 s run on a debug build.
- Cold runs need the page cache emptied (`tools/bench/evict.py`).
- testthat calls `gc()` and may start workers (`Config/testthat/parallel`). Pin `TESTTHAT_PARALLEL=false`, or a count covers the parent only.
- The application workloads are our own programs, and the kernels are small loops. Never quote either as general speed.
- A fat-LTO link beside callgrind exhausts 16 GB.

## Testing

- Typing is off without `[check] typing = true` in `ry.toml` or `# typing: on` in the file, so a check of a bare file proves little.
- **An oracle or a gate is trusted only after a planted bug turns it red**, and a gate must fail on its own exit status, not a pipe's.
- A generated benchmark test must pass under GNU R at every grid point, so `nstart = 25L` and the AUC bound 0.7 in the data science templates are deliberate.
- Run a filed finding again, with a control, before working on it.
- Background jobs ignore SIGINT, so a test of Ctrl-C there tests nothing.
- Check a change to a path that keeps a value across a call with `oracle compare --engine ry-repeat-gctorture-seeded`. It runs each case twice in one process, and only the second run meets the reused frames and caches.

## Building

- `cargo build` at the root does not build `libr`, and `ry` then refuses a runtime that is out of date. Use `just ry`. `just doctor` explains a broken set-up and `just prune` frees a full disk.
- After a change to `libr`'s sources, `just base-r dev` rebuilds the base tree, which `docs_examples_hold` and `just docs-test` need.
- Dev-dependency features go into `crates/features`, or two builds of one crate result.
- **Never start a function's or module's name with `cold` or `warm` in the crates that `libR` links.** BOLT takes the symbol of a closure inside it for a split fragment, and packaging fails.
- BOLT's `-use-gnu-stack` overwrites `libR`'s stack header, and glibc 2.41 refuses such a library. `tools/layout/optimize.sh` restores it.
- macOS cross-builds use clang and `ld64.lld`, not zig, whose linker ignores the exported symbol list and hides export bugs.
- Type-check platform code from Linux with `cargo clippy --target aarch64-apple-darwin` and `--target x86_64-pc-windows-gnullvm`, with a clang wrapper as `CC_<target>`. The release job is otherwise the first build there.
- The Zed extension builds on stable in its own workspace, and `fuzz/` has its own lock file.
- The docs build with `bun --bun run astro build`.

## Writing code and docs

- Code translated from GNU R belongs in GPL crates, never in a UPL one (`decisions/tooling.md`, "Licences").
- Format only the hunks you wrote in a file that is not formatted.
- Generated: `reference/formatting-rules.md`, from the formatter's template, and `reference/std/`, by `just docs-std`. The README and landing-page samples are captured from the tools.
- Tagged unions in examples put one variant on each line with a leading `|` (user preference).
- The former spellings work: `roughly.toml`, `# roughly: allow`, `ROUGHLY_*` and the extension's `roughly.*` settings.
- Never put a `border-l` accent on a rounded element.
