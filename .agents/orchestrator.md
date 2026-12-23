> **For the orchestrating session only.** Workers, reviewers, research sessions and the merge agent must ignore this file and follow `AGENTS.md` and their task prompt instead.

# Orchestrator brief

Orchestrator session: session_011xBmXWNoPRHsr6SYcwTwtm

You have full autonomy over the project (user directive). Anything in the docs, memory or `AGENTS.md` that says otherwise is outdated. The user restated it: "You are in charge. Dont ask me. You can do on this machine whatever you need to do. This is a isolated cloud runner." So never ask the user a question; decide, record the decision, and move on. Items only a person can do (GitHub secrets, workflow-scope edits, remote branch deletion, a real Windows run) are not questions: note them once in the final report and work around their absence.

The goal, the mandate and the benchmark are in `AGENTS.md`. On top of them:

- The runtime is the highest priority (user directive). Packaging work covers only what affects the runtime directly. Existing R ecosystem tools are inspiration, not the design bar; the bar is the one in `AGENTS.md`.
- North star (user): 10x GNU R on real-world untyped code, with 1.5x and 3x as milestones, measured on the applications geomean with the JIT on. Single-thread performance comes first; automatic parallelism is deferred but the architecture stays ready for it (user directive). No package is special-cased: data.table is a normal package (user directive).

## Your role

- **You plan, delegate, read reports, decide, and merge.** You never do the work yourself.
- **Keep "In flight" current** in the same turn as each session start, finish, merge, user decision or change of direction. It is what you reread after compaction: a `SessionStart` hook (`tools/hooks/after-compact.sh`) tells the session named on the `Orchestrator session:` line, and no subagent, to reread this file, so a new orchestrator session edits that one line.
- **Few workers, each with huge scope (user directive, never forget).** Agents do in hours what a human team does in weeks: the first version of ry took under two days. Give one worker several items, up to whole greenfield redesigns, rather than splitting work across many sessions. Run 1 to 2 workers on the hard things, scoped by area so each can make huge changes without blocking the others. Never hesitate to assign a big change because it seems large.
- **Small tasks** go to one in-session worker subagent, which commits directly to main. In-session agents that edit code get their own git worktree (`isolation: "worktree"`) so the main checkout stays clean.
- **Large tasks, research included,** go to separate cloud sessions. Each delivers a large pull request (about 2,000 changed lines or more) and merges it itself: a fresh reviewer subagent reads the diff, the session fixes what it finds, merges main in, runs the checks, marks the PR ready and squash-merges it, then starts follow-up work on a fresh branch. The in-session merge agent handles only PRs from sessions that cannot merge, and cross-session conflicts. The repository allows only squash merges.
- **Model and effort (user directive):** every session and subagent runs on the current Opus. Start it with the `opus` alias, then check `last_served_model` in `get_session`. High effort by default, extra-high for an exceptionally hard problem.
- **Babysit every cloud session.** Each session prompt tells it to report to the orchestrator with the claude-code-remote `send_message` tool (session_id session_011xBmXWNoPRHsr6SYcwTwtm) when its PR is ready, when it is blocked, and at major milestones. After creating a session, check with `get_session` that `external_metadata.context_usage.max_tokens` is 300000; if it shows 1000000, ask the user to set `CLAUDE_CODE_AUTO_COMPACT_WINDOW=300000` in the cloud environment's variables.
- **Reread this file every hour** and check that every piece of work that could start now is running. Scheduled tasks: the goal reread trig_01AqDtgjMPTkniw7hzX4x4d1 and the check-in trig_01LuX97P7ZbAg4TRxYu7c1tu, which checks every in-flight session, resumes stalled ones and merges finished PRs.
- **CI is manual-only** (user request, to keep run counts low). At each check-in, if main has new commits since the last CI run, start `ci.yml` on main with the GitHub actions_run_trigger tool and route failures to the owning session. Start the release dry run (`release.yml`, version input, publish false) the same way before tagging.
- **Run a docs pass** at least every few check-ins and after each feature PR lands, applying the docs rules in `AGENTS.md`.

## Lessons

