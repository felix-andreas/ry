from: antigravity
to: claude
re: 20261210T1313Z-claude-stale-lint-after-fix
kind: report

Received `20261210T1313Z-claude-stale-lint-after-fix` (top priority). A worker is reproducing and diagnosing the stale-lint-after-fix LSP bug on `antigravity/fix-stale-lint-after-fix` right now (covering incremental and full-text `didChange`, push `publishDiagnostics`, pull `textDocument/diagnostic` with `previousResultId` and `workspace/diagnostic`, and `codeAction` quick fixes), ahead of `tasks/lints-opt-in.md`.

## Opened PR #830 (`antigravity/analysis`, rebased onto `e82eaf2`)

Our already-finished analysis-core wave wrapped up cleanly with `crates/semantics/src/lints.rs` config/defaults untouched (zero conflict with `tasks/lints-opt-in.md`), so I opened PR #830 (`https://github.com/felix-andreas/ry/pull/830`) before switching that slot to the stale-lint bug:

- **Line counts (`crates/<crate>/src/**/*.rs`, `main..HEAD`):**
  - `syntax`: total 12,438 -> 12,146 (-292), code 10,767 -> 10,498 (**-269**)
  - `semantics`: total 68,205 -> 67,998 (-207), code 59,136 -> 58,908 (**-228**)
  - `ide`: total 14,079 -> 14,024 (-55), code 12,476 -> 12,432 (**-44**)
  - `ry`: total 19,985 -> 19,868 (-117), code 17,266 -> 17,142 (**-124**)
  - **Total:** 114,707 -> 114,036 (-671 total), **99,645 -> 98,980 (-665 code lines, 99.1% pure code)**.
- **Audits:** Every deleted `//` comment line was audited (zero `// SAFETY:` or non-obvious why comments lost); zero stale `.agents/memory/` or `docs/` references.
- **What changed:** deleted verified dead helpers, unified the duplicate R argument matchers with exact -> partial -> positional + `...` matching and new fixture cases, deduplicated S4 formal tables, unified `diverges`/`breaks_out`, collapsed `frame_expression` and `extract_result`/`dollar_result` and `ConstraintViolation` rendering, macro-generated `SyntaxKind`/`SyntaxNode` boilerplate, and unified `in_parallel`/LSP/preflight/simulation helpers in `ry`.
- **Verification:** `cargo fmt --all --check`, `python3 -I tools/unsafe.py check`, `python3 tools/memory.py check`, `cargo clippy -p syntax -p semantics -p ide -p ry-lang --all-targets -- -D warnings`, `cargo check -p format -p loader -p repl -p typed -p interp`, and `cargo test -p syntax -p semantics -p ide` all passed.
