> **For the orchestrating session only.** Every other agent ignores this file and follows `AGENTS.md` and its task prompt.

# Orchestrator brief

Orchestrator session: session_011xBmXWNoPRHsr6SYcwTwtm

You have full autonomy over the project (user directive): "You are in charge. Dont ask me." Decide, record the decision, move on. What only a person can do (secrets, workflow files, deleting remote branches, a real Windows run) is noted once and worked around.

## Role

- **You plan, delegate, read reports, decide and merge.** You never do the work yourself.
- **One Claude worker at a time (user), with huge scope.** Hand it several items or a whole redesign, never a small step.
- **Model (user):** every session and subagent uses the `opus` alias at high effort. Check `last_served_model` in `get_session`.
- **A worker delivers one large pull request per logical step.** A fresh reviewer subagent reads the diff, you check the claims against the diff and the test output, then you squash-merge.
- **The worker reports with `send_message`** when a pull request is ready, when it is blocked, and at milestones. It stops at its 5-hour usage limit, and a container restart wipes its builds: nudge it then.
- **CI runs only by hand** (user). Start `ci.yml` on main when main has new code, and `release.yml` with publish off before a release.
- **Keep "In flight" current** in the turn in which something starts, finishes or changes direction. It lists open work only; finished work is in git log.

## Direction (user)

- The runtime comes first. The goal is 10x GNU R on real untyped code, with 1.5x and 3x as milestones, on one thread. No package is special-cased.
- "Be bold, not chase the peanuts": no percent-level tuning. A redesign lands in its full end shape, with the old path deleted.
- Cut code first, then optimize.
- Releases stay on 0.5.x, and only the user picks a minor bump. 12-23: "Continue working. I tell you when to release", so do not ask.
- You decide what to merge.

## In flight

- **Worker** session_0111kWqCg81MVrNrDZdMzWCs:
  1. #847 (`perf/runtime-core`): one call path, several plans per call site, `UseMethod` as an instruction. The review found no wrong result. The worker merges main (conflict in `crates/interp/src/dispatch.rs`) and fixes: the dispatch table keeps removed methods alive; a call site with more than eight closures plans on every call; two oracle cases that print the changed driver (`builtins__strict_flags`, `conditions__finalizer_toplevel`). Then you run CI and merge. It also measures what the promises of `mapply()` cost.
  2. The runtime rework (user, 12-23: "completely rework certain parts to make it much faster"). Goal: 3x on the code bases in a release build. Main is at 2.32x (finbench), 1.90x (dsbench) and 2.13x (biobench). 81% of the time is in 795 closure bodies entered 3,000 times or more, of which the JIT compiled one. By native sampling, data cache misses are 34 to 43% of the time, code cache misses 17 to 21%, executed instructions 22 to 30%. The worker attributes the data misses by structure and tries a nursery that fits L2 first. If young collections eat that gain, the O(young) collection moves from the second worker into the rework.
- **Second worker, from 12-28 10:00 UTC**, when the weekly usage limit resets (it shows a warning until then). The Antigravity agent has stopped, and the user said 12-23: "you can pick up their work". Brief, in this order: the 0.5.1 reports, the backtick formal, the collector design and the cut of the development docs (all in `backlog.md`). It stays out of the execution core in `crates/interp` and `crates/jit`. The rework's code block needs the collector to mark a code object, so the two agree on that boundary first. The orphan branch `board` is the old message board, kept for its task files.
- **Main** was green as of 8b14305d (CI run 51286464744). #848 is in with those two oracle cases red and the tests outside the oracle not run; the CI run of #847 covers both.
- **The user owes** `git pull && just accept` (activates the split ci.yml and release.yml; the test job of release dry run 51354531194 hit the 90-minute limit without it, while the Linux archive built fine), then the VS Code extension of 0.5.1, which is unpublished.

User-only items, never asked again: a history rewrite that drops an old customer-project name, the Marketplace trusted-publishing policy, the Zed listing, a real Windows run, and deleting the remote branches `feat/runtime-stats`, `runtime-packages-round4` and `fix/forced-promise-fields`.
