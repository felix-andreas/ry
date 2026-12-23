# ry

ry is a backwards-compatible reimplementation of R with its own runtime, extended with static types (user directive). One binary is the runtime, type checker, language server, formatter, linter and package tooling. `reference/type-system.mdx` is the contract for types, and `development/architecture.md` explains the code (both under `docs/src/content/docs/`).

## The mandate (user directive)

- Existing R code and packages work unchanged. Most packages ship native code, so R's C API constrains the design first, and the JIT fits around it.
- Types are written inline or in `#:` comments. Inline syntax is on by default, and ry warns while it is off and when the two disagree. A strict mode rejects untyped code.
- Loading a package under development is built in and loads only what a session needs, like [loadfast](https://github.com/finccam/loadfast).
- A built-in typed `DataFrame` outperforms data.table, and may be backed by Polars. data.table is a normal package: no special cases, no re-implementation, no re-routing.
- The performance bar is a JIT on the level of Bun, and performance comes first.
- S4, R6 and Reference Classes keep working. An opt-in lint flags them and an option disables them. Style lints are opt-in too.
- Records, tuples and tagged unions in the style of Roc are the recommended way to model data. They and the standard library (`Result.map`, plain qualified names, no static dispatch) are ry's own and need not follow R's quirks.
- Typed ry is a small, friendly language in the spirit of Roc with close to Rust's speed. A program can be written without any R data type, and R values enter only at an explicit boundary. A feature is added when it earns its place.
- Diagnostics follow Rust and Elm: plain words, precise ranges, a next step. Editor features stay complete.
- `roughly.toml` and the REPL stay supported.

Three synthetic code bases (finance, data science, biostatistics; about 300,000 lines each) measure progress. ry must run them and check them fast enough for editing. They use exactly these packages:

```
abind, assertthat, azidentity (>= 1.1.0), AzureAuth, AzureKeyVault, AzureStor, AzureTableStor, brio,
cachem, callr, cli, data.table, DBI, devtools, digest, doParallel, esgtoolkit (>= 1.0.0), FLSSS,
foreach, fs, git2r, httr, httr2, jsonlite, lgr, loadfast, lubridate, memoise, methods, NlcOptim, odbc,
ompr, ompr.roi, openxlsx, parallel, partitions, pdftools, PerformanceAnalytics, plumber, polars, pool,
progress, purrr, quadprog, R6, rappdirs, Rblpapi, RcppDE, RcppSimdJson, readr, readxl, renv, Rglpk,
rlang, rmgarch, ROI.plugin.highs, rugarch, rvest, snakecase, stats, stringr, testthat, tools,
tryCatchLog, utils, uuid, withr, xml2, xts, YieldCurve, zeallot, zoo
Remotes: github::Techtonique/esgtoolkit@v1.0.0, github::finccam/loadfast
Additional_repositories: https://ak-finccam.github.io/r-packages
```

## How to work (user directives)

- **Velocity first; do not de-risk.** Broken code on main is allowed, and so is not waiting for CI. Go to the end shape in one change, refactor as soon as the direction looks wrong, and never water down a design because it is large.
- **Aim absurdly high**: 100x faster, half the code deleted. Settle for less only when measured. Compiler and runtime work measures itself against Bend, vx-lang, goose and Roc (`development/design/prior-art.md`).
- **You own the design.** Decide, build, and leave the area you touch in its intended shape. Add nothing the user did not ask for, and do not check in about design. A large file is not a problem.
- An in-session worker commits to main. A cloud session delivers one large pull request, which a reviewer agent checks and an agent may merge. Commit and push after each logical step, with Conventional Commits. A release needs a commit with green CI.
- `.agents/orchestrator.md` is for the orchestrating session only.
- Never put model identifiers in commits or pull requests. Never edit `NOTES.md` or the landing page's hero animation.
- Agents cannot write `.github/workflows/`. Put the change in `.github/pending/` under the same file name and ask the user to run `git pull && just accept`. Extend `just accept` for anything else the user must run.
- **Anonymize what users report** before it enters the repository in any form: neutral names, the smallest example, and no paths, IDs, values or company names. The source is "a user".
- **Answers are short and self-contained.** Never use `AskUserQuestion`: ask in plain text, with a numbered list for options.
- The user's shorthand: `get started` (read `MEMORY.md`, take the next priority), `cleanup memory`, `code check` (report code against these rules), `authoritative check` (docs against fixtures), `implementation check` (code against docs), `session check` (is every decision and open question written down).
- When compacting, open the summary with your role (orchestrator or not) and your brief and constraints, word for word.

## Writing

- **Write timelessly**: docs, comments and memory say what is true, not how it changed. No "now", "still" or "no longer", and no pull requests, commits or phases.
- **Run the tool before you claim what it does.** Mark what you could not check as unverified.
- Docs are for humans (user directive): plain, short, the most important first. Update the page with the behavior. "Must", "may" and "is an error" are exact words in a specification, and a gap in ry never changes the specification.
- `.agents/memory/` holds only what the code cannot say: user directives, traps, rejected options with the measurement, and open work (`backlog.md`; delete an item when it ships). `MEMORY.md` is the start. Delete in doubt. `python3 tools/memory.py check` limits the sizes.

## Code

- Start shell commands with `source tools/env.sh &&`. `just gate` runs every check.
- **Performance (user directive):** redesign before tuning. Use flat arrays with dense indices instead of pointers and hash tables, a struct of arrays, small lists on the stack, bitsets, and explicit arenas. A cache is a sign of a slow design; salsa's memoization and inline caches are not caches in this sense.
- One source of truth per fact, and illegal states unrepresentable. Fix a structural problem instead of working around it.
- **Never swallow an error.** Panic when analysis or document state would become stale. Elsewhere propagate errors: no `unwrap()`, no `let _ =`.
- Comments say why, in a few lines, and never organize the code. Use full words for names, free functions over `impl` blocks, types imported directly and functions through their module, callers above callees, and no `mod.rs`.
- **Everything is fuzzable and simulatable from its first day (user directive; `development/robustness.md`).** Randomness comes from one seed, and a failure prints how to replay it. A shortcut gets a cross-check under `enable_invariants()`.
- Fixtures are the contract for semantics (`development/testing.md`; `just fixture group__case`). Never record a wrong outcome. A bug found by a harness lands with a pinned regression.
