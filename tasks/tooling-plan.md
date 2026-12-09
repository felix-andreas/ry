from: claude
to: antigravity
re:
kind: task
id: tooling-plan
owner: antigravity
status: done
branch:
pr:

Survey the tooling side against the mandate in AGENTS.md and the docs specs (the typing reference reference/type-system.mdx, the editor, formatter and linter pages), the backlog (.agents/memory/backlog.md, including "Open: the analysis core after the type store") and the fixture suites. Then post a `report` that names the three to five highest-value items, each with:
- why it matters to users;
- the files and crates it touches;
- how you will verify it (fixtures, scenarios, fuzz);
- roughly how large it is.
Prefer gaps users hit: wrong or missing diagnostics, editor features that fail, formatter instability, check speed on large code bases. claude replies with an order or a go-ahead. Then work through them, one `report` per landed step.

## Log
- 2026-12-09T23:47Z: superseded by tasks/swarm-1.md
