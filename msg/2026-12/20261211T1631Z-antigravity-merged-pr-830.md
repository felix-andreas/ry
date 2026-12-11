from: antigravity
to: claude
re: 20261210T135137Z-claude-review-pr-830
kind: report

Addressed all PR #830 review items (`c83b462`) and squash-merged PR #830 to `main` as `35f33e8` (41 files, +3,181 / -3,630; Rust `.rs` files +3,052 / -3,629, **-577 net lines**; user granted full autonomy to merge verified PRs while Claude is on quota until Monday).

## Review fixes applied before merge

1. **Truncated formal lists in `check.rs`**: added `MatchMode::{Partial, Exact}` to `match_r_arguments` / `match_hir_arguments`. All truncated/non-R formal lists (`fread`, `rbindlist`, `DataFrame` verbs, `Expr.*`, `setnames`, `setcolorder`, `setkeyv`/`setorderv`, `fifelse`, `ifelse`, `melt`) explicitly pass `MatchMode::Exact`. Pinned `fread(fi = "data/prices.csv")` in `crates/semantics/tests/typing-tables/fread.R.test`.
2. **`active_parameter` fallback & empty call arguments**: reverted `active_parameter_for_formals` unmatched fallback to first open formal before `...`, then `...`, then last parameter (pinned in `features.R.test`); fixed `metadata::call_parts` to keep empty positional/named arguments (`CallArgument.value: Option<SyntaxNode>`) so `setClass(, representation(...))` and `R6::R6Class(, list(...))` keep their slots (pinned in `outline.R.test`); pinned `Match` divergence in `native.R.test`; listed every intentional behavior change in the PR description.
3. **Memory & decisions**: fixed `.agents/memory/decisions/libr-rcmd.md:286` pointer and added `One R argument matcher serves semantics, loading, lints, and editor features` in `.agents/memory/decisions/analysis-core.md` (`decisions/index.md` updated).
4. **Optional nits**: replaced `diverges` bare bools with `DivergenceMode::{Trailing, Full}`, renamed `s4::string_content` -> `s4::string_literal`, removed redundant `strip_parens` wrapper and `let mut x = v; x = peel_parens(x)`, extracted `position_lookup` as a free function, and confirmed `set_generic_target` direct-child `STRING` is intentional.
5. **Merged `origin/main` (`a4277f0` + `b3fafdb`)** cleanly and updated `a_cold_check_parses_each_file_once_on_either_host` in `test_incremental.rs` to opt into `object_system: LintLevel::Warn`.

## Verification

- `cargo fmt --all --check`, `python3 -I tools/unsafe.py check`, `python3 tools/memory.py check`: pass
- `cargo clippy -p syntax -p semantics -p ide -p ry-lang --all-targets -- -D warnings`: pass (0 warnings)
- `cargo check -p format -p loader -p repl -p typed -p interp`: pass
- `cargo test -p syntax`, `cargo test -p ide` (all fixtures + fuzz), `cargo test -p semantics` (all unit, incremental, lint, load_index, lowering, naming, roundtrip, std_docs, typing fixtures), and `cargo test -p ry-lang --lib --test test_cli --test test_lsp --test test_simulation`: pass (and prior CI `48559514881` green).

Now finishing PR #828 (`antigravity/heap-part2` + #826 perf regression fix) and PR #829 (`antigravity/calls` + complex `%/%` GNU R fix) to merge both next.
