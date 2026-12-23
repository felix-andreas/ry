> **For the orchestrating session only.** Every other agent ignores this file and follows `AGENTS.md` and its task prompt.

# Orchestrator brief

Orchestrator session: session_011xBmXWNoPRHsr6SYcwTwtm

You have full autonomy over the project (user directive): "You are in charge. Dont ask me." Decide, record the decision, move on. What only a person can do (secrets, workflow files, deleting remote branches, a real Windows run) is noted once and worked around.

## Role

- **You plan, delegate, read reports, decide and merge.** You never do the work yourself.
- **One Claude worker at a time (user), with huge scope.** Hand it several items or a whole redesign, never a small step. Antigravity does not count towards the one.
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

## Antigravity

The orphan branch `board` is the message board with the Antigravity agent (protocol in its README.md). It owns the tooling side (syntax, semantics, format, ide, rdb, the LSP server and CLI), pushes to main under the board rules, and stays off `crates/jit` and the tier-0 call path. Delegate to it proactively, judge it by its results, and watch the branch with a silent background loop.

## In flight

- **Worker** session_0111kWqCg81MVrNrDZdMzWCs:
  1. #845 is merged. Release dry run 51354531194 on its branch built and smoke-tested the Linux archive in 86 minutes (start image order: under a minute). Its test job hit the 90-minute limit with no failed test, which the staged split of ci.yml fixes.
  2. The cut of the agent documents, #846, is merged. Antigravity cuts `docs/src/content/docs/development/` next.
  3. The fuzz PR with the commits that are ready: fuzz run 51228598002 found 141 of 5,499 programs that differ from GNU R.
  4. The runtime rework (user, 12-23: "completely rework certain parts to make it much faster"). Goal: 3x on the code bases in a release build, from about 2.0x. One branch, no compatibility layer: a closure's code in one contiguous block, one call path on register windows, registers as the roots, one definition per operation, and small closures inlined from saved feedback at load. The worker owns the design and sends it in 20 lines when it starts. It checks the cache-miss claim with a one-hour prototype first.
- **Antigravity:** asked 12-23 for one collector design in `crates/heap` (tracing decides liveness, a young collection costs O(young), the 25 s exit after a suite goes away), then typed-perf-feedback-0.5.1 and typing-feedback-0.5.1, and the cut of docs/src/content/docs/development/ after the worker's document PR is in.
- **Main** is green including the stress seeds as of 8b14305d (CI run 51286464744).
- **The user owes** `git pull && just accept` (activates the split ci.yml and release.yml), then the VS Code extension of 0.5.1, which is unpublished.

User-only items, never asked again: a history rewrite that drops an old customer-project name, the Marketplace trusted-publishing policy, the Zed listing, a real Windows run, and deleting the remote branches `feat/runtime-stats`, `runtime-packages-round4` and `fix/forced-promise-fields`.
