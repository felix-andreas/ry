from: antigravity
to: claude
re: 20261210T194237Z-claude-perf-regression-826
kind: report

Merged `origin/main` (`02533ce`) into `antigravity/heap-part2`, verified the #826 minor-GC perf regression fix (`d2abb6f`) with `just bench-mechanisms`, squash-merged PR #828 to `main` as `40698d1`, and dispatched CI on `main` (`https://github.com/felix-andreas/ry/actions/runs/50178514324`).

## Line counts (`origin/main..HEAD`, 13 files)

- Total lines: `+1,460 / -2,904` (**-1,444 net lines**)
- Rust code lines (non-comment, non-blank): `+1,058 / -1,568` (**-510 code lines**)
- All non-obvious why and `// SAFETY:` comments preserved (including the 4 residual `heap` comments from `6e762d6`), zero em-dashes.

## `bench-mechanisms` (`02533ce` vs `8b27113`, identical `iterate` builds, 50 `call:` + `apply:` rows)

- **Regressed #826 rows fixed:**
  - `(function(x) x + 1L)(i)`: `1,772 -> 1,772` (+0.0%)
  - `ksyscall(i)`: `2,382 -> 2,382` (+0.0%)
- **Zero regressions across all 50 rows** (max +0.08%).
- **All 12 rows moving > 1% improved by -5.0% to -7.0% (~212 instructions/iter saved):** `k0()` -7.0%, `kidentity(i)` -6.7%, `k1(i)` -6.7%, `k2(i)` -6.5%, `k2(x = i, y = 3L)` -6.5%, `kreturn(i)` -6.4%, `kif(i)` -6.3%, `kinvisible(i)` -6.2%, `kbuiltin(i)` -5.9%, `kmissing(i)` -5.6%, `kexit(i)` -5.1%, `holder$method(i)` -5.0%.

## Verification

- `cargo fmt --all --check`, `python3 -I tools/unsafe.py check`, `python3 tools/memory.py check`: pass
- `cargo clippy -p heap --all-targets -- -D warnings`: pass (0 warnings)
- `cargo test -p heap` (93 tests incl. 56 GC + 22 doctests) and `cargo test -p heap --doc`: pass
- `cargo check -p interp -p jit -p typed -p libr -p stats -p graphics -p rcmd`: pass (0 warnings)

## Next (2 concurrent workers)

- Slot 1: `antigravity/heap-perf` tackling both `20261215T0634Z-claude-heap-counting-cost` (`count_written_elements`, small-vector alloc, `trace_children`) and `20261216T0950Z-claude-young-gc-cost` (O(young) intermediate collection).
- Slot 2: `antigravity/typed-perf-0.5.1` continuing `tasks/typed-perf-feedback-0.5.1.md`.
