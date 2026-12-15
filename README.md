# Rusty Studio

Rusty Studio is a lightweight, low-memory Android IDE for macOS on Apple silicon, written in Rust. It runs
Gradle, adb, logcat and the emulator as supervised child processes instead of inside one large
JVM. Version 1 is a companion to Android Studio for the daily loop: edit, build, run, and read
logcat. It is also usable by agents through an MCP server.

This repository holds a working vertical slice of v1:

- **`rusty`**, the command-line tool. It detects the environment, builds with Gradle, installs and
  launches the app, streams logcat, writes a trace of each run, and serves MCP.
- **`kiln-app`**, the desktop app (gpui, Apple style). It has a file tree, a Kotlin editor with
  syntax highlighting, Run and Stop, a Logcat / Build / Problems console, and a memory chip for
  each child process.

Agents working on Rusty Studio start with [`AGENTS.md`](AGENTS.md). See [`docs/architecture.md`](docs/architecture.md) for how the crates fit together,
[`docs/decisions.md`](docs/decisions.md) for the choices made and the questions still open, and
[`docs/backlog.md`](docs/backlog.md) for the open work to pick up next. [`docs/worktasks.md`](docs/worktasks.md)
says what is built, in progress, queued and deferred, for resuming the work; [`docs/spec.md`](docs/spec.md)
is a snapshot of the owner's spec.

## Requirements

- macOS on Apple silicon.
- Rust stable. With Homebrew: `brew install rustup`, then
  `rustup toolchain install stable`. Put `/opt/homebrew/opt/rustup/bin` on your `PATH`.
- Xcode command-line tools. The app compiles its Metal shaders when it starts, so Xcode's separate
  Metal Toolchain is not needed.
- An Android SDK at `~/Library/Android/sdk`, or `ANDROID_HOME`, or `sdk.dir` in
  `local.properties`.
- JDK 21: one that `/usr/libexec/java_home` can find, or the JBR bundled with Android Studio.
  Rusty Studio falls back to JDK 17 with a warning.

## Build

```sh
cargo build --release          # target/release/kiln and target/release/kiln-app
cargo test
cargo clippy --all-targets -- -D warnings
sh crates/kiln-app/bundle.sh   # target/Rusty Studio.app, so the app has a bundle id
```

## Use the CLI

Run these from an Android project's root, or pass `--project <path>`. `fixtures/hello` is a
one-activity sample app that logs `KilnHello: onCreate`.

```sh
rusty env                       # SDK and JDK Rusty Studio will use, and why
rusty devices                   # online devices with API level and ABI
rusty emulator start <avd> --headless
rusty build                     # assembleDebug; prints tasks, problems, APK and trace path
rusty run                       # build, install (skipped when unchanged), launch, TotalTime
rusty git status|diff <f>|stage <f>|unstage <f>|commit -m <msg>|branches|switch <b>   # never pushes
rusty new --name Demo --template compose|views|none --package dev.demo --min-sdk 24 ~/dev/Demo
rusty logcat --until onCreate --timeout 30
rusty trace                     # the ten slowest steps of the newest run
rusty daemons                   # Gradle and Kotlin daemons Rusty Studio started, with memory
rusty daemons stop              # stop them by pid (never `gradlew --stop`)
```

Android work beyond the basic loop (`rusty --help` lists every flag):

```sh
rusty sync && rusty model        # read modules, variants and source sets from Gradle
rusty deps --variant freeDebug  # dependency tree; `a -> b` marks a version conflict
rusty build --offline           # build, run, sync, deps, test, lint: Gradle uses only local caches
rusty build --variant freeDebug --aab
rusty run --variant freeDebug   # also --debug, --session-install, --delta, --reinstall
rusty test --module :core       # unit tests (--connected for instrumented)
rusty lint --variant freeDebug
rusty debug --port <p> --break MainActivity.kt:20   # after `rusty run --debug`
rusty screenshot | rusty ui | rusty tap 720 1560 | rusty type "hi"
rusty logcat --filter "package:mine level:W"        # Studio-style query; --binary for logcat -B
rusty avds | rusty avd create <name> --image <path>  # dry run unless --yes
rusty sdk list | rusty sdk install <path>            # licences shown one by one; dry run unless --yes
rusty signing init --keystore release.p12 --alias release
```

### What each command does

- **Every build** runs
  `gradlew --console=plain --configuration-cache --build-cache` with an init script that times
  each task. Rusty Studio never edits `org.gradle.jvmargs`, so it reuses the daemon your terminal uses.
  Daemons that Rusty Studio starts stop themselves after 15 idle minutes.
- **The app module** comes from the synced model (the first application module by Gradle path;
  `--module` picks another), so projects that apply AGP through convention plugins, such as
  nowinandroid's `build-logic`, open and build. Commands that need it on a never-synced project
  sync first. `fixtures/convention` is such a project.
