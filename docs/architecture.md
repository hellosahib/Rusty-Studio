# Rusty Studio architecture (v1 vertical slice)

Rusty Studio is a native Rust shell over the Android toolchain. Every heavy piece (gradlew, the Gradle
and Kotlin daemons, adb logcat, the emulator) is a supervised child process; nothing JVM-based
runs in Rusty Studio's address space. This document is the contract between the crates. The public
signatures live in each crate's `lib.rs`; change them only through the tech lead.

## Crates and dependencies

```
kiln-proc     supervisor, ledger, stop ladders, memory, single instance (no Rusty Studio deps)
kiln-trace    init script, KILN-TASK parsing, Chrome-trace writer (no Rusty Studio deps)
kiln-android  env (SDK, JDK), project, sync (model), build, testrun, lint, adb + adbsock,
              logcat, emulator, avd, device, delta, pairing, sdk, signing, res, xml, ops
                                                                          -> proc, trace
kiln-debug    JDWP client: breakpoints, step, frames, locals              (no Rusty Studio deps)
kiln-lsp      LSP client over stdio, fake server, jdtls/kotlin-lsp hosting,
              verified downloads into ~/Library/Caches/kiln/servers   -> proc
kiln-mcp      MCP over stdio and loopback HTTP                            -> android, proc, trace
kiln-git      Git through the git CLI: status, hunks, stage, commit, switch (no Rusty Studio deps)
kiln-index    symbol index: tree-sitter Kotlin/Java, class-file reader, on-disk cache,
              completion, definition, outline; the `rusty index serve` child   -> android, proc
kiln-emu      emulator gRPC: streamScreenshot frames, sendMouse/sendKey; the only tokio user
                                                                          (no Rusty Studio deps)
kiln-cli      the `rusty` binary                                           -> android, debug, git, index, lsp, mcp, proc, trace
kiln-app      the `kiln-app` binary (gpui)                                -> android, emu, mcp, proc
```

No async runtime. Children are driven with `std::process` and one reader thread per pipe;
results reach the UI over channels. A tokio runtime would add threads and memory for nothing
this slice needs (see `docs/decisions.md`). The one exception is `kiln-emu`: a current-thread
runtime on one thread per Running Devices stream, behind std types (D2 exception).

## Process model (`kiln-proc`)

- `Supervisor::spawn(kind, cmd)` makes the child lead its own process group
  (`CommandExt::process_group(0)`), pipes stdin so the child sees EOF if Rusty Studio dies, and writes the
  ledger entry before returning.
- Ledger: `~/Library/Application Support/Kiln/ledger.json`, a JSON array of `Entry {kind, pid,
  start_time, exe, argv, cwd, owner}`. `start_time` comes from `proc_pidinfo(PROC_PIDTBSDINFO)`.
  Every read-modify-write holds `flock` on the file, because the CLI, the app and `rusty mcp` share
  it.
- On `open`, entries that still match a live `(pid, start_time)` and whose owner is dead are
  reaped: persistent kinds (GradleDaemon, KotlinDaemon, Emulator) are adopted by the new owner,
  everything else is stopped. Entries that do not match are dropped. A pid alone never proves
  ownership.
- Stop ladders: gradlew SIGINT, 10 s, SIGKILL; others SIGTERM, 3 s, SIGKILL; signals go to the
  process group when the pid leads one.
