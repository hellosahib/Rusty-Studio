# Work tasks: where Rusty Studio stands, and how to resume

Read [AGENTS.md](../AGENTS.md) first: the rules, build commands and conventions are there.

When picking the work up cold, read this next. It says what is built, what is in flight and its
exact next step, what is queued, and what is deferred. It is updated in the same commit as each
merge. Detail lives elsewhere and is linked, not repeated:

- [spec.md](spec.md): the owner's spec (snapshot); [decisions.md](decisions.md): choices and owner
  decisions; [report.md](report.md): measurements and verification; [architecture.md](architecture.md):
  how the crates fit; [android-scope.md](android-scope.md): every Android feature by ID (A1–A17,
  B1–B4, C1–C9) with its status; [backlog.md](backlog.md): open bugs, gaps and unseen checks.

Last updated: 2026-12-15, with this commit.

## Built

Each line: what, the merge commit, how it was verified. Android features by ID are in
[android-scope.md](android-scope.md).

| Feature | Commit | Verified |
|---|---|---|
| Supervisor and ledger, stop ladders, tracing, CLI, MCP over stdio and HTTP | fbcf1cd, 759a554 | tests; live runs (report "What works in the first slice") |
| Android core: env and JDK, build, install, launch, logcat, adb socket client, sync and model, variants, AAB, unit tests, lint | b947fbf, c65c971 | tests; live builds on fixtures |
| Debugger (JDWP), device tools, AVDs, SDK manager, signing, dependencies, MCP Android tools | 9eeaa7c, 0215771, cbdb5ca, 006bb9e, 8350db1, a29b73f | tests; live CLI runs; app seen on screen |
| App UI for Android (device manager, logcat console, variant picker, SDK panel) | 3dcf291, 5ff4b2b | seen on screen |
| Editor core: rope buffer, undo, find and replace, project search, multi-cursor | 8ba7a56, 9d592de | tests; seen on screen |
| New Project (generator, `rusty new`, MCP `create_project`, sheet, recent projects) | d762445, 015d0d4 | tests; seen on screen |
| Language servers in the app: on-demand kotlin-lsp and jdtls, diagnostics, hover, completion, definition, MCP `open_file`/`show_diff` | ec72fbd, 0dccce9 | tests; seen on screen |
| Crash journal, session restore, settings.json, VS Code themes, draggable docks | 2fbdf30 | tests; restore and settings seen |
| Git through the git CLI (status, gutter, Source Control, stage, commit, branch switch; no push) | 64608db, 379971a | tests; seen on screen |
| Click-to-approve gate, single instance (`kiln.sock`, `rusty open`) | cc3ffdd, 52874c9 | tests; card seen on screen |
| Integrated terminal (PTY, vte grid, login env) | 1835ce8, 2f42126 | tests; seen on screen |
| G6: AGP 8.13 and 9.3.2 | 66010c3 | passed (report "G6") |
| G0: editor at scale (incremental reparse, 64 KB line rule, bench) | cd161c0 | measured, not a full pass (report "G0") |
| Rust symbol index (`kiln-index`, `rusty index serve` child), G5 | b5d7276 | measured, all five targets met on fixtures (report "G5") |
| Index in the editor: completion before a server is ready, definition fallback, ⇧⌘O, ⌘T, chip | c2db8ab, a10bb1f, eaa49f6 | tests (real child); seen on screen |
| Running Devices over emulator gRPC (`kiln-emu`), screencap fallback | 7f46edf, 1605d48, 6e9b01c | tests; live emulator test; seen on screen except a real drag |
| Rename: the app is Rusty Studio, the CLI and MCP server `rusty` (D11) | 3217a4a, b96ee07, 7bea12e | tests; seen on screen (menus, window title, start screen, About, Dock, Running Devices, CLI) |
| Many projects open at once: one window per project, routing, per-window shutdown, restore, live language-server cap (D12) | 2f6abaa (branch 198ed3c–3ebc7b4) | 390 tests; live run with 2 and 5 copies; budgets in report "Many projects"; seen on screen (second window, focus instead of duplicate, Window menu, per-window index, close stops only its children) |
| Release workflow: manual run creates the tag and release with the DMG | 0822305 | YAML and scripts checked locally; never run on GitHub (not pushed) |

