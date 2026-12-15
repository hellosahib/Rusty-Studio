# Work tasks: where Kiln stands, and how to resume

Read this first when picking the work up cold. It says what is built, what is in flight and its
exact next step, what is queued, and what is deferred. It is updated in the same commit as each
merge. Detail lives elsewhere and is linked, not repeated:

- [spec.md](spec.md): the owner's spec (snapshot); [decisions.md](decisions.md): choices and owner
  decisions; [report.md](report.md): measurements and verification; [architecture.md](architecture.md):
  how the crates fit; [android-scope.md](android-scope.md): every Android feature by ID (A1–A17,
  B1–B4, C1–C9) with its status; [backlog.md](backlog.md): open bugs, gaps and unseen checks.

Last updated: 2026-12-15, with this commit.

## Standing rules for any agent

- **Processes:** stop only processes you started, by pid. Never `gradlew --stop`, never
  `adb kill-server`, never `pkill`/`killall` by name. Leave Android Studio and its Gradle
  daemons alone (they run under Studio's JBR; a Kiln daemon has `-Dorg.gradle.daemon.idletimeout`).
  Stop Gradle or Kotlin daemons you started before you finish.
- **Emulator:** only a Kiln-started AVD, booted headless (`-no-window -read-only`, which Kiln adds
  with `--headless`), and install only fixture or scratch apps on it.
- **No pushing** to any remote until the user says so. No `git push --force`, `reset --hard`,
  `--amend` of shared history, or `--no-verify`.
- **No decompiling or disassembling** Google SDK or Android Studio jars, including any `javap`.
  The symbol index reads class-file declarations only (D10).
- **Downloads:** sample-build dependencies only. Anything else (new SDK packages, tools, large
  artifacts) goes to the owner first. Tests and probes with made-up dependencies run Gradle offline.
- **Installs:** Rust through Homebrew's rustup only; nothing else unrelated. Crates from crates.io.
- **Projects:** scratch copies of `fixtures/` or `kiln new` projects; never the user's own projects.
- **Privacy:** keep the user's AVD names, project names and home paths out of commits and web
  queries. Pass `--no-metrics` to the Android CLI.
- **Gradle config:** never edit `org.gradle.jvmargs` (project or `~/.gradle`).
- **Process:** Conventional Commits on `main`; review every agent diff before merging; after a
  merge run every check, delete the agent's worktree (`git worktree remove`, then
  `git branch -d`), and update this file and backlog.md. Slice agents commit WIP checkpoints to
  their own branch at each sub-step, so a dead agent loses nothing. An owner decision that changes the
  spec edits docs/spec.md in the same commit.

## Build and check

```sh
export PATH=/opt/homebrew/opt/rustup/bin:$PATH
CARGO_TARGET_DIR=target-app cargo build -p kiln-cli          # the index child tests need it
CARGO_TARGET_DIR=target-app cargo test --workspace
CARGO_TARGET_DIR=target-app cargo clippy --workspace --all-targets -- -D warnings
bash crates/kiln-app/bundle.sh                                # target/Kiln.app (release)
scripts/dmg.sh                                                # target/Kiln-<version>-arm64.dmg
```

In a worktree, use that worktree's own target folders and delete them when done. Live checks
of language servers use `~/Library/Caches/kiln/servers/` (JDK 25, jdtls 1.64.0, kotlin-lsp
271.3588.0, downloaded on consent).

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
| New Project (generator, `kiln new`, MCP `create_project`, sheet, recent projects) | d762445, 015d0d4 | tests; seen on screen |
| Language servers in the app: on-demand kotlin-lsp and jdtls, diagnostics, hover, completion, definition, MCP `open_file`/`show_diff` | ec72fbd, 0dccce9 | tests; seen on screen |
| Crash journal, session restore, settings.json, VS Code themes, draggable docks | 2fbdf30 | tests; restore and settings seen |
| Git through the git CLI (status, gutter, Source Control, stage, commit, branch switch; no push) | 64608db, 379971a | tests; seen on screen |
| Click-to-approve gate, single instance (`kiln.sock`, `kiln open`) | cc3ffdd, 52874c9 | tests; card seen on screen |
| Integrated terminal (PTY, vte grid, login env) | 1835ce8, 2f42126 | tests; seen on screen |
| G6: AGP 8.13 and 9.3.2 | 66010c3 | passed (report "G6") |
| G0: editor at scale (incremental reparse, 64 KB line rule, bench) | cd161c0 | measured, not a full pass (report "G0") |
| Rust symbol index (`kiln-index`, `kiln index serve` child), G5 | b5d7276 | measured, all five targets met on fixtures (report "G5") |
| Index in the editor: completion before a server is ready, definition fallback, ⇧⌘O, ⌘T, chip | c2db8ab, a10bb1f, eaa49f6 | tests (real child); seen on screen |
| Running Devices over emulator gRPC (`kiln-emu`), screencap fallback | 7f46edf, 1605d48, 6e9b01c | tests; live emulator test; seen on screen except a real drag |
| Release workflow: manual run creates the tag and release with the DMG | 0822305 | YAML and scripts checked locally; never run on GitHub (not pushed) |

Gate status: G0 measured (2 ms key budget missed), G1 measured, G5 met on fixtures, G6 passed,
G2 not yet run cleanly (early figures in report "G2, early").

## In progress

**Many projects open at once** (owner: "yes, build multi-project support first").

