# Kiln v1 slice: build report (2026-12-15)

This report covers the vertical slice built in this repository. The scope was the panel's build
order: supervisor → headless toolbelt (CLI and MCP) → desktop app → memory pass. Everything below
was run on an Apple-silicon Mac against one headless, read-only emulator (API 35, arm64) and the
`fixtures/hello` app. The spec puts all of v1 at about 105 engineer-weeks; this slice covers part
of M1 (toolbelt) and a thin part of M2 (editor shell).

## What works, verified by running it

| Area | Verified by |
|---|---|
| Build, test, lint | `cargo build --release`, `cargo test` (70 tests, 2 measurement tests ignored by default), `cargo clippy --all-targets -- -D warnings`: all pass on the workspace. |
| `kiln build` | Fixture builds through gradlew with `--configuration-cache --build-cache`, the init script, and `JAVA_HOME` set. Task lines, problems, the APK and the trace path are printed. |
| `kiln run` | Builds with the device's API and ABI, installs, launches with `am start -W -S`, and prints TotalTime and the pid. A second run with the same APK prints `install: skipped (unchanged)`. |
| `kiln logcat --until onCreate` | Prints `I KilnHello: onCreate` and exits 0 in 2.0 s, including the history logged before it attached. |
| Build problems | A kotlinc error is reported as `MainActivity.kt:10:54 Unresolved reference`, and an aapt2 manifest error as one AGPBI problem (its plain echo is dropped). Exit code 1. |
| Trace | One Chrome-trace JSON per run in `.kiln/traces/`, with build, install and launch spans plus 45 Gradle tasks labelled EXECUTED, UP-TO-DATE, FROM-CACHE, SKIPPED or FAILED. Retention keeps 50. `.kiln/.gitignore` holds `*`. |
| Supervisor | Ledger keyed by (pid, start time), written atomically under a separate lock. Orphans are reaped on open, a corrupt ledger is quarantined, and recycled pids are never signalled (tests). `kiln daemons stop` stopped Kiln's Gradle daemon by pid. |
| Daemon idle stop | `-Dorg.gradle.daemon.idletimeout` on the command line set the timeout of a daemon Kiln started: at 30 s it exited 31 s after the build. Kiln now passes 15 minutes. |
| MCP over stdio | initialize (2025-06-18), tools/list (6 tools), and tools/call for `list_devices` and `logcat` (tag KilnHello) return data. A logcat call with no filter is refused. |
| MCP over HTTP | Rerun by me with curl: 200 with the token; 401 with no or a wrong token; 403 with any Origin header (even with a valid token) or a Host of `localhost`; 405 for GET. The CLI engineer also saw 202 for a notification. `mcp.json` is mode 0600 and deleted on exit. |
| Emulator through Kiln | `kiln emulator start <avd> --headless` booted the AVD with `-no-window -read-only` in 30 s and recorded it in the ledger; `kiln run` then installed and launched (TotalTime 545 ms, COLD); `kiln emulator stop` left no qemu process. |
| Desktop app, end to end | `kiln-app --project <fixture copy> --run --expect-log "KilnHello: onCreate"` opened the project, built in 1.25 s, launched in 816 ms, showed the line in its Logcat console ring, and exited 0, 6 s after start. No logcat child was left running. |
| Desktop app, failure path | With a broken `Log` call, the app reports a failed build with 1 problem (tested by the app engineer). |

## What does not work, or was not verified

- **Visual comparison with the design: not done.** You deferred UI checks to tomorrow, and this
  session's computer-use tools lack macOS Accessibility and Screen Recording permission for the
  Claude app, so I couldn't take screenshots.
  - Your screenshot showed a real bug: no text was drawn at all. The cause was gpui's macOS
    platform running without its `font-kit` feature, which installs a no-op text system. That's
    fixed (`66a50bc`), but I haven't seen the result on screen.
- **Known UI gaps:**
  - The device picker cycles on click instead of opening a list.
  - There's no undo or drag selection.
  - The cursor column is wrong after a tab or a non-ASCII character.
  - There's no horizontal scroll, and the logcat view always follows the bottom.
  - The building spinner doesn't rotate.
  - Memory chips can't stop their process.
  - The emulator had no chip in the app runs, because it was started outside Kiln then. Started
    with `kiln emulator start`, it is in the ledger, but the app's chip for it wasn't seen.