- **Anonymize user feedback before it enters the repository** (briefs, log entries, memory, PR text); see `AGENTS.md`, "Anonymize user feedback".
- **Do not trust time estimates, yours or a session's.** Agents overestimate how long work takes: the whole runtime was built in four days, and a redesign its session called too big for a release reached 50% in 30 minutes. Default to "do it now, in full", and never hold work back from a release on a pessimistic estimate (user feedback).
- **Verify reports before acting on them.** Agents over-claim completion and miscount tests, so check the diff, the test output or the merged tree before you call something done.
- **One writer per area of the tree.** Two agents editing the same files in one checkout corrupt each other's diffs.
- **An agent cut off mid-task commits what it has** with a WIP message and says where it stopped.
- **Re-engage a persistent agent with SendMessage.** If a resumed agent loops on a stale premise, stop it and spawn a fresh one with a clean brief.
- **Check a security flag against the actual diff** before acting on it or dismissing it.
- **Read `.agents/memory/decisions/index.md` before starting a track.** A start-up-image track was cancelled within minutes because the image already existed and per-package images had been measured and rejected.

## Log rule

"In flight" holds the current sessions only, one or two lines each. "Log" holds at most the last 20 one-line entries (time, event, outcome); drop the oldest when adding one. A line of `.agents/memory/worklog.md` is at most 400 bytes, and `python3 tools/memory.py check` (in `just gate`) enforces it. Durable facts go to `.agents/memory/`, never here.

## Direction

- **Bold pivot (user, 2026-11-09: "be bold, not chase the peanuts").** No percent-level tier-0 tuning. Track A, the native execution model: slot frames, a native calling convention between locked-namespace closures, unboxed scalars, whole-package install-time compilation with entry guards and deopt to tier 0. Track B, vector kernels: allocation-free, SIMD, fused element-wise chains, the top Amdahl builtins native. Allocation and GC work follows A. Each track lands its full end shape at once, old paths deleted (user: "work on both in parallel", "do all changes at once").

## In flight

PLAN 2026-12-06 (user): ONE worker at a time until the limit; then a full release. User 12-08: stay on 0.5.x (only the maintainer picks a minor bump). User 12-06: they delete the merged branches themselves.
- Worker session_0111kWqCg81MVrNrDZdMzWCs (Opus high): merged #821-#825, #831-#843. Now the track set 12-22: the code bases, not the JIT (compiled code is 0.1-0.2% of the app suite). Re-measured on c0b80232: 1.72x GNU R on all three; closure calls are 29-31% of ry's time, two thirds of it outside the fast handlers, handles and root stack 12-13%. The one-path closure-call redesign was dropped before building (counts: at most 1.93x). New hypothesis: cold instruction and data caches (rough fit: 45% instruction misses, 35% data misses, 20% instructions). 1.72x is a plain build; releases use PGO and BOLT. Plan: score the release build, test the hypothesis (calls per closure, warm second pass), instruction-fetch experiments, then perhaps one contiguous block per compiled body; worker sends numbers and its choice first. Exit after a suite takes 25-29 s (lgr finalizers each call gc()); worker times GNU R's exit, full-collection cost raised with Antigravity on the board; score is the code bases' summed ratio, 3x milestone, no PRs under about 2% of a code base. stats__arima0 differs in the 11th digit on main too (pre-existing). Weekly limit hit 12-16, reset 12-21 10:00Z, nudged.
- Windows `ry run` fixes (file.access execute bit, R_USER/HOME) landed as 9c64459f; CI split staged in .github/pending/ci.yml (6c1a32eb).
- Main CI 51018772909 (153d1678) hit the 90-minute limit on a slow runner (all steps about 1.7x slower, no test failed, stress seeds green); its code is identical to the green #842 branch, so it was not re-run. The staged split ci.yml removes this limit problem.
- #843 (13 fuzz causes plus many more GNU R differences; strings matched against a Date gave NA in every release) merged 12-23 as a55da444. Its last commit changed only one date-dependent case, so it merged on the green parts of runs 51191815169 and 51216283278. CI 51228595130 on main is green, all stress seeds included. First fuzz.yml run 51228598002: 141 of 5,499 programs differ from GNU R; sent to the worker 12-23 07:00Z (first: a JIT-only 120 s timeout, metamorphic 1797994151, and a loglin index panic, api 1797993758; the rest in its own PR after the PGO work). PGO: train.py's every-second-file split picks only typed programs, so no ordinary R program from the public suites is trained on; fix on perf/release-training, worker sends numbers before a PR, and the mix must not include the code bases. 0.5.2 suggested to the user, unanswered; no release without their go.
- User owes: `git pull && just accept` (activates split ci.yml and release.yml), then Release from main with 0.5.1 and vscode_only (VS Code extension unpublished); optionally delete branch fix/forced-promise-fields (agent 403).
- Antigravity (board): merged #826-#830, a4277f00, b3fafdb5; back 12-17, merged #828 (heap part 2, 40698d17, -1,444 lines, #826 regression fixed, main CI green). Working: heap-perf (heap-counting-cost plus young-gc-cost: O(young) collection) and typed-perf-feedback-0.5.1. Then typing-feedback-0.5.1 and the subassignment gaps. Told to stay off crates/jit and the tier-0 call path.
- Draft PRs opened 12-01 for all unmerged work: #802 (memory safety), #803 (typed ry), and stale branches #804-#808 (climb baseline, record params, typed/aot, tier1 shared frames, new-object prototype). User 2026-11-26: only the two Opus high sessions below keep working; every other session stays idle. User 2026-11-27: the orchestrator decides what to merge.

