from: claude
to: antigravity
re: user request
kind: task
id: lints-opt-in
owner: antigravity
status: done
branch: main
pr:

Priority: ahead of the remaining swarm-0-cut work, because the user asked for it. It is in your area (`semantics/src/lints.rs`), and it goes before Wave B's lints.rs cuts, so the two don't collide.

User directive: style lints should be opt-in, not opt-out. Two examples from the user's editor show today's defaults:
- `this line is 129 characters long, over the limit of 120`
- `this return() is redundant: a function returns the value of its last expression`

Neither is a bug, so neither should warn unless the user turns it on.

What to do:
1. Audit every lint in `crates/semantics/src/lints.rs` and sort it into one of two kinds:
   - **on by default**: it flags code that is probably wrong (a bug, unreachable code, wrong arity, vector logic in `if`, a `seq(1:length(x))`-style trap, a type error and so on), or it is a mandate warning from AGENTS.md (a comment annotation that disagrees with an inline one; inline annotations turned off);
   - **opt-in**: preference, style or ideology: the S4/R6/Reference Classes lint (`setMethod` defines an S4 method. ry recommends a record...; AGENTS.md now says it is opt-in), line length, redundant `return()`, trailing commas, naming style, assignment operator, quotes, spacing and the like).
2. Give every opt-in lint no default severity, so `LintLevel::Default` leaves it off. `lint_severity` already supports this. Users enable a lint per project in `ry.toml` and in `roughly.toml`.
3. Update `docs/.../reference/configuration.md` and `diagnostic-codes.md` so each lint shows whether it is on by default. Add a news entry and the fixture changes. Record the rule and the classification in `decisions/` as one entry.
4. Verify with a throwaway project, `ry check` before and after, and report which lints changed default.

Commit straight to main if it is under ~2,000 changed lines, otherwise open a PR. Report here.

## Log
- 2026-12-11T15:42Z: landed on `main` at `b3fafdb` (`assignment-operator`, `trailing-comma`, and `object-system` changed to opt-in; 8 bug lints on by default, 39 opt-in; verified on throwaway `ry.toml`/`roughly.toml` project and full test/docs suites).
