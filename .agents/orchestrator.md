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

- **Release 0.5.2 (user, 12-31: prepare it).** d6660906 carries the version and the news. Its trial run failed on the bounded fuzz pass and on one oracle case that printed today's date; 1218d575 to 549e9d00 correct both and everything longer fuzzing found. Trial run 52996390593 of `release.yml` (all platforms, publish off) is green on 549e9d00, and the review of that range found nothing that blocks. The user has been asked for the OK to publish and has not answered. After the OK, correct the month in the news entry if needed, start `release.yml` on main with publish on, and follow the checklist in `releasing.md` from step 7.
- **All other work has stopped (user, 12-24).** The scheduled check-in is switched off. Start nothing else, the second worker included, until the user says to continue.
- **Worker** session_0111kWqCg81MVrNrDZdMzWCs is idle, not stale: never archive it. When the user continues, it finishes `fix/table-types` (64bba25f): seven 0.5.1 reports, no oracle run or battery, no pull request. The speed work on the code bases pauses at 2.32x (finbench), 1.90x (dsbench) and 2.13x (biobench): the side-by-side in `decisions/runtime.md` shows that only closures and interpretation are worth 10%, and no native experiment there gave more than 5%. A redesign starts again only on a native experiment that shows 10%.
- **Second worker, only when the user continues**, and after the weekly usage limit resets on 12-28 10:00 UTC. The Antigravity agent has stopped, and the user said 12-23: "you can pick up their work". Brief, in this order: what is left of the 0.5.1 reports, the backtick formal, the collector design and the cut of the development docs (all in `backlog.md`). It stays out of the execution core in `crates/interp` and `crates/jit`. The rework's code block needs the collector to mark a code object, so the two agree on that boundary first. The orphan branch `board` is the old message board, kept for its task files.
- **Main** is green as of a437d1b0: CI run 52572848607 passed on the same code, with all three stress seeds.
- **The user owes** a try of the Windows archive of 0.5.2 once it is out. The unpublished VS Code extension of 0.5.1 is replaced by that of 0.5.2.

User-only items, never asked again: a history rewrite that drops an old customer-project name, the Marketplace trusted-publishing policy, the Zed listing, a real Windows run, and deleting the remote branches `feat/runtime-stats`, `runtime-packages-round4` and `fix/forced-promise-fields`.
