# Rusty Studio v1 slice: build report (2026-12-15)

This report covers the vertical slice built in this repository. The scope was the panel's build
order: supervisor → headless toolbelt (CLI and MCP) → desktop app → memory pass. Everything below
was run on an Apple-silicon Mac against one headless, read-only emulator (API 35, arm64) and the
`fixtures/hello` app. The spec puts all of v1 at about 105 engineer-weeks; this slice covers part
of M1 (toolbelt) and a thin part of M2 (editor shell).

## Android feature set (second pass)

After the slice, the owner asked for every Android feature in v1, v1.5, v2 and v3.
`docs/android-scope.md` has the item-by-item table (A1–A17, B1–B4, C1–C9) with status. All of
it was run against the same headless, read-only emulator, on scratch copies of `fixtures/hello`
and a new `fixtures/multi` (two modules, free and paid flavours, a JUnit test).

| Area | Verified by |
|---|---|
| Sync and model (A1–A3) | `rusty sync` 1.0–1.6 s; never-synced, stale and failed states; `rusty model` lists modules, variants and each variant's source sets (a `src/free/java` file only under the free variants). `--variant paidDebug` and `--aab` (760 KB bundle) build. |
| Run paths (A5–A8, C1, C3) | Signature mismatch classified and `--reinstall` retried; no launcher activity lists activities; `track-app` pid equals `pidof`; session install 72–75 ms vs 81–96 ms for `adb install`; `--delta` sent a 16 KB patch for a 20 MB APK and the new code ran. |
| Dependencies (C6) | `rusty deps` showed `:core` and kotlin-stdlib; a pinned older stdlib in `:core` showed `2.0.21 -> 2.2.20`. One run with a made-up coordinate probably queried Google's and Maven Central's repositories for it, because Rusty Studio's Gradle runs had no offline switch. Fixed: `build`, `run`, `sync`, `deps`, `test` and `lint` take `--offline`, and the MCP `build` and `sync_project` tools take `offline: true`; the build's recorded command ends in `--offline`. |
| Tests and lint (B2–B4) | `rusty test --module :core` (pass and fail runs, JUnit XML); `rusty lint` 2 warnings on the fixture. Instrumented tests built but not run (no androidTest). |
| Debugger (A14, B1) | `rusty run --debug` then `rusty debug --break MainActivity.kt:20`: hit in `Counter.next` with `n = 1`, step over to `m = 2`; a blank line reports "no code on line 17 (nearest: 18)"; the forward is removed. |
| Device tools (A9, A11) | `rusty avds`, `screenshot` (590×1280 JPEG, 0.3 s), `ui` (found the GREET button), `tap` (the app logged `Hello, tap`), `swipe`, `type`, `key`. |
| Logcat (A12, C2) | Studio-style queries (`package:mine` follows the flavour's app id), reconnect with `-T` and no duplicates after adb EOF, `--binary` missed 0 of 5,361 lines. |
| SDK, AVD, signing (A10, A13, C5, C7) | `rusty sdk list` matched `sdkmanager --list_installed` (22 packages) with no JVM; licences shown one by one (decline path, real sdkmanager, temp roots); `rusty avd create` against a temp AVD home; `rusty signing init` produced a release APK that `apksigner` verifies, for Kotlin and Groovy DSL. |
| MCP (A15) | 20 tools over stdio, each annotated; tap and Gradle tasks refused without their opt-in flag; build, install and run, ui_tree, tap then logcat, screenshot (image content), tests, lint, sync; every call in `.kiln/command-log.jsonl`. |
| App (A16, A17, C8) | Scripted flags drove: variant builds (APK and AAB), sync banner states, a problem opening the file at 10:54, tests and lint panes, debug launch and forward cleanup, XML completion (`@string/g` → `@string/greet`, `visibility` values, manifest attributes), logcat filter and a clickable stack frame, Running Devices at 3.9 fps. |
| App SDK Manager and debugger (A16, B1) | `--debug --break MainActivity.kt:20 --step over --expect-hit`, then a tap: paused in `Counter.next` with `n = 1`, step to line 21 with `m = 2`, detached, forward removed. SDK install on a temp root opened the licence dialog for `android-sdk-license`, declined, nothing installed. Uninstall through the Android CLI unpacked a 265 MB embedded install into the (temp) Android home on first use; a user's first Uninstall will do the same in `~/.android`. |
| Install on other Macs | `scripts/dmg.sh` builds `target/Rusty-Studio-0.1.0-arm64.dmg`; it mounted, `rusty env` and the app ran from it, no `/Users/` paths in the binaries. Not tried on a second Mac; Gatekeeper rejects the ad-hoc signature, as expected. |

**Language servers (P1 backend, G1).** `crates/kiln-lsp`: a stdio JSON-RPC client on std threads
(incremental sync with UTF-16 columns, diagnostics, hover, completion, definition, timeout with
`$/cancelRequest`, shutdown then the supervisor's stop ladder by pid), a scripted fake server, and
hosting for jdtls and kotlin-lsp. Downloads approved by the owner in chat, each verified against the
vendor's published SHA-256 into `~/Library/Caches/kiln/servers/` only:

| Artifact | Version | URL | SHA-256 | Size |
|---|---|---|---|---|
| Temurin JDK (runs jdtls) | 25.0.5.1+2 | github.com/adoptium/temurin25-binaries/…/OpenJDK25U-jdk_aarch64_mac_hotspot_25.0.5.1_2.tar.gz | 248353ea41be39d5d2c1c67c7ce0ae4d1668966aacd0c5308464bc1be42f677b (Adoptium API) | 136 MB (294 MB unpacked) |
| Eclipse jdtls | 1.64.0 | download.eclipse.org/jdtls/milestones/1.64.0/jdt-language-server-1.64.0-202612071418.tar.gz | 3621cbc4649c676873676bfde8bcf07bf3ed08da19e04bd98ab8aff5debdf6fd (`.sha256` beside it) | 48 MB (52 MB) |
| JetBrains kotlin-lsp | 271.3588.0 | download.jetbrains.com/language-server/kotlin-server/271.3588.0/kotlin-server-271.3588.0-aarch64.sit | db72f02b4a70936133d66ffbe7540bbed1da3740ab4822dc6684edd04e51b296 (`.sha256` beside it) | 366 MB (1.1 GB) |

- kotlin-lsp v262.9593.0 (the brief's v262.x) was downloaded first and refused to start: "This
  build of intellij-server has expired". It was replaced by v271.3588.0 (the spec's version) and
  deleted. kotlin-lsp bundles its own JBR 25, so the Temurin JDK 25 is needed only by jdtls (its
  README requires Java 25).
- The `download-cdn.jetbrains.com` link on the release page answers 404; `download.jetbrains.com`
  redirects to a signed CDN link that works.

G1 on the multi fixture, taken while another session ran a Studio comparison (under load):

| | kotlin-lsp 271 (MainActivity.kt) | jdtls 1.64 (core Greeter.java) |
|---|---|---|
| initialize | 5.2 s | 6.0 s |
| spawn to first diagnostics | 34.8 s | 48.3 s |
| hover, 3 samples | 196, 16, 9 ms | 7,965, 5, 2 ms (no result) |
| completion, 3 samples | 1,002, 108, 107 ms | 30, 8, 6 ms (no items) |
| RSS / footprint, 10 s idle | 2,286 MB / 990 MB | 1,118 MB / 968 MB |
| shutdown | 0.8 s, process gone | 1.0 s, process gone |

- **kotlin-lsp RSS (2.3 GB) is under the panel's 2.5 GB G1 line but over the delivery lead's
  1.5 GB.** Its Gradle import started a Gradle daemon on Homebrew's OpenJDK 21, not the project
  JDK; Rusty Studio stopped it by pid.
- **jdtls does not understand Android modules.** It logged
  "src/main/java/dev/kiln/core [in core] does not exist" and gave no hover or completion on the
  library's Java file. Rusty Studio has to hand jdtls the source roots and `android.jar` classpath from its
  own model; that is part of the app-integration slice. Its import also started a Gradle daemon,
  stopped by pid.

**New Project (start screen, `rusty new`, MCP `create_project`).** One generator; templates and
the Gradle wrapper built into Rusty Studio. Live, offline, on the emulator:

| Template | Sync | Build | Run |
|---|---|---|---|
| Views | 10.5 s | 24.9 s | 7.2 s, launched (TotalTime 1,544 ms) |
| Compose | 7.9 s | 4.9 s offline after one online build | 4.6 s, launched (TotalTime 1,410 ms) |
| No Activity | 6.3 s | 23.9 s | installs; `run` stops with "has no launcher activity" (expected) |

- The installed Android CLI's `create` has only two Compose templates for AGP 9 and no Views or
  No Activity, so Rusty Studio embeds its own. Listing them (`android --no-metrics create --list`)
  downloaded a 295 KB templates zip from Google into the CLI's cache; it was not run again.
- Compose needed one download for a sample build: `kotlin-compose-compiler-plugin-embeddable`
  2.2.20 (935 KB) was not in the Gradle cache. After that, new Compose projects build offline.
- None of the sheet has been seen on screen yet.

**Language servers in the app (P1 app).** Each server starts at the first open of a file of its
language (jdtls only for a `.java` file in a model source set), stops by pid after 15 idle
minutes and restarts on the next edit; a footer chip shows its state. Diagnostics are underlined
and listed in Problems, with hover, completion (⌃Space or typing) and go-to-definition (F12 or
⌘-click). Edits go out as incremental UTF-16 changes, multi-cursor included. MCP gained
`open_file` and `show_diff` (shown in the app, never written). Live, headless `--lsp-check` on a
copy of the multi fixture:

| | jdtls (Java) | kotlin-lsp |
|---|---|---|
| first diagnostics | 3.2 s | 8.3 s (15.8 s on a cold Gradle import) |
| hover | 210 ms (`android.util.Log.i`) | 344 ms |
| completion | 96 ms, 24 items after `Log.` | 382 ms, 23 items |
| diagnostics after an edit | 1.1 s, moved down a line | 0.6 s, moved down a line |

- **jdtls is fed from Rusty Studio's model.** Its Gradle import is off. Rusty Studio writes an Eclipse `.project`
  and `.classpath` (source roots, generated sources, `android.jar` of the compile SDK, R.jar) under
  `~/Library/Caches/kiln/servers/jdtls-projects/`, never in the project. `sourcePaths` settings
  do not work inside a Gradle project. Gaps: no AAR or Maven jars yet, so real projects show
  false jdtls errors; only the default variant's sources.
- **Heap caps:** jdtls `-Xmx1024m` (768 MB made indexing 3–4× slower and saved nothing; warm
  RSS 400–470 MB). kotlin-lsp `IJ_JAVA_OPTIONS=-Xmx1536m`, confirmed with `jcmd`; no measurable
  effect on this fixture (RSS 1.6–1.7 GB either way), because its heap never reaches the cap.
- **kotlin-lsp has no documented way to take a model**, so it runs its own Gradle import. That
  import uses Rusty Studio's JDK (JAVA_HOME in the child) and reuses Rusty Studio's Gradle daemon when it is free;
  otherwise it starts one that outlives the server. Rusty Studio does not stop that daemon yet. First
  diagnostics follow daemon reuse: 11.5–14.4 s reused, 29–35 s with its own.
- Completion inserts the bare name: kotlin-lsp applies imports and parentheses through a command
  Rusty Studio does not run yet.
- The editor visuals (squiggles, popups, chips) were since seen on screen; the diff view was not.

**Editor basics (P2b).** A crash journal of unsaved buffers (2 s debounce, kept on SIGTERM,
offered back on the next open), per-project session restore in `.kiln/session.json`,
`settings.json` with fallback to the last good values, VS Code theme import (JSONC), and
draggable docks. Checked by tests and headless flags; session restore and settings were since
seen on screen, the crash journal's offer, theme import and dock dragging were not.

**Visual review.** A second session captured the bundled app (rebuilt from `060139b`) and compared
it with the Apple boards. The toolbar capsules, glass navigator, editor card, segmented console,
inline error, Problems badge, footer memory chips and single accent matched closely. Fixed from
its findings:
- Run with no device stopped before Gradle, hiding compile errors. It now builds first and fails at
  install ("built, but cannot install: …"); a broken project shows its compile error.
- The Product menu gained Build APK and Build App Bundle (AAB).
- The SDK Manager moves out of the 250 px navigator into the editor area, per-row Update is gone
  (Rusty Studio has no remote listing), and Uninstall becomes a secondary action; the Device Manager
  specs line no longer splits; `--appearance dark|light` checks dark mode without touching the
  system setting.

**Not done**
- **Accessibility.** The window exposes only its close, minimise and full-screen buttons, so
  VoiceOver and Accessibility Inspector see nothing inside it. gpui's accessibility support is
  limited; this needs work in or around gpui.

**Not verified in the Android pass**
- **Visuals.** Later visual passes covered most states (see "What does not work"); the ones
  still unseen are listed there.
- **Paths that would change the user's machine** ran only against temp folders or fakes: real
  SDK installs (accepting a licence), AVD creation in `~/.android/avd`, booting a Rust-written
  AVD. Emulator start and stop through MCP were run for their refusals only.
- **Unit-tested only:** the emulator's discovery file and `-grpc-use-token` (this emulator wrote
  no `pid_*.ini`); wireless pairing (no phone); app click-to-tap; stack-trace joining on a real
  crash.
- **Changed on this Mac:** an early SDK probe rewrote `~/Library/Android/sdk/.knownPackages`, a
  16-byte hash that sdkmanager rewrites whenever it loads the SDK. No package or AVD changed;
  `~/.android/avd` is untouched.
- **Licence rule source.** The SDK agent first found sdklib's licence normalisation with
  `javap`, against the owner's no-decompiling rule. It is now sourced from AOSP's public
  `TrimStringAdapter` (Apache-2.0), which matches; a test checks it against the hashes in the real
  SDK's `licenses/` folder.

## What works in the first slice, verified by running it

| Area | Verified by |
|---|---|
| Build, test, lint | `cargo build --release`, `cargo test` (70 tests, 2 measurement tests ignored by default), `cargo clippy --all-targets -- -D warnings`: all pass on the workspace. |
| `rusty build` | Fixture builds through gradlew with `--configuration-cache --build-cache`, the init script, and `JAVA_HOME` set. Task lines, problems, the APK and the trace path are printed. |
| `rusty run` | Builds with the device's API and ABI, installs, launches with `am start -W -S`, and prints TotalTime and the pid. A second run with the same APK prints `install: skipped (unchanged)`. |
| `rusty logcat --until onCreate` | Prints `I KilnHello: onCreate` and exits 0 in 2.0 s, including the history logged before it attached. |
| Build problems | A kotlinc error is reported as `MainActivity.kt:10:54 Unresolved reference`, and an aapt2 manifest error as one AGPBI problem (its plain echo is dropped). Exit code 1. |
| Trace | One Chrome-trace JSON per run in `.kiln/traces/`, with build, install and launch spans plus 45 Gradle tasks labelled EXECUTED, UP-TO-DATE, FROM-CACHE, SKIPPED or FAILED. Retention keeps 50. `.kiln/.gitignore` holds `*`. |
| Supervisor | Ledger keyed by (pid, start time), written atomically under a separate lock. Orphans are reaped on open, a corrupt ledger is quarantined, and recycled pids are never signalled (tests). `rusty daemons stop` stopped Rusty Studio's Gradle daemon by pid. |
| Daemon idle stop | `-Dorg.gradle.daemon.idletimeout` on the command line set the timeout of a daemon Rusty Studio started: at 30 s it exited 31 s after the build. Rusty Studio now passes 15 minutes. |
| MCP over stdio | initialize (2025-06-18), tools/list (6 tools), and tools/call for `list_devices` and `logcat` (tag KilnHello) return data. A logcat call with no filter is refused. |
| MCP over HTTP | Rerun by me with curl: 200 with the token; 401 with no or a wrong token; 403 with any Origin header (even with a valid token) or a Host of `localhost`; 405 for GET. The CLI engineer also saw 202 for a notification. `mcp.json` is mode 0600 and deleted on exit. |
| Emulator through Rusty Studio | `rusty emulator start <avd> --headless` booted the AVD with `-no-window -read-only` in 30 s and recorded it in the ledger; `rusty run` then installed and launched (TotalTime 545 ms, COLD); `rusty emulator stop` left no qemu process. |
| Desktop app, end to end | `kiln-app --project <fixture copy> --run --expect-log "KilnHello: onCreate"` opened the project, built in 1.25 s, launched in 816 ms, showed the line in its Logcat console ring, and exited 0, 6 s after start. No logcat child was left running. |
| Desktop app, failure path | With a broken `Log` call, the app reports a failed build with 1 problem (tested by the app engineer). |

## What does not work, or was not verified

Updated 2026-12-15 against main. Seen on screen in visual passes by a second session (light and
dark): the editor and its popups, squiggles, Problems, chips, find and replace, Git (tree marks,
gutter, Source Control, branch menu), the terminal (colours, alternate screen, exit and restart),
the New Project sheet, the start screen and File menu, the save prompt and the approval card.

- **Known UI gaps:**
  - Logcat and Build always scroll to the bottom on new output; there is no "stop following".
  - The building spinner doesn't rotate.
  - Memory chips show a process but can't stop it.
  - A click maps x to a column with one fixed character width, so it lands on the wrong column
    after a tab or a double-width character. There is no horizontal scroll for long lines.
  - Accessibility: VoiceOver sees only the window buttons (gpui).
- **Not seen on screen:** the approval card's Allow Once clicked live; the card in dark mode; the
  window coming forward on a single-instance hand-off; hover popups (the tools can't move the
  pointer without taking the screen); drag selection and ⌘C/⌘V in the terminal; the crash
  journal's offer after a real crash; VS Code theme import and draggable docks; a real-pointer
  drag on Running Devices opening the app drawer (synthetic drag moves reached the device, with
  no elapsed time).
- **Running Devices over gRPC, seen on screen** (6e9b01c): frames streaming, the first in 1–2 s;
  Back, Home and Overview; a tap opening Gallery at the right device coordinates; the stream
  closing when the pane is hidden, with Rusty Studio's CPU idle and RSS back to about 120 MB.
- **Not run on the real machine:** Stop during a real build in the app (the CLI's cancel path is
  tested); JDK ladder rungs 1–3; `install-multiple` for split APKs.
- **Known limits:**
  - Each CLI invocation spends about 1 s capturing the login-shell environment.
  - MCP has no request cancellation, and stdio handles one request at a time.
  - Terminal: no reflow on resize, F7–F9 go to the debugger, one terminal per project.
  - Git: local branches only; the gutter compares the saved file with HEAD.
  - The Java server sees no AAR or Maven jars yet (false errors on real projects); kotlin-lsp
    completion inserts the bare name (no auto-import).

## Measurements

### G2, early side-by-side with Android Studio (under load)

Taken by the review session while Rusty Studio's agents compiled, so both IDEs ran under the same load.
Rusty Studio.app was built from 263c668. Studio is Android Studio Preview 2025.3, timed from idea.log
"Gradle sync finished". Both use JBR 21. A clean re-run in a quiet window is still to do.

Two-module multi fixture (AGP 8.13, Gradle 9.0):

| | Rusty Studio | Studio |
|---|---|---|
| Cold open to project shown | 0.21 s file tree; 1.35 s services ready (no auto-sync, stale banner) | 49 s wall to sync done |
| Cold sync, no daemon | 20.6 s (`rusty sync`) | 34.5 s |
| Warm sync | 2.7–5.6 s; 3.3 s after a build-file edit | 6.7 s |
| IDE process RSS | 103 MB | 2,179 MB |
| Gradle daemon RSS | 1,638 MB after several syncs | 642 MB after its first sync |

The two daemon samples were taken at different points, so they are not comparable yet.

android/nowinandroid at 7d45eae4 (AGP 9.0.0, Gradle 9.2.1, 35 modules), Studio only so far:
- First open, including dependency downloads: sync 7 m 15 s; Studio 4.1 GB, daemon 1.6 GB.
- Cold reopen, warm caches, no daemon: sync requested 22 s after launch, sync 2 m 5 s,
  indexing 1 m 46 s, about 2 m 27 s to ready; Studio 4.4 GB, daemon 1.2 GB.
- Warm resync: 43.6 s.
- Studio Preview cannot sync nowinandroid HEAD (AGP 9.3.2): its ceiling is 9.2.0-alpha07, and
  the sync failed after 4 m 24 s. Rusty Studio has no AGP ceiling of its own; the Gradle model decides.
- Rusty Studio could not open nowinandroid at all before the P0 fix (the app module was guessed from
  build-file text, and nowinandroid applies AGP through convention plugins).

nowinandroid at 7d45eae4 (AGP 9.0.0, Gradle 9.4.0), Rusty Studio.app from 66f4dd3, under load:

| | Rusty Studio | Studio |
|---|---|---|
| Open to project shown | 0.25 s (62 tree rows); services ready 1.37 s; no auto-sync, stale banner | about 2 m 27 s to ready (sync and indexing) |
| Cold sync, no daemon, warm caches | 37.3 s (`rusty sync`, CLI 122 MB RSS) | 2 m 5 s |
| Warm sync | 3.4–3.9 s; 3.5 s after a build-file edit | 43.6 s |
| In-app Sync Now from the stale banner | 8.6 s | n/a |
| IDE process RSS | 105 MB | 4.1–4.4 GB |
| Gradle daemon RSS | 2.5 GB | 1.2–1.6 GB |

Daemon heaps vary between machines: `~/.gradle/gradle.properties` overrides a project's
`org.gradle.jvmargs` (on this Mac it sets `-Xmx4g`, so a project asking for `-Xmx2048m` gets a
3.4 GB daemon). Rusty Studio honours it and never edits it. The project's gradle.properties sets the daemon heap (`-Xmx4g -Xms4g`) for both IDEs, and the
two daemon samples were taken at different points, so they are not comparable. Rusty Studio found
`:app` and `:app-nia-catalog` as application modules and picked `:app` with `demoDebug`.
Found here and fixed in 2109ef5: with an included build, every KILN-TASK line was
printed twice (the trace listener registered once per build of the composite).

### G2, many projects: Rusty Studio's side (quiet machine)

2026-12-15, Rusty Studio.app (release) from f7b4da6, emulator stopped, no Gradle daemon at the
start. Projects: scratch copies of hello, multi, hello2 (hello), multi2 (multi), hello3 (hello),
each synced once with `MainActivity.kt` open. Daemon heap from `~/.gradle/gradle.properties`
(`-Xmx4g`) for every daemon. Family = the app's process tree plus every Gradle or Kotlin daemon
started during the run (kotlin-lsp's import daemon is not the app's child). One sample per row,
taken once every server's CPU stayed under 2% for 10 s. MB, macOS footprint / RSS.

| Projects | Row | Family footprint | Family RSS | IDE only (no daemons) |
|---|---|---|---|---|
| 1 | one server | 1,446 | 1,929 | 932 / 1,376 |
| 2 | cap, two live | 1,974 | 2,551 | 1,433 / 1,902 |
| 2 | focused only (after 2 min) | 1,415 | 1,714 | 874 / 1,061 |
| 5 | cap, two live | 2,665 | 4,040 | 1,935 / 3,202 |
| 5 | focused only (after 2 min) | 1,953 | 2,584 | 1,224 / 1,743 |

Per process at 5 projects: kiln-app 379 / 124, each `rusty index` child 10 / 14, each
kotlin-lsp 731–793 / 1,487–1,549, the one Gradle daemon (kotlin-lsp's import) 730 / 838.
kiln-app's footprint grows about 38 MB per window (174 at 1, 227 at 2, 379 at 5).

Found here:
- Fixed in f7b4da6: with the app in the background (another app in front) every window counted
  as background, so after 2 minutes even the focused project's server stopped. The first
  two-project run sampled no server at all in its "focused only" row; it is discarded.
- Open (backlog, Leak): kotlin-lsp's import daemon outlives the app in every run.

Android Studio's side, run by the review session the same way: Android Studio Preview
AI-253.32098.37, IDE heap `-Xmx4096m` (the owner's studio.vmoptions; the default is 2048m),
each project in its own window, synced, `MainActivity.kt` open with analysis done (check mark
seen in every window), then 120 s idle. One Gradle daemon (`-Xmx4g`) served all five projects;
no Kotlin daemon (syncs only, no builds).

| Projects | Studio family | Studio IDE only | Rusty Studio family (cap) | Saving, footprint | Saving, RSS |
|---|---|---|---|---|---|
| 1 | 3,273 / 4,085 | 2,193 / 3,081 | 1,446 / 1,929 | 56% | 53% |
| 2 | 3,389 / 3,314 | 2,302 / 2,638 | 1,974 / 2,551 | 42% | 23% |
| 5 | 4,037 / 4,315 | 2,946 / 3,342 | 2,665 / 4,040 | **34%** | 6% |

**Verdict: G2 passes** on the headline fixed before measuring (5 projects, cap with two
servers live, family footprint): Rusty Studio uses 34% less, against the 25% line. With only the
focused project's server (after 2 minutes) the saving at 5 projects is 52% (1,953 MB).

Read with care:
- RSS gives a much smaller saving at 5 projects (6%). The JVMs' RSS moves with GC and memory
  compression (Studio's family RSS fell from 4,085 to 3,314 MB between 1 and 2 projects while
  its footprint rose), which is why footprint was chosen as the headline beforehand.
- From 2 to 5 projects (both sides past their fixed costs; Rusty Studio's second server arrives
  at 2) each extra project costs both IDEs about 220 MB footprint: Studio 216 (almost all in its
  one JVM), Rusty Studio 230 (window state, the shared import daemon, and the two live servers
  growing). Rusty Studio stays about 1.4 GB lower across that range (1,415 MB at 2, 1,372 at
  5). The cap bounds the servers' count, not their size.
- One sample per row. A later one-project run of Rusty Studio (5c8101b) measured 1,115 MB
  against 1,446 here, so single samples move by a few hundred MB.
- Both sides count one Gradle daemon while running. The difference after quitting: Studio's
  exits with it; kotlin-lsp's import daemon did not until 5c8101b, which now stops it with the
  last server (checked live: none left after quit).


### Memory levers MVP (owner: "see how much we can save without affecting functionality")

Five levers, built behind settings.json keys that are all off by default (merged from the slice
agent's branch; brief: briefs/memory-levers.md). Measured with G2's harness at 5 projects,
`kotlin_lsp_heap_mb` 1536, each run with its own support folder, the cap row sampled after 46 s
idle as in G2. The machine was never fully quiet: another session's idle Gradle and Kotlin
daemons ran throughout (under 1% CPU) and other sessions' builds ran during some rows; kiln-app's
own footprint swings 254–434 MB between runs (window GPU memory), about ±100 MB in every row.
Two rows were discarded because a review session's app overlapped them, three for harness
faults, one because macOS never focused the last window.

Family footprint / RSS in MB, two samples per row (Android Studio at 5 projects: 4,037 / 4,315):

| Row | Cap row (mean) | Focused only | Footprint vs Studio |
|---|---|---|---|
| Base (003f58a, cap 2) | 2,331 / 2,762 | 1,647–1,796 | −42% |
| L1, stop idle import daemons | 1,501 / 1,925 once fired (2,769 at 46 s, not yet fired) | 908–1,225 | −63% once fired |
| L2, shrink idle heap | 2,173 / 2,554 | 1,666–1,696 | −46% |
| L3, one live window | 1,672 / 1,872 | 1,620–1,628 | −59% |
| **L1 + L2, cap 2** | **1,412 / 1,753** | 802–808 | **−65%** (RSS −59%) |
| L1 + L2 + L3, cap 1 | 913 / 944 | 921–923 | −77% (RSS −78%) |

One project: base only, 1,381 / 1,720 (Studio 3,273). No combined row at 1 or 2 projects.

- **L1, `lsp_stop_import_daemons`.** A server's worker checks every 10 s and stops, by pid, the
  Gradle and Kotlin daemons its own import started (its descendants) and those kept from stopped
  servers, once every server of the process has been quiet on `$/progress` for 30 s and the
  server is 30 s old. It skips while a gradlew of the ledger runs and skips a daemon with an
  established TCP client (`lsof`; live: one connection while importing, none idle). A daemon the
  server only reused is no descendant and is left alone. The daemon alone is 690–818 MB
  footprint. Cost: the next import or build starts Gradle cold; **that time is not measured**.
- **L2, `kotlin_lsp_shrink_heap`.** `-XX:MinHeapFreeRatio=10 -XX:MaxHeapFreeRatio=20
  -XX:G1PeriodicGCInterval=30000` in `IJ_JAVA_OPTIONS`: about −75 MB footprint per server at the
  cap row, −100 MB for one idle server. Not confirmed with `jcmd VM.flags` or a heap timeline.
- **L3, `lsp_live_windows` (1 or 2, default 2).** −660 MB footprint / −890 MB RSS at the cap
  row. Cost: switching back to a window restarts its server; first diagnostics after a warm
  restart took 5.8–6.1 s (cold start 11.4–17.7 s). Hover after a restart not measured.
- **Usability gates not run** (lsp bench, index agreement, warm `--lsp-check`, window switching,
  build, run, the cold-build penalty), so no lever is on by default yet.

**Lever 4, kotlin-lsp fed a JSON model (spike, `crates/kiln-lsp/examples/jsonimport.rs`).**
kotlin-lsp 271.3588 still has its `json` build tool. Facts, from the public repo at tag
`kotlin-lsp/v271.2085.0` (the importer's source left the community repo in November 2026; the
driver is still registered on `main`) and from live runs on a scratch copy of hello:

- Format: `workspace.json`, the IntelliJ workspace model (modules with content and source
  roots, module/library/SDK dependencies, libraries with jar roots, SDKs, per-module Kotlin
  and Java settings). No documentation; a maintainer calls it a temporary makeshift that might be
  dropped (issue #153). Paths may use `<WORKSPACE>/`, `<HOME>/`, `<MAVEN_REPO>/`.
- The server writes one itself: `workspace/executeCommand` `exportWorkspace [<dir>]` after its
  own Gradle import wrote a 12 KB file for hello (5 modules per variant, android.jar as a
  library, R.jar, the AGP classes jar, kotlin-stdlib and annotations from the Gradle cache, the
  JDK as an SDK).
- It takes one in `initialize`: `initializationOptions` `{"buildTools": {<folder uri>: "json"},
  "projects": [{"type": "json", "path": <dir uri>}]}`. `<dir>` can be outside the project
  (tested with a copy in a cache folder, `<WORKSPACE>` replaced by the project path), so
  nothing needs to be written into the user's project.
- Live, hello, from the exported file: "Importing with Json" took about 1 s, **no Gradle daemon
  started**, hover answered, and `super.onCreate` resolved into android.jar. Cold Gradle import of
  the same project (the export run, machine under another session's load): daemon after 47 s,
  import done at 92 s, first diagnostics 98 s. JSON (cold index): first diagnostics 9.4–25 s.
  Footprint after 20 s idle 764–803 MB with JSON against 580 MB after the Gradle import (one
  sample each, not on a quiet machine: not a memory result).
- **Why it stops here (the brief's condition):** Rusty Studio's sync model cannot write that
  file. `.kiln/model.json` and the AGP dumps in `build/kiln/` (AndroidProject, BasicAndroidProject,
  AndroidDsl, Versions) carry source roots, `bootClasspath` (android.jar) and the R.jar class
  folder, but no library classpath: not kotlin-stdlib, no Maven jars, no AAR `classes.jar`, no
  module-to-module dependencies, no Kotlin compiler arguments (JVM target, language version,
  compiler plugins such as Compose). Without the stdlib every Kotlin file shows false errors.
  Sync would need AGP's `VariantDependencies` model (per variant: the library table and the
  dependency graph) and the Kotlin settings, a change in kiln-android's sync outside this
  slice. Not built, no setting added.
- Another route, not built: run kotlin-lsp's Gradle import once per project, `exportWorkspace`
  into Kiln's cache, and start later servers (cap restarts, app restarts) with `json` until a
  build file changes. That keeps the first import's cost and drops the daemon and the 19–41 s
  re-import on every later start. It leans on an undocumented format JetBrains says it may drop.

**Lever 5, kiln-app GPU memory per window (source reading, gpui 0.3.0 and
gpui_platform_macos/gpui_platform_apple 0.3.0 in the cargo registry; nothing built).**

- Each window has its own `MetalRenderer` (CAMetalLayer, command queue, pipelines) and its own
  `MetalAtlas` (`metal_renderer.rs:375`); only the instance-buffer pool is shared. Atlas pages
  are created lazily (1024², A8 for glyphs at 1 MiB, BGRA for images at 4 MiB).
- The IOSurface share is the layer's drawables: BGRA8, window size × scale, up to
  `maximumDrawableCount` 3 (`metal_renderer.rs:199`); the depth texture is memoryless on Apple
  GPUs.
- A hidden, minimised or covered window stops drawing (`windowDidChangeOcclusionState`), but
  nothing is released: `MetalRenderer::destroy()` is empty, drawables and atlas pages live until
  the window is dropped.
- Public API: no trim, release or shared atlas. `Window::observe_window_visibility` exists; the
  atlas and platform window are private.
- What it would take: (a) two drawables instead of three: one line in a fork, or about 20 lines
  of objc2 in the app through the window's raw handle (untested; may stall frames under
  load); (b) release drawables while occluded (shrink the drawable size, restore on show): a
  fork, about 20–40 lines in 2 files, and whether Core Animation then frees the IOSurfaces needs
  measuring; (c) trim the atlas while hidden: a fork, 30–60 lines, saves a few MB per window;
  (d) one atlas shared across windows: a fork of a few hundred lines in 4–5 files (per-window
  invalidation, per-key refcounts, scale-aware eviction), and it does nothing for the IOSurfaces.
  Stopped here as the brief says.

### D13 feasibility, light Compose previews

**Viable.** 2026-12-15, Android CLI 1.1.17205650 (`android --no-metrics preview`), the
`rusty new --template compose` sample (AGP 8.13, Kotlin 2.2.20, plain `@Preview` in `main`, no
screenshot-testing plugin). The owner allowed the renderer download ("Yes, allow it").

- **Works on an ordinary project.** `preview list --format=json :app` returned the preview's
  `methodFqn` (`com.example.previewprobe.MainActivityKt.GreetingPreview`) and its parameters;
  `preview render --format=json -o <dir> --fqn=<fqn> :app` wrote a correct PNG (white
  background from `showBackground`, the text as edited) and printed its path as JSON.
- **Downloads, once:** a 15.5 MB "gradle pack" on the first `list` and a 279.9 MB "preview pack"
  on the first `render`, into `~/.android/cli` (288 → 582 MB). After that, renders with
  `-- --offline` (passed to Gradle) downloaded nothing.
- **Time:** first render 29.3 s (including the 280 MB download); after an edit, 7.0, 5.8 and
  8.5 s; no change, 5.0 s. A compile error fails in 2.5 s with `"success": false` and the
  compiler's `file:line:col` message in the output, so the last good image can stay up with the
  error under it.
- **Memory:** each render's own processes (the CLI, its Gradle client, the renderer JVM) peak
  at 401–438 MB footprint, 505–776 MB RSS, and all exit when it finishes. Nothing is resident
  without `--daemon`.
- **The Gradle daemon is the real cost.** The CLI builds with its own JDK (JBR 17), so by
  default it starts a second Gradle daemon (1.1 GB footprint, Gradle's 3-hour idle stop) beside
  Rusty Studio's (JBR 21). Passing `-Dorg.gradle.java.home=<Rusty Studio's JDK>` after `--`
  made the build run on Rusty Studio's own daemon (its CPU time rose, the other's did not), so
  previews add no daemon.

What building D13 would take (no layoutlib or JVM inside Rusty Studio): on save of a file with
`@Preview`, run `preview list` (cached per file until it changes) and one `render` with every
`--fqn` of that file, with `-- --offline -Dorg.gradle.java.home=<JDK>`, the process in the ledger
and stopped by pid; show the PNGs in the right panel with a picker; on failure keep the last
image with the error. Cost per save: 5–9 s and about 400 MB for those seconds.

### G6, AGP 8 and 9

**Passed.** The sync init script, the trace init script and `android describe` all work on AGP
8.13.0 and 9.3.2. No Tooling API helper is needed. The runs were on 2026-12-15, 12:39–12:48, at
the same time as another session's editor timings (G0, G5), so the times are indicative only.

Setup:
- Throwaway copies of `fixtures/multi` and `fixtures/convention`, one per AGP version. Every
  Rusty Studio step ran with `--offline` first, falling back to one online build only when an artifact
  was missing. All runs used Android Studio's JBR 21, the JDK `rusty env` picks.
- `android describe` is the Android CLI's, version 1.1.17205650. It has no offline switch.
- **Scope:** two small fixtures. There is no KSP, Hilt, Compose or dynamic-feature module on
  AGP 9 here.
- **AGP 8.13.0 copies:** unchanged (Gradle 9.0.0).
- **AGP 9.3.2 copies:** only the AGP version was changed, plus two changes that AGP 9 requires:
  - **Gradle 9.5.0.** AGP 9.3.2 refuses older versions: "Minimum supported Gradle version is
    9.5.0". It rejected 9.4.0, and it also rejected 9.5.0-milestone-7, the newest version
    already cached here.
  - **`org.jetbrains.kotlin.android` removed from `multi`'s `:app`.** AGP 9 fails to configure
    a module that applies it, because Kotlin is now built in. The root build still declares the
    plugin with `apply false`, which keeps Kotlin 2.2.20 on the build classpath.
  - `convention` needed no other change. Its Java convention plugin compiles against AGP 9's
    `ApplicationExtension` as it is.

| Fixture | AGP / Gradle | Sync (`rusty sync`) | `android describe` | Debug assemble (`rusty build`) | Trace |
|---|---|---|---|---|---|
| multi | 8.13.0 / 9.0.0 | OK. 5.7 s on an already-running daemon; 2.1 s warm | OK in 4.9 s: `:app`, 4 variants, freeDebug APK listed | OK: `app-free-debug.apk` in 2.5 s; 0.7 s on configuration-cache reuse | 70 tasks, all unique; one KILN-DAEMON line |
| multi | 9.3.2 / 9.5.0 | OK. 13.7 s with a new daemon; 1.8 s warm | OK in 4.6 s, same output | OK after one online build (below): 1.1 s; 0.7 s on reuse | 65 tasks, all unique; one KILN-DAEMON line |
| convention (included build-logic) | 8.13.0 / 9.0.0 | OK. 3.1 s; 1.7 s warm | OK in 3.2 s: `:app`, debug and release | OK: `app-debug.apk` in 2.2 s; 0.7 s on reuse | 47 tasks (42 on reuse), all unique; one KILN-DAEMON line |
| convention (included build-logic) | 9.3.2 / 9.5.0 | OK. 19.7 s with a cold build-logic; 2.0 s warm | OK in 2.7 s, same output | Failed offline twice (aapt2 missing). OK once aapt2 was cached; then through Rusty Studio's retry without the configuration cache until one online build: 0.8 s, and 0.6 s on reuse | 47 tasks (42 on reuse), all unique; one KILN-DAEMON line |

- **The model Rusty Studio reads is the same on both AGP versions.**
  - Apps: `:app` APPLICATION, with `dev.kiln.multi` or `dev.kiln.convention`.
  - Variants: multi has freeDebug, paidDebug, freeRelease and paidRelease (application IDs
    `dev.kiln.multi.free` and `dev.kiln.multi`); convention has debug and release.
  - `:core` is a LIBRARY with debug and release; minSdk is 26 everywhere.
  - Tasks: the assemble and bundle task names are the same.
  - Dumps: all four (BasicAndroidProject, AndroidProject, AndroidDsl, Versions) are written for
    every module, with no KILN-MODEL-ERROR.
  - Versions.json: `model_producer` goes from 16 ("AGP 8.13") to 23 (labelled "AGP 9.1" on 9.3.2);
    `minimum_model_consumer` stays at 66.1.
  - Dump sizes for `:app`: AndroidProject 100 KB → 77 KB, BasicAndroidProject 222 KB → 191 KB.
- **`rusty deps --variant freeDebug` works on both.** That is the reflective
  `kilnDumpDependencies` task with its `ModelBuilderParameter` proxy, Rusty Studio's most fragile Gradle
  code, and it gave no errors. On AGP 9 the tree also shows `kotlin-stdlib` under the Java
  `:core`: AGP 9's built-in Kotlin adds it.
- **Trace.** The build logs were checked for both a fresh configuration-cache entry and a reused
  one. Each has one KILN-DAEMON line and no task path printed twice. That includes the composite
  build on Gradle 9.5.0, where the duplicate bug once lived.
- **Two artifacts were missing offline on AGP 9.** The owner approved the downloads, so each was
  fetched by one online `rusty build`, and every offline run after that succeeded:
  - **Both assembles failed offline at first.** `aapt2:9.3.2-15703166` for macOS was not in the
    cache. So no AGP 9.3.2 assemble had completed against this Gradle cache before, and Gradle
    9.5.0 was not here either. I could not confirm an earlier Rusty Studio run on nowinandroid at 9.3.2:
    the G2 section above records 9.0.0.
  - **With aapt2 cached, convention's offline assemble still needed a retry.** Storing the
    configuration cache needed `kotlin-build-tools-impl:2.2.10` for AGP 9's built-in Kotlin.
    Kotlin 2.2.10 is AGP 9.3.2's default Kotlin version, and the app is Java-only. The build
    failed with the configuration cache, and Rusty Studio's "configuration cache rejected, retried
    without" retry built the APK.

Downloads, all approved by the owner for this gate:

| What | From | Size |
|---|---|---|
| `gradle-9.5.0-bin.zip` (via the wrapper) | services.gradle.org | 140,319,124 bytes (151 MB unpacked in `~/.gradle/wrapper/dists`) |
| `com.android.tools.build:aapt2:9.3.2-15703166` (osx jar and pom) | Google Maven | 4,464,298 bytes |
| Kotlin 2.2.10: `kotlin-compiler-embeddable` (56.3 MB), `kotlin-daemon-embeddable`, `kotlin-build-tools-impl`, `kotlin-scripting-{common,jvm,compiler-embeddable,compiler-impl-embeddable}`, `kotlin-script-runtime` (16 files) | Maven Central | 57,885,903 bytes |

Warnings and deprecations. I ran Rusty Studio's two init scripts by hand with `--warning-mode all`: the
sync tasks, `kilnDumpDependencies`, and an assemble with the configuration cache. These are the
warnings that predict AGP 10 and Gradle 10 breakage:
- **Rusty Studio's init scripts: none.** There was nothing on Gradle 9.0.0 with AGP 8.13, and nothing on
  Gradle 9.5.0 with AGP 9.3.2. Gradle wrote no problems report for those runs.
- **`android describe`'s own script, on both Gradle 9.0.0 and 9.5.0:**
  - It warns 4 times on `:app:dumpAndroidProjectModel`: "Invocation of Task.project at execution
    time has been deprecated. This will fail with an error in Gradle 10." It is not tied to AGP.
  - On Gradle 10, the fallback the spec names would break before Rusty Studio's own script would.
  - It also leaves `.gradle/init.gradle.kts` and `app/build/*.json` in the project.
- **Rusty Studio's script has the same weak spot, but Gradle doesn't flag it:**
  - It reads the Project at execution time through a captured reference, not `Task.project`.
  - It uses the internal `ProjectInternal.services`.
  - `kilnDumpDependencies` reflects on a Gradle-internal field.
  - None of this works with the configuration cache, which Gradle says will become its only
    mode.
  - AGP 10 is not the risk. The risk is a Gradle that drops non-configuration-cache builds;
    that would need the Tooling API helper.
- **From AGP 9 itself, all about the project, not Rusty Studio:**
  - "The option setting 'android.useAndroidX=false' is deprecated … It will be removed in
    version 10.0 of the Android Gradle plugin". It applies to both fixtures; `rusty new` writes
    `true`.
  - The kotlin-android hard error and the Gradle 9.5.0 minimum, above.
  - `rusty new`'s templates (AGP 8.13.0, Gradle 9.0.0, kotlin-android applied) need both changes
    before they can move to AGP 9.

Processes:
- AGP 8 runs: they reused a Gradle 9.0.0 daemon that was already running before this work, as
  `rusty build` does. It was not started by this gate and was left alone.
- Daemons this gate started, all stopped by pid at the end:
  - Gradle 9.4.0 and 9.5.0-milestone-7 daemons, from the rejected attempts.
  - The Gradle 9.5.0 daemon.
  - One Kotlin compile daemon.
- `android describe` reused the running daemons. `pgrep` then showed only the pre-existing
  daemon. The scratch copies were deleted.

### Q1, Running Devices: emulator gRPC against screencap

Measured on 2026-12-15 with `cargo run -p kiln-emu --example bench -- <grpc|screencap> 60`, a
headless harness. The GUI was not used for the numbers because the harness can drive input and
time it. Each path ran twice, alternating, on the same emulator (Rusty Studio-started, headless,
`-read-only`, 1440 × 3120, API 35, the launcher in front), and both delivered frames 480 px wide.
Each frame gets the app's work before it can be drawn: screencap decodes the PNG and scales it,
then both swap RGBA to BGRA. Debug build, with `image` and `png` at opt-level 3 as in the app.
"Rusty Studio" is the harness process plus its reaped children (`adb exec-out`). "Animating" means
`adb shell input swipe` opening and closing the app drawer once a second; the same driver ran for
both paths. Latency is 20 volume-key presses, each timed to the first frame that differs: gRPC
`sendKey` for gRPC, and `adb shell input keyevent` for screencap, which is the app's fallback.

| 60 s each | gRPC (run 1 / run 2) | screencap, the app's 4 fps cap (run 1 / run 2) |
|---|---|---|
| Static launcher, frames delivered | 3 / 4 (the emulator sends only on change) | 91 / 88 (1.52 / 1.46 fps) |
| Animating, delivered fps | **17.96 / 18.26** | 2.15 / 2.03 |
| Key → changed frame, p50 / p95 | **146 / 164 ms; 152 / 257 ms** | 1,304 / 1,502 ms; 1,291 / 1,355 ms |
| Rusty Studio CPU, static | 0.1% / 0.2% | 20.7% / 20.5% |
| Rusty Studio CPU, animating | 31.4% / 32.3% (about 17 ms a frame) | 18.4% / 17.7% (about 87 ms a frame) |
| Rusty Studio footprint, avg (max) | 3 (3) / 4 (4) MB | 1 (2) / 2 (2) MB |
| Emulator CPU, static | 6.5% / 8.2% | 129.8% / 128.2% |
| Emulator CPU, animating | 443.9% / 466.3% | 567.0% / 543.6% |
| Emulator footprint, avg | 4,877–5,072 MB | 4,915–5,086 MB |
| adb server CPU | 0.0% | 0.6–0.8% |
| Rusty Studio threads: before / streaming / after drop | 1 / 2 / 1 | 1 / 4 / 1 |
| Pane hidden (stream dropped), 10 s | Rusty Studio 0.0–0.2% CPU | Rusty Studio 0.1% CPU |

- **Decision: gRPC.** It is faster on every rate and latency measured: about 9× the frame rate
  while animating and about 8× faster from input to frame. It also costs the emulator about 120
  points less CPU while the screen is still, because nothing is captured until something
  changes. `emulator_stream` defaults to `"auto"`: gRPC when the emulator is Rusty Studio's and its
  discovery file has a token, else screencap.
- **In the app:** `kiln-app --project <hello copy> --frames 60`, with the drawer driver running,
  printed `Running Devices streams emulator-5554 over gRPC` and `60 frames, 14.26 fps`. The app
  polls its event channel every 50 ms, so the panel shows at most 20 fps. The stream waits until
  the UI has taken a frame and then sends the newest one, so a busy UI thread never queues 2 MB
  frames.
- **Hidden pane:** dropping the stream ends its thread (and the tokio runtime) and closes the
  connection. The emulator's CPU in the 10 s after the latency phase was 31–36% for both paths,
  against 4–10% before streaming. It was the same with or without gRPC, so it is the guest's own
  work after the volume-key presses, not the stream (not investigated further).
- **Screencap ran at about 1.5 fps here,** not the 3.9 fps recorded earlier. The capture itself
  is the limit: kiln-android's `frames_fps` test, with no cap, measured 1.52 fps at 651–664 ms a
  `screencap -p`. Each capture cost the emulator about 130% CPU. This emulator renders with
  SwiftShader (its log); whether that is the whole cause was not checked. gRPC also wins against
  the earlier 3.9 fps.
- **Input over gRPC, checked on the device** (`cargo test -p kiln-emu -- --ignored`): a wrong
  token gets `UNAUTHENTICATED`. A `sendMouse` drag from y 2600 to 800 opened the app drawer
  (the frame changed). A down and up at the Gallery icon's centre, in device pixels (444, 2397),
  opened `com.android.gallery3d`. `GoBack` and `GoHome` brought the launcher back.
- **Not verified:** the app's stop path when the panel is hidden (only the harness was seen
  going from 2 threads back to 1); `emulator_stream` set to `"grpc"` or `"screencap"` in the
  app, and the `"auto"` fallback for an emulator without a token (only the parsing is tested);
  a landscape screen.
- **Before this change a Rusty Studio-started headless emulator had no gRPC at all.** It was booted with
  `-grpc-use-token` but no `-grpc <port>`, so it started no gRPC server and wrote no discovery
  file. Fixed on main in 1605d48 (`-grpc <console port + 3000>`; the discovery reader accepts
  `pid_<pid>.ini` and `pid_<pid>_info.ini`).
- **New crates** (all from crates.io, for `kiln-emu` only): `h2` 0.4.21 (MIT), `tokio-util`
  0.7.20 (MIT), `prost` and `prost-derive` 0.14.6 (Apache-2.0). `tokio` 1.54.2 (MIT) was already
  in the lockfile for gpui's web target and is now built on macOS too. `http` and `bytes` were
  already built for gpui. No protoc and no build script: the seven messages Rusty Studio uses are declared
  with `prost` derives, using the field numbers of the SDK's `emulator_controller.proto`, which
  is not copied into the repo.

### Rusty Studio's own memory

| Measure | Before | After | Spec target |
|---|---|---|---|
| App, project open, idle (release) | 100–102 MB RSS, 80–81 MB footprint | 105–109 MB RSS; footprint 80–86 MB, or 182–188 MB in some samples | ≤ 150 MB |
| App, project open, idle, after the Android features (Rusty Studio.app from `060139b`, multi fixture, 40 s) | n/a | 104 MB RSS; footprint 171–172 MB, flat | ≤ 150 MB (RSS; footprint is over) |
| App, during build, run and logcat streaming | 104–110 MB RSS | 105–107 MB RSS | ≤ 300 MB (20 files, logcat) |
| Logcat console ring, full | 46.1 MB (200,000 `Entry`) | 17.5 MB footprint, 16 MB live (103k rows) | ≤ 16 MB per device |
| CLI (`rusty build` or `rusty run`) | 2.8–3.0 MB peak footprint | same | n/a |
| Gradle daemon Rusty Studio started, idle | stays until Gradle's 3 h default | set to stop after 15 idle minutes (expiry seen only with a 30 s setting) | stopped after 15 min |

- **Idle "before" vs "after".** "Before" is the first release build, which drew no text. "After"
  draws text, which costs about 5–9 MB.
- **The app is under budget.** Of its 82 MB of dirty memory, the window's triple-buffered IOSurfaces
  are 40 MB and Rusty Studio's own heap is about 14 MB.
- **Footprint swings between about 80 and 188 MB** from one sample to the next. One `footprint`
  report attributed the extra 100 MB to reclaimable graphics memory, which macOS takes back under
  pressure. That explanation rests on a single sample; it is an inference, not a measurement. At
  188 MB the app would be over the 150 MB idle target, so this needs a longer look.
- **CLI max RSS reads 114–140 MB** under `time -l`. I didn't attribute it: it may count shared
  libraries or the children `rusty` waits on. The CLI's own sampled footprint is 2.8–3.0 MB.

### Process family (warm, after a run)

| Process | RSS | Footprint |
|---|---|---|
| Gradle daemon (`-Xmx4g` from `~/.gradle/gradle.properties`, untouched) | 878 MB | 848 MB |
| Kotlin compile daemon | 414 MB | 391 MB |
| Emulator, headless (qemu) | 1.8–4.1 GB | 2.1–4.5 GB (4.5 GB is the ledger's figure for the Rusty Studio-started one) |
| Rusty Studio app | 105–109 MB | 80–86 MB (182–188 MB in some samples) |

### Times

| Step | Cold | Warm |
|---|---|---|
| Emulator boot, headless, read-only | 23.2 s by hand, 30 s through `rusty emulator start` | n/a |
| `rusty build` (Gradle time) | 10.8 s: new daemon, configuration cache stored, build cache already warm | 0.59–0.74 s no-op, configuration cache reused |
| One-line Kotlin edit (kiln-android engineer) | 3.8 s, Kotlin daemon cold | 1.3–2.0 s |
| `rusty run` wall time | 4.4 s: build 1.25 s, install, launch | 4.2 s, install skipped |
| Install | 0.17 s | skipped (hash match) |
| `am start -W -S` TotalTime | 545–1,438 ms across runs, all COLD starts | same |
| App: start to `KilnHello: onCreate` in its console | 6 s | n/a |

- **A truly cold build was not measured.** The local build cache was already warm, and 21 tasks
  came from it.
- **Warm no-op vs the spec.** The spec measured 0.38–0.42 s with plain gradlew. Rusty Studio's figure adds
  the init script and output parsing.

### Many projects: kotlin-lsp, one server or several

Phase 1 of "many projects open at once", measured on 2026-12-15 with kotlin-lsp 271.3588.0 and
`crates/kiln-lsp/examples/multiroot.rs`. Scratch copies: `ha`, `hb`, `he` and `hx` of
fixtures/hello (same package and class names), `mc` of fixtures/multi, `nd` from `rusty new`
(Views). `he` runs the Gradle 8.14.3 wrapper instead of 9.0.0. Only AGP 8.13.0 and Kotlin 2.2.20
are in the Gradle cache, so no project uses another Kotlin or AGP. `hx` has a syntax error in
app/build.gradle.kts. Every server ran with Rusty Studio's `-Xmx1536m` (IJ_JAVA_OPTIONS) and the project
JDK (Studio JBR 21). Memory was read after `jcmd GC.run` and 3 s. A folder counts as ready once
go-to-definition of `MainActivity`, from a second file in its package, lands in its own project.

**Folders added after `initialize` are ignored.** kotlin-lsp advertises
`workspace.workspaceFolders {supported, changeNotifications}`, but its log says "Notification
handler for workspace/didChangeWorkspaceFolders is not found". Folders added that way never ran
a Gradle import, and definition never resolved in 300 s. Removing folders the same way changed
nothing (footprint 731 MB before, 764 MB after). Folders listed in `initialize` all import, one
after another. So "add a folder when a window opens" is not possible with this server; sharing
means restarting the server with the new folder list.

| One server, folders in `initialize` | Folders ready | RSS | Footprint | Heap used |
|---|---|---|---|---|
| 1 (`ha`), cold | 9.5 s | 1,288 MB | 580 MB | 155 MB |
| 2 (`ha hb`), cold | 11.4, 15.6 s | 1,264 MB | 610 MB | 116 MB |
| 5 (`ha hb mc he hx`), cold | 4.7, 16.8, 21.9, 34.1 s; `hx` never | 658 MB | 772 MB | 106 MB |
| 4 (`ha hb mc he`), warm restart | 19.0, 19.0, 28.2, 28.2 s | 1,397 MB | 706 MB | 99 MB |
| 3 (`ha hb mc`), warm restart | 28.8, 41.4, 41.4 s | 1,266 MB | 624 MB | 122 MB |
| 1 (`ha`), warm restart | 1.1 s | 682 MB | 468 MB | 141 MB |

| Two servers, one project each, cold | Ready | RSS | Footprint | Heap used |
|---|---|---|---|---|
| `ha` | 1.0 s (import settled 14.1 s) | 691 MB | 581 MB | 95 MB |
| `nd` | 2.1 s (import settled 37.9 s) | 994 MB | 730 MB | 148 MB |
| Both | | 1,685 MB | 1,311 MB | |

- **Memory.** Each extra folder in one server added about 30–50 MB of footprint (580 → 610 → 772
  MB for 1, 2 and 5 folders). A second server costs a whole server (581 + 730 MB). RSS after a
  GC swings by hundreds of MB between runs of the same setup (the JVM returns pages lazily), so
  footprint is the figure to compare. Heap used stayed at 100–160 MB in every run, far under the
  1.5 GB cap.
- **Isolation held for folders given at `initialize`.** In every project, completion of `Only`
  offered only its own `Only<TAG>`, and definition of `MainActivity` (the same class name in `ha`,
  `hb` and `he`) landed in its own project.
- **A broken import did not poison the others.** `hx` never resolved and got no diagnostics; the
  four other projects in the same server resolved and stayed isolated.
- **Dropping a folder frees memory only by restarting.** A warm restart with 4 folders: 706 MB
  footprint; with 3: 624 MB. There is no runtime removal (see above).
- **Switching versus restarting.** Swapping one folder for another in a running server is not
  possible (added folders are ignored). A warm restart of one project's own server answered
  definition in 1.1 s. A warm restart with every folder re-imports all of them: 19–28 s for 4
  folders and 29–41 s for 3, before the last one answers.
- **Gradle daemons.** A server imports its folders one at a time, so one server started one daemon
  per Gradle version (two for `ha hb mc he hx`: 9.0.0 and 8.14.3). Two servers on the same Gradle
  version shared one daemon. Every daemon the probe caused was stopped by pid (pids.txt in the
  branch's worktree).
- **jdtls, quick check.** One server, two plain Java folders: footprint 611 MB with one, 624 MB with
  two (RSS 694 and 418 MB). Diagnostics arrived for a file in each folder. Whether jdtls imported
  the second folder as a full project, rather than only opening the file, was not checked.
- Not measured: first-diagnostics times for the `initialize` runs (the probe timed definition),
  and RSS figures stable enough to compare.
- Decided by the owner (D12): one server per project with a live cap (the focused window and one more; a background window's servers stop
  after 2 unused minutes).

### Many projects: windows, budgets and a live run

One window per project in one process (architecture.md, App). Live on 2026-12-15, a debug build
with its own support folder (`KILN_SUPPORT_DIR`), on synced scratch copies of the fixtures
(`ha`, `hb`, `he` hello, `mc` multi, `nd` from `rusty new`). Each project after the first was
handed over by a second launch of the app (single instance), 15 s apart:

| Windows | Rusty Studio RSS | Rusty Studio footprint |
|---|---|---|
| 1 | 109 MB | 47 MB |
| 2 | 108 MB | 73 MB |
| 3 | 113 MB | 104 MB |
| 4 | 116 MB | 129 MB |
| 5 | 119 MB | 155 MB |

- **Idle project budget (≤ 20 MB of Rusty Studio's own memory): met on RSS, missed on footprint.** RSS
  grows 2–3 MB per window. Footprint grows about 26 MB per window, and most of it is the
  window's drawing surfaces: with five windows, `footprint` lists 99 MB of IOSurface and 29 MB of
  graphics memory. A debug build; a release build was not measured. The surfaces scale with
  the window's size and the display's scale, not the project.
- **Reopening a synced project: 49–55 ms** in `open_project` (model read, file tree built), for
  each of the five windows restored at launch (budget 300 ms). Not included: creating the
  window, the first frame, and the services (environment, MCP server, index) coming up after.
- **No JVM at open.** Opening the five projects started five index children (Rust) and no JVM. On
  the restore run before the fix below, every restored window's visible tab started its own
  kotlin-lsp (five at once, for about 20 s, all stopped at quit). Since that fix only the focused
  window starts servers. The rerun (launched the same way, from a shell) started none; why no
  window counted as focused was not checked, and a server starting once a window is focused
  was not seen live (a unit test covers the wait in `Lsp`, not the window's focus state).
- **Hand-off and focus:** a second launch with an open project's path brought its window forward;
  five projects made five windows, never a replacement.
- **MCP routing:** a forwarded read (`diagnostics`) over the app's kiln.sock reached the right
  window for each of the five projects; a sixth project, not open, got "… is not open in Rusty Studio".
- **Quit:** each window stopped its own index child and servers by pid. Afterwards the ledger
  held only persistent entries (the emulator, Gradle daemons), and `windows.json` listed the
  five projects. The next plain launch reopened all five.
- Not seen on screen: switching windows, per-window servers, index and console, closing one
  window while another stays, servers and daemons stopping per window. A gpui test covers the
  last three (three windows, a fake language server each, one ledger).

### G0, the editor at scale, and G5, the index (P6a)

Release build, Apple-silicon Mac. The window was on a 75 Hz external display. Another agent's
Gradle builds (gate G6) ran at the same time.
- Headless 10k figures: the median of 5 runs. Runs 4 and 5 were added because run 1 was an
  outlier (reparse p99 10.6 ms, Replace All 123 ms).
- Other figures: the median of 3 runs. Each run gives a p50 or p99, and the table shows the median
  of those.
- Figures marked "one run" were taken once.

The files come from `scripts/bench.py`:
- 10,000 lines of Kotlin (331 KB), the spec's G0 size;
- 50,000 lines (1.67 MB), the brief's scale case, which the spec does not name;
- one 100 KB line, past the spec's 64 KB line limit.

| Measure | 10k lines | 50k lines | 100 KB line | Spec target |
|---|---|---|---|---|
| Highlighting | on | off (over the 1 MB limit) | off (large-file mode, new) | off over 16 MB or with a line over 64 KB |
| Open: read + parse + first rows (model only) | 41.8 ms (25–68 by run; parse 40.9) | 1.6 ms | 0.6 ms | first paint ≤ 50 ms (10k) |
| Memory added by the open file | +14.3 MB RSS (mostly the tree) | +3.1 MB | +0.6 MB | n/a |
| Reparse per keystroke | p95 0.21 ms | none | none | p95 ≤ 5 ms (10k) |
| Keystroke handler, in the window | p50 1.15, p99 2.05 ms | p99 0.06 ms | p99 0.07 ms | ≤ 2 ms main-thread work per key (10k) |
| Keystroke handler + its frame (CPU draw and present) | p50 3.8, p99 7.6 ms | p50 2.9, p99 5.3 ms | p50 6.9, p99 11.3 ms | p99 ≤ 16 ms keystroke to pixels |
| Same, 10k, no flood (one run) | p50 5.0, p99 6.6 ms | | | |
| Page jump + its frame | p99 8.3 ms | p99 6.3 ms | p99 5.4 ms | n/a |
| Scroll, model only (spans and text of 40 rows) | p99 0.14 ms per page | p99 0.03 ms | n/a | n/a |
| Find all `count` (plain) | 0.4 ms, 5,994 matches | 1.5 ms, 29,997 | n/a | n/a |
| Replace All `count`, then reparse | 38.6 ms (5,994 edits) | 41 ms (29,997 edits) | n/a | n/a |
| Undo of that Replace All | 36.3 ms | 39 ms | n/a | n/a |
| Save (temp file, fsync, rename) | 13.8 ms | 9.7 ms | 9.1 ms | n/a |

**Fixed: every keystroke reparsed the whole file.**
- The highlighter parsed from scratch after every edit.
- On the 10k file that is the open's parse time, 25–65 ms per key. This is inferred: the pre-fix
  build was not benchmarked per key.
- The targets are a reparse p95 ≤ 5 ms and ≤ 2 ms of main-thread work per key.
- `Buffer::record` is the one hook that splice, undo and redo share. It now also logs a
  tree-sitter `InputEdit`. The editor applies those to the old tree and reparses incrementally,
  in 0.2 ms.
- Tested after typing at several cursors, undo, redo, Replace All, reload and a replaced
  selection. The edited old tree lines up with the new text, and the reparsed tree equals a
  fresh parse. A wrong byte or row in the edit fails the test.

**Fixed: no line-length limit.**
- On the 100 KB line every keystroke cost 11.6 ms before any drawing: 3 ms reparse and 8.4 ms of
  query spans over the line (one run).
- The spec's large-file mode now applies to a file with a line over 64 KB. It opens without
  highlighting (tested).
- Two gaps remain:
  - The check runs at open only, so pasting such a line into a highlighted file brings the cost
    back.
  - The language server still attaches, although the spec's large-file mode excludes it.

**G0 verdict: the CPU-side figures pass, but the gate itself is not shown.**
- Handler plus frame is p99 7.6 ms on 10k lines under the flood. That leaves 8.4 ms for the
  vsync wait and the GPU, whose real share was not measured. At 75 Hz the wait alone can reach
  13.3 ms, so p99 ≤ 16 ms is plausible but unproven.
- The ≤ 2 ms main-thread budget is missed:
  - The handler alone is p99 2.03, 2.50 and 2.05 ms in the three runs: at the line or over it.
  - gpui's draw and present of the whole window adds 1.2–5 ms per frame. That cost is the same
    with or without the flood and with or without highlighting, so it is gpui's and the window's,
    not the editor model's.

**The 10k handler is bimodal.**
- Two of five windowed runs had p50 about 0.35 ms, and three had 1.2–1.35 ms (counting a first
  trial run and the no-flood run).
- The same work takes 0.18–0.29 ms headless.
- The cause is not verified. A low CPU clock between keys 50 ms apart is a guess.

**Open is near the 50 ms line.**
- It took 25–68 ms by run, before the first frame's paint, and the parse runs on the main thread.
- The spec's background parse would take it off the main thread. It is not built.

**50k lines are not highlighted.**
- The editor's limit is 1 MB, not the spec's 16 MB.
- With the limit raised (one run), the 50k file opened in 210 ms (207 ms of parse) and took
  +68 MB. The tree is about 40 bytes per source byte. Typing still cost p99 2.0 ms per key.
- At 16 MB that would mean seconds to open and a tree of about 650 MB, so the limit is 1 MB.
  **Approved by the owner** ("approve … the 1 MB limit"): larger files open as plain text.

**Replace All keeps at most 100,000 matches** (`find::MAX`).
- No run reached that limit: all 73,329 matches of `e` in the 50k file were kept.
- A file with more matches would be replaced only in part, and nothing would say so.

**Search with the find bar open** runs the query over the whole buffer again on each keystroke,
about 0.4 ms on the 10k file. No change is needed at this size.

**How it was measured.**
- `kiln-app --bench-editor <file>` (new) runs the editor's own code without a window: open, parse,
  500 keystrokes mid-file with a newline every 25, scrolling page by page, find, Replace All,
  undo, redo, and a save to a temp file beside the original.
- `GPUI_MEASUREMENTS=1 KILN_MOCK_LOGCAT_RATE=10000 kiln-app --project <dir> --mock ok --run
  --bench-type <file>` (new) uses the real window, where `<dir>` holds a `settings.gradle.kts`
  and the file:
  - The mock build ends in the Logcat console, which stays visible and follows the tail.
  - The flood comes from an in-process mock, not a child's pipe. It is nominally 10,000 lines/s;
    100,000 lines reached the console in 10.6 s, about 9,400 per second.
  - The bench types 300 keys through the editor's input handler, then makes 300 page jumps,
    50 ms apart. It prints each handler's time, and gpui prints each frame's CPU draw and
    present time.
  - `scripts/bench.py pair <log>` pairs each step with the frame after it.
- `scripts/bench.py` also generates the test files.

**Not measured.**
- Input timestamp to the Metal present time. gpui's `profiler` feature measures it but needs
  `hdrhistogram`, which is not in the offline registry, so the vsync wait and GPU time are not in
  the figures.
- Real key events. Synthetic events need a permission this session lacks, so the keys enter
  through the editor's input handler.
- gpui churn per month.

**G5, the Rust symbol index (`kiln-index`, `rusty index bench|agree`).**
- **Profile.** Release build of `rusty` (`cargo build --release -p kiln-cli`) in the index
  branch's own target folder. The team rule is debug builds only, so this is a stated deviation:
  debug times are about 5–10× slower and would not say anything about the targets. Apple-silicon
  Mac; other sessions may have been building at the same time, so the times are indicative.
- **Inputs.**
  - `fixtures/multi` and `fixtures/convention`, unsynced: convention source roots plus
    android.jar (android-36, declarations only);
  - a generated 50-module tree of 10,000 Kotlin files (`scripts/bench.py tree <dir> 10000`,
    39 MB). It is Kotlin only; no Java tree was generated;
  - a synthetic library unit of 1,000,000 symbols (`rusty index bench --synthetic 1000000`).
- **Runs.** 10k tree and 1M: 3 runs each, ranges shown. Fixtures: one run each.

| Target (spec G5) | Measured | Verdict |
|---|---|---|
| About 32 MB resident per 10k files; over 64 MB per project fails | 10k tree with android.jar (258,665 symbols), the `rusty index serve` child (1.2 MB idle before open). Opened warm from the cache: footprint 22.5 MB, RSS 30.5 MB. Opened cold (it parsed the 10k files): footprint 19.9–20.5 MB, RSS about 95 MB. Tables' heap 22.9 MB | pass on footprint and on warm RSS; RSS after a cold index is over the line |
| Cold index of 10k files ≤ 20 s | 0.46–0.62 s (10k files parsed in 0.41–0.56 s on 10 worker threads, 12 cores) | pass |
| android.jar ≤ 3 s | 62–71 ms (97,937 symbols) | pass |
| Completion over 1M symbols, p99 ≤ 30 ms | p99 8.2–8.5 ms, p50 0.89–0.93 ms, max 10–24 ms; 1-character prefixes p99 8.6–9.0 ms | pass |
| Definition agrees with kotlin-lsp ≥ 90% on the large app | 95% first answer, 96% any answer (220 and 221 of 231 Kotlin references); `fixtures/multi` alone: 19 and 20 of 21 | ≥ 90% on a 231-reference sample; the large app was not measured |

Other figures:
- Warm start (nothing changed): 88–103 ms on the 10k tree, 5 ms on each fixture.
- Completion on the 10k tree (limit 50): p50 0.52–0.56 ms, p99 1.69–1.77 ms. Through the child,
  JSON included: p99 about 1.9 ms. Fixtures: p99 0.34–0.38 ms.
- Definition by name on the 10k tree: p50 about 0.35 ms, p99 0.62–0.73 ms; 300 of 300 found their
  own declaration. Definition at a position (the agreement run): p50 0.32 ms, p99 1.46 ms.
- 1M table: built and sorted in 0.40–0.44 s, 66.7 MB heap (the 1M figure is a stress case for
  the query, not a project).
- RSS against footprint. After a cold index the child's RSS is about 95 MB and its footprint
  20 MB. A new child that opens the same project warm has RSS 30.5 MB and footprint 22.5 MB
  (two runs, the same both times). So the extra RSS comes from the cold parse: memory the 10
  parse workers used and freed. Footprint does not count it, and macOS reclaims it under
  pressure. Why the allocator keeps it mapped was not investigated. An app that wants RSS under
  64 MB after a cold index can restart the child once the cache is written: a warm open takes
  about 0.1 s.

Definition agreement:
- Setup:
  - a scratch copy of `fixtures/multi`, offline (`gradle.startParameter.isOffline = true`),
    synced with `rusty sync --offline`, `rusty deps --offline`, and built with
    `rusty build --offline`;
  - kotlin-lsp from `~/Library/Caches/kiln/servers`, started through `kiln-lsp` under a scratch
    ledger;
  - every identifier reference in the sources that is not a declaration name, a keyword, or a
    package or import line, asked of both. The index's answer is compared with kotlin-lsp's
    file and line for sources, and by class for jars.
- The sample is small. `fixtures/multi` alone has 24 references (21 that kotlin-lsp answers), so
  three files were added to the scratch copy only:
  - `NotesActivity.kt` (107 references, Kotlin), written before the resolution work and then
    used while developing it, so it is not independent;
  - `Tally.java` (55 references). kotlin-lsp answers nothing in Java files, so Java is not compared
    (jdtls would be the reference; not done);
  - `TimerScreen.kt` (103 references), written after that work by the same author, who knew
    what the index resolves, and measured as it was:
    96 of 101 agreed. The 5 misses were the probe's own errors (`text` answered with
    `TextView.getText` in the same class file; the `L` of `0L` taken as a name). After the probe
    was fixed: 101 of 101. The index was not changed in between.
- Final run: 283 references, 231 that kotlin-lsp answers; 220 agree on the first answer (95%),
  221 on any answer (96%). The rest:
  - members of built-in Kotlin collections (`size`, `add`): built-ins have no class file;
  - call chains with no declared type (`prefs.edit().putInt`, `makeText(...).show()`);
  - a named argument (`separator =`);
  - `T::class.java`;
  - an implicit receiver inside `apply { }`.
- Before the second round of work the same harness gave 82% on the first answer and 88% on any
  answer (130 references; locals, inherited members and getter properties were not resolved).
- kotlin-lsp was ready 19–53 s after start and was shut down by the probe each time. The sync and
  builds used a Gradle daemon that was already running and that this work did not start. The
  first `rusty build --offline` of the scratch copy started a Kotlin compile daemon. Rusty Studio recorded
  it in the ledger as KotlinDaemon; it was left for the lead to stop.

What the index does:
- Declarations come from tree-sitter for Kotlin and Java sources.
- Library declarations come from the class files' declaration data only: constant pool, access
  flags, supertypes, names, descriptors and `Signature`. Code attributes are skipped by their
  length, never read, and javap is never run. **Approved by the owner** for android.jar and all
  library jars, under the no-decompiling rule.
- Storage is one string arena per unit and fixed-size symbol rows. Name lookups use sorted
  8-byte prefix keys plus a camel-hump key. The cache holds one file per project's sources and
  one per jar (by path, size and mtime), so projects share jar tables.

Deviations from the spec's G5 design:
- No SQLite and no class-file or protobuf crate: the stores are flat binary files and the jar
  reader is the index's own (zip over `miniz_oxide`, already a dependency of the workspace).
- **No Kotlin metadata.** What that loses, for library Kotlin:
  - properties appear as `getX`/`setX` and extension receivers as the first parameter;
  - typealiases and `internal` name mangling are not known;
  - `@JvmName` facades stay classes;
  - nullability is unknown;
  - a facade's private statics are kept, because Kotlin's `@InlineOnly` functions (`apply`,
    `let`, `println`) compile to them. They are marked `private` and rank last in completion,
    and they cannot be told apart from top-level functions that really are private.

  File facades are recognised by name (`FooKt`, and multi-file parts `FooKt__Bar`), and their
  members become top-level declarations of the package. Kotlin's built-in classes (`Int`,
  `String`, `List`, …) are added by name for kotlin-stdlib, without members.
- tree-sitter-kotlin-ng 1.1 rejects a class body closed on the same line as its last member
  (`interface I { fun a() }`) and can turn a whole file into an ERROR node. The parser retries
  with `" }"` changed to `";}"` (same length, so offsets hold), and also walks ERROR nodes.

## Gaps against the spec's v1

Updated 2026-12-15 against main.

- **Built:**
  - **M1:** supervisor and ledger; headless build, run and logcat through the CLI and MCP;
    tracing; fake adb and fake gradlew for tests; MCP `open_file` and `show_diff` (20 tools);
    one Rusty Studio per user (`flock` plus `kiln.sock`, `rusty open <path>`); the click-to-approve card
    for side effects not covered by flags.
  - **M2:** the editor (rope buffer, atomic save, tree-sitter highlighting with incremental
    reparse, undo with coalescing, multi-cursor, find and replace, project search), crash
    journal, session restore, `settings.json`, VS Code theme import, draggable docks, the
    integrated terminal.
  - **M3–M6:** the LSP client with kotlin-lsp and jdtls (downloaded on consent, checksummed);
    the Rust symbol index (`kiln-index`, `rusty index`, G5 measured) wired into the app: a child
    per project, completion while no server is ready (badged `index`), definition fallback,
    ⇧⌘O outline and ⌘T symbols pickers, restarted warm after a cold index to drop RSS from about
    95 to 30 MB; Git through the git CLI
    (status, gutter, stage, unstage, commit, branch switch; never push).
  - **M0 gates:** G0 measured (not a full pass: the 2 ms key budget is missed, keystroke to
    pixels not measured); G1 measured; G5 measured and met on fixtures; G6 passed on AGP 8 and 9;
    a clean G2 runs last.
- **Not built:**
  - NDK and C++ (Q2).
  - Notarisation and Sparkle (needs a Developer ID certificate).
  - Kotlin metadata in the index; members of Kotlin built-ins; call-chain inference.

## Decisions and questions for the owner

Each of these is recorded in `docs/decisions.md`, with the safer default chosen.

1. **D5, JDK. Decided: use Android Studio's JBR 21.** `java_home -v 21` silently returns JDK 17
   on this Mac. Rusty Studio now takes Studio's bundled JBR 21 before falling back to 17, and the fixture
   builds with it (11.6 s with a new daemon).
2. **D8, logcat ring. Decided by the owner: keep.** The spec's 200,000 entries and ≤ 16 MB can't
   both hold with real lines of about 110 bytes. Memory wins, which keeps about 100k lines.
3. **D3, crates.** The spec says one crate until compile times force a split. The team brief said
   to split by crate, and I followed the brief.
4. **D2, async runtime.** No tokio: std threads and channels are enough for this slice. One
   exception, for Q1: `kiln-emu` runs a current-thread tokio runtime per Running Devices stream.
5. **D7, daemon idle stop.** Rusty Studio uses Gradle's own idle timeout rather than a Rusty Studio timer, so it
   never stops a daemon that a terminal build is using.
6. **D1, shaders.** gpui uses `runtime_shaders`, because Xcode's Metal Toolchain isn't installed.
   It wasn't installed because that's outside the approved installs.
7. **Q1, embedded emulator. Decided by the owner: build gRPC if it is faster. It is.** Running
   Devices streams the emulator's gRPC `streamScreenshot` and sends taps, drags and keys with
   `sendMouse` and `sendKey`, and falls back to `screencap` over adb. The setting is
   `emulator_stream`, default `"auto"`. Measured on one emulator (see "Q1, Running Devices"
   below): about 18 fps while animating against about 2, and key to changed frame at a p50 of
   about 150 ms against about 1.3 s. tokio runs only inside `kiln-emu` (D2 exception).
8. **Q2, NDK and C++.** Not built; the spec gives it no release.
9. **Q3, SDK installs.** `sdkmanager` installs and updates, with Rusty Studio showing each licence; the
   Android CLI 1.1 writes licence files itself, so it is used only for uninstall.
10. **Highlight limit. Decided by the owner: 1 MB.** Tree-sitter highlighting stops at 1 MB (the
    spec said 16 MB); larger files open as plain text. A 50k-line file would take seconds and
    about 650 MB of tree at 16 MB.
11. **Symbol index and android.jar. Decided by the owner: declarations only.** The index reads
    class files' declaration metadata (names, descriptors, `Signature`), never Code attributes,
    never javap.
12. **Compose previews. Decided by the owner: light previews, after multi-project and G2.** The
    spec keeps Compose preview after v3; the owner pulled a light form forward: PNGs rendered out
    of process by `android preview` on save, shown in the right panel, no layoutlib in Rusty Studio.
    Queued in docs/backlog.md behind a feasibility check.
13. **Distribution.** A DMG for other Macs needs a Developer ID Application certificate and a
    notary profile to pass Gatekeeper; this Mac has only Apple Development and Distribution.

## Process hygiene

- During the G2 runs the review session ran `./gradlew --stop` once in its scratch project. That
  stops every daemon of that Gradle version, and it took down Gradle 9.0.0 daemon 17033, which a
  Rusty Studio agent had started. The review session has since stopped only pids it started; affected
  agent runs were re-run.

Processes this team started were stopped by pid:
- the Gradle daemon, with `rusty daemons stop`; the Kotlin daemon was already gone right after;
- before the cold-build measurement, the Gradle daemons then in the ledger, with `rusty daemons
  stop`, and a Kotlin daemon that a team build had started (per the kiln-android engineer), by pid;
- the hand-started emulator, with `adb -s <serial> emu kill`, and the Rusty Studio-started one with
  `rusty emulator stop`;
- the app and its logcat children, which exit with the app.

At the end, `pgrep -fl 'GradleDaemon|KotlinCompileDaemon|qemu-system|kiln-app|logcat -v epoch'`
printed nothing, the ledger was empty, and no `mcp.json` was left. A broader sweep (emulator
helpers, `netsimd`, `rusty`, gradle, kotlin and the scratch probes) found none of ours. The adb
server still runs; it was started before this work began and was left alone.

Machine changes: rustup from Homebrew and the stable arm64 toolchain, nothing else installed.
Builds wrote to the shared `~/.gradle` caches and daemon registry. No Gradle or Kotlin daemon was
running when the work started. Rusty Studio's own state is in
`~/Library/Application Support/Kiln/` (the ledger and its lock) and in
`~/Library/Caches/Kiln/` (the init script and build logs).