- Single instance (`kiln_proc::instance`): the primary holds a non-blocking `flock` on
  `~/Library/Application Support/Kiln/lock` for its lifetime and serves `kiln.sock` (0600, peers
  of another uid dropped). Requests are one JSON line each: `{ping}`, `{open: path}`,
  `{mcp: msg, project, allow}`. Only the lock holder replaces a stale socket, and only after a
  connect to it fails. `rusty mcp` forwards tool calls to the running app when it has the same
  project open; the client's `--allow-*` flags must allow a call first (a refusal there stays a
  refusal, nobody is asked), then the app's own gate: its flags or the user's click. So
  forwarding never relaxes a gate. With no app the call runs in-process under the flags alone.
  With an app running that has another project (or none) open, reads run in-process but a side
  effect is refused ("open this project in Rusty Studio, or quit Rusty Studio"), so nothing acts without a click
  while Rusty Studio is on screen. The app (`kiln-app/src/instance.rs`) acquires on a plain launch (only
  `--project`, `--nav`, `--appearance`); a second plain launch hands over its `--project` (or
  pings) and exits 0, and `rusty <path>` / `rusty open <path>` do the same from the CLI ("no Rusty Studio
  running", exit 1, without an app). The project's window comes to the front, or a new window
  opens for it (the start screen's window is reused); nothing open is replaced. A forwarded MCP
  call goes to the window whose project is the call's `--project` (`instance::FORWARD`, one
  entry per open project); a project with no window gets the "not open" refusal above. Scripted runs (any other flag) stay out of it, so checks can run
  beside a user's Rusty Studio.
- Gradle daemons leave gradlew's process group. The init script prints `KILN-DAEMON <pid>`; when
  the same build printed "Starting a Gradle Daemon", Rusty Studio adopts that pid. A Kotlin compile daemon
  is adopted when a `KotlinCompileDaemon` pid appears during a build that was not there before it.
  Rusty Studio stops daemons only by ledger pid, never with `gradlew --stop`.
- Memory: `footprint(pid)` (phys_footprint via `proc_pid_rusage`) and `rss(pid)`.
- `Kind::Indexer` is the symbol index child (`rusty index serve`). It is not persistent: it is
  stopped with its owner, and it exits on its own when stdin closes.

## Symbol index (`kiln-index`)

- Sources: tree-sitter Kotlin (kotlin-ng) and Java. Each declaration keeps package, container,
  kind, visibility, signature text (to the body, 200 bytes at most), receiver (extensions) or
  supertypes (classes), file and range.
- Libraries: jars and AARs (`classes.jar`, `libs/*.jar`). Only the class files' declaration data
  is read: constant pool, access flags, this/super/interfaces, fields, methods, `Signature`.
  Code attributes are skipped by length, never decoded; there is no disassembler. No Kotlin
  metadata: `*Kt` facades are recognised by name. A malformed or missing jar is skipped and
  reported in `errors`.
- Tables (`table.rs`): one string arena per unit and u32 ids; symbol rows sorted by an 8-byte
  lowercase name key and by a camel-hump key, plus an unsorted tail for recent edits. Unit 0 is
  the project's sources; each jar is its own unit.
- Cache: `~/Library/Caches/kiln/index/<hash of roots>/sources.bin` (files by mtime and size) and
  `~/Library/Caches/kiln/index/jars/<hash of path, size, mtime>.bin`, shared across projects.
  Written to a temp file and renamed; a corrupt file is treated as absent.
- Inputs (`project::options`): with a synced model, every source set's roots, generated sources,
  the boot classpath and `.kiln/deps-*.json` artifacts; otherwise `src/<set>/java|kotlin` and the
  android.jar of the highest `compileSdk`.
- Queries: completion by prefix and camel humps, definition by name from a file (imports, the
  file, its package, star imports, default imports) or at a position (adds locals and parameters,
  inherited members, `super.`), outline, workspace symbols. Every answer has `source: "index"`.
- Child: `rusty index serve`, line-delimited JSON on stdio (`serve.rs`). `serve::Client::spawn`
  starts it through the Supervisor as `Kind::Indexer`. The child is a subcommand of `rusty`, not
  a separate binary, because the bundle already ships and signs `rusty`.

## Environment (`kiln-android::env`)

- SDK: `local.properties` `sdk.dir`, then `ANDROID_HOME`/`ANDROID_SDK_ROOT`, then
  `~/Library/Android/sdk`.
- Gradle's JDK, first hit wins: `gradle/gradle-daemon-jvm.properties`, `org.gradle.java.home`,
  `.idea/gradle.xml` `gradleJvm`, `/usr/libexec/java_home -v 21`, Android Studio's bundled JBR 21
  (D5), then `-v 17` with a warning.
  Each candidate's major version is read from its `release` file: on this Mac `java_home -v 21`
  exits 0 and prints a JDK 17 home.
- Children get the login-shell environment (`$SHELL -l -i -c '/usr/bin/env -0'`, 5 s timeout),
  plus `JAVA_HOME` and `ANDROID_HOME`. It is never stored or logged.

## Project and app module (`kiln-android::project`, `::sync`)

- Opening reads settings and build files as text and never runs Gradle. It fails only for a
  folder with neither settings.gradle(.kts) nor build.gradle(.kts) ("isn't a Gradle project").
- `Project::app_module` is a pre-sync hint (a build file naming the AGP application plugin) and
  may be None, for example with convention plugins. Once a sync has produced a model,
  `sync::app_module` takes the model's application module (the first by Gradle path) and the
  hint is ignored. Build, run, test, lint and deps sync first when the model is missing or stale;
  a model with no application module fails with "no application module in the synced model".

## Build (`kiln-android::build`)

```
<root>/gradlew --console=plain -Pandroid.injected.invoked.from.ide=true \
  [-Pandroid.injected.build.api=<n> -Pandroid.injected.build.abi=<abi>] \
  --configuration-cache --build-cache -Dorg.gradle.daemon.idletimeout=900000 \
  --init-script <cache>/kiln.init.gradle.kts :app:assembleDebug
```

- Output is parsed line by line as it arrives. Problems come from AGPBI JSON (0-based, +1),
  kotlinc `e:`/`w: file://…:l:c`, aapt2 `ERROR: …:l:c-c: AAPT: error:`, and javac `X.java:l:
  error:`. The AGPBI twin wins over its plain echo.
- If the configuration cache is rejected, Rusty Studio retries once without it and records that.
- The full log spills to `~/Library/Caches/Kiln/projects/<hash>/build-logs/<ts>.log`. The result
  is saved to `<root>/.kiln/last-build.json` so that MCP `diagnostics` works across processes.
- `org.gradle.jvmargs` is never touched, so Rusty Studio reuses the terminal's daemon.
- APKs come from the redirect file `app/build/intermediates/apk_ide_redirect_file/<variant>/
  create<Variant>ApkListingFileRedirect/redirect.txt` → `output-metadata.json`.

## Install, launch, logcat (`kiln-android::adb`, `::logcat`)

- Devices: `adb devices -l`, plus `getprop ro.build.version.sdk` and `ro.product.cpu.abilist`.
- Install skip: `pm path <appId>` lists N paths. For each, `sha256sum` on the device is compared
  with the local APK of the same file name (base.apk ↔ the single APK). It is skipped only when
  every path matches and the counts agree; otherwise `adb install -r -t`.
- Launch: `cmd package resolve-activity --brief -c android.intent.category.LAUNCHER <appId>`
  (last line), then `am start -W -n <c> -a android.intent.action.MAIN -c
  android.intent.category.LAUNCHER`, which gives TotalTime, then `pidof`.
- Logcat: `adb -s <serial> logcat -v epoch,uid` through the supervisor (Kind::Logcat), with
  history, so `KilnHello onCreate` shows even when it was logged before the stream attached.
  Filtering happens in Rusty Studio: by package pid, re-resolved when a line from an unknown pid arrives
  after a restart, and by tag and level. The UI keeps a ring bounded by memory first (decisions D8): 16 MB, which
  holds about 100k typical lines, and never more than 200,000 entries.

## Tracing (`kiln-trace`)

- `kiln.init.gradle.kts` (from the proven probe) prints `KILN-TASK <path> <startMs> <endMs>
  <result>` and `KILN-DAEMON <pid>`. It is configuration-cache safe.
- One run gives one Chrome trace (`{"traceEvents":[{"ph":"X","ts":µs,"dur":µs,…}]}`) holding
  Rusty Studio's spans (build, install, launch, each with its exact command and RSS) plus every Gradle
  task on its own track. It is written to `<root>/.kiln/traces/<YYYYmmdd-HHMMSS-mmm>.json`; the
  newest 50 are kept, and `<root>/.kiln/.gitignore` holds `*`.

## MCP (`kiln-mcp`)

- JSON-RPC 2.0, protocol revision negotiated from `initialize` (Rusty Studio offers 2025-06-18). Methods:
  `initialize`, `notifications/initialized`, `ping`, `tools/list`, `tools/call`.
- Tools (20, `crates/kiln-mcp/src/tools.rs`): `list_devices` (devices and AVDs), `build {module,
  variant, kind}`, `install_and_run {module, variant, serial}`, `logcat {package|tag|query, level,
  since, max_lines≤200}`, `diagnostics {max≤50}`, `get_trace`, `start_emulator`, `stop_emulator`
  (ledger emulators only), `screenshot` (image content), `ui_tree` (≤300 nodes), `tap`, `swipe`,
  `type_text`, `sync_project`, `run_tests` (≤20 failures), `lint` (≤50 problems),
  `run_gradle_task`, `create_project {dir, name, template, package, min_sdk}`, `open_file {path, line, column}` and
  `show_diff {path, new_text}` (both read-only; they need the app and answer so from `rusty mcp`).
  Each carries readOnly / destructive / idempotent / openWorld hints, and
  descriptions say device and app text is untrusted.
- Opt-ins: `--allow-device-input` (tap, swipe, type_text), `--allow-gradle-tasks`
  (run_gradle_task), `--allow-create-project` (create_project), `--allow-first-build` (any
  side-effecting tool on a project with no `.kiln/last-build.json`). Headless `rusty mcp` refuses
  what its flags don't cover, naming the flag. In the app (HTTP, and forwarded calls the client's
  flags allow) such a call shows a non-modal approval card instead (`kiln_mcp::Approver`,
  `workspace/approve.rs`): the tool, what it does in plain words ("tap at 720, 1560 on Pixel 9
  (emulator-5554)", "run Gradle task :app:clean"), why a first build matters, and the client's
  self-reported name when known. Deny has the focus (Return and Escape deny); Allow Once; Allow
  for This Session only for device input, until the project closes. The call waits at most 60 s,
  then is refused ("not approved in Rusty Studio"), as on Deny or when the project closes. Nothing in a
  call's arguments or in device text approves it.
- Every call, refusals included, is appended to `<root>/.kiln/command-log.jsonl` with the command
  it ran (never image bytes); an approval decision adds `approval` (once, session, denied,
  timeout) and `client`.
- Transports: stdio for `rusty mcp`; HTTP POST on `127.0.0.1:<random>` inside the app. Any
  `Origin` header → 403, `Host` ≠ `127.0.0.1:<port>` → 403, wrong or missing bearer token → 401.
  The token is 32 random bytes from `/dev/urandom`, hex, in `mcp.json` (0600).

## CLI (`kiln-cli`)

`rusty --help` is the full list. Groups: project (`sync`, `model`, `deps`, `build`, `run`, `test`,
`lint`, `wrapper`), device (`devices`, `shell`, `pid`, `screenshot`, `ui`, `tap`, `swipe`,
`type`, `key`, `logcat [--filter]`), emulator and SDK (`avds`, `emulator`, `avd`, `sdk`),
`signing init`, `debug`, `trace`, `daemons`, `mcp`, `index` (`build`, `stats`, `query`, `def`,
`bench`, `agree`, `serve`). Subcommands live in their own files (`project_cmds`, `device_cmds`,
`ui_cmds`, `sdk_cmds`, `debug_cmds`, `index_cmds`) with dispatch in `main.rs`.
Commands that change the SDK, AVDs or app data are dry runs unless `--yes` (or opt in with
`--reinstall`).

`.kiln/last-build.json` is the last app build (outputs, app id); explicit-task runs (tests, lint,
`run_gradle_task`) go to `.kiln/last-task.json`. `package:mine` resolves to the last build's app
id, so flavour suffixes are followed.

`--project` defaults to the current directory. Exit code 0 on success. `logcat --until` exits once
a line containing the text arrives, so scripts and tests terminate.

## App (`kiln-app`)

- Many projects, one process (spec "Many projects open at once"): one window per project, each a
  `Workspace` with its own editor, services, `Ctx` (and `Supervisor` handle on the shared
  ledger), MCP server, language servers, index child, logcat stream and terminal. Shared by all
  windows: adb and the device list, emulators, Gradle daemons (Gradle reuses compatible ones),
  the login environment capture, settings, theme and the server caches.
  - Opening (File › Open…, Open Recent, the start screen, New Project, `rusty <path>`) focuses the
    project's window if it has one, else opens it in the start screen's window, else in a new
    window (`lifecycle::open_or_focus`). The window's title is the project's folder, so macOS's
    Window menu lists the projects; switching starts nothing.
  - Closing a project window (⌘W, the red button) asks about its unsaved files, then stops that
    project's children by pid: language servers, index child, logcat, terminal, MCP server, and
    the Gradle daemon its builds ran on unless another open window's builds ran on the same
    one. Other windows are untouched. The last project window goes back to the start screen
    (as Xcode); closing the start screen quits. ⌘Q asks each window with unsaved files in turn.
  - Every window's `Supervisor` has the same owner (the process), so `Supervisor::shutdown`
    would stop every window's children: per-window close stops pids only, and the sweep runs at
    quit only, in the future each window's `on_app_quit` returns. gpui runs every quit callback
    before polling any future, so each window's index saves its cache and its servers stop
    before the sweep's SIGTERM.
  - Language servers: one set per project with D12's live cap: only the
    focused window starts servers, at most the focused window and the one focused before it keep
    theirs (LRU, `lsp::evict`), and a background window's servers stop after 2 unused minutes.
    Focusing a window again restarts its visible tab's server.
  - Session: `windows.json` in the support folder lists the projects open at quit; a plain launch
    without `--project` reopens them all. `KILN_SUPPORT_DIR` moves the support folder (settings,
    recent, windows, kiln.sock) so a check can run its own Rusty Studio beside the user's.
  - Footer chips per window: its servers, index and Gradle daemon; emulators and logcat are
    marked shared (the ledger does not record which window started a logcat).
- gpui 0.3.0 with `runtime_shaders`. Each window matches `reference/design/Main.dc.html`
  (Apple style; palette in `apple_states.py` `APPLE`).
  - Toolbar: traffic lights, sidebar toggle, Run/Stop capsule, the module and device picker, a
    status capsule ("Build Succeeded · 0.70 s"), and the branch.
  - Navigator: a floating rounded panel with the file tree.
  - Editor: tabs, breadcrumb, line numbers, tree-sitter Kotlin highlighting, edit and save
    (Cmd-S, atomic: temp file + rename). Every change logs a tree-sitter `InputEdit` in
    `Buffer::record`, so the editor reparses incrementally on the main thread. Files over 1 MB, or
    with a line over 64 KB, open without highlighting.
  - Console: a segmented Logcat / Build / Problems.
  - Footer: branch, problem count, launch time, and memory chips: this project's Gradle daemon
    (the KILN-DAEMON pid of its latest sync or build; other Rusty Studio daemons, Kotlin included, in
    the tooltip), the emulator, logcat, the language servers and the index ("Indexing…" while
    its first open runs, then "index · N MB", its footprint).
- Symbol index in the app (`index.rs`, `editor/intel.rs`, `editor/symbols.rs`): one
  `rusty index serve` child per open project (`rusty` beside `kiln-app`, else on PATH), started
  once the environment is in (`Ev::Opened`) and only while settings.json `index_enabled` (default
  true). A worker thread owns `serve::Client`; each request answers on its own channel that the
  editor polls on its tick, so the UI never waits. It is fed `changed` on save and for every
  file whose Git status entry came, went or changed between two polls (edits in another app or
  the terminal; a file that stays modified is not seen again until it is saved here), and
  re-sends `project` (a warm re-open: unchanged files and jars come from the cache) when HEAD
  moves (branch switch, pull, reset) and after a successful sync (new jars). After a `project` the child is restarted
  once when its RSS is over 64 MB, unless it is a fresh child whose open was already warm: a cold
  10k-file index leaves it at ~90 MB RSS and the restarted child opens warm at ~30 MB (debug
  build: 2.4 s cold, 0.38 s warm). A re-open in the same child keeps both tables alive for a
  moment (10k files: 30 → 52 MB RSS, then flat). Stopped on project switch or close (the editor's
  hub drops: `shutdown`, the cache is saved, the ledger entry goes) and on quit before the
  supervisor's sweep, which would SIGTERM it (the child saves only on `shutdown` or EOF).
  - Completion: while the file's server is not Ready or doesn't have the buffer yet, the popup
    asks the index `complete {prefix}` (not after a `.`: no members by receiver type), on every
    keystroke since it matches camel humps; marked `index`. A Ready server's list is used alone.
  - Go to Definition (F12, ⌘-click): the server when Ready, else the index `definition` with the
    unsaved text; the index also answers when the server finds nothing or times out. A jar
    answer opens nothing and shows its FQN and signature (never decompiled). Columns: the index
    uses bytes, the editor chars.
  - ⇧⌘O lists `outline {file}` (filtered as you type), ⌘T asks `symbols {query}`; Enter or a click
    opens the symbol. The breadcrumb keeps the live tree-sitter scope (it follows unsaved edits;
    the outline is the saved file's).
- The right panel stays closed (reserved for previews).
- States from the design: building (progress in the capsule, Stop active), failed (Problems
  badge), no device, and welcome.
- Window lifecycle (`workspace/lifecycle.rs`): Close Window on a project returns to the start
  screen; ⌘Q quits. Quit, Close Window, opening another project and Create over unsaved files
  ask "Do you want to save the changes to N file(s)?" (Save / Don't Save / Cancel). The File menu
  has New Project… (⇧⌘N), Open… and Open Recent (from recent.json).
- settings.json reaches the language servers: `lsp_idle_minutes` and `lsp_live_windows` at once,
  `kotlin_lsp_heap_mb` (default 1536) and `kotlin_lsp_shrink_heap` at kotlin-lsp's next start,
  `lsp_stop_import_daemons` at a server's next start (its worker then checks every 10 s, and
  stops the server's import daemons by pid once every server's `$/progress` has been quiet for
  30 s, no gradlew runs in the ledger and the daemon has no TCP client). A restored session's visible tab starts its server
  once a synced model exists ("Code intelligence starts after Sync" before that).
- Terminal (`terminal.rs`, `terminal/{grid,pty,view}.rs`): the console's Terminal tab runs the
  user's `$SHELL` as a login shell on a PTY (`openpty`, `setsid`, `TIOCSCTTY`) in the project
  root, with the same captured login environment as Gradle and git, plus TERM=xterm-256color.
  `vte` parses; Rusty Studio keeps its own grid (SGR 16/256/truecolor, scroll region, alternate screen,
  bracketed paste, line drawing), scrollback capped by `terminal_scrollback` (default 5000).
  One reader and one writer thread (a write can block); repaints only on output, at most ~60 Hz,
  so an idle terminal costs nothing. Recorded in the ledger (Kind::Other); stopped with SIGHUP
  to its process group, SIGKILL after 3 s, before the language servers on quit. About 2–4 MB per
  terminal plus the shell; `seq 1 100000` in ~0.2–0.3 s.
- Debugging a language server: `KILN_LSP_TRACE=<file>` (in the app's or the CLI's environment)
  appends every JSON-RPC message sent (`>`) and received (`<`) to that file. It holds source
  text, so it is opt-in only. Put it outside the project and its parent folder: kotlin-lsp
  re-indexes on every write in either, and each run's progress messages are written again
  (inside: 10,067 Indexing runs in 4 minutes; beside the project: 2,252 in 2 minutes; neither
  with diagnostics. In a folder that is neither: diagnostics at 16 s).
- Git (`kiln-git`, `workspace/git.rs`, `editor/git.rs`): in the app, git and its hooks run with the
  login-shell environment kiln-android captures for Gradle (one owner; gpg, node or ktlint from
  Homebrew work in hooks), and `git` is found on that PATH (else /usr/bin/git); one
  short process per call with `LC_ALL=C`, `GIT_TERMINAL_PROMPT=0`, no pager or prompts; reads use
  `--no-optional-locks`. Status (`--porcelain=v2 -z --branch`) every 3 s while the window is
  active and on focus, save and tab change; names in the tree carry M/A/D/U/? marks with folder
  roll-up; the gutter marks lines changed against HEAD on disk. The Source Control tab stages,
  unstages and commits (message required; hooks run; their output is shown on failure). The
  branch pill switches local branches with `git switch --no-guess`, refused while a buffer is
  unsaved and whenever git refuses. A held `index.lock` is retried for 1 s, then reported, never
  deleted. Never push, force, reset a branch, amend or skip hooks.
- Start screen: New Project, Open Folder and Recent (`~/Library/Application Support/Kiln/
  recent.json`, at most 10, written on every successful open; missing folders greyed with a
  remove button). Clone Repository stays hidden until Git lands. A folder with no settings or
  build file stays on the start screen with "This folder isn't a Gradle project" and a New
  Project button.
- New Project sheet: Compose, Views or No Activity template; name, package (follows the name
  until edited), save location (native picker), minimum SDK (23 to 36, default 24; only compileSdk 36 must be installed),
  Kotlin. Create writes the project, opens it and syncs. The generator is
  `kiln_android::newproject::create`, shared with `rusty new` and MCP `create_project`; the
  templates and the Gradle wrapper (Apache-2.0, `crates/kiln-android/wrapper/NOTICE`) are built
  in, pinned to AGP 8.13.0, Gradle 9.0.0, Kotlin 2.2.20 and compileSdk 36, so creating needs no
  network. It writes with `create_new` into a missing or empty folder only.
- Run configuration: module and variant pickers from the synced model; Product menu with Build
  APK / AAB (⌘B), Test (⌘U), Lint, Sync; a Sync Now banner when the model is stale or failed.
- Problems and test failures open the file at line and column. Debug launches with a JDWP
  forward the app owns and removes.
- XML completion from `res::Schema` (platform `attrs.xml`) and `res::ResIndex` (`@string/…`).
- Device Manager (AVDs, boot and stop), a logcat console with Studio-style queries, saved
  filters and clickable stack frames, and Running Devices (below), plus a button that opens
  `android --no-metrics device hub`.
- SDK Manager pane (in the editor area): installed packages, the outdated cmdline-tools warning,
  Install, Update All and a secondary Uninstall that show the exact command and run only after a
  click; each licence is a dialog.
- Running Devices lives in the 340 px right panel (⌥⌘0); frames flow only while it is open.
  For an emulator in Rusty Studio's ledger whose discovery file has `grpc.port` and `grpc.token`
  (`emulator::grpc_endpoint`), `kiln-emu` streams `streamScreenshot` as RGBA, 480 px wide, with
  `authorization: Bearer <token>`. Mouse down, drag and up on the screen go to `sendMouse`, and
  Back, Home and Overview go to `sendKey`. Otherwise it falls back to `screencap -p` at 4 fps, with
  `input tap`, `input swipe` on release, and `input keyevent`. `emulator_stream` in settings.json
  picks `"auto"` (the default), `"grpc"` or `"screencap"`. Hiding the panel drops the stream,
  which ends its thread and tokio runtime. Measured in report.md, "Q1, Running Devices".
  Devices are named by AVD display name. Menus: Rusty Studio, File, Edit (Undo, Redo, Cut, Copy, Paste,
  Select All), View, Product, Debug, Tools, Window, Help.
- Debugger: gutter breakpoints (state from `kiln_debug::Session::breakpoints`), a Debug pane with
  threads, frames and locals, Resume F9, Step Over F8, Into F7, Out ⇧F8; detach before the forward
  is removed.
- `--project <path>` opens a project; `--run` builds and runs on start, and `--build`,
  `--build-aab`, `--test`, `--lint`, `--sync`, `--avds`, `--frames <n>`, `--complete f:l:c`,
  `--logcat-filter`, `--debug --break F:l [--step k] --expect-hit`, `--sdk-list`, `--sdk-root`,
  `--sdk-install`, `--sdk-uninstall`, `--nav files|devices|screen|sdk` (screen opens the right
  panel, sdk the pane) and `--appearance light|dark` drive the same code
  paths for scripted checks. `--settings-path`, `--settings <file>`, `--import-theme <file>`,
  `--journal-check <project>` and `--session <project>` check settings, themes, the journal and
  the session without a window. `--bench-editor <file>` (no window) and `--bench-type <file>`
  (window; with `GPUI_MEASUREMENTS=1` and, for a logcat flood, `KILN_MOCK_LOGCAT_RATE` under
  `--mock ok --run`) time the editor for gate G0. The app also starts the MCP
  HTTP server, and its language servers share the project's ledger (the shared one).
- Settings: `~/Library/Application Support/Kiln/settings.json` (`settings.rs`; font size, tab
  width, theme, LSP idle minutes, kotlin-lsp heap, autosave), written with defaults on first run,
  reread on save from the editor and on window activation; an invalid file keeps the last good
  values and shows the error in the footer. The values are a gpui global (`settings::Settings`)
  for other views. Rusty Studio › Settings… opens it; Rusty Studio › Import Theme… and `--import-theme` convert a
  VS Code theme (JSONC) to `themes/<name>.json` (`vstheme.rs`: workbench keys and tokenColors
  scopes onto `Palette` fields) and select it.
- Crash journal (`journal.rs`): dirty buffers to `Application Support/Kiln/journal/<project
  hash>/<path hash>.json` 2 s after the last edit, from the UI pump; removed when saved or closed
  and on a clean quit, so entries at open mean an unclean exit: a banner offers Restore (the
  text as one undoable edit) or Discard per file.
- Session (`session.rs`): `.kiln/session.json` holds tabs (cursor, first visible line), the
  active tab, navigator and console tabs, open panels and dock sizes; written every second when
  it changes and on quit, restored on open (command-line flags win).
- Docks: the 10 px gaps beside the navigator, above the console and beside the right panel are
  splitters (`workspace/dock.rs`), clamped per panel and to the window; double-click resets.
- Selections paint in the accent tint while the window is active and in macOS's unemphasized
  grey while it isn't. Edit › Find… (⌘F) works whenever an editor tab is open, also from the
  sidebar search, and focuses that tab's find bar.
- Work runs on background threads; the UI thread only drains channels.
