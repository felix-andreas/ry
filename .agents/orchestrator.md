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
- **Never write "fixes", "fixed" or "closes" before a pull request number** in a commit on main: GitHub closes that pull request.
- **Keep "In flight" current** in the turn in which something starts, finishes or changes direction. It lists open work only; finished work is in git log.

## Direction (user)

- The runtime comes first. The goal is 10x GNU R on real untyped code, with 1.5x and 3x as milestones, on one thread. No package is special-cased.
- "Be bold, not chase the peanuts": no percent-level tuning. A redesign lands in its full end shape, with the old path deleted.
- Cut code first, then optimize.
- Releases stay on 0.5.x, and only the user picks a minor bump. 12-23: "Continue working. I tell you when to release", so do not ask.
- You decide what to merge.

## In flight

- **Worker** session_0111kWqCg81MVrNrDZdMzWCs:
  1. #849 (`perf/runtime-data`) deletes promise elision: package suites run in 0.946x of the time, and the code bases stay level with the single call path. The review found no bug. CI run 51532505145 failed on a use after free that main has too (a fused arithmetic program freed while an outer activation reads it), fixed in 78ecce04. CI run 51555609294 is on that commit; merge when it is green.
  2. #850 (`perf/inline-closures`, battery running): fixes only, for bugs main has too (`switch` with dots crashes, `x + y * 2` on long vectors reads the wrong `y` when forcing `x` binds it, a counter underflow in the JIT, `SETLEVELS`). It also records why a second form of a hot body was rejected: about 4% where the bar was 15%. Review it, run CI, merge.
  3. Next, decided 12-24: a native side-by-side of ry and GNU R on dsbench and finbench by unit (builtin, package code, calls, collector, system calls) and by phase, with the highest ratio each code base allows. The goal is 3x in a release build; the last one measured 2.32x (finbench), 1.90x (dsbench) and 2.13x (biobench). A redesign is built only for a family that a native experiment shows to be worth 10% of a code base. If none is, the speed work pauses and this worker takes the 0.5.1 reports.
- **Second worker, from 12-28 10:00 UTC**, when the weekly usage limit resets (it shows a warning until then). The Antigravity agent has stopped, and the user said 12-23: "you can pick up their work". Brief, in this order: the 0.5.1 reports, the backtick formal, the collector design and the cut of the development docs (all in `backlog.md`). It stays out of the execution core in `crates/interp` and `crates/jit`. The rework's code block needs the collector to mark a code object, so the two agree on that boundary first. The orphan branch `board` is the old message board, kept for its task files.
- **Main** is green as of 4591a9c8: CI run 51487632165 passed on the same change, with all three stress seeds.
- **The user owes** `git pull && just accept` (activates the split ci.yml and release.yml; the test job of release dry run 51354531194 hit the 90-minute limit without it, while the Linux archive built fine), then the VS Code extension of 0.5.1, which is unpublished.

User-only items, never asked again: a history rewrite that drops an old customer-project name, the Marketplace trusted-publishing policy, the Zed listing, a real Windows run, and deleting the remote branches `feat/runtime-stats`, `runtime-packages-round4` and `fix/forced-promise-fields`.
