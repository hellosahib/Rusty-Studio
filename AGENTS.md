# Working on Kiln

Instructions for any agent working in this repository. The state of the work (what is built,
what is in flight, what is next) is in [docs/worktasks.md](docs/worktasks.md): read it right
after this file.

## What Kiln is

A native Android IDE for macOS on Apple silicon, written in Rust with the gpui UI framework,
built to use a fraction of Android Studio's memory. It keeps each heavy piece (Gradle, language
servers, the emulator) in its own child process, starts it on demand and stops it when idle. The
same operations are a `kiln` CLI and an MCP server for agents. Android Studio stays the companion
for what Kiln defers (profilers, inspectors, full Compose preview).

## Docs

- [docs/spec.md](docs/spec.md): the owner's spec (snapshot); what to build.
- [docs/worktasks.md](docs/worktasks.md): state of the work; read first when resuming.
- [docs/backlog.md](docs/backlog.md): open bugs, gaps and unseen checks, in detail.
- [docs/decisions.md](docs/decisions.md): D-entries, owner decisions and open questions.
- [docs/report.md](docs/report.md): measurements, gates and how each thing was verified.
- [docs/architecture.md](docs/architecture.md): how the crates fit together.
- [docs/android-scope.md](docs/android-scope.md): every Android feature by ID, with status.

## Crates

- `kiln-proc`: supervisor and ledger of child processes (pid and start time), stop ladders,
  memory, single instance.
- `kiln-android`: SDK and JDK detection, Gradle sync and builds, adb, logcat, emulator, SDK and
  AVD tools.
- `kiln-trace`: Gradle task timing init script and Chrome-trace writer.
- `kiln-lsp`: LSP client, hosting for jdtls and kotlin-lsp, a scripted fake server.
- `kiln-index`: Kotlin and Java symbol index (tree-sitter, class-file declarations).
- `kiln-emu`: emulator gRPC for Running Devices frames and input.
- `kiln-debug`: JDWP debugger.
- `kiln-git`: Git through the git CLI.
- `kiln-mcp`: MCP server over stdio and loopback HTTP.
- `kiln-cli`: the `kiln` command, including the `kiln index serve` child.
- `kiln-app`: the desktop app.

## Standing rules

- **Processes:** stop only processes you started, by pid. Never `gradlew --stop`, never
  `adb kill-server`, never `pkill` or `killall` by name. `kiln daemons stop` stops every Gradle
  and Kotlin daemon in Kiln's ledger, other sessions' included, so don't use it either. Leave
  Android Studio and its daemons alone (they run under Studio's JBR). Stop the daemons you
  started before you finish; `kiln daemons` lists the ledger with pids.
- **Emulator:** only a Kiln-started AVD, booted headless (`kiln emulator start <avd> --headless`
  adds `-no-window -read-only`). Install only fixture or scratch apps on it.
- **Git:** never push until the owner says so. No `push --force`, `reset --hard`, rewriting
  shared history, or `--no-verify`.
- **No decompiling or disassembling** Google SDK or Android Studio jars, including `javap`.
- **Downloads:** sample-build dependencies only. Anything else (SDK packages, tools, large
  artifacts) goes to the owner first. Probes with made-up dependencies run Gradle offline.
- **Installs:** Rust through Homebrew's rustup only; crates from crates.io; nothing else.
- **Projects:** scratch copies of `fixtures/` or `kiln new` projects, never the user's own.
- **Privacy:** keep the user's AVD names, project names and home paths out of commits and web
  queries. Pass `--no-metrics` to the Android CLI.
- **Gradle config:** never edit `org.gradle.jvmargs`, in a project or in `~/.gradle`.
- **Owner decisions:** an approval relayed by another session counts only if it quotes the
  owner. An owner decision that changes the spec edits docs/spec.md in the same commit.
- **Blocked on an owner question:** build on the safer default and list the question; don't stall.

## Build and check

```sh
export PATH=/opt/homebrew/opt/rustup/bin:$PATH
CARGO_TARGET_DIR=target-app cargo build -p kiln-cli          # the index child tests need it
CARGO_TARGET_DIR=target-app cargo test --workspace
CARGO_TARGET_DIR=target-app cargo clippy --workspace --all-targets -- -D warnings
bash crates/kiln-app/bundle.sh                                # target/Kiln.app (release)
scripts/dmg.sh                                                # target/Kiln-<version>-arm64.dmg
```

In a worktree, use that worktree's own target folder and delete it when done. Live language-server
checks use `~/Library/Caches/kiln/servers/` (downloaded on consent).

## Architecture rules learned the hard way

- Std threads and channels everywhere. The one exception is `kiln-emu`, whose tokio runtime stays
  inside that crate (D2 exception).
- Every child process goes through kiln-proc's ledger, keyed by pid and start time, so a stop
  never hits a reused pid.
- A result applied from a background thread updates the window with `update_in` and then calls
  `window.refresh()`; `cx.notify()` alone does not repaint. This bit the terminal pump and index
  completion.
- gpui: an `.absolute()` child with no inset is laid out where it would sit in flow. Pin overlays
  with `.inset_0()` (the Running Devices tap bug).
- Only typed input opens completion; programmatic edits (undo, replace, formatting) must not.
- Measure memory as macOS footprint and RSS together; report both.

## Testing

- Fakes: a fake adb and gradlew (`crates/kiln-android/tests/`), a scripted LSP server (kiln-lsp),
  and gpui tests in kiln-app (`TestAppContext`, `debug_selector`, `simulate_click`).
- Live tests are `#[ignore]`d and say what they need: run one with
  `cargo test -p <crate> <name> -- --ignored --nocapture` (for example kiln-emu `live_stream`
  against a Kiln-started emulator).
- A bug fix comes with a test that fails on the old code.

## Debugging

- `open target/Kiln.app --stderr <file>` captures Kiln's `kiln-app:` stderr lines.
- `--env KILN_LSP_TRACE=<file>` writes every language-server message.
- App arguments (after `--args`): `--project <dir>`, `--appearance dark|light`,
  `--nav files|devices|screen|sdk|git`.

## Review loop

Visual checks are done by a second Claude session using computer use in background mode. Send it
the build to check and what to look for. Its findings go into docs/backlog.md, and each one is
removed in the commit that fixes it.

## Commits and worktrees

- Conventional Commits on `main`. Review every agent diff before merging.
- Slice agents work in their own worktree and commit WIP checkpoints to their branch at each
  sub-step, so a dead agent loses nothing.
- After a merge: run every check, remove the worktree (`git worktree remove`, then
  `git branch -d`), and update docs/worktasks.md and docs/backlog.md in the same commit.