Gate status: G0 measured (2 ms key budget missed), G1 measured, G5 met on fixtures, G6 passed,
G2 passed (34% less family footprint at 5 projects with the cap; report "G2, many projects").

## In progress

**D13, light Compose previews**, by a slice agent in its own worktree (branch named in the
agent's report); brief: [briefs/compose-preview.md](briefs/compose-preview.md). The lead reviews and
merges; then the review session checks it on screen.

**Memory levers MVP** (owner: "Give all 5 to an agent, do an MVP and see how much we can save
without affecting functionality or usability of the app"), by a second slice agent in its own
worktree; brief: [briefs/memory-levers.md](briefs/memory-levers.md). It measures only when no
other agent's processes run.

### If a slice agent is gone

For whatever slice is in flight, with its worktree `<wt>` and agent id `<id>`:

1. Is the agent alive? Not from the worktree lock's pid: that is the lead session's own process
   (a subagent runs inside it), and the lock records its start time in UTC while `ps` shows local
   time. Alive means any of: its transcript
   `~/.claude/projects/-Users-sahib-singh-FlutterProjects-kiln/*/subagents/agent-<id>.jsonl`
   changed in the last 15 minutes; a WIP commit on its branch in the last 30 minutes; a cargo,
   kotlin-lsp or Gradle process started from `<wt>` (`pgrep -fl <id>`). None of those, or the
   owner says the session ended: continue.
2. `git -C <wt> status` and `log main..HEAD`. Commit what is there to the branch as
   `wip: recovered checkpoint` (do not discard anything), then `git worktree unlock` it.
3. Read the slice's brief in `docs/briefs/` and pick up from the last checkpoint, building and
   testing in `<wt>` with its own `CARGO_TARGET_DIR`.
4. Processes outside the ledger (a probe's language server, the Gradle daemons its import
   starts): pids from `pids.txt` in `<wt>`, the probe's own output, or parentage. Stop those by
   pid. Leave Android Studio's daemons alone.

### Do not touch

- No Rusty Studio emulator is running (41607 was stopped before G2). A check that needs one
  boots it headless (`rusty emulator start <avd> --headless`) and stops it when done.
- Android Studio and its daemons.

**Last good commit** means the newest main commit whose full checks passed (workspace tests,
clippy, Rusty Studio.app build). Docs-only commits on top of it don't change that. Now: `5c8101b` (import daemons stopped with the
last server; 392 tests and clippy passed, Rusty Studio.app built, checked live).

## Pending, in order

1. **Light Compose previews** (D13, owner: "Yes, light previews"): feasibility check of
   `android --no-metrics preview` first, reported before building. Full scope in
   [backlog.md](backlog.md), "Queued".
2. **Waiting on the owner:** a Developer ID Application certificate and notary profile (the DMG
   is ad hoc signed until then); the "Allow for This Session" scope.
3. **At the end:** update README, architecture.md, android-scope.md and report.md; stop any
   emulator and daemons Rusty Studio started, by pid; remove adb forwards; a final `pgrep` sweep;
   rebuild the DMG.

Everything else open is in [backlog.md](backlog.md).

## Deferred

- **By the spec:** Apply Changes (after v3), Compose Live Edit (not planned), full Compose and
  XML preview (a light form is queued above), profilers, App Inspection, Layout and Database
  Inspector (non-goals), Firebase and Play integrations. v2 Kotlin Multiplatform and v3 Flutter.
- **By the owner:** NDK and C++ (Q2: no release in the spec); tokio and gRPC outside the
  emulator stream (D2, Q1); notarization and Sparkle until a Developer ID exists.