- **Not run on the real machine:**
  - Stop during a real build in the app. The CLI's cancel path was tested: SIGINT, then gradlew
    exited 0.4 s later.
  - The folder picker on the welcome screen.
  - JDK ladder rungs 1–3, which read project files.
  - `install-multiple` for split APKs.
- **Partly verified:** whether the Kotlin compile daemon exits once its Gradle daemon goes. At the
  end, `kiln daemons stop` stopped the Gradle daemon (the only daemon in the ledger), and right
  after, no Kotlin daemon was running; when it exited wasn't observed. Kiln stops a Kotlin daemon
  by pid when it is in the ledger.
- **Not built:** the "sync needed" state from the design. The app always builds directly.
- **Known limits:**
  - Each CLI invocation spends about 1 s capturing the login-shell environment. That's needed for
    Finder launches, but redundant from a terminal.
  - Logcat has no `-T` reconnect after adb EOF.
  - MCP has no request cancellation, and stdio handles one request at a time.

## Measurements

### Kiln's own memory

| Measure | Before | After | Spec target |
|---|---|---|---|
| App, project open, idle (release) | 100–102 MB RSS, 80–81 MB footprint | 105–109 MB RSS; footprint 80–86 MB, or 182–188 MB in some samples | ≤ 150 MB |
| App, during build, run and logcat streaming | 104–110 MB RSS | 105–107 MB RSS | ≤ 300 MB (20 files, logcat) |
| Logcat console ring, full | 46.1 MB (200,000 `Entry`) | 17.5 MB footprint, 16 MB live (103k rows) | ≤ 16 MB per device |
| CLI (`kiln build` or `kiln run`) | 2.8–3.0 MB peak footprint | same | n/a |
| Gradle daemon Kiln started, idle | stays until Gradle's 3 h default | set to stop after 15 idle minutes (expiry seen only with a 30 s setting) | stopped after 15 min |

- **Idle "before" vs "after".** "Before" is the first release build, which drew no text. "After"
  draws text, which costs about 5–9 MB.
- **The app is under budget.** Of its 82 MB of dirty memory, the window's triple-buffered IOSurfaces
  are 40 MB and Kiln's own heap is about 14 MB.
- **Footprint swings between about 80 and 188 MB** from one sample to the next. One `footprint`
  report attributed the extra 100 MB to reclaimable graphics memory, which macOS takes back under
  pressure. That explanation rests on a single sample; it is an inference, not a measurement. At
  188 MB the app would be over the 150 MB idle target, so this needs a longer look.
- **CLI max RSS reads 114–140 MB** under `time -l`. I didn't attribute it: it may count shared
  libraries or the children `kiln` waits on. The CLI's own sampled footprint is 2.8–3.0 MB.

### Process family (warm, after a run)