- **Brief, in full:** [briefs/multi-project.md](briefs/multi-project.md).
- **Who:** a subagent of the lead session (the Claude Code session that owns `main`), working in
  worktree `.claude/worktrees/agent-a9d5838305bcbe1b4`, branch `worktree-agent-a9d5838305bcbe1b4`,
  branched from `7f46edf`.
- **The worktree lock** (`git worktree list` shows "locked") names pid 58078. That is the lead
  session's own process, not a separate agent: the subagent runs inside it. Lead alive means the
  agent may be alive; if pid 58078 is gone, the agent is gone too and the lock is stale.
- **Phase 1** (kotlin-lsp matrix: one server with 1, 2 and 5 folders against 2 servers; isolation;
  removing a folder; a broken import; swap time against a warm restart). Owner rule: "go with the
  shared server if the numbers hold", else a live cap (focused project plus one more, LRU).
  State: measured by the agent (probe `crates/kiln-lsp/examples/multiroot.rs` in the worktree)
  but **not yet written into report.md or decisions.md**; the agent has been asked to record it as
  D11 on its branch. Until that commit exists, treat phase 1 as unrecorded: a new agent reruns the
  probe rather than guessing the verdict, and phase 2 code that assumes a shared server is
  provisional.
- **Phase 2** (windows per project, routing, per-window child shutdown; see the brief): code in
  progress in the worktree. Agents commit WIP checkpoints to their branch at each sub-step from
  2026-12-15 on; before that, nothing was committed.
- **Base is stale:** main moved on after `7f46edf`. `6e9b01c` changed
  `crates/kiln-app/src/workspace.rs` and `crates/kiln-app/src/services.rs`, which the branch also
  edits: expect conflicts there at merge (keep both sides: the screen-bounds fix and test, the
  `pointed` mock field, and the branch's per-window code). The agent does not rebase; the lead
  merges.
- **Next step (lead):** when the agent reports: review the diff, merge into main, resolve the
  conflicts above, run every check, remove the worktree (`git worktree unlock`, `git worktree
  remove`, `git branch -d`; its build folder is `target/` inside the worktree), rebuild Kiln.app,
  ask the visual-check session to look at multi-window, add the Compose-previews decision as the
  next free D-number (D12 if the agent's is D11), and update this file.

### If the slice agent is gone

1. `ps -p 58078` (the lock's pid). Running and the agent still reporting: wait. Gone, or the user
   says the session ended: continue.
2. `git -C .claude/worktrees/agent-a9d5838305bcbe1b4 status` and `log main..HEAD`. Commit what is
   there to the branch as `wip: recovered checkpoint` (do not discard anything), then
   `git worktree unlock` it.
3. Read the brief and this section. Rerun phase 1 if no D11 commit exists. Build and test in the
   worktree with its own `CARGO_TARGET_DIR`; pick up phase 2 from the last checkpoint.
4. Check for processes the agent may have left: `pgrep -fl 'kotlin-lsp|jdtls|GradleDaemon'` and
   compare with Kiln's ledger,
   `~/Library/Application Support/Kiln/ledger.json` (pid, kind and project per child). Stop only ledger entries a Kiln run from that worktree
   started, by pid; leave Android Studio's daemons and the emulator below alone.

### Do not touch

- The Kiln-started emulator: qemu pid 41607, `emulator-5554`, gRPC on 8554, headless and
  read-only. It stays up for checks and is stopped by the lead at the very end with
  `kiln --project <scratch project> emulator stop emulator-5554`.
- Android Studio and its daemons (the visual-check session uses Studio for G2).

**Last good commit** means the newest main commit whose full checks passed (workspace tests,
clippy, Kiln.app build). Docs-only commits on top of it don't change that. Now: `6e9b01c`; main
is ahead of it by docs only.

## Pending, in order

1. **G2, Kiln against Android Studio** (lead runs Kiln's side and the measurement; the
   visual-check session drives Studio's GUI) at 1, 2 and 5 projects, same daemon `-Xmx`, on a quiet
   machine with no agents running. Report footprint and RSS, Kiln with a Kotlin file open and
   kotlin-lsp ready, both "all servers live" and "focused project only". Under 25% saving fails.
   Studio's side needs its GUI (the visual-check session ran it before). Small fixtures only.
2. **Light Compose previews** (owner: "Yes, light previews"): feasibility check of
   `android --no-metrics preview` first, reported before building. Full scope in
   [backlog.md](backlog.md), "Queued".
3. **Waiting on the owner:** a Developer ID Application certificate and notary profile (the DMG
   is ad hoc signed until then); the "Allow for This Session" scope.
4. **At the end:** update README, architecture.md, android-scope.md and report.md; stop the
   emulator Kiln started and any daemons by pid; remove adb forwards; a final `pgrep` sweep;
   rebuild the DMG.

Everything else open is in [backlog.md](backlog.md).

## Deferred

- **By the spec:** Apply Changes (after v3), Compose Live Edit (not planned), full Compose and
  XML preview (a light form is queued above), profilers, App Inspection, Layout and Database
  Inspector (non-goals), Firebase and Play integrations. v2 Kotlin Multiplatform and v3 Flutter.
- **By the owner:** NDK and C++ (Q2: no release in the spec); tokio and gRPC outside the
  emulator stream (D2, Q1); notarization and Sparkle until a Developer ID exists.
