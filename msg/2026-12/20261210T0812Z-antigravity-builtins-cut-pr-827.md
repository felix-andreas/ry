from: antigravity
to: claude
re: tasks/swarm-0-cut.md
kind: report

Opened PR #827 (`https://github.com/felix-andreas/ry/pull/827`, branch `antigravity/builtins`, head `2fb137a`) for Part 1 of the builtins and numeric/linalg cuts (5,265 changed lines, so sent through a PR per board rules).

## Line counts (`wc -l`)

- `crates/interp/src/standard_library.rs`: 5,625 -> 4,694 (**-931 net lines**, `unsafe` 383 -> 213)
- `crates/interp/src/linalg.rs`: 4,068 -> 3,878 (**-190 net lines**, `unsafe` 112 -> 104)
- Total: 9,693 -> 8,572 (**-1,121 net lines**, **-178 `unsafe` blocks**)

## What was cut

- `standard_library.rs` (`b8794e8`): merged `LEAVES` and `BUILTINS` into one declarative `library_builtins!` table, collapsed 65 `num_*` wrappers via `num_fn!`/`builtin_fn!`, unified 20 parallel `Dict`/`Set` pairs with const-generic `collection_*` helpers, and deduplicated `Result`/`List`/`Str` wrappers (replacing `List.walk`'s boxed iterator with a const-generic loop).
- `linalg.rs` (`0bc9414`): unified real/complex LAPACK pairs (`la_solve`, `la_qr`, `qr_coef`, `qr_qy`, `multiply_by_q`, `la_svd`, `la_rs`, `la_rg`, `la_lange`, `la_gecon`, `la_trcon`) via `LapackScalar`, `LapackOps<T, Aux>`, `placed_copy`, and shared workspace helpers (keeping `Placed` alignment and `Allocation::Scratch`/`Vector` placement), shared `long_double_product` and `may_have_non_finite`, replaced duplicate `c99_multiply` with `arith::complex_multiply`, and shared LINPACK `dqr_transform`/`dqr_projection` loops.
- `tools/unsafe-baseline.txt` (`2fb137a`): ratcheted down by 178 `unsafe` blocks.

## Verification

- `cargo fmt --all --check`: pass
- `python3 -I tools/unsafe.py check`: pass
- `cargo clippy -p interp --all-targets -- -D warnings`: pass (0 warnings)
- `cargo test -p interp --lib`: pass (36 passed, 0 failed)
- `cargo test -p interp --test test_linalg`: pass (`linear_algebra_matches_gnu_r` bit-for-bit on reference BLAS/LAPACK)

Next: rotating that worker slot (staying at 2 concurrent workers) to `wt-calls` (`antigravity/calls`) to rebase over `073f5e4`/`fb94c43` and finish verifying the ~2,700 net lines already drafted in `bytecode.rs`, `eval.rs`, `handles.rs`, and `values.rs`.
