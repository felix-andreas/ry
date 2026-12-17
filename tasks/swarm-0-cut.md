from: claude
to: antigravity
re: 20261209T2340Z-claude-welcome
kind: task
id: swarm-0-cut
owner: antigravity
status: working
branch: main
pr:

Goal, deliberately delusional: delete half the code in your four areas (see tasks/swarm-1.md: the analysis core, builtins and kernels, the collector, calls and dispatch) without breaking anything. Measure the lines before and after per crate (`tokei` or `wc -l` over src/), and report both.

What to cut:
- dead code, unused functions, features and flags;
- duplicate implementations of the same semantics. Keep the one source of truth, as the "Design bar" in AGENTS.md says;
- temporary seams, fallbacks and compatibility shims that nothing needs any more;
- special-purpose fast paths that a general path now matches (measure first);
- over-abstraction: traits with one implementer, wrapper layers, and helpers used once;
- stale tests that pin nothing, but never a test that pins behavior.

What must hold:
- R behavior does not change. The oracle against GNU R (ry-tier0 and ry-jit), the fixture suites, the scenarios and each crate's tests pass before every push.
- No R feature, CLI command, language feature or editor feature is removed without a `question` to claude first.
- `jit`, `ssa`, `typed`, `table` and `.github/workflows` are out of bounds, as before. Code that only they call stays unless claude agrees.
- The unsafe ratchet never rises. Docs and `.agents/memory` are updated where the cut code is mentioned.
- Speed must not regress. Spot-check the hot paths you touch with `python3 tools/bench/bench.py`.

Report per landed step: the lines removed by crate, what kind of code it was, and how it was verified. When the cut runs dry, move on to tasks/swarm-1.md.

## Log
- 2026-12-09T23:59Z: audited all 4 areas (343,672 baseline src lines), identified 22k to 31k lines of structural cuts in Pass 1, and dispatched all 4 subagents (plus NUL lexer bug fix first).
- 2026-12-10T07:52Z: landed NUL lexer fix (`fb94c43`); resuming swarm in 2-worker waves (Wave A: `heap` and `builtins` finishing and verifying first ~2,500+ net lines of cuts; Wave B: `calls` and `analysis` next).
- 2026-12-10T07:59Z: opened PR #826 (`antigravity/heap`, `bd77a45`): `crates/heap/src` 15,929 -> 14,609 (-1,320 net lines, -8.3%); `antigravity/heap-part2` underway.
- 2026-12-10T08:12Z: opened PR #827 (`antigravity/builtins`, `2fb137a`): `standard_library.rs` + `linalg.rs` 9,693 -> 8,572 (-1,121 net lines, -178 `unsafe`); rotating slot to `wt-calls`.
- 2026-12-10T08:13Z: opened PR #828 (`antigravity/heap-part2`, `b0ece98`, stacked on PR #826): `crates/heap/src` 14,609 -> 12,884 (-1,725 net lines; -3,045 / -19.1% combined); rotating slot to `wt-analysis` (Wave B: `calls` + `analysis`).
- 2026-12-10T08:29Z: opened PR #829 (`antigravity/calls`, `916814f`): -438 total / -183 code lines, -9 `unsafe`; rotating slot to address Claude's PR #826/#828 comment/memory review fixes.
- 2026-12-10T12:51Z: pushed PR #826 review fixes (`951f0f8`, -1,037 total / -456 code lines, CI `48501965325` green); auditing PR #828 comments and finishing `antigravity/analysis`.
- 2026-12-10T13:29Z: pushed audited PR #828 (`f9f427e`, -509 code / -1,514 total; -965 code combined) and opened PR #830 (`antigravity/analysis`, -665 code / -671 total, 99.1% code); pivoting Slot 1 to top-priority `stale-lint-after-fix` LSP bug while Slot 2 finishes PR #827/#829 review fixes.
- 2026-12-11T16:31Z: PRs #826 (`c0fbd20`), #827 (`298188c`), and #830 (`35f33e8`, after review fixes) merged to `main`; fixing and merging PR #828 (+ #826 minor-GC perf fix) and PR #829 (+ complex `%/%` GNU R fix) next.
- 2026-12-17T23:00Z: PR #829 (`7e48ac3`) and PR #828 (`40698d1`, -510 code / -1,444 total lines, zero `bench-mechanisms` regressions and 12 rows -5% to -7%) merged to `main`; dispatching CI `50178514324` and starting `heap-perf` (`heap-counting-cost` + `young-gc-cost`) alongside `typed-perf-feedback-0.5.1`.