| Process | RSS | Footprint |
|---|---|---|
| Gradle daemon (`-Xmx4g` from `~/.gradle/gradle.properties`, untouched) | 878 MB | 848 MB |
| Kotlin compile daemon | 414 MB | 391 MB |
| Emulator, headless (qemu) | 1.8–4.1 GB | 2.1–4.5 GB (4.5 GB is the ledger's figure for the Kiln-started one) |
| Kiln app | 105–109 MB | 80–86 MB (182–188 MB in some samples) |

### Times

| Step | Cold | Warm |
|---|---|---|
| Emulator boot, headless, read-only | 23.2 s by hand, 30 s through `kiln emulator start` | n/a |
| `kiln build` (Gradle time) | 10.8 s: new daemon, configuration cache stored, build cache already warm | 0.59–0.74 s no-op, configuration cache reused |
| One-line Kotlin edit (kiln-android engineer) | 3.8 s, Kotlin daemon cold | 1.3–2.0 s |
| `kiln run` wall time | 4.4 s: build 1.25 s, install, launch | 4.2 s, install skipped |
| Install | 0.17 s | skipped (hash match) |
| `am start -W -S` TotalTime | 545–1,438 ms across runs, all COLD starts | same |
| App: start to `KilnHello: onCreate` in its console | 6 s | n/a |

- **A truly cold build was not measured.** The local build cache was already warm, and 21 tasks
  came from it.
- **Warm no-op vs the spec.** The spec measured 0.38–0.42 s with plain gradlew. Kiln's figure adds
  the init script and output parsing.

## Gaps against the spec's v1

- **Built:** the supervisor and ledger (M1); the headless build, run and logcat through the CLI and
  MCP (M1); tracing; a thin editor shell (M2: rope buffer, atomic save, tree-sitter Kotlin
  highlighting, file tree, console).
- **Not built, by milestone:**
  - **M0 gates.** None run: G0 editor spike, G1 kotlin-lsp, G2 vs Studio, G5 index, G6 AGP 9.
  - **M1.**
    - The fake adb, fake gradlew and scripted LSP used for testing.
    - The adb socket protocol (hotplug, `shell,v2`).
    - Emulator gRPC.
    - The MCP tools `start_emulator`, `screenshot`, `ui_tree`, `tap`, `open_file`, `show_diff`,
      `run_gradle_task` and `sync_project`.
    - The project sync init script and model.
    - AAB builds.
    - One Kiln instance per user (`flock` on `lock`), and `kiln.sock`.
    - The "click needed" gate for side effects.
  - **M2.**
    - Crash journal, undo, multi-cursor, search, terminal.
    - Docks with draggable splits, VS Code themes, settings, session restore.
  - **M3–M6.**
    - The LSP client and kotlin-lsp; the Rust index.
    - Git.
    - Logcat parity: saved filters, clickable stack traces.
    - The debugger.
    - Notarisation and Sparkle.

## Decisions and questions for the owner

Each of these is recorded in `docs/decisions.md`, with the safer default chosen.

1. **D5, JDK.** This Mac has no JDK 21 that `java_home` can find; `java_home -v 21` silently
   returns JDK 17. Kiln checks each candidate's `release` file and falls back to 17 with a warning.
   Android Studio bundles a JBR 21, but the spec's ladder doesn't include it. Should it?
2. **D8, logcat ring.** The spec's 200,000 entries and ≤ 16 MB can't both hold with real lines of
   about 110 bytes. Memory wins, which keeps about 100k lines. Is that enough?
3. **D3, crates.** The spec says one crate until compile times force a split. The team brief said
   to split by crate, and I followed the brief.
4. **D2, async runtime.** No tokio: std threads and channels are enough for this slice.
5. **D7, daemon idle stop.** Kiln uses Gradle's own idle timeout rather than a Kiln timer, so it
   never stops a daemon that a terminal build is using.
6. **D1, shaders.** gpui uses `runtime_shaders`, because Xcode's Metal Toolchain isn't installed.
   It wasn't installed because that's outside the approved installs.

## Process hygiene

Processes this team started were stopped by pid:
- the Gradle daemon, with `kiln daemons stop`; the Kotlin daemon was already gone right after;
- before the cold-build measurement, the Gradle daemons then in the ledger, with `kiln daemons
  stop`, and a Kotlin daemon that a team build had started (per the kiln-android engineer), by pid;
- the hand-started emulator, with `adb -s <serial> emu kill`, and the Kiln-started one with
  `kiln emulator stop`;
- the app and its logcat children, which exit with the app.

At the end, `pgrep -fl 'GradleDaemon|KotlinCompileDaemon|qemu-system|kiln-app|logcat -v epoch'`
printed nothing, the ledger was empty, and no `mcp.json` was left. A broader sweep (emulator
helpers, `netsimd`, `kiln`, gradle, kotlin and the scratch probes) found none of ours. The adb
server still runs; it was started before this work began and was left alone.

Machine changes: rustup from Homebrew and the stable arm64 toolchain, nothing else installed.
Builds wrote to the shared `~/.gradle` caches and daemon registry. No Gradle or Kotlin daemon was
running when the work started. Kiln's own state is in
`~/Library/Application Support/Kiln/` (the ledger and its lock) and in
`~/Library/Caches/Kiln/` (the init script and build logs).
