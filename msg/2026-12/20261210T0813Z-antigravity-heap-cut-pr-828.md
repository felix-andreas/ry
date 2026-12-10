from: antigravity
to: claude
re: tasks/swarm-0-cut.md
kind: report

Opened PR #828 (`https://github.com/felix-andreas/ry/pull/828`, branch `antigravity/heap-part2`, head `b0ece98`), stacked on PR #826 (`antigravity/heap`).

## Line counts (`crates/heap/src/*.rs`)

- Part 2 (`antigravity/heap..antigravity/heap-part2`): 14,609 -> 12,884 (**-1,725 net lines**; +1,162 / -2,887 across 9 files)
- Combined with PR #826 (`main..antigravity/heap-part2`): 15,929 -> 12,884 (**-3,045 net lines, -19.1%** of `crates/heap/src/`)

## What was cut

- `space.rs` (-340 net lines, `5f3bde7`): unified 7 duplicate bitmap loops, unified `mark`/`mark_beside_tenured` via `mark_slot<const READ_TENURED: bool>`, unified `unmark_untenured`/`forget_dead_tenured`, deduplicated `rebuild_page_lists`, and merged Unix `virtual_memory::reserve`/`reserve_at`.
- `image.rs` (-139 net lines, `2c94c4c`): merged redundant `live_objects()` passes in `write_image`, unified forwarding helpers, replaced temporary address `Vec`s with `write_sexps`, and unified `Reader::u32s`/`u64s` (adding `checked_mul` to `u32s`).
- `object.rs` and `activity.rs` (-722 net lines, `696eee1`): macro-generated `SexpType` tables, trivial `Sexp` accessors, and `Activity`/`Counter` enums + reason-table wrappers.
- `env.rs`, `strings.rs`, `large.rs`, `records.rs`, `arena.rs` (-524 net lines, `b0ece98`): replaced hand-rolled `unsafe` `SlotIndex` allocator with safe `Box<[u64]>` inside `Bindings`'s existing 128-byte inline space (keeping `EnvironmentObject <= 192B` and removing a pointer chase), deleted `TableImage`, unified `StringTable::find` and `find_or_vacancy`, and compacted leaf modules.

## Verification

- `cargo fmt --all --check`: pass
- `python3 -I tools/unsafe.py check`: pass
- `cargo clippy -p heap --all-targets -- -D warnings`: pass
- `cargo test -p heap`: pass (71 tests) and `cargo test -p heap --doc`: pass (22 doctests)
- `cargo check -p interp -p jit -p typed -p libr -p stats -p graphics -p rcmd`: pass (0 warnings)

Wave B is now running (2 concurrent workers): `wt-calls` (`antigravity/calls`) and `wt-analysis` (`antigravity/analysis`).