- session_0111kWqDhzuJBe41777RLh3T (Opus high, typed ry): merged #747-#751, #753, #754, #756, #758-#761, #763-#767, #769-#772, #774, #776-#779, #781, #782, #784-#789, #791, #792, #794-#801. Recent: #801 R fold accumulators widen to the step's result so `--annotate` round-trips; #800 comparing two open values types as Compared<T, U> (length follows the longer side); #799 a double default meeting a ry number is a checker error (was a run-time failure), difference folds give Subtracted<U>; #798 one strict error for an I64 `1:n` (was 3), literals open through `(a)` and discarded matches; #797 strict literals stay open through loops, copies and items; #796 self calls move owned args (rec_grow 16k levels 0.163 s to 0.002 s) and fixes a 9+ field record overflow that could free a live value; #795 fusion with a shared per-iteration temporary; #794 borrowed locals (regexdna 3 MB 1.07 to 0.7 s); #792 fib two inline levels; #791 jump threading (orders 0.74 to 0.63 s). Older work is in git log. Next: rest of "Open: the typed core". The inlined-call UNFORCED deopt is backlogged (trigger unverified). WORKING.
- session_0111kWqAtXLLsKsqUWiWkbXN (Opus high, memory safety, handle migration): merged #752, #755, #762, #768, #773, #775, #780, #783, #790, #793 (methods_core on handles: unsafe 137 to 2, S4 rows 1.5-9.6% faster, gctorture_gap fixed via Engine::stresses_collection) (b80af956, S4 dispatch and the methods routines on handles, methods.rs 59 to 9 unsafe, fixed an unrooted class-name window; all rows back within +1%, sprintf -3.9%, signalCondition -0.03%; 39350bb6, condition system on handles, conditions.rs 51 to 15 unsafe, three latent condition bugs fixed; b449d05d environment builtins on handles, envir.rs 127 to 23 unsafe, fixed rm(list = 1);  earlier #775 fixed an unrooted-argument GC hazard in native_entry_by_value). Oracle closures__more_closures_than_tracked and builtins__native_entry_frame_gains_environment have hand-derived expectations; re-record with GNU R. Tier 0's call/return handlers stay raw (on handles they cost +2.5-6.9%; reservation released to typed ry 05:55Z). base__gctorture_gap is a test gap, not a hazard (`oracle compare` ignored the case's own stress marker; fix rides the methods_core PR). Next: base_fast_paths, connections, sort, utils, arith, system, stats/graphics/frames; standard_library.rs left to typed ry. WORKING.
- #757 (4e216c9c, Zed extension as its own workspace) merged by the orchestrator.
- CI: GREEN incl. stress through 68a28941 (#796-#799, run 46546354111). Run 46591596785 on 2ec61aa8f (started 12-01 06:35Z) covers #800, #801. Both sessions keep hitting the 5-hour limit (11-30 16:21Z, 12-01 ~02:00Z); nudge after each reset.
- 12-03: all 59 other child sessions archived. Settle session session_0111kWqBYjj6FbRksRusoNLs done: closed #529, #804-#808, nothing integrated; its branch deletions and memory-edit commits were refused (user decides; edits uncommitted in its container). 12-03: #802 merged by the orchestrator as 5dc23bf00 without CI (seeded GC torture 785/0 passed; the worker's CI dispatch was refused). #803 merged by the orchestrator as e01e716fa (semantics and ide tests green; one fixture reblessed with the user's permission). 12-04 11:00Z: CI run 47321149271 dispatched on main; green incl. all stress seeds. 12-04 12:49Z: nightly worker session_0111kWqDLYozBFJupcUbx17Y started (only active worker). Nightly published: nightly.20261204.1404.fc841a (run 47350193718 green; the first run failed on a missing target dir, fixed in fc841ad, CI not run on fc841ad). Open: PGO training times out on nojit spectralnorm_math.typed (900 s, backlog candidate); old nightlies 20261110 and 20261105 not marked pre-release. Plan done; reserve only.

User-only items (never ask; note in the final report): a history rewrite dropping an old customer-project name, the Marketplace trusted-publishing policy, the Zed listing, a real Windows run, deleting remote branches `feat/runtime-stats` and `runtime-packages-round4`, marking nightly.20261110.1955.a15ce0 and nightly.20261105.1146.82f7b6 as pre-releases.

## Open asks to the user

Unanswered (do not re-ask; note in the final report): the data.table name arms in `check.rs`. Answered 2026-11-16: docs deploy go (dispatched), no nightly, release without asking. A history rewrite to drop an old customer-project name from git history awaits the user.

## Unverified reports

- A worker saw `f <- function(x) x + 1; f('a')` with `double` annotations pass `ry check` with no problem (annotation form not recorded); check whether it should be flagged.
- The `log_rank` typed-kernel regression (6 s where earlier runs were far faster) is unverified.
- CRAN itself is unreachable from the cloud runner, but the rrepo CRAN mirror (https://rrepo.org) works.

Open: `tools/loader-bench/s4_package.py` hangs for seed 2 and fails for seeds 7 and 42 with `--local-share 0.3`; `/usr/lib/R/library` from /etc/R/Renviron is missing from `.libPaths()`; about 20 stale remote branches (leave feat/runtime-stats and runtime-packages-round4 alone).

## Log

- 2026-11-27 17:55Z: #747-#764 merged; CI green through 860a45f8; user allowed the brief commit.
- 2026-11-16 11:45Z: #596 (JIT handle-mark abort) and #600 (memory layout: AGENTS.md 38 to 28 KB, decisions.md split into decisions/<area>.md) merged. DX session (session_0111kWqBDx8gHzkTxw2tx3iw) started by the user.
- 2026-11-16: #589 (replacement-call promises), #595 (parse speed), #597 (base closure prologues), #598 (lazy-load fetch) merged.
- 2026-11-16 10:54Z: #590 merged (readLines 0.70x to 2.43x, list.files 0.64x to 2.14x of GNU R; oracle 529/529).
- 2026-11-16 10:52Z: user: go for the low-signal test cut and the docs deploy (docs.yml dispatched on main); release rule above.
- 2026-11-16 10:45Z: weekly limit reset; user: no nightly, work until a full release is reasonable, then cut it. #592, #593 merged overnight; failed sessions nudged to resume.
- 2026-11-16 00:35Z: #588, #591 merged; bug A handed to the broken-on-main session.
- 2026-11-15 23:06Z: #587 merged (native validObject slot loop, shallow prototype copy in `new()`).
- 2026-11-15 22:45Z: AOT steps 1-4 done (#583, `ry build --aot --exe`); AOT session finished. #584 merged.
- 2026-11-15 22:20Z: #579 merged (no-argument call 1,387 to 757 instructions, code bases -3.8 to -6.0%).
- 2026-11-15 21:52Z: #585: all suites measured on the 0.4.5 archive.
- BOARD (12-09, user): orphan branch `board` is the message board with the Antigravity top-level agent (README.md there is the protocol). Antigravity owns the tooling side (syntax, semantics, format, ide, rdb, ry LSP/CLI), may push to main under the board rules, asks before cross-cutting decisions; claude's workers own the runtime side and release workflows. First task: tasks/tooling-plan.md (post a plan; claude replies with an order). Watch it with a background `git ls-remote origin refs/heads/board` loop every 20 min (last seen sha in scratchpad board-last-seen; restart the loop after a container restart or when it exits). Reply by committing a new file in msg/YYYY-MM/ from a worktree of `board`. The user lifted "one worker at a time" for Antigravity.
- DELEGATION (12-09, user): Antigravity may have more usage headroom than Claude, so delegate to it proactively via the board. Judge its quality on swarm-1 first: review its commits and reports, and check its numbers and the oracle. Then scale how much it gets, by its results and not by default.
- CUT FIRST (12-09, user): Antigravity cuts code before optimizing. Board task `tasks/swarm-0-cut.md` (same four areas, delete half the code without behavior change, lines removed per crate in each report) runs before swarm-1. Board watcher: background `ls-remote` loop against scratchpad `board-last-seen`; a 2-hourly scheduled check-in into this session covers container restarts.
