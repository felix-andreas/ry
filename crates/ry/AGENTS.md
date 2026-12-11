# ry

Read this before you change the language server and the CLI. Cross-cutting traps live in `.agents/memory/MEMORY.md`.

## Document sync failures panic

A document-sync or analysis-sync failure in the LSP path is unrecoverable: panic instead of keeping the server alive in a bad state. If syncing an open document into analysis state fails during `did_open`, `did_change`, or `did_save`, do not fall back to stale state or settle for best-effort logging. Call `panic!`.

## Traps

- **Server inputs are `Durability::MEDIUM`, except open documents and `ProjectFiles` (`LOW`), and every setter names its durability.** One `LOW` input that most memos read turns each keystroke into a project-wide verification (`.agents/memory/decisions/ide-server.md`, "Editor responsiveness at 300,000 lines").
- **The worker's cancellation token flips only inside `Worker::armed`** (which `Worker::cancellable` and request reads use). A tracked read outside every armed scope cannot be abandoned, so wrap one that may be long-running, or a queued job waits for it (`.agents/memory/decisions/ide-server.md`, "A cancellation flips the worker's token only inside an armed scope").
- **Salsa clears a handle's cancellation flag whenever a top-level query returns**, so background work that must yield polls `CancelHandle::has_queued_jobs` between units (`Worker::in_parallel`).
- **miette's header column counts bytes, so `read_span` re-counts characters** (`crates/ry/src/cli.rs`); a multi-line range clamps to the first line, and sources are borrowed (`NamedText`).
- **The CLI and the language server must compute `check_cache::key` identically, and whatever a name-keyed cross-file map reads must stay inside `check_cache::surface`** (`crates/ry/src/check_cache.rs`). Otherwise `.ry_cache/check.json` hands back stale findings. The seeded simulation in `cli.rs` catches a read that escapes the surface.
- **A simulator failure is a server bug until shown otherwise, but check the client model first**: a reopened document continues its version, and the first-wave-is-a-subset check holds only when no config or disk change landed since the sync.
- **A pull-diagnostics client never receives `publishDiagnostics` for an R, stub or `NAMESPACE` document.** Editors such as Zed store pushed and pulled diagnostics in separate sets, so a single unsolicited push (such as after `pending_lowering`) leaves stale diagnostics stuck after edits because `did_change` and `did_save` never push to pull clients. Lowered documents warm via `pending_warming`, never `defer_semantic_publish`.
- **`just ci` exports `R_HOME` as GNU R's home, and ry's runtime then emulates that R**, so a session's `install.packages`, `callr` or `system("R ...")` runs GNU R, whose parser rejects ry syntax. A scenario whose session must start ry's own `R` unsets `R_HOME` first (`install-typed-package.scenario`); reproduce CI with `R_HOME=$(R RHOME)`.
- **Scenarios run in parallel, so a scenario writes only under its own directory.** Shared work, such as `missing_package`'s probe of whether a package loads, runs once per distinct input behind a lock and in a directory of its own; one shared probe file let parallel scenarios overwrite each other's script.