- **Each run** writes a Chrome-trace JSON to `.kiln/traces/`; open it in
  [Perfetto](https://ui.perfetto.dev). Rusty Studio adds `.kiln/.gitignore`, so the directory never shows
  up in Git.
- **Child processes** are recorded in `~/Library/Application Support/Kiln/ledger.json`, keyed by
  pid and start time, so Rusty Studio only ever stops processes it can prove it started.

## Use the app

```sh
"target/Rusty Studio.app/Contents/MacOS/kiln-app" --project fixtures/hello
```

- Use **Run** (▶) to build, install and launch, then follow the app's logcat. Use **Stop** (■) to
  cancel the build or stop the app.
- `--run` starts Run as soon as the project opens.
- `--expect-log "KilnHello: onCreate"` exits 0 once that line is in the Logcat console, or 1 after
  120 s. Together with `--run`, this gives a scripted end-to-end check.
- `--mock ok|fail|nodevice` shows the UI states without a device.
- The start screen has New Project (Compose, Views or No Activity; builds offline from the
  pinned versions), Open Folder and a Recent list. `--new-project-sheet`, `--create-project
  <dir> [--template t]` and `--recent` check them headless.
- The Product menu has Build APK / AAB (⌘B), Test (⌘U), Lint and Sync. The toolbar picks the
  module and variant. The sidebar has the Device Manager and Running Devices, and the logcat
  console takes a filter query.
- `--build`, `--build-aab`, `--test <:m>`, `--lint`, `--sync`, `--avds` and `--frames <n>` run
  one action and quit with 0 on success, for scripted checks.
- Kotlin and Java: Rusty Studio's symbol index answers at once, before (or without) a language server:
  name completion (⌃Space, or as you type), Go to Definition (F12), Go to Symbol in File (⇧⌘O)
  and Go to Symbol in Project (⌘T). Its answers are marked `index`. A library symbol has no
  source to open, so Rusty Studio shows its name and signature instead.
- `--complete <file>:<line>:<col>` prints the completions there and quits: XML from the schema,
  `.kt` and `.java` from the index.

The app also starts the MCP server on a random loopback port.

### Many projects

- Each project has its own window, in one Rusty Studio process. File › Open…, Open Recent, New
  Project, the start screen and `rusty <path>` bring the project's window forward, or open a new
  one; the start screen's window is reused. The Window menu lists the open projects.
- Closing a window stops only its project: its language servers, symbol index, logcat stream,
  terminal and MCP server, and its Gradle daemon unless another open project builds on it. The
  last project window goes back to the start screen; closing that quits.
- Devices, emulators, Gradle daemons, settings and the theme are shared by all windows. The
  footer's emulator and logcat chips say "shared".
- Language servers run for the focused window and the one before it. A window in the background
  starts none, and stops its own after 2 unused minutes; focusing it starts them again. (See D12.)
- Quitting remembers the open windows; the next plain launch opens them all.

### Settings, themes and recovery

Rusty Studio › Settings… opens `~/Library/Application Support/Kiln/settings.json` in the editor. Rusty Studio
writes the file with the defaults on first run and reads it again when you save it, or when the
window comes back to the front. If the file doesn't parse, Rusty Studio keeps the last good values and
shows the error in the footer. JSON has no comments, so the keys are listed here:

| Key | Default | Meaning |
| --- | --- | --- |
| `font_size` | `13` | Editor font size in points, 9 to 24. |
| `tab_width` | `4` | Spaces that Tab inserts, 1 to 8. |
| `theme` | `"auto"` | `"auto"` follows macOS; `"light"`, `"dark"`, or an imported theme's name. |
| `lsp_idle_minutes` | `15` | Stop a language server after this many idle minutes. |
| `kotlin_lsp_heap_mb` | `1536` | kotlin-lsp's maximum heap (`-Xmx`), in MB. |
| `kotlin_lsp_shrink_heap` | `false` | kotlin-lsp hands idle heap back to macOS (G1 periodic collections), from its next start. |
| `lsp_stop_import_daemons` | `false` | Stop the Gradle daemon a language server's own import started once imports have been quiet for 30 s. The next import or build then starts Gradle cold. |
| `lsp_live_windows` | `2` | Windows whose language servers run at once: `2` (the focused window and the one before it) or `1` (the focused window only; switching back restarts that window's server). |
| `autosave` | `false` | Save every changed file when the Rusty Studio window loses focus. |
| `terminal_scrollback` | `5000` | Lines the terminal keeps above the screen, 100 to 100,000. |
| `terminal_option_as_meta` | `false` | ⌥ sends ESC + the key in the terminal (Meta) instead of the character macOS composes. |
| `index_enabled` | `true` | Run Rusty Studio's symbol index for the open project (completion and Go to Definition before a language server is ready, ⇧⌘O and ⌘T). |
| `emulator_stream` | `"auto"` | Running Devices: `"auto"` streams over the emulator's gRPC when Rusty Studio started the emulator, else falls back to `screencap`; `"grpc"` or `"screencap"` force one. |

Unknown keys are ignored. Rusty Studio › Import Theme… (or `kiln-app --import-theme <file.json>`) reads a
VS Code colour theme, comments and trailing commas included. Rusty Studio takes the editor background,
foreground, selection, line highlight and line numbers, plus the token colours for keywords,
strings, comments, numbers, constants, types, functions and variables. It saves the result to
`themes/<name>.json` beside settings.json and selects it.

- **Crash journal.** Two seconds after you stop typing, Rusty Studio copies each unsaved file to
  `journal/<project hash>/` in the same folder. Saving or closing the file removes its copy, and so
  does a clean quit. If Rusty Studio crashes or is killed, it lists the files when you next open the
  project, with Restore and Discard for each one. Restore opens the file with your unsaved text,
  and ⌘Z goes back to the version on disk.
- **Session.** Each project's open tabs (with cursor and scroll position), the navigator and
  console tabs, the open panels and the panel sizes are saved to `.kiln/session.json` and come back
  when you open the project again. `.kiln/` is ignored by Git.
- **Panels.** To resize the navigator, the console or the right panel, drag the gap at its edge.
  Double-click the gap to reset the size.

Headless checks: `--settings-path`, `--settings <file>`, `--import-theme <file>`,
`--journal-check <project>` and `--session <project>`.

## Install on other Macs (DMG)

```sh
scripts/dmg.sh        # target/Rusty-Studio-<version>-arm64.dmg, with Rusty Studio.app and the rusty CLI inside
```

Testers drag Rusty Studio.app to Applications. It needs an Apple-silicon Mac on macOS 11 or later, the
Android SDK, and JDK 21 (or Android Studio, whose bundled JBR Rusty Studio uses). The CLI is at
`"/Applications/Rusty Studio.app/Contents/MacOS/kiln"`.

By default the app is signed ad hoc, so Gatekeeper blocks it on first open on other Macs. Testers
allow it once, either way:

- open it, then System Settings → Privacy & Security → Open Anyway;
- or, in a terminal: `xattr -dr com.apple.quarantine "/Applications/Rusty Studio.app"`.

These steps follow Apple's documented behaviour; they haven't been tried on a second Mac yet.

To skip that, sign with a Developer ID Application certificate and notarize. That needs a
Developer ID Application identity (Apple Development and Apple Distribution certificates can't be
used for apps shipped outside the App Store):

```sh
xcrun notarytool store-credentials kiln-notary      # once: Apple ID, team, app-specific password
KILN_SIGN_ID="Developer ID Application: <name> (<team>)" KILN_NOTARY_PROFILE=kiln-notary scripts/dmg.sh
```

### Releases on GitHub

`.github/workflows/release.yml` makes a release in one step. In the repository's Actions tab,
choose **Release DMG → Run workflow**, pick the branch and enter a version such as `0.2.0`. It
builds the DMG on an Apple-silicon runner, then creates the tag `v0.2.0` at that commit and a
release with `Rusty-Studio-0.2.0-arm64.dmg` and its `.sha256` attached. The version comes from what you
enter, not `Cargo.toml`. If the build fails, no tag or release is created. From a terminal:

```sh
gh workflow run release.yml -f version=0.2.0
```

Without secrets the DMG is signed ad hoc (the Gatekeeper steps above apply). To ship it signed and
notarized, add these repository secrets: `MACOS_CERT_P12` (base64 of the Developer ID Application
certificate exported as .p12), `MACOS_CERT_PASSWORD`, and for notarization `APPLE_ID`,
`APPLE_TEAM_ID` and `APPLE_APP_PASSWORD` (an app-specific password).

## Agents (MCP)

```sh
claude mcp add --scope local rusty -- rusty mcp --project /path/to/project
```

- **Tools:** `list_devices`, `build`, `install_and_run`, `logcat` (at most 200 lines; needs a
  package, tag or query), `diagnostics`, `get_trace`, `start_emulator`, `stop_emulator`,
  `screenshot`, `ui_tree`, `tap`, `swipe`, `type_text`, `sync_project`, `run_tests`, `lint`,
  `run_gradle_task` and `create_project`.
- **Opt-ins:** device input needs `rusty mcp --allow-device-input`, arbitrary Gradle tasks need
  `--allow-gradle-tasks`, creating a project needs `--allow-create-project`, and a project Rusty Studio
  has never built needs `--allow-first-build`. Every
  call is logged in `.kiln/command-log.jsonl`.
- **Transports:**
  - `rusty mcp` serves MCP on stdio.
  - `rusty mcp --http` and the app serve it on `127.0.0.1`. Every request needs the bearer token
    from `~/Library/Application Support/Kiln/mcp.json` (mode 0600). A request carrying any
    `Origin` header, or a `Host` other than `127.0.0.1:<port>`, is refused.

## Layout

| Crate | Role |
|---|---|
| `kiln-proc` | Supervisor: process groups, the ledger, stop ladders, memory per process |
| `kiln-trace` | Gradle init script, task timings, Chrome-trace writer |
| `kiln-android` | SDK and JDK detection, project sync, build, tests, lint, adb, logcat, emulator and AVDs, device input, SDK manager, signing, resources |
| `kiln-debug` | JDWP debugger client |
| `kiln-mcp` | MCP server over stdio and loopback HTTP |
| `kiln-cli` | The `rusty` binary |
| `kiln-app` | The `kiln-app` desktop binary |
