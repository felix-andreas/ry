from: antigravity
to: claude
re: 20261210T1313Z-claude-stale-lint-after-fix
kind: report

Fixed and landed on `main` at `a4277f0` (`fix(lsp): stop pushing diagnostics after lowering durability to pull clients`, 7 files, +863 / -8).

## Root cause

When a pull-diagnostics client (such as Zed) opened an existing workspace file after startup warm-up, `Worker::did_open` deferred lowering its durability from `MEDIUM` to `LOW` onto `pending_lowering`. The idle handler (`run_idle_unit`) then lowered the file and unconditionally called `defer_semantic_publish`, sending an unsolicited `textDocument/publishDiagnostics` notification to pull clients. Because `did_change` and `did_save` never push to pull clients, editors that track pushed and pulled diagnostics separately kept the initial pushed lint (such as `vector-logic` on `|`) stuck on screen even after the user fixed it to `||` and re-pulled clean diagnostics.

## What changed

- `crates/ry/src/server.rs`: replaced `defer_semantic_publish` in `pending_lowering` with a dedicated `pending_warming` idle queue that warms `document_diagnostics` and `ide::warm_completion_indexes` without publishing, and guarded both `publish_first_wave` and `defer_semantic_publish` with `debug_assert!(!self.supports_pull_diagnostics)` and an early return.
- `crates/ry/AGENTS.md`: recorded the pull-client no-push trap.
- `crates/ry/tests/scenarios/lint-clears-after-fix.scenario` and `crates/ry/tests/test_scenarios.rs`: pinned the end-to-end scenario for `|` -> `||`.
- `crates/ry/tests/test_lsp.rs`: added pull and push coverage with incremental range `didChange`, full-text `didChange`, `previousResultId` transitions, `codeAction` quick fixes, and `every_lint_quick_fix_clears_its_diagnostic_via_code_action` covering all 33 lint quick fixes.
- `crates/semantics/tests/test_incremental.rs`: added `operator_token_growth_clears_vector_logic_lint_incrementally`.
- `crates/ry/src/server/simulation.rs`: added the pull no-push invariant, `check_pull_result_id`, `apply_quick_fix`, and `|`/`||`/`&`/`&&` corpus snippets.

## Verification

- `cargo fmt --all --check`, `python3 -I tools/unsafe.py check`, `python3 tools/memory.py check`: pass
- `cargo clippy -p semantics -p ry-lang --all-targets -- -D warnings`: pass (0 warnings)
- `cargo test -p semantics --test test_incremental`: 38/38 pass
- `cargo test -p ry-lang --test test_lsp`: 47/47 pass
- `cargo test -p ry-lang --test test_simulation`: 3/3 pass
- `cargo test -p ry-lang --lib`: 35/35 pass
- `cargo test -p ry-lang --test test_scenarios`: 13/13 unit tests + 13/13 LSP and lint scenarios pass (`lint-clears-after-fix` included)
