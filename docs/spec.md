# Rust Android IDE: Android Studio teardown and spec

> Snapshot of the owner's spec doc as of 2026-12-15 (rev 75): https://claude.ai/artifact/1ivZcQaEsBmGQq7JvuznoC.
> An owner decision that changes the spec updates both copies: this file in the same commit, and
> the doc. The doc's "Captures" tab (raw observations) is not included.

Dec 14, 2026 · @Sahib Singh

## Summary

The new IDE, **Rusty Studio** (named by the owner on 2026-12-15; the working name was Kiln, which the code still uses for internal identifiers), is a native Rust shell that orchestrates the Android toolchain Android Studio already depends on: Gradle, adb, the emulator, the SDK tools, and language servers. Android Studio's weight comes from hosting all of that inside one 2–4 GB JVM heap with 63 bundled plugins. Rusty Studio keeps each heavy piece in its own child process, starts it only when needed, and stops it when idle.

The JVM shrinks to the jobs that cannot leave it. Gradle builds and kotlin-lsp's type analysis run on the JVM; navigation, indexing, SDK and AVD listing, APK reading and device I/O are Rust inside Rusty Studio, while Git, SDK installs and AVD creation go through their own command-line tools. Rusty Studio's gains are a small, fast UI process plus lazy, bounded children, and no JVM until a build, run or sync, apart from kotlin-lsp for the active project (on by default only if gate G1 passes).

**Evidence tags used in this doc:** *observed* = seen on the author's machine on 2026-12-14 (Android Studio Preview AI-253.32098.37, build 2025.3.4, a canary build); *source* = read from a public page linked in Sources; *inferred* = reasoning from names or layout, not yet confirmed.

### Goals

- Ship in three releases. **v1: Android only**: open a Gradle Android project, edit Kotlin, Java and XML, build an APK or AAB, install and run on an emulator or device, read logs, all without the Android Studio process. **v2: Kotlin Multiplatform**, including running the iOS app on an iOS simulator. **v3: Flutter**, on Android devices and iOS simulators.
- Open many projects at once, in tabs or windows, the way Zed and VS Code do. An idle project costs only its file tree and model (target ≤ 20 MB each), and devices, emulators and daemons are shared instead of duplicated per project.
- Agent-friendly from v1: a user's own Claude Code works inside Rusty Studio, and every IDE capability (build, run, emulator, screenshot, logcat, diagnostics) is a tool an agent can call.
- The UI stays responsive (60+ fps scroll and typing) whatever the children are doing.
- Every child (Gradle daemon, language server, emulator) is visible, has a memory figure, and can be stopped from the UI.
- Every action maps to a command or protocol call a user could run by hand. Rusty Studio shows the exact command it ran.

### Non-goals (v1)

- XML layout preview, and Compose preview inside the IDE (both need layoutlib on the JVM). A light
  Compose preview, PNGs rendered out of process by `android preview`, is in v1 (D13).
- Profilers, App Inspection, Layout Inspector, Database Inspector (each needs an on-device agent).
- Apply Changes (after v3, reusing AOSP's deployer if built); Compose Live Edit (needs the Compose compiler in the IDE).
- A plugin marketplace, a built-in AI model (agents come from the user's own tools, such as Claude Code), Firebase and Play Console integrations.
- Replacing Gradle, AGP, R8 or the emulator.

### Legal basis for the study

- The Android plugin, "the main part of Android Studio", is published as source at [platform/tools/adt/idea](https://android.googlesource.com/platform/tools/adt/idea/) (*source*). adb's protocol is documented in [services.md](https://android.googlesource.com/platform/packages/modules/adb/+/refs/heads/main/docs/dev/services.md) (*source*).
- This teardown reads public source, public docs, the installed bundle's file layout, and CLI `--help` output. No jars were decompiled.
- Not every bundled plugin is assumed open source (for example `gemini`, `firebase`). Rusty Studio re-implements behaviour from documented contracts and copies no code without checking its licence.
- Rusty Studio must not use the name "Android Studio". Whether "Android" may appear in the product name is an open question for Google's brand guidelines.

## Teardown: what Android Studio ships and where the memory goes

Android Studio is an IntelliJ Platform IDE: one JVM process (JetBrains Runtime) that loads 63 bundled plugins into a single heap. Kotlin, Java, NDK and design tooling are each hundreds of megabytes of in-process code (*observed*).

### Bundle anatomy (*observed*)

| Item | Value |
| --- | --- |
| App bundle on disk | 3.1 GB |
| `Contents/plugins` | 2.2 GB, 63 plugins |
| `Contents/lib` | 763 MB, 145 entries |
| Bundled JVM (`jbr`) | 96 MB |
| Class loading | `com.intellij.util.lang.PathClassLoader`, `platform-loader.jar`, `app.jar`, 559 module layout entries in `product-info.json` |
| Default heap | `-Xms256m -Xmx2048m`, `-XX:ReservedCodeCacheSize=512m` (`bin/studio.vmoptions`) |
| User heap override | `-Xmx4096m` (user `studio.vmoptions`) |
| IDE caches | 564 MB (`~/Library/Caches/Google/AndroidStudio2025.3.4`) |
| Gradle home | 15 GB (`~/.gradle`), 5 wrapper distributions, daemon `-Xmx4g` from `gradle.properties` |
| UI stack | Swing/AWT on Metal, plus Compose for Desktop via Skiko (`-Dskiko.library.path`, `compose.swing.render.on.graphics`) |

### Largest plugins (*observed*)

| Plugin | Size | Holds (inferred from contents) |
| --- | --- | --- |
| `android` | 517 MB | Project system, deploy, logcat, emulator UI, profilers, inspectors, layoutlib loader, lint |
| `Kotlin` | 395 MB | Kotlin compiler front end and IDE analysis |
| `android-ndk` | 348 MB | C/C++ support (with `cidr-*`, `c`) |
| `design-tools` | 243 MB | Compose / layout preview, design surfaces |
| `java` | 124 MB | Java analysis, JDI debugger |
| `gemini` | 113 MB | AI assistant |
| `gradle` | 82 MB | Gradle Tooling API integration (`gradle-tooling-extension-*`) |

### Subsystems inside the `android` plugin (*inferred* from jar names)

- **Device I/O:** `libadblib-tools-proto`, `libadb-server-proto`: talks to the adb server over its socket, not the `adb` binary. Confirmed by adblib's README (*source*).
- **Emulator:** `emulator_java_proto`, `studio-grpc`: gRPC control and the embedded "Running Devices" display.
- **Deploy:** `deploy_java_proto`, `resources/installer/<abi>`: an on-device installer for Apply Changes.
- **Logcat:** `logcat-proto`.
- **Profiling and inspection:** `android-profilers`, `perfetto-*`, `transport_java_proto`, `resources/transport`, `perfa.jar`, `app-inspection`, `*_inspector_*_proto`, `shark-*` (heap dump analysis).
- **Mirroring physical devices:** `resources/screen-sharing-agent`.
- **Build models:** `android-project-system-gradle-models`, `manifest-merger`, `aapt2-proto`, `lint-ide`, `r8`, `smali-*`.

### Where the memory goes

Measured on the Hello sample (*observed*, 30 s samples over 4 minutes): Studio's main process held 2.0–2.5 GB RSS. A child JVM rose to 1.1–1.4 GB during sync, and sync also started a Gradle 9.0 daemon with `-Xmx4g`. One small project brought the process family to about 4.7 GB at peak. The cause is structural: PSI trees, indexes, Kotlin analysis caches and every plugin's services share one heap capped at 2–4 GB, plus a 512 MB code cache. Per-sample figures are in the Captures tab; the comparison with Rusty Studio's targets is in Performance and memory budgets.

## Command contract: every external tool and how Rusty Studio drives it

Android Studio drives the toolchain through a mix of CLIs and wire protocols: the Gradle Tooling API, the adb server socket, and emulator gRPC. Rusty Studio uses a CLI where its output is stable and a protocol where it needs streaming or structure. Every row below was exercised on 2026-12-14 against SDK platform-tools 36.0.0, emulator 36.1.9, Gradle 8.14.3, AGP 8.13.0 and Kotlin 2.2.20, unless the Evidence column says otherwise.

| Capability | Android Studio does (source) | Rusty Studio v1 contract | Evidence |
| --- | --- | --- | --- |
| Device list and hotplug | adblib `host:track-devices` | Same socket service | observed |
| Device features | adblib `host-serial:<serial>:features` | Same socket service | observed |
| Shell commands | adblib `shell,v2:` | Socket `shell,v2:` (exit codes). CLI `adb shell` fallback | source |
| Install APK | adblib session install: `abb_exec package install-create`, `install-write`, `install-commit`, flags `-r -t --user current --full --dont-kill` | v1: `adb -s <serial> install -r -t <apk>`. v2: socket session install with Studio's flags | observed / source |
| Launcher activity | Reads the built APK's manifest (`DefaultApkActivityLocator`), prefers LAUNCHER + DEFAULT | v1: `cmd package resolve-activity --brief -c android.intent.category.LAUNCHER <appId>` after install | observed / source |
| Launch | `am start -n <c> -a android.intent.action.MAIN -c android.intent.category.LAUNCHER`, `-D` for debug, `--suspend` when `am capabilities` reports it | Same command with `-W` for timing | observed / source |
| Process id | ddmlib client wait, adblib `track-jdwp` / `track-app` | Socket `track-app` (protobuf `AppProcesses`). `pidof <appId>` fallback | observed (`pidof`) / source |
| Logcat | adblib, `logcat-proto` | `logcat -v epoch,uid (filtered in Rusty Studio)`. v2: `-B` binary | observed |
| Build | Tooling API, always `-Pandroid.injected.invoked.from.ide=true`. Run adds `enableStableIds=true`, `build.api`, `build.abi` | `gradlew --console=plain -Pandroid.injected.invoked.from.ide=true [-Pandroid.injected.build.api=<n> -Pandroid.injected.build.abi=<abi>] <task>` | observed / source |
| Build errors | `AGPBI:` JSON lines, kotlinc and javac text parsers | Parse `AGPBI: {json}`, kotlinc `e: file://<path>:<line>:<col> <msg>`, aapt2 `ERROR: <path>:<l>:<c>-<c>: AAPT: error: <msg>` | observed / source |
| Project model | Tooling API `BuildAction` fetching `BasicAndroidProject`, `AndroidProject`, `AndroidDsl`, `VariantDependencies` | Init script that dumps the v2 models to JSON, the technique `android describe` uses | observed |
| Build outputs | `assembleTaskOutputListingFile` → `redirect.txt` → `output-metadata.json` | Same files | observed |
| List AVDs | `sdklib` | Read `~/.android/avd/*.ini`, or `android emulator list` | observed |
| Boot emulator | CLI: `-netdelay none -netspeed full -qt-hide-window -grpc-use-token -idle-grpc-timeout 300` | Same flags without `-qt-hide-window` (v1 keeps the emulator's own window) | observed / source |
| Emulator control | gRPC `android.emulation.control.EmulatorController` (43 rpcs) | gRPC on `grpc.port` from the discovery `.ini` | protos observed; live call untested |
| Embedded display | gRPC `streamScreenshot` | v2 | proto observed |
| Stop emulator | gRPC or console | `adb -s <serial> emu kill` | observed |
| SDK packages | `sdklib` in-process | `sdkmanager` or `android sdk` | observed |
| Create AVD | `sdklib` in-process | `avdmanager create avd` or `android emulator create` | observed (help) |
| Debug (JVM) | JDI over `adb forward tcp:<n> jdwp:<pid>` | v2: JDWP forward plus a debug adapter | source |

### The traced golden path (observed)

1. `gradlew --console=plain assembleDebug`: cold 20 s, warm no-op 0.8 s. 35 tasks.
2. Read `app/build/intermediates/apk_ide_redirect_file/debug/createDebugApkListingFileRedirect/redirect.txt`, whose `listingFile=` line points to `output-metadata.json`. Its `elements[].outputFile` gives `app-debug.apk` and `applicationId`.
3. `adb -s emulator-5554 install -r -t app-debug.apk`: 0.15 s.
4. `cmd package resolve-activity --brief …`: its last line, `dev.kiln.hello/.MainActivity`, is the component.
5. `am start -W -n …`: `Status: ok`, `LaunchState: COLD`, `TotalTime: 848` ms.
6. `pidof dev.kiln.hello` → `2020`, which also appears in `adb jdwp`.
7. `logcat -v threadtime --pid=2020` → `12-14 22:30:12.157  2020  2020 I KilnHello: onCreate`.

Raw captures for each step are in the **Captures** tab.

## Feature inventory and MVP cut

v1 is one complete Android loop: open, edit with language intelligence, build an APK or AAB, run on a device, read logs, manage Git, and let an agent do all of it through Rusty Studio's tools. v2 adds Kotlin Multiplatform (with iOS simulators) and v3 adds Flutter; each also carries the Android depth items scoped to it below. Platform: macOS arm64 only.

| Feature | How Android Studio does it | How Rusty Studio does it | Scope |
| --- | --- | --- | --- |
| Open Android Gradle project | Tooling API sync | Init-script model dump to JSON; re-sync on build-file change | v1 |
| Many projects open at once | One heavy JVM heap per project | One process, one window per project; per-project tree, model and language servers (live for the focused window and one more); shared adb, devices and daemons | v1 |
| Kotlin and Java intelligence | In-process K2 analysis and PSI | Rust index always; kotlin-lsp on by default for one active project if gate G1 passes; JDT LS in v1.5 if G4 passes | v1 |
| Android XML and manifest | android plugin resource model | Syntax, schema completion, aapt2 errors after build. Full resource intelligence is an open gap | v1 |
| Build, variants, run configurations | Tooling API | `gradlew` CLI with injected properties | v1 |
| Build APK and AAB | Build menu: Build APK(s), Build Bundle(s), Generate Signed | `assemble<Variant>` and `bundle<Variant>`; outputs found through the redirect files | v1 |
| Install and launch | adblib session install | `adb install` then `am start`; `android run` as an alternative | v1 |
| Device manager | sdklib plus gRPC | AVD .ini files, emulator CLI, discovery files, adb | v1 |
| Logcat | adblib | Streamed logcat with pid, tag and level filters | v1 |
| SDK manager | sdklib in-process | `sdkmanager` or `android sdk` | v1 |
| Git: status, diff, commit, branches, fetch, pull, push, log, blame | git4idea runs the git CLI | git CLI | v1 |
| Git: shelf, interactive rebase, 3-way merge | git4idea, with REST callbacks for editor and askpass | git CLI. v1: stash and 3-way merge view; v1.5: shelf store and rebase editor | v1 |
| Terminal | terminal plugin (pty4j) | Native PTY plus a VT parser | v1 |
| Agent tools over MCP | Gemini plugin, in-process | Rusty Studio's MCP server: build, run, screenshot, logcat, emulator, diagnostics | v1 |
| Claude Code in the terminal | Claude Code JetBrains plugin | `claude` in Rusty Studio's terminal with the MCP server pre-registered | v1 |
| Claude Code agent panel | None built in | ACP client running `claude-agent-acp` | v2 |
| Android Studio layout, VS Code themes | IntelliJ New UI, IntelliJ themes | Own dock layout; imports VS Code theme JSON | v1 |
| JVM debugger | JDI over JDWP | v1.5, before KMP (v1 only launches with -D and a Rusty Studio-owned forward so Studio can attach). Debug adapter over `adb forward … jdwp:<pid>` | v2 |
| Embedded emulator and device mirroring | gRPC streamScreenshot, screen-sharing-agent | gRPC stream; emulator's own window meanwhile | v2 |
| Lint | lint-ide in-process | `gradlew lint` report | v2 |
| Unit and instrumented tests | Gradle plus UTP | Gradle test tasks, JUnit XML results | v2 |
| Open KMP project | Kotlin MPP Tooling API model | kotlin-lsp imports the build; Rusty Studio reads source sets and the AGP dump for Android targets | v2 |
| Run KMP app on iOS simulator | KMP plugin: Gradle framework task, then xcodebuild | `embedAndSignAppleFrameworkForXcode`, `xcodebuild`, `simctl` | v2 |
| Open Flutter project | Flutter plugin: `flutter daemon`, Dart analysis server | `flutter daemon` plus `dart language-server` | v3 |
| Dart intelligence | Dart analysis server | `dart language-server` (LSP) | v3 |
| Flutter run, hot reload and restart | flutter daemon `app.restart` | `flutter run --machine`, same `app.restart` | v3 |
| Run Flutter app on iOS simulator | Flutter plugin plus Xcode | `flutter run --machine --device-id=<udid>` | v3 |
| Dart and Flutter debugger | Dart VM service | `flutter debug_adapter` (DAP) | v3 |
| Compose preview | layoutlib in-process | `android preview` renders the shown preview to a PNG out of process (D13) | v1 (light) |
| Apply Changes and delta install | deployer agent | `android run --use-delta-install` | v2 |
| Layout inspector | App Inspection agents | `android layout` tree | Later |
| Profilers | transport agents, Perfetto | `android profiler`, Perfetto traces | Later |
| NDK and C++ | clangd, LLDB | clangd over LSP, LLDB | Later |
| Gemini, Firebase, Play integrations | Bundled plugins | None | Out of scope |

## Architecture

Rusty Studio is one Rust process: a GPU-rendered UI plus async core services. Every heavy capability runs as a supervised child process behind a documented protocol. Nothing JVM-based is loaded into Rusty Studio's own address space, so a stuck language server or build can never freeze typing.

*Diagram: One small Rust process supervises every heavy child process (Rusty Studio process model · 1 Rust process, 10 kinds of child, devices reached over adb and simctl)*

The JVM children (the Gradle daemon, the Kotlin compile daemon, kotlin-lsp for one active project, and jdtls from v1.5) are where the memory goes. The Rust index also runs as its own child, so a malformed jar can crash only the indexer. The supervisor starts each child on first need, shows its memory live, records it in the ledger, and stops it after an idle timeout the user can set. Devices are not children: Rusty Studio reaches a phone through adb and an iOS simulator through simctl.

### UI toolkit

**Recommendation: gpui**, with Iced as the fallback if gpui's pre-1.0 API churn becomes too costly. gpui was built for Zed's code editor, so large text views and 60+ fps scrolling are its proven case.

| Toolkit | Version | Licence | Fit for Rusty Studio |
| --- | --- | --- | --- |
| [gpui](https://github.com/zed-industries/gpui) | 0.3.0 | Apache-2.0 | GPU-rendered, built for an editor. Pre-1.0: "releases can include breaking API changes" |
| Iced | 0.14.0 | MIT | Elm-style, mature widgets. Text editing at IDE scale less proven |
| egui | 0.38.0 | MIT or Apache-2.0 | Immediate mode, simple. Redraws the whole frame each time, so large editors cost more |
| Slint | 1.19.1 | GPL-3.0 or Slint royalty-free / commercial | Licence choice needed before use |
| Tauri | 3.0.0-alpha.7 | Apache-2.0 or MIT | Webview UI adds a browser engine's memory, which works against the goal |
| Fork of [Zed](https://github.com/zed-industries/zed) | n/a | GPL-3.0-or-later | Editor, LSP and terminal for free, but the whole product becomes GPL. Zed extensions cannot add panels ([docs](https://zed.dev/docs/extensions)) |

Zed's editor crates are GPL even though gpui is Apache-2.0. Rusty Studio uses gpui only and writes its own editor component, or the product takes on the GPL.

### Window layout and themes

Rusty Studio copies Android Studio's window layout and reads VS Code colour themes, so it looks like a clean editor and works like Studio.

**Layout ([IntelliJ New UI](https://www.jetbrains.com/help/idea/new-ui.html), [tool windows](https://www.jetbrains.com/help/idea/tool-windows.html), [Android Studio UI](https://developer.android.com/studio/intro/user-interface)).**

- **Header.** Project switcher (lists every open project, so it is also the multi-project entry point), branch widget, and run widget: run configuration, device picker, Run, Debug, Stop.
- **Left bar.** Project, Commit (with a Stash tab; Shelf in v1.5), Resource Manager (v2), Agent (v2).
- **Right bar.** Device Manager, Gradle tasks, Running Devices (v2).
- **Bottom bar.** Logcat, Build, Problems, Terminal, Git Log, Run.
- **Centre.** Editor tabs with vertical and horizontal splits.
- **Status bar.** Breadcrumbs, line and column, language-server state, and one chip per running child (Gradle, kotlin-lsp, emulator) with its RSS and a Stop action.
- **Modes.** Compact mode (shorter toolbars and headers) and distraction-free mode, as Studio has.

Rusty Studio draws its own docks on gpui: left, right and bottom, each holding panels as tabs, with draggable splits. The layout is saved per project in `.kiln/layout.json`. Zed's dock lives in its GPL workspace crate, so Rusty Studio does not reuse it.

*Diagram: One toolbar, one sidebar, the editor in the middle, everything else one click away (IDE layout mockup · header, three tool bars, editor, bottom panel, status bar)*

The mockup borrows from Xcode and VS Code. From Xcode: one unified toolbar with Run and Stop, a scheme and device picker, and a centre pill that reports the last action ("Build succeeded · 0.9 s · installed"). From VS Code: an icon activity bar with a change-count badge, a quiet tinted sidebar, tabs with a breadcrumb under them, and a status bar along the bottom. From Android Studio: the right-edge Device Manager and Gradle bars and the Logcat panel. Colours come from the active VS Code theme, and the status bar carries each child process's memory.

Visual style: Apple (owner decision, 2026-12-15), chosen from three probes of the main view. The canvas [Rusty Studio main view: three style probes](https://claude.ai/artifact/E8G4Swd6DbMtfqC1ZiJdF2) holds the Apple style's guidelines, its main view and its states in light and dark, with the Google and Zed probes on a second page. The mockup above shows the earlier layout until it is redrawn in the Apple style.

**Themes ([VS Code colour themes](https://code.visualstudio.com/api/extension-guides/color-theme), [theme colours](https://code.visualstudio.com/api/references/theme-color), [semantic highlighting](https://code.visualstudio.com/api/language-extensions/semantic-highlight-guide)).** Rusty Studio reads a VS Code theme JSON as it is:

- `type` (`dark` or `light`); `colors`, a map of workbench keys; `tokenColors`, entries of `{"scope", "settings": {"foreground", "fontStyle"}}`; `semanticTokenColors`, selectors of the form `type.modifier:language`.
- tree-sitter captures are named with TextMate scopes (for example `entity.name.function.kotlin`), so `tokenColors` apply directly, most specific scope first. rscode works the same way and recolours on a theme change without re-parsing.
- Semantic tokens from the language servers are layered on top, using VS Code's standard types (`namespace`, `class`, `function`, `method`, `variable`, `property`, `parameter`, `keyword`, ...) and modifiers (`declaration`, `readonly`, `static`, `deprecated`, ...).

| Rusty Studio surface | VS Code key |
| --- | --- |
| Editor | `editor.background`, `editor.foreground`, `editorLineNumber.foreground` |
| Left and right docks | `sideBar.background`, `sideBar.border`, `sideBarTitle.foreground` |
| Tool-window bars | `activityBar.background`, `activityBar.foreground` |
| Bottom dock | `panel.background`, `panel.border`, `panelTitle.activeForeground` |
| Editor tabs | `tab.activeBackground`, `tab.inactiveBackground`, `tab.activeBorder` |
| Status bar | `statusBar.background`, `statusBar.foreground` |

A missing key falls back to the nearest surface's value, then to Rusty Studio's built-in dark or light theme. Users add a theme by dropping its `.json` into Rusty Studio's themes folder, or by picking a `.vsix`, whose `package.json` lists themes under `contributes.themes[]` (`label`, `uiTheme`, `path`). Downloading from Open VSX is v2: its download API was not confirmed. Zed's theme importer is GPL, so Rusty Studio writes its own mapping.

**Reference: [rscode](https://github.com/rokartur/rscode).** rscode is a Rust port of VS Code on a gpui fork, Apache-2.0 with Microsoft's MIT notice, and about three weeks old. Its README reports 232 MiB peak against VS Code's 1,203 MiB on one machine (self-reported).

- **Patterns Rusty Studio copies.**
  - Models are plain data with no gpui, so they are tested without a window.
  - The main thread never waits on another process.
  - Keys, menus and commands share one command path.
  - Each window part redraws on its own, with render-count tests.
  - Background tokenizing drops stale results by version.
  - Typing and scroll budgets are gated by a benchmark harness.
- **What Rusty Studio avoids.**
  - rscode's design is VS Code's, and every language feature, Git and the debugger go through a Node or Bun extension host.
  - Its buffer is `Vec<String>`, where Rusty Studio uses a rope.
  - It depends on a single-company gpui fork with 45 patched files.

### Core building blocks

- **Text:** a rope buffer, tree-sitter grammars for Kotlin, Java, XML, Dart, Groovy and KTS (highlighting and folding without a language server).
- LSP host: if a server advertises workspaceFolders with changeNotifications, one process per (language, project JDK, server version) shared through `didChangeWorkspaceFolders`; otherwise one per project. Started on the first file open and stopped after the idle timeout. Requests are cancelled when the user moves on.

  Language-server JDKs. Each server gets two JDKs, and Rusty Studio configures them separately. The **project JDK** is what the server analyses against (JDK classes, language level). It is the JDK Gradle uses for the project, found as in "Environment and JDK" below, which is JDK 21 for most Android projects. The **runtime JDK** only launches the server process. Current releases need JDK 25 for that: kotlin-lsp v262.4739.0 says it "requires JDK 25 to run" (source: its release notes), and Red Hat's jdtls distribution makes Java 25 the minimum for the JDK that launches the server (source: its marketplace page; the upstream jdtls README still says 21, which may be stale). Configuration (inferred, not yet run):
  - jdtls: `java.configuration.runtimes` holds one entry, `JavaSE-21`, pointing at the project JDK and marked default. `java.jdt.ls.java.home` points at the runtime JDK.
  - kotlin-lsp: the project JDK comes from its Gradle import, which reads the project's toolchain. Rusty Studio sets `JAVA_HOME` for the server process to the runtime JDK only, never for Gradle.
  - If no JDK 25 is installed, Rusty Studio offers to download one, with the user's confirmation, and keeps it under Application Support for servers only. Still open: whether to pin kotlin-lsp to the last release that launches on JDK 21 instead, so most users need no second JDK.
- **Async runtime:** tokio. Every child runs in its own process group so the supervisor can stop the whole tree.
- **gRPC:** tonic, with client code generated from the `.proto` files the emulator ships in `$SDK/emulator/lib` (*observed*: `emulator_controller.proto`, `snapshot_service.proto`, `ui_controller_service.proto` and 8 more).
- **Terminal:** a native PTY plus a VT parser.
- **Code layout:** one crate with a module per service until compile times force a split. No plugin API in v1.

### Rules every service follows

- Each action shows the exact command or protocol call it ran, with a copy button.
- Each child has an owner, a start reason, a live RSS figure and a stop button.
- Output is streamed and parsed incrementally. Nothing waits for a child to exit before showing text.

### JVM budget: Rust first

Rusty Studio runs no JVM while a user reads, edits and navigates Android code. A JVM starts only for Gradle (sync and builds) and, opt-in, for kotlin-lsp; every other job is Rust inside the Rusty Studio process.

| Job | JVM tool it replaces | Rusty Studio, in Rust | JVM left |
| --- | --- | --- | --- |
| List, install, update SDK packages | `sdkmanager`, a Java launcher: 126 MB peak, 0.38 s for `--list_installed` (observed). The Android CLI also bundles a JRE and `main.jar` (201 MB on disk): 163 MB peak, 2.25 s for `android sdk list` (observed) | v1 lists installed packages by reading each `package.xml` (21 in this SDK, observed) and runs `sdkmanager` to install or update, so Google's tool records licence acceptance. A Rust installer waits for v2 | None |
| Create and edit AVDs | `avdmanager` (Java launcher, observed) | v1 lists and boots AVDs by reading their `.ini` files; creating one runs `avdmanager`. Writing `.ini` files directly waits for v2 | None |
| Read an APK: app id, launcher activity, size | `apkanalyzer` (Java launcher, observed); Studio's DefaultApkActivityLocator | zip reader plus a binary-XML (`AndroidManifest.xml`) and `resources.arsc` parser | None |
| Devices, install, logcat | adblib in Studio's heap | adb socket protocol in Rust | None |
| Git reads: status, log graph, blame, diff | git4idea in Studio's heap | the git CLI for all reads and writes, so Rusty Studio sees what hooks, credentials and the terminal see; only .git/HEAD and rebase state are read directly | None |
| Kotlin and Java navigation: outline, go to declaration, find usages by name, completion of project and library names, imports | K2 and PSI in Studio's heap | Rusty Studio's index: tree-sitter over sources plus a class-file reader over dependency jars (names, signatures, Kotlin metadata) | None |
| Type-aware completion, inference, refactors, errors while typing | K2 | kotlin-lsp, opt-in per project, stopped after 15 minutes idle | kotlin-lsp (unmeasured) |
| Kotlin compile | Kotlin compile daemon (376 MB after the first build, observed) | Kotlin daemon kept by default: a one-line edit took 0.60–0.71 s with it and 2.16–2.27 s with `-Pkotlin.compiler.execution.strategy=in-process` (observed). In-process is a per-project low-memory mode | Kotlin daemon kept by default (581 MB, observed) |
| Sync, build, lint, tests | Gradle | Gradle CLI | Gradle daemon (1.7 GB after a cold build, observed) |

**Gradle stays, used less.** Measured on Hello (observed, warm daemon):

- No-op build: 0.52–0.55 s plain, 0.38–0.42 s with the configuration cache reused. About 0.28 s of that is the Gradle client JVM starting: `gradlew --version` alone takes 0.27–0.29 s.
- One-line Kotlin change with the configuration cache: 0.60–0.71 s with the Kotlin daemon (compile step 0.23 s), but 2.16–2.27 s with `-Pkotlin.compiler.execution.strategy=in-process` (compile step 1.78 s), n=4.
- Clean rebuild, warm daemon: 2.59 s, or 0.70 s with `--build-cache` (21 of 36 tasks from cache).
- Cold daemon, `clean assembleDebug`: 7.56 s, of which startup 1.40 s, configuration 1.33 s and tasks 3.93 s (`--profile`).

Rusty Studio passes `--configuration-cache` and `--build-cache` per run, never by editing project files, and falls back to a plain run when a project's plugins reject the configuration cache. The Kotlin compile daemon stays the default because it makes edits about three times faster; in-process compilation is a per-project low-memory mode that saves the daemon's 581 MB. Rusty Studio never passes daemon JVM options (`org.gradle.jvmargs`), because a different option set starts a second daemon beside the terminal's. Gradle daemons stop by their own idle timeout or by process id from Rusty Studio's daemon ledger, never through `gradlew --stop`, which kills every daemon of that Gradle version, Android Studio's and the terminal's included. This machine's `~/.gradle/gradle.properties` sets `-Xmx4g` and overrides the project's `-Xmx1536m` (observed); Rusty Studio shows the value in effect beside the daemon's RSS.

**Why Gradle is not rewritten in Rust.**

- `build.gradle.kts` files are Kotlin programs, and AGP, KSP, Hilt, Room and the Compose compiler plugin are JVM code; a Rust build tool would still have to run them.
- The compilers are JVM too: `d8` and `apksigner` are shell launchers for Java on this machine, and kotlinc is JVM (observed); only `aapt2` is native.
- [Buck2](https://buck2.build/), a Rust build system that builds Android apps, still calls kotlinc and d8.
- A Rust orchestrator would therefore save Gradle's configuration time, which the configuration cache already cuts to about half a second, and it would lose compatibility with every plugin.
- A Rusty Studio-native debug-build fast path stays a research item after v3, and only if M0 shows Gradle's own overhead dominates the edit-build-run loop on large projects.

### How Gradle works, and which parts Rusty Studio takes over

A study of Gradle 8.14.3 and AGP source (Apache-2.0, read as source, not decompiled), with runs on a copy of Hello under Gradle 9.0.0. Hello has one module and no AndroidX, Compose or KSP, so claims about large builds are inferred.

| Phase | What Gradle does | Rusty Studio's part |
| --- | --- | --- |
| Client | `gradlew` starts a client JVM (0.27–0.29 s, observed) that finds or starts a daemon over loopback TCP with a per-daemon token | Skip the whole run when nothing changed (below) |
| Daemon | One registry per Gradle version in `~/.gradle/daemon/<version>/`. A daemon is reused only if the Java executable, the daemon JVM options, priority, agent status and native-services mode match; `-P` and `-D` values are not compared. Expires after 3 h idle, on low system memory, or on poor GC health | Never change JVM options; stop by ledger PID; set `-Dorg.gradle.daemon.idletimeout` (that it works from the command line is inferred) |
| Configuration | Init scripts, settings, then each build script. Cold: 0.30 s settings and 1.33 s configuring; warm: 0.05 s (observed) | Static Rust reader for the first view; `--configuration-cache` |
| Configuration cache | One entry per key (Gradle version, settings, requested tasks, some flags). `-P` values are checked separately, so changing `android.injected.build.api` between devices re-stores the entry each time (observed) | Show "reconfiguring for API 35" instead of hiding the cost; Rusty Studio cannot fix it from outside |
| Execution | Each task runs a fixed pipeline: load history, fingerprint inputs (MD5), skip if up to date, else try the build cache, run, store history in `.gradle/<ver>/executionHistory/` | Read nothing internal; parse `KILN-TASK` timings |
| File watching | The daemon keeps a virtual file system fed by FSEvents; no other process can read or feed it | Rusty Studio runs its own FSEvents watcher for the editor and the skip check |
| Build cache | Local cache `~/.gradle/caches/build-cache-1`, already shared by every project; HTTP protocol is `GET`/`PUT <url>/<key>` | `--build-cache` on every run; no Rust cache server |
| Tools | aapt2 is a pool of native daemons; d8, packaging (apkzlib) and signing run in the Gradle daemon heap; kotlinc in its own daemon or in-process | None: AGP owns their flags, incremental state and output layout |
| Dependencies | Files in `modules-2/files-2.1/<group>/<module>/<ver>/<sha1>/`; transforms (unpacked AARs, dexed libraries) in `caches/<ver>/transforms/`, 966 entries and 511 MB here | Rust index reads jars and AARs read-only, at paths from the synced model |

**Skipping Gradle when nothing changed (cut from v1).** It would recover the warm no-op's 0.38–0.55 s, most of it client start-up, but its key needs more than a dozen inputs and one miss installs a stale app. v1 only records, from the `KILN-TASK` lines, how often every task was already up to date. If pilot data shows more than 30% such runs and more than 1 s saved per run, the design kept here is built: a key over the project tree's files (excluding `build/`, `.gradle/` and `.kiln/`), the requested tasks and every `-P` and `-D` value, `JAVA_HOME`, `~/.gradle/gradle.properties`, `local.properties`, the debug keystore, the SDK packages in use, included builds outside the root, the last build's result and the output APK's entry hashes; off for dynamic or SNAPSHOT dependencies; verified in shadow mode before it is switched on.

**Comparing builds.** A whole-file APK hash cannot prove two builds are the same: three clean builds of Hello gave three different SHA-256s with identical contents, because only the zip entry order changed (observed). Rusty Studio compares the sorted list of (entry name, SHA-256 of the uncompressed bytes) plus the signer certificate digests from `apksigner verify --print-certs`.

**Never.** A Rust client for the daemon protocol, which is internal and changes per Gradle version. Reading or writing Gradle's binary stores (`executionHistory`, `configuration-cache`, `metadata-2.*`, `registry.bin`). Running aapt2, d8, packaging or signing outside AGP for build outputs. A Rust HTTP build-cache server on one machine, because the local cache is already shared.

**Later.** A small persistent JVM using the public Tooling API, which might save about 0.25 s per run and gives structured progress and cancellation (inferred, to measure in v2). Pre-warming the daemon on project open, opt-in, which saved about 2.3 s on the first build but keeps 639 MB resident (observed). Isolated Projects for faster sync, once Gradle calls it stable.

### Fast open and fast rerun: the parts of Gradle's job done in Rust

Rusty Studio opens and shows a project without running Gradle, and reruns an app after an edit with as little Gradle work as possible.

**Open without Gradle (v1).** A Rust reader builds a first project view from files alone:

- `settings.gradle(.kts)`: `rootProject.name` and literal `include(...)` calls give the module list. Hello has `include(":app")` (observed).
- `build.gradle(.kts)`, parsed with tree-sitter Kotlin or Groovy: plugin ids and literal `android { namespace, compileSdk, defaultConfig { applicationId, minSdk, targetSdk } }` values. All of Hello's are literals (observed).
- `gradle/libs.versions.toml`: libraries and versions, read as TOML.
- Source folders by convention (`src/<sourceSet>/java`, `kotlin`, `res`, `AndroidManifest.xml`) when they exist on disk.
- Library jars for the Rust index, from Gradle's cache at `~/.gradle/caches/modules-2/files-2.1/<group>/<artifact>/<version>/<sha1>/<artifact>-<version>.jar`, with `-sources.jar` beside it when present (observed for kotlin-stdlib 2.2.20; 244 groups in this cache).

Each fact records where it came from: static (read from files) or synced (from Gradle's model). A value the reader cannot evaluate, such as a variable, a function call or a convention plugin, stays unknown until a sync; it is never guessed. After the first sync, the model cached in `.kiln/` wins. A sync follows the policy in Project model and sync: an explicit Sync, or Build or Run while the model is never-synced or stale. A build-file change only marks the model stale. Budget: an interactive file tree within 300 ms with no JVM started.

**Rerun after an edit (v1).** Rerun is Gradle with the configuration cache and the build cache, then `adb install`, then `am start`. On Hello the observed parts add up to about 2 s: build 0.9 s for a one-line change, install 0.15 s, cold start 0.85 s; that the 0.9 s build used the Kotlin daemon is inferred from the later study's figures. Rusty Studio always runs Gradle in v1. It skips the install only when every APK path that `adb shell pm path <appId>` lists has a SHA-256 (from `adb shell sha256sum`) equal to the matching local APK's; any mismatch reinstalls. These two device commands have not been run yet (M0 check).

**Apply Changes (after v3).** Studio swaps new code into a running app through an on-device agent that redefines classes over JVMTI; its deployer is open source in AOSP `tools/base` ([source](https://android.googlesource.com/platform/tools/base/)). The panel rejected writing that agent in Rust: it would run inside the user's app across many API levels. If Apply Changes is built after v3, Rusty Studio reuses AOSP's Apache-2.0 deployer. Before then, `android run --use-delta-install` can be an opt-in in v2, only after it passes a stale-install test.

**Not planned.** Live Edit for Compose on Android needs the Compose compiler running inside the IDE, which is a JVM. Compose Hot Reload for desktop targets is covered in the KMP section (v2). Flutter hot reload replied in 50 ms (observed) and needs nothing more (v3).

### Tracing: where every second goes (v1)

Every Rusty Studio action and every build, install and launch is recorded as a timeline, so later versions optimise what was measured. Traces stay on the machine; nothing is uploaded.

**Rusty Studio's own spans.** Each service opens a span with the Rust `tracing` crate: start-up, open project, static read, index, sync, LSP request, build, install, launch, Git command and MCP tool call. Every span carries its project, the exact command it ran, and its child process's RSS at start and end. Spans are written in the Chrome trace JSON format, which Perfetto opens.

**Gradle task timings, without build scans.** Rusty Studio's init script registers a shared build service as a task-completion listener (`BuildEventsListenerRegistry.onTaskCompletion`). The listener prints one line per task, `KILN-TASK <path> <startMs> <endMs> <result>`, which Rusty Studio parses into the same timeline. Observed on Hello with the configuration cache on: 45 task lines, both when the cache entry was stored and when it was reused. The first, cold-daemon build took 9 s; `:app:compileDebugKotlin` took 2,309 ms, `:app:dexBuilderDebug` 316 ms and `:app:packageDebug` 150 ms. The reused run took 393 ms. `--profile` writes Gradle's own HTML report as a fallback.

**Device side.** Launch time comes from `am start -W` (`TotalTime` 848 ms on Hello, observed). On-device Perfetto traces are a later option.

**One run, one trace.** A Run produces a single timeline: static read or sync, Gradle configuration, each task, install, launch and first frame. Traces are saved to `.kiln/traces/<timestamp>.json`, keeping the last 50 per project. A Trace tab in the bottom panel shows the timeline, the ten slowest steps and a comparison with the previous run. Agents read the same summary through an MCP tool, `get_trace {run_id?}`.

**Budget.** Span-level tracing is always on and must cost under 1% CPU. Finer levels are switched on per session.

### Many projects open at once

Android Studio keeps each open project's indexes, PSI caches and services in its single heap, and each project tends to bring its own Gradle daemon. Opening a second project is therefore expensive (*inferred*: two-project memory was not measured in this study). Rusty Studio is designed so that the tenth open project costs about as much as the first idle one.

**What one Rusty Studio process holds per project:** the file tree, the synced model JSON (about 200 KB for Hello), open buffers, Git status, run configurations and UI state. Nothing JVM-based.

**What is shared across all projects:**

| Resource | Shared how | Why it is safe |
| --- | --- | --- |
| adb server and device registry | One per machine | adb already serves all clients through port 5037 |
| Emulators and iOS simulators | One instance per AVD or udid, visible to every project | A device is not tied to a project; Run asks which project's app to install |
| Flutter device daemon | One per Flutter SDK version | Device discovery is SDK-wide; each `flutter run` session stays per app |
| Gradle daemons | Gradle reuses a daemon when the Gradle version, JVM and JVM args match | Rusty Studio shows which projects share each daemon and stops idle ones |
| Language servers | One process per language per project, live for the focused window and one more (owner decision, 2026-12-15) | kotlin-lsp 271 ignores workspace folders added after start (measured) |
| Git | Stateless `git` processes per command | Nothing to share |

**What starts per project, only on use:**

- Sync: a Gradle run for the sync dump, only on an explicit Sync or on Build or Run while the model is never-synced or stale. The model is cached in `.kiln/` and reused on the next open, so reopening needs no Gradle run.
- **Language servers:** each project window runs its own servers. Only the focused window starts one; the focused window and the most recently focused other window keep theirs (the live cap), and a background window's servers stop after 2 unused minutes. Owner decision, 2026-12-15 (D12).
- **Run sessions:** build, install, launch, logcat filter, and a Flutter run session.

**Switching projects** is a change of focused window inside one process. Under the live cap (D12) it can start the focused project's language server and stop the least recently focused window's; a background project keeps its last diagnostics on screen.

**Budgets.**

- Each additional idle project: ≤ 20 MB in Rusty Studio's own RSS.
- Opening a previously synced project, to an interactive file tree: ≤ 300 ms.
- No JVM starts until the user builds, runs or syncs, or turns on deep analysis.

**Open.**

- Measured for kotlin-lsp 271 (report, "Many projects: kotlin-lsp, one server or several"): it ignores folders added to a running server, so sharing one would mean restarting it with every folder (19–41 s) whenever a project opens or closes. One shared server costs about 30–50 MB per extra folder against about 600–700 MB per extra server; the owner chose the cap over the restarts. jdtls and the Dart analysis server are unverified.
- Android Studio's actual cost for a second project is unmeasured. It is the first comparison in the measurement protocol.

## Agent integration

Rusty Studio is agent-ready in v1 in two ways. It serves every IDE capability as an MCP tool, and it runs the user's own Claude Code against those tools inside Rusty Studio. Neither path needs an API key in Rusty Studio: Claude Code keeps its own login and billing.

### Rusty Studio's MCP server (v1)

- **Protocol.** MCP, spec revision 2026-07-28 ([spec](https://modelcontextprotocol.io/specification/latest)), with the Rust SDK `rmcp` 3.14.0, Apache-2.0 ([crate](https://crates.io/crates/rmcp)). Whether rmcp implements 2026-07-28 is unverified. Rusty Studio speaks the revision Claude Code negotiates.
- **Transport.** The server runs inside the Rusty Studio process, so it adds no child. Streamable HTTP on `127.0.0.1` at a random port, with a per-session token in a header. `rusty mcp --project <path>` is a stdio mode of the same binary that forwards to the running Rusty Studio, reading the token from a 0600 file in `~/Library/Application Support/Kiln/`.
- **Registration.** When the user turns on agent tools for a project, Rusty Studio runs `claude mcp add --scope local rusty -- rusty mcp --project <path>`, which writes nothing into the repository. A team that wants the server shared can confirm writing `.mcp.json` (`{"mcpServers":{"rusty":{"command":"rusty","args":["mcp","--project","."]}}}`); Claude Code asks each user to approve project servers ([Claude Code MCP](https://code.claude.com/docs/en/mcp.md)).
- **Results.** Tools return parsed results and file paths, never raw logs, to keep agent tokens low. Screenshots are downscaled to 1,280 px on the long side, and logcat is bounded by line count.

| Tool | What it does | Backed by (observed timing) |
| --- | --- | --- |
| `list_devices` | Emulators, devices, AVDs; iOS simulators from v2 | adb `host:track-devices`, AVD .ini files, discovery files |
| `start_emulator {avd}` | Boot and wait until ready | emulator CLI, then `sys.boot_completed` (15–29 s cold) |
| `stop_emulator {serial}` | Stop one Rusty Studio started | `adb emu kill` |
| `screenshot {serial, annotate?}` | PNG of the screen | `adb exec-out screencap -p` (0.96 s, 1440 × 3120, 1.2 MB); with `annotate`, `android screen capture --annotate` (1.33 s) |
| `ui_tree {serial}` | View hierarchy with bounds | `adb exec-out uiautomator dump /dev/tty` (2.7 s, 9 KB XML) or `android layout` (JSON) |
| `tap`, `swipe`, `type_text` | Drive the UI | `adb shell input tap x y` (0.07 s), `input swipe`, `input text` |
| `build {module, variant, kind: apk\|aab}` | Build and return status, output path and problems | `assemble<Variant>` or `bundle<Variant>` plus the build parser |
| `install_and_run {module, variant, serial}` | Install, launch, return pid | The install-and-launch sequence |
| `logcat {serial, package?, level?, since?, max_lines}` | Recent log lines | Rusty Studio's ring buffer, filtered |
| `diagnostics {path?}` | Errors and warnings | Language servers plus the last build's problems |
| `open_file {path, line}`, `show_diff {path, new_text}` | Put a file or a proposed change in front of the user | Rusty Studio's editor and diff view |
| `run_gradle_task {task}` | Any Gradle task | `gradlew`; needs a click in Rusty Studio each time |
| `sync_project` | Refresh the project model | The sync init script |

**Safety.** Each tool is marked read-only or side-effecting in its MCP annotations. Every agent call lands in Rusty Studio's command log next to the user's own, with the exact command it ran. Destructive steps (uninstall or clear app data, delete an AVD, arbitrary Gradle tasks) need a click in Rusty Studio, whatever the agent's own permission mode.

**Transport hardening.** The MCP transport spec, revision 2025-06-18 (the 2026-07-28 text was not checked), says servers must validate the Origin header ([source](https://modelcontextprotocol.io/specification/2025-06-18/basic/transports)). Rusty Studio listens on 127.0.0.1 only and rejects any request that carries an Origin header or whose Host is not `127.0.0.1:<port>`. The token is 32 random bytes in `~/Library/Application Support/Kiln/mcp.json` `{port, token, pid, start_time}`, mode 0600, deleted on exit and ignored when that pid is not alive with that start time; `rusty mcp` re-reads it on reconnect. One Rusty Studio instance per user, enforced with `flock` on `Application Support/Kiln/lock`.

**Default output caps.** logcat returns at most 200 lines and requires a package or tag filter; diagnostics at most 50, errors first; the UI tree only clickable or text nodes `{id, text, bounds}`, at most 300; screenshots as JPEG quality 70 at 1,280 px on the long side. Tool descriptions say that device and app text is untrusted. A side-effecting call on a project Rusty Studio has never built needs a click, because a build runs the project's own build-script code.

**Prior art.** [mobile-mcp](https://github.com/mobile-next/mobile-mcp) (Apache-2.0) exposes screenshot, tap, swipe, element list, install and device logs over adb. Google's Android CLI has an official Claude Code plugin ([agent plugins](https://developer.android.com/tools/agents/android-cli/agent-plugins)). Rusty Studio's tool shapes follow mobile-mcp's so prompts carry over, and add what only an IDE has: the project model, build problems and editor state.

### Claude Code inside Rusty Studio

- **v1: in the terminal.** Rusty Studio's terminal starts `claude` in the project root with the MCP server registered. Claude Code edits files on disk. Rusty Studio's file watcher reloads open buffers, and asks first when a buffer has unsaved edits. Observed here: Claude Code 2.1.318, whose `claude mcp add` takes stdio and HTTP servers.
- **v2: an agent panel over ACP.** Rusty Studio implements an [Agent Client Protocol](https://agentclientprotocol.com/protocol/overview) client (JSON-RPC over stdio, protocol version 1, Apache-2.0) with the crate `agent-client-protocol` 5.9.0. It spawns `claude-agent-acp` (npm `@agentclientprotocol/claude-agent-acp` 0.117.1, Node 22 or later), or the adapter's standalone binary pointed at the user's `claude` through `CLAUDE_CODE_EXECUTABLE`, which needs Claude Code 2.1.328 or later ([adapter](https://github.com/agentclientprotocol/claude-agent-acp)). Rusty Studio implements `session/request_permission` as an approval dialog and renders `session/update` (messages, tool calls, plans). It also serves `fs/read_text_file` and `fs/write_text_file`, so the agent sees unsaved buffers and its edits arrive as reviewable diffs, and `terminal/*`, so its commands run in Rusty Studio's terminal. Other ACP agents work through the same client.
- **Not relied on: Claude Code's `/ide` protocol.** Anthropic's IDE plugins run a WebSocket MCP server and write a token to `~/.claude/ide/<port>.lock`; the CLI sends it in `X-Claude-Code-Ide-Authorization` ([docs](https://code.claude.com/docs/en/vs-code-settings.md)). The full tool list (`openDiff`, `getCurrentSelection`, ...) comes only from a [third-party write-up](https://github.com/coder/claudecode.nvim/blob/main/PROTOCOL.md), and nothing says the protocol is supported for other IDEs. ACP is the documented path.

The ACP adapter is a Node process whose memory is unmeasured; it starts only when the panel opens and follows the same idle-stop rule as other children.

## Subsystem specs

Each subsystem below has five parts: contract, real sample, states, failures, and an acceptance check against the Hello sample project (`dev.kiln.hello`, AGP 8.13.0, Gradle 8.14.3, one `Activity`, no AndroidX).

### Project detection

- `pubspec.yaml` containing a `flutter:` SDK dependency → Flutter project. Its `android/` folder is also opened as a Gradle project.
- `settings.gradle(.kts)` → Gradle project. Any module applying `org.jetbrains.kotlin.multiplatform` → KMP project.
- Both can be true at once (a Flutter app with a native Android module). Rusty Studio shows one tree with a node per kind.

### Project model and sync (Gradle, Android)

**Contract.** Rusty Studio ships its own init script and runs:

```bash
gradlew --console=plain -Pandroid.injected.invoked.from.ide=true --init-script <kiln>/sync.init.gradle.kts kilnDumpModels
```

The script copies the technique `android describe` uses (*observed*, 92 lines). It hooks `plugins.whenPluginAdded` for `com.android.build.gradle.api.AndroidBasePlugin`, registers a task per model, asks `ToolingModelBuilderRegistry.getBuilder("com.android.builder.model.v2.models.<Model>")` for the model, and writes it with `JsonOutput`. Rusty Studio's script differs from the CLI's in three ways:

- It also runs for `com.android.library` and `com.android.kotlin.multiplatform.library`. The CLI only dumps application and dynamic-feature modules.
- It also dumps `AndroidDsl` and `Versions`. Observed with the CLI's script extended to four models: all four dumped in 2 s warm; `AndroidDsl.json` 6 KB (`defaultConfig.applicationId`, `versionCode`, `targetSdkVersion`), `Versions.json` 1 KB (`agp` 8.13.0 plus a model version per model).
- It writes to `build/kiln/<Model>.json` and prints one machine-readable line per file: `KILN-MODEL <module-path> <model> <absolute-path>`.

**Sample (observed).** `BasicAndroidProject.json` is 125 KB and `AndroidProject.json` is 76 KB for one module. Every field path below was checked against the dump, with the value shown. Files serialise as `java.io.File` objects, `{"absolute":true,"absolutePath":"…","canonicalPath":"…",…}`: Rusty Studio reads `absolutePath`. Fields Rusty Studio reads:

| Need | Model | Field path | Value on Hello |
| --- | --- | --- | --- |
| Module path and kind | BasicAndroidProject | `path`, `projectType` | `:app`, `APPLICATION` |
| Source folders | BasicAndroidProject | `mainSourceSet.sourceProvider.{javaDirectories, kotlinDirectories, resDirectories}[].absolutePath`, `.manifestFile.absolutePath` | `app/src/main/java`, `…/kotlin`, `…/res`, `…/AndroidManifest.xml` |
| Namespace | AndroidProject | `namespace` | `dev.kiln.hello` |
| Variants | AndroidProject | `variants[].name` | `debug`, `release` |
| Application id | AndroidProject | `variants[].mainArtifact.applicationId` (not on the variant itself) | `dev.kiln.hello` |
| Min SDK | AndroidProject | `variants[].mainArtifact.minSdkVersion.apiLevel` | 26 |
| APK task and output | AndroidProject | `variants[].mainArtifact.assembleTaskName`, `.assembleTaskOutputListingFile.absolutePath` | `assembleDebug`, `…/apk_ide_redirect_file/debug/…/redirect.txt` |
| AAB task and output | AndroidProject | `variants[].mainArtifact.bundleInfo.bundleTaskName`, `.bundleTaskOutputListingFile.absolutePath` | `bundleDebug`, `…/bundle_ide_redirect_file/debug/…/redirect.txt` |
| Signing config | AndroidProject | `variants[].mainArtifact.signingConfigName`, `.signed` | read, not yet used |

**States.** never-synced → syncing → synced or failed, and synced → stale. Editing `*.gradle(.kts)`, `gradle.properties`, `gradle/libs.versions.toml` or `local.properties` moves synced to stale and shows a "Sync now" banner. A sync runs only on an explicit Sync, or on Build or Run while the model is never-synced or stale. Opening a project never starts a JVM; the static reader serves until then. Sync passes `--no-configuration-cache`, because the model task reads the project at execution time, and builds each module's models inside a try/catch so one bad module prints `KILN-MODEL-ERROR <path> <message>` instead of failing the rest (inferred, M0 check).

**Failures.** A failed sync keeps the last good model and marks it stale. Gradle's "What went wrong" block is shown verbatim with file links.

**Acceptance.** On Hello, Rusty Studio lists module `:app`, variants `debug` and `release`, min SDK 26, task `assembleDebug`. Observed timing for the same dump through `android describe`: 16 s with a warm Gradle cache.

**Open.** Per-variant dependencies (`VariantDependencies`) need a `ModelBuilderParameter`. Whether a hand-built parameter works from an init script is unverified. The editor does not need it, because kotlin-lsp imports the build itself. Only a Dependencies view does, so it is v2.

### Build

**Contract.**

```bash
gradlew --console=plain -Pandroid.injected.invoked.from.ide=true -Pandroid.injected.enableStableIds=true [-Pandroid.injected.build.api=<api> -Pandroid.injected.build.abi=<abi>] <assembleTaskName>
```

The `build.api` and `build.abi` values come from the target device's `getprop ro.build.version.sdk` and `ro.product.cpu.abilist`. That is what Studio injects on Run (*source*).

**Output parsing.** Rusty Studio parses line by line as output arrives:

| Line shape | Source | Example (observed, with `invoked.from.ide=true`) |
| --- | --- | --- |
| `> Task :app:compileDebugKotlin` | Gradle | Task progress tree |
| `AGPBI: {json}` | AGP-wrapped tools (aapt2 seen) | `{"kind":"error","text":"Android resource linking failed","sources":[{"file":"…/AndroidManifest.xml","position":{"startLine":5,"startColumn":76,"endColumn":84}}],"original":"ERROR: …","tool":"AAPT"}` |
| `ERROR: <path>:<l>:<c>-<c>: AAPT: error: <msg>` | aapt2, also printed beside its AGPBI line | `ERROR: …/AndroidManifest.xml:6:77-85: AAPT: error: unexpected element <bogus> found in …` |
| `e: file://<path>:<line>:<col> <msg>` | kotlinc; not wrapped in AGPBI even with the flag | `e: file:///…/MainActivity.kt:10:54 Unresolved reference 'undefinedThing'.` |
| `<path>.java:<line>: error: <msg>` | javac | Not captured (Hello has no Java) |
| `BUILD SUCCESSFUL in 20s` / `BUILD FAILED` | Gradle | Final state |

AGPBI positions are 0-based: the same aapt2 error is line 6, column 77 in text and `startLine` 5, `startColumn` 76 in JSON. Rusty Studio adds 1 to both. When an AGPBI line and its plain `ERROR:` echo both arrive, Rusty Studio keeps the AGPBI one and drops the echo by matching `original`.

**APK and AAB.** Build APK runs `mainArtifact.assembleTaskName`; Build Bundle runs `bundleInfo.bundleTaskName` and reads its own redirect file (observed: `bundleDebug` in 2 s warm, `app/build/outputs/bundle/debug/app-debug.aab`, 759 KB; its redirect points at `bundle_ide_model/debug/produceDebugBundleIdeListingFile/output-metadata.json`). Release builds use the module's `signingConfig`; a signing wizard that writes one is v2.

**Projects without a wrapper.** Hello started with no `gradlew`. While Android Studio synced it, a `gradlew` and a Gradle 9.0.0 wrapper appeared in the project (observed timestamps; that Studio wrote them is inferred). Rusty Studio never writes a wrapper silently. With no `gradlew` it offers two choices: run a Gradle the user picks (a `~/.gradle/wrapper/dists` install or one on `PATH`), or create a wrapper after confirmation with `gradle wrapper --gradle-version <v>`, where `<v>` is the AGP-compatible version.

**States.** `idle` → `running` → `succeeded`, `failed` or `cancelled`. Cancel sends SIGINT to the `gradlew` process group, then SIGKILL after 10 s.

**Measured (observed).** Hello: cold build 20 s with 35 tasks; no-op rebuild 0.8 s. After one build the Gradle daemon held 1,722 MB RSS and the Kotlin compile daemon 376 MB. The daemon ran with `-Xmx4g` from `~/.gradle/gradle.properties`, not the project's `-Xmx1536m`; a later study saw its RSS reach 1.56 GB with 3% of the heap in use, because ParallelGC does not return committed heap. Studio's "Stop build daemons" runs `gradlew --stop`, which Rusty Studio does not copy.

**Acceptance.** The kotlinc error above appears in the Problems panel at `MainActivity.kt:10:54`, and a click opens that position.

### Devices and emulator

**adb client.** Rusty Studio connects to `127.0.0.1:5037`. If that fails it runs `adb start-server` once and retries. Each request is a 4-hex-digit length plus the payload, and each reply is `OKAY` or `FAIL` plus a hex4-prefixed reason (*observed*):

```
> 000chost:version
< OKAY00040029
> 0012host:track-devices
< OKAY0015emulator-5554\tdevice\n   (one hex4 block per change)
> 0022host-serial:emulator-5554:features
< OKAY0112shell_v2,cmd,stat_v2,…,track_app,devicetracker_proto_format,…
```

The `<` replies are observed. The `>` request lines are reconstructed from the protocol: the prefix is the payload length in hex (`host-serial:emulator-5554:features` is 34 bytes, so `0022`).

Device states: `device`, `offline`, `unauthorized`, `authorizing`, `connecting`. Only `device` was observed; the other states come from adb help and services docs. Wireless pairing uses mDNS `_adb-tls-pairing._tcp` and `_adb-tls-connect._tcp` with a six-digit code (*source*) and is v2.

**AVD list.** Read `~/.android/avd/*.ini` and each `<name>.avd/config.ini`. Keys shown in the device manager (*observed*): `avd.ini.displayname`, `abi.type`, `hw.lcd.width`, `hw.lcd.height`, `hw.lcd.density`, `hw.ramSize`, `PlayStore.enabled`.

**Boot.**

```bash
$SDK/emulator/emulator -avd <id> -netdelay none -netspeed full -grpc-use-token
```

- The emulator writes `~/Library/Caches/TemporaryItems/avd/running/pid_<pid>.ini` (*observed*). Keys: `avd.id`, `avd.name`, `avd.dir`, `port.serial` (5554), `port.adb` (5555), `grpc.port` (8554), `grpc.token`, `grpc.jwk`, `grpc.allowlist`, `emulator.version`, `cmdline`.
- The adb serial is `emulator-<port.serial>`. Rusty Studio matches the discovery file to the AVD by `avd.id`.
- Booted means gRPC `getStatus().booted == true`, with `adb shell getprop sys.boot_completed` = `1` as the fallback.
- Do not pass `-idle-grpc-timeout` unless Rusty Studio keeps a gRPC stream open: the emulator exits after that many seconds with no gRPC activity (*observed*, help text).

**Measured (observed).** Pixel 6 Pro AVD (arm64, 4 GB RAM, API 35), headless, read-only: cold boot 29.1 s ("Boot completed in 29138 ms"); `qemu-system-aarch64-headless` at 1,732 MB RSS, `netsimd` at 18 MB.

**Ready check (v1).** Rusty Studio polls `adb -s <serial> shell getprop sys.boot_completed` once a second until it prints `1`. A second cold boot of the same AVD (observed, `-no-window -read-only`): adb saw the device at 7 s and `sys.boot_completed` was `1` at 15 s. The gRPC boot signal waits until the gRPC auth header is verified.

**Stop.** `adb -s <serial> emu kill` → `OK: killing emulator, bye bye` (*observed*).

**Open.** The gRPC auth header that carries `grpc.token` is unverified (most likely `authorization: Bearer <token>`). No gRPC call was made in this study.

### Install and launch

The sequence, with observed timings on Hello:

1. Read the redirect file at `assembleTaskOutputListingFile`, a two-line file: `#- File Locator -` then `listingFile=../../../../outputs/apk/debug/output-metadata.json`, a path relative to the redirect file.
2. Read `output-metadata.json` (version 3): `applicationId`, `variantName`, `elements[].outputFile` (`app-debug.apk`).
3. `adb -s <serial> install -r -t <apk>` → `Performing Streamed Install` / `Success`, 0.15 s.
4. `adb -s <serial> shell cmd package resolve-activity --brief -c android.intent.category.LAUNCHER <appId>`. The last line is the component: `dev.kiln.hello/.MainActivity`.
5. `adb -s <serial> shell am start -W -n <component> -a android.intent.action.MAIN -c android.intent.category.LAUNCHER` → `Status: ok`, `LaunchState: COLD`, `TotalTime: 848`. For debug, add `-D`.
6. Track the process: socket `track-app` (hex4 + protobuf `AppProcesses { ProcessEntry { pid, debuggable, process_name, package_names, waiting_for_debugger, … } }`, *source*). Fallback `pidof <appId>` → `2020`.

**Failures.** An `INSTALL_FAILED_*` line from `pm` is shown with a fix action. For a signature mismatch the action is "Uninstall and retry", which needs confirmation because it deletes app data. A launch with no launcher activity says so and offers a component picker.

**Alternative.** `android run --device=<serial> --apks=<apk>` did the same in 5 s (*observed*) and adds delta install. Rusty Studio v1 keeps the adb sequence so every step is visible. `android run` is a v2 option for delta install.

### Logcat

**Contract.** `adb -s <serial> logcat -v epoch,uid` streamed through `shell,v2:`, the format observed below. Adding `printable` is untested. Filters (package, level, tag, text) are applied in Rusty Studio, so changing a filter needs no restart.

**Sample (observed).** `1797267612.157 10149  2020  2020 I KilnHello: onCreate` = epoch seconds, uid, pid, tid, level, tag, message.

**Parser.** `^\s*(\d+\.\d+)\s+(\S+)\s+(\d+)\s+(\d+)\s+([VDIWEFA])\s+(.*?): (.*)$`. Lines that do not match continue the previous entry (stack traces).

**Bounds.** A ring buffer of 200,000 entries per device. Older entries drop with a visible "N lines dropped" marker.

**v2.** `logcat -B` binary (`logger_entry`: `len`, `hdr_size`, `pid`, `tid`, `sec`, `nsec`, `lid`, `uid`, *source*) removes text parsing.

### SDK manager

- **List:** `sdkmanager --list_installed` prints a `Path | Version | Description | Location` table (*observed*).
- **Install / uninstall / update:** `sdkmanager "<path>"`, `--uninstall`, `--update`.
- **Licences:** `sdkmanager --licenses` is interactive. Rusty Studio shows each licence text and sends `y` only after the user accepts it in the UI.
- **Gotcha (observed).** cmdline-tools 19.0 warned "This version only understands SDK XML versions up to 3 but an SDK XML file of version 4 was encountered". `avdmanager` and `sdkmanager` also printed `line 173: test: : integer expression expected`. Rusty Studio detects an outdated cmdline-tools and offers `android sdk update`, or uses `android sdk list` when the Android CLI is installed.

### Language intelligence

| Language | Server | Runtime | Status (source) |
| --- | --- | --- | --- |
| Kotlin (Android, KMP, JVM) | [kotlin-lsp](https://github.com/Kotlin/kotlin-lsp) v271.3588.0, 2026-11-28 | JDK 25 since v262 | Alpha. Imports Gradle and KMP itself; AGP support experimental; experimental DAP attach |
| Java | [Eclipse JDT LS](https://github.com/eclipse-jdtls/eclipse.jdt.ls) | Java 25 minimum | Active. Gradle via Buildship; Android import experimental. EPL-2.0 |
| Dart | `dart language-server` | Ships with the Dart SDK | Stable |
| Android XML, manifest | None found |  | Gap: Rusty Studio ships schema completion from the platform's `attrs.xml` and shows aapt2 errors after a build |
| Gradle KTS | kotlin-lsp |  | Script support unverified |

**JDK 25 is required and missing on this machine** (*observed*: only JBR 17, Temurin 21 and Homebrew OpenJDK 21). Onboarding must detect a JDK 25 (`/usr/libexec/java_home -v 25`) or offer to download one, with the user's confirmation.

**Lifecycle.** Rusty Studio's Rust index serves navigation, outline and name completion at once, with no JVM. If gate G1 passes, kotlin-lsp starts by default for Kotlin projects, for one active project at a time: opening it for another project stops the least recently used one. It is downloaded on the user's consent and never bundled; Rusty Studio sets its `-Xmx` and uncommit flags and records any Gradle daemon its import starts. If G1 fails, kotlin-lsp is opt-in. jdtls (v1.5) starts only for projects with `.java` sources. Both stop after 15 minutes idle (configurable), and their memory is shown in the status bar. Neither has been measured yet.

### Flutter projects (v3)

**Detection.** A `pubspec.yaml` whose `dependencies` has the key `flutter` is a Flutter root. This is the Flutter IntelliJ plugin's rule ([FlutterUtils.java](https://github.com/flutter/flutter-intellij/blob/main/src/io/flutter/FlutterUtils.java)). `android/` and `ios/` are helper folders. `android/` is also synced as a Gradle project, and its `settings.gradle.kts` includes `$flutter.sdk/packages/flutter_tools/gradle`.

**SDK discovery, in order:**

1. The `flutter` package path in `.dart_tool/package_config.json`, two folders up.
2. `flutter.sdk=` in `android/local.properties`.
3. `.fvm/flutter_sdk` when `.fvmrc` exists.
4. `which flutter`, two folders up.
5. A path the user picked.

The Dart SDK is `$FLUTTER_ROOT/bin/cache/dart-sdk`.

**Device daemon.** One `flutter daemon` per Flutter SDK version, shared by every open project, started with env `FLUTTER_HOST=RustyStudio`. Messages are one JSON array per line: `[{"id":1,"method":"daemon.version"}]`. Live capture (*observed*, Flutter 3.44.1):

| t (s) | Message |
| --- | --- |
| 0.29 | `daemon.connected` `{"version":"0.6.1","pid":…}` |
| 4.01 | Reply to `daemon.version`: `"0.6.1"` |
| 5.26 | `device.added` macOS desktop, with `capabilities.hotReload/hotRestart` |
| 5.27 | Reply to `emulator.getEmulators`: both AVDs |
| 5.37 | `device.added` Chrome (web) and `emulator-5554` (`emulatorId` = the AVD id) |
| 5.52 | `device.added` iOS Simulator |
| 9.37 | `device.added` a wireless physical iPhone; reply to `device.getDevices` |

- The daemon process used 81 MB RSS.
- `device.getDevices` answered only after wireless discovery finished (9.4 s). Rusty Studio therefore shows devices from `device.added` events as they arrive, and never blocks on `getDevices`.
- **One device registry.** Android device ids from the daemon equal adb serials (`emulator-5554`). Rusty Studio's adb tracker stays the owner of Android devices, and the daemon adds iOS, desktop and web targets.

**Run.** Debug runs use:

```
flutter run --machine --track-widget-creation --device-id=<id>
```

The Flutter IntelliJ plugin also passes `--start-paused` ([FlutterSdk.java](https://github.com/flutter/flutter-intellij/blob/main/src/io/flutter/sdk/FlutterSdk.java)), because its debugger resumes the app. Rusty Studio has no Dart debugger until later in v3, so it leaves the flag out; the observed iOS run below used exactly this command. Profile and release runs add `--profile` or `--release`.

- **Events:** `app.start` {appId, deviceId, mode}, `app.debugPort` {wsUri}, `app.started`, `app.log`, `app.progress` (`finished:true` ends it), `app.stop`.
- **Hot reload on save:** `app.restart` {appId, fullRestart:false, reason:"save"}. **Hot restart:** `fullRestart:true`. A reply `code` of 0 means success. Stop is `app.stop`, detach is `app.detach`.
- Rusty Studio accepts only stdout lines that start with `[{` and end with `}]`, and keeps the last 100 stderr lines for error reports (as the plugin does).

**Analysis.** `dart language-server --client-id=rusty --client-version=<v>` with initializationOptions `onlyAnalyzeProjectsWithOpenFiles: true` (bounds memory), `flutterOutline: true`. Rusty Studio renders `dart/textDocument/publishClosingLabels` and the Flutter outline.

**Debug (v3).** `flutter debug_adapter` speaks DAP. Launch args are `program`, `cwd`, `toolArgs`; the custom requests are `hotReload` and `hotRestart`. How to pick the device (`toolArgs: ["-d", <id>]`) is unverified.

**DevTools.** The daemon's `devtools.serve` returns {host, port}. Rusty Studio opens `http://<host>:<port>?uri=<wsUri>` in the system browser.

**Acceptance.** `flutter create` a sample, run it, edit a string, save, and see the change through hot reload within 2 s. Observed on an iOS simulator (next section): hot reload replied in 50 ms and hot restart in 180 ms. The same run on an Android emulator is not yet captured.

### Kotlin Multiplatform projects (v2)

**Detection.** A module that applies `org.jetbrains.kotlin.multiplatform`.

**Editor intelligence.** kotlin-lsp imports Gradle KMP builds itself (*source*: README), so Rusty Studio hands it the project root and nothing else.

**Project tree.** Android Studio gets KMP structure from the Tooling API model `KotlinMPPGradleModel`, backed by KGP's `kotlin-gradle-plugin-idea` (dependency data is protobuf-serialisable). Rusty Studio's v1 avoids a JVM client: its sync init script gains a Groovy task that reads the `kotlin` extension dynamically and writes `build/kiln/kmp.json`:

- `targets[]`: `name`, `platformType` (`androidJvm`, `jvm`, `native`, `js`, `wasm`).
- `sourceSets[]`: `name`, `dependsOn[]` names, `kotlin.srcDirs`, `resources.srcDirs`.

The tree groups source sets by the default hierarchy (`commonMain` → `appleMain` → `iosMain` → `iosArm64Main`…). Reading these DSL properties from an init script is *inferred* and needs a test on a real KMP project.

**Android target.**

- A KMP module with `com.android.library` is covered by the AGP model dump.
- A module with `com.android.kotlin.multiplatform.library` (AGP 8.10+, configured in `kotlin { android { } }`) has one variant, no build types and no flavours. Whether the AGP v2 models cover it is unverified. If they do not, Rusty Studio uses its Gradle task names.

**Run targets.**

| Target | Command | Scope |
| --- | --- | --- |
| Android app module | Same as the Android path | v1 |
| Desktop JVM (Compose) | `gradlew :<module>:run` | v2 |
| Desktop with Compose Hot Reload | `gradlew :<module>:hotRunJvm`, reload with `gradlew :<module>:reload` | v2 |
| iOS simulator | Gradle builds the framework, then `xcodebuild` with `OVERRIDE_KOTLIN_BUILD_IDE_SUPPORTED=YES` so the Xcode phase `embedAndSignAppleFrameworkForXcode` skips its second build, then `xcrun simctl install` and `launch` | v2 |
| Tests | Per-target test tasks from the task list | v2 |

The exact `xcodebuild` and `simctl` sequence JetBrains' KMP plugin runs is not documented. Rusty Studio's v2 spec for iOS needs a captured run first.

**Acceptance.** Not yet exercised: no KMP project was built in this study. The first v1 milestone for KMP is the Compose Multiplatform wizard template opening with a correct source-set tree and running on Android and desktop.

### iOS simulator (v2 for KMP, v3 for Flutter)

Rusty Studio boots, shows, runs on and stops iOS simulators for Flutter and KMP projects, through `xcrun simctl` and `xcodebuild`. This requires macOS with Xcode. Observed here: Xcode 27.2 (27B52) with simulator runtimes iOS 18.5, 26.5 and 27.0.

**List.** `xcrun simctl list devices available --json` returns devices keyed by runtime id. Each device has `name`, `state` (`Booted`, `Shutdown`), `udid`, `deviceTypeIdentifier`, `isAvailable`, `dataPath`, `logPath` and `lastUsedAt` (*observed*). Rusty Studio merges these with the Flutter daemon's `device.added` events by `udid`, so one simulator appears once.

**Lifecycle commands** (*observed* in `simctl help`):

| Action | Command | Observed result |
| --- | --- | --- |
| Create | `xcrun simctl create <name> <deviceTypeId> <runtimeId>` | Not exercised |
| Boot | `xcrun simctl boot <udid>` | Returned in 1.3 s |
| Wait until usable | `xcrun simctl bootstatus <udid> -b` | Ready 68.9 s after boot (first cold boot of an iPad mini, iOS 27.0) |
| Show window | Open the simulator host app with the device | `Simulator.app` is absent in Xcode 27.2; `DeviceHub.app` is present and likely replaces it (*inferred*) |
| Install | `xcrun simctl install <udid> <path/App.app>` | Exercised through `flutter run` |
| Launch | `xcrun simctl launch [--terminate-running-process] <udid> <bundleId>` | `dev.kiln.helloFlutter: 66779` (bundle id and pid) in 0.20 s |
| App logs | `xcrun simctl spawn <udid> log stream --style compact --predicate 'process == "<Executable>"'` | `Runner[66779:1f7a6a] (Flutter) flutter: The Dart VM service is listening on http://127.0.0.1:…` |
| Stop app | `xcrun simctl terminate <udid> <bundleId>` | Exit 0 |
| Shut down | `xcrun simctl shutdown <udid>` | Exit 0 |
| Erase, delete | `xcrun simctl erase <udid>`, `delete <udid>` | Not exercised; both need confirmation in Rusty Studio |

Rusty Studio only shuts down simulators it booted. A simulator that was already booted when Rusty Studio started is left running.

**Run a Flutter app on a simulator (observed).** `flutter run --machine --track-widget-creation --device-id=<udid>`, started with `FLUTTER_HOST=RustyStudio`:

| Step | Cold run | Warm run |
| --- | --- | --- |
| `app.progress` "Running Xcode build…" finished | 49.4 s (Xcode build 34.1 s) | 8.5 s (Xcode build 3.4 s) |
| `app.debugPort` with `wsUri`, `app.devTools` URI, `app.dtd` URI | 58.9 s |  |
| `app.started` | 59.1 s | 10.7 s |
| `app.restart` fullRestart:false (hot reload) |  | 50 ms, reply `{"code":0,"message":"Reloaded 0 libraries"}` |
| `app.restart` fullRestart:true (hot restart) |  | 180 ms, reply `{"code":0}` |
| `app.stop` |  | Reply `true`, then the `app.stop` event |

Two findings from this run shape the spec:

- **Build errors arrive on stderr, not as events.** The first attempt failed: Flutter 3.44.1's template sets `IPHONEOS_DEPLOYMENT_TARGET` to 13.0, but Xcode 27.2 accepts only 15.0 to 27.2.x. The only events were `app.progress` then `app.stop`; the reason was on stderr. Rusty Studio keeps the stderr tail, parses Xcode's error lines into the Problems panel, and offers this specific fix as an edit the user confirms.
- **stdout carries noise.** About 25 non-protocol lines from macOS's Shortcuts action indexer (`WFIsolatedShortcutRunner …`) appeared in `flutter run`'s stdout. Accepting only lines that start with `[{` and end with `}]` is required, not optional.

**Run a KMP iOS app on a simulator.** Rusty Studio reproduces what JetBrains' KMP plugin documents: build the Kotlin framework with Gradle first, then let Xcode skip its own Kotlin build phase.

```bash
gradlew :shared:embedAndSignAppleFrameworkForXcode   # run with the Xcode env vars below
xcodebuild -project iosApp/iosApp.xcodeproj -scheme iosApp -configuration Debug \
  -destination 'platform=iOS Simulator,id=<udid>' -derivedDataPath build/kiln/ios \
  OVERRIDE_KOTLIN_BUILD_IDE_SUPPORTED=YES build
xcrun simctl install <udid> build/kiln/ios/Build/Products/Debug-iphonesimulator/<App>.app
xcrun simctl launch --terminate-running-process <udid> <CFBundleIdentifier from the app's Info.plist>
```

This sequence is *inferred* from the KMP docs and `simctl help`; it has not been run on a KMP project yet. Debugging Kotlin/Native on iOS (LLDB) is v2.

**Showing the simulator.** Xcode 27.2 ships no `Simulator.app`; its device app is `DeviceHub.app` (bundle id `com.apple.dt.Devices`, version 27.2), which registers the URL scheme `devices:` (observed in its Info.plist). Whether `open -b com.apple.dt.Devices` or a `devices:` URL shows one udid's screen is untested. Until it is, Rusty Studio boots the simulator, runs the app and shows its log; the window is the user's to open.

**Not in v2 or v3.** Physical iOS devices (the Flutter daemon already lists them, including wireless ones), embedding the simulator screen inside Rusty Studio, and creating simulator runtimes.

**Acceptance.** From a shut-down simulator: one Run click boots it, waits for `bootstatus`, builds, installs and launches the Flutter sample. Hot reload on save changes the screen. Stop terminates the app and leaves the simulator booted until the user shuts it down.

### Git

Android Studio's Git support is IntelliJ's git4idea plugin (15 MB in the bundle, *observed*). It runs the native `git` executable for every write and most reads, and parses the output. Its UX comes from four pieces of engineering: callback helpers for credentials and editors, hunk-level staging on the real index, a 3-way merge view, and the shelf. Rusty Studio rebuilds all four on the `git` CLI. Facts about git4idea are *source*, read from [intellij-community](https://github.com/JetBrains/intellij-community) master on 2026-12-14 (Apache-2.0 headers).

**Process rules.**

- Every invocation: `git -c core.quotepath=false -c log.showSignature=false <cmd>` (git4idea's globals), with `LC_ALL=C` so output parses the same in every locale.
- Read-only polling commands add `GIT_OPTIONAL_LOCKS=0` so they never contend with the user's own `git` in a terminal.
- Branch, HEAD and rebase or merge state are read straight from `.git` files (`HEAD`, `packed-refs`, `refs/`, `MERGE_HEAD`, `rebase-merge/`), as git4idea does. `git for-each-ref` is the fallback for reftable repositories.
- A file watcher on `.git` (`index`, `HEAD`, `refs/`, `packed-refs`, `rebase-merge/`, `info/exclude`) and on `.gitignore` triggers a status refresh, debounced by 500 ms.

**Credentials and editors.** git4idea sets `GIT_ASKPASS`, `SSH_ASKPASS` (with `SSH_ASKPASS_REQUIRE=force`) and `GIT_EDITOR` to generated scripts. Those scripts POST to the IDE's built-in HTTPS server on 127.0.0.1, using the env vars `INTELLIJ_GIT_ASKPASS_HANDLER` and `INTELLIJ_GIT_ASKPASS_PORT`. Rusty Studio does the same with a small helper binary, `kiln-git-helper`, that talks over a Unix socket:

| Env var Rusty Studio sets | Value | Helper behaviour |
| --- | --- | --- |
| `GIT_ASKPASS`, `SSH_ASKPASS` | `kiln-git-helper askpass` | Sends git's prompt to Rusty Studio; Rusty Studio shows a dialog; the answer goes to stdout. Cancel exits non-zero |
| `SSH_ASKPASS_REQUIRE` | `force` |  |
| `GIT_SEQUENCE_EDITOR` | `kiln-git-helper todo` | Rusty Studio opens the rebase todo editor on the given file |
| `GIT_EDITOR` | `kiln-git-helper message` | Rusty Studio opens a commit-message editor |
| `KILN_GIT_SOCKET`, `KILN_GIT_TOKEN` | Socket path, one-time token | Authenticates the helper to this Rusty Studio window |

Rusty Studio never stores a credential itself. git's own credential helper stays in charge.

**Status and gutter.**

- Status: `git status --porcelain=v2 -z --untracked-files=all`.
- Gutter diff: compare the editor buffer with the HEAD blob (`git cat-file -p HEAD:<path>`), recomputed on each edit.

**Commit selected hunks.** git4idea works on the real index; Rusty Studio instead uses a temporary index (panel decision), so other staged files and a concurrent terminal git are untouched:

1. Copy `.git/index` to a temporary file and set `GIT_INDEX_FILE` to it. Build the partial file content from the chosen hunks, write it with `git hash-object -w --stdin --path <p>`, then `git update-index --cacheinfo <mode>,<sha>,<path>` in the temporary index.
2. `git write-tree` on the temporary index, then `git commit-tree <tree> -p HEAD -F <msgfile>` (amend: the parent of HEAD; signoff added to the message; hooks run by Rusty Studio when not skipped).
3. `git update-ref <branch> <new> <old>`: a compare-and-swap that fails if the branch moved meanwhile.
4. Refresh the real index for the committed paths only with `git update-index --cacheinfo`, then delete the temporary index. How hooks behave outside `git commit` is an M0 check.

Named changelists, which move chunks between lists from the gutter, are v2. v1 uses staging-area mode.

**Shelf.** (v1.5) A shelf is an IDE-side patch, separate from `git stash`: it can hold a subset of changes, down to single hunks. git4idea stores each shelf as a folder under `<project>/.idea/shelf/` with a `shelved.patch` (unified diff) and copies of binary files. Rusty Studio design:

- **Store:** `~/Library/Application Support/Kiln/shelves/<project-hash>/<id>/shelved.patch`, binaries beside it, and `shelf.json` (name, created time, base commit, file list).
- **Shelve:** write `git diff --binary HEAD -- <paths>` (or Rusty Studio's generated partial patch), then revert those changes in the working tree with `git apply -R`.
- **Unshelve:** `git apply --3way <patch>`. Conflicts open the merge view. A failed or partly applied shelf stays in the list.
- **Compatibility:** Rusty Studio lists shelves found in `.idea/shelf/*/shelved.patch` and can unshelve them, so work shelved in Android Studio is not lost on switching.
- Like git4idea, untracked files cannot be shelved in v1.

**Interactive rebase.**

- Start: `git -c core.commentChar=\u0001 rebase -i <base>` with the env vars above. The odd comment character (git4idea's choice) lets commit messages keep lines that start with `#`.
- The todo editor shows one row per commit: action (`pick`, `reword`, `edit`, `squash`, `fixup`, `drop`), hash and subject, reorderable by drag. Saving writes `<action> <hash> <subject>` lines and the helper exits 0. Cancel makes the helper exit non-zero, so git aborts with nothing changed.
- `reword` and `squash` reach `GIT_EDITOR`. Rusty Studio pre-fills messages typed in the todo editor, as git4idea does.
- Stops: a conflict opens the merge view. An `edit` stop shows a banner with Continue, Skip and Abort, which run `git rebase --continue`, `--skip` and `--abort`.
- Progress ("3 of 7") comes from `.git/rebase-merge/msgnum` and `end`.

**Merge conflict resolution.**

- **Detect:** `git ls-files --exclude-standard --unmerged -t -z`. Status codes `DD`, `AA` and any code containing `U` are conflicts.
- **Load:** `git cat-file -p :1:<path>` (base), `:2:` (yours), `:3:` (theirs). During a rebase or unstash, "yours" and "theirs" are swapped for display, because stage 2 is the branch being rebased onto.
- **Conflicts list:** each file with Accept Yours, Accept Theirs and Merge…, plus "Resolve all simple conflicts".
- **Three-pane merge view:**
  - Left = yours (read-only), centre = result (editable, starting from base), right = theirs (read-only).
  - Non-conflicting changes are applied automatically (a setting, on by default).
  - Per change: accept left, accept right, or ignore.
  - A magic-wand action resolves conflicts whose two sides change different words.
- **Save:** write the result, then `git add -- <path>`.
- **Deleted versus modified:** a missing stage means that side deleted the file. Rusty Studio asks keep or delete, then runs `git add` or `git rm`.
- **Binary files:** only whole-file choice. The chosen stage is written with `git cat-file -p :2:` or `:3:`, then `git add`.

**Sample (observed, scratch repository).** Hunk commit: one file with two changed hunks. Rusty Studio wrote the first-hunk-only content with `hash-object -w --stdin --path f.txt`, then ran `update-index --cacheinfo 100644,<sha>,f.txt` and `commit`. Afterwards `git diff` showed only the second hunk unstaged. Conflict: `merge` exited 1. `ls-files --unmerged -t -z` printed three entries tagged `M` with stages 1, 2 and 3, and `status --porcelain=v2` printed `u UU`. `cat-file -p :1:`, `:2:` and `:3:f.txt` returned base `c`, ours `c-main` and theirs `c-other`. After writing the result, `git add` and `commit`, status was empty.

**Git UI layout (copied from IntelliJ, [source](https://www.jetbrains.com/help/idea/version-control-integration.html)).**

- **Commit tool window, left bar.** Tabs Commit, Stash, Shelf. A changes tree grouped by directory, with Unversioned Files and a Merge Conflicts node. An Amend checkbox, a message box with history, and Commit and Commit and Push buttons ([commit](https://www.jetbrains.com/help/idea/commit-and-push-changes.html)). Rusty Studio v1 uses staging-area mode with per-hunk checkboxes in the diff preview.
- **Git tool window, bottom bar, Log tab.** Branches pane on the left; commit graph with message, author and date columns in the centre; changed files and commit details on the right. Filter bar: text or regex, Branch, User, Date, Paths. Labels: HEAD yellow, local branches green, remote branches violet ([log](https://www.jetbrains.com/help/idea/log-tab.html)).
- **Branch widget in the window header.** Shows the current branch with incoming and outgoing counts. Its popup lists Recent, Local, Remote and Tags with New Branch, Checkout, Compare, Merge into, Rebase onto, Pull, Push, Rename and Delete. During a merge or rebase it shows Continue and Abort ([branches](https://www.jetbrains.com/help/idea/manage-branches.html)).
- **Gutter markers.** Added green, modified blue, deleted a grey triangle. A click shows the old text with Revert and Show Diff.
- **Interactive rebase dialog.** A commit table with Pick, Edit, Reword, Squash or Fixup, Drop, move up and down, and Reset; then Start Rebasing. A stopped rebase raises a notification with Continue and Abort ([rebase](https://www.jetbrains.com/help/idea/edit-project-history.html)).
- **Conflicts.** A "Files Merged with Conflicts" dialog with Accept Yours, Accept Theirs and Resolve Manually. The merge window has three panes: yours (read-only, left), the result (editable, starts as the base, centre) and theirs (read-only, right). Its toolbar applies all non-conflicting changes; it closes with Apply Changes ([conflicts](https://www.jetbrains.com/help/idea/resolve-conflicts.html)).
- **Diff and blame.** The diff viewer toggles side-by-side and unified. "Annotate with Git Blame" puts author and date in the gutter, one colour per commit ([diff](https://www.jetbrains.com/help/idea/comparing-file-versions.html), [blame](https://www.jetbrains.com/help/idea/investigate-changes.html)).

**Log and history.**

- **Graph pass:** `git log --pretty=format:<record-marked fields> --decorate=full --encoding=UTF-8 HEAD --branches --remotes --tags`, reading hash, parents and commit time only. Rusty Studio computes lane layout itself.
- **Details:** fetched lazily with `git log --stdin --no-walk=unsorted` for visible rows.
- **Search:** v1 uses `git log --grep`. v2 adds a persistent trigram index over messages, like IntelliJ's VCS log index.
- **Blame:** `git blame --porcelain -l -t -w <rev> -- <path>`.
- **File history:** `git log --follow --name-status -- <path>`.

**Fetch, pull and push.** Push uses `--progress --porcelain` (with `--force-with-lease` when forcing), fetch uses `--progress --prune`. A progress bar weights git's phases as git4idea does: Counting objects 5%, Compressing 10%, Receiving or Writing 80%, Resolving deltas 5%.

**Acceptance.** Scripted throwaway repositories cover:

- (a) a three-commit interactive rebase with one reword and one conflict, resolved in the merge view;
- (b) (v1.5) a shelf round trip with one partial hunk and one binary file;
- (c) a hunk-level commit leaving other staged files untouched;
- (d) unshelving a patch created by Android Studio.

Each checks the final `git log` and `git status`.

## Implementation details (v1)

Added after review by a devil's advocate and an IDE engineer. Everything in this section is the reviewers' proposal and inferred unless tagged otherwise; none of its commands (for example `gradlew --status` pid discovery or logcat `-T` resume) has been run. Crate versions and licences were read from crates.io on 2026-12-14; numbers marked target are budgets, not measurements.

### Crates

| Job | Crate (version, licence) | Note |
| --- | --- | --- |
| Text buffer | ropey 1.6.1, MIT | O(1) snapshots, UTF-16 offsets, CRLF as one break |
| Parsing | tree-sitter 0.27.3; tree-sitter-kotlin-ng 1.1.0, -java 0.23.5, -xml 0.7.0, -groovy 0.1.2; all MIT | Grammar ABI under 0.27 is an M0 check |
| LSP types | lsp-types 0.97.0, MIT | Framing written by Rusty Studio; async-lsp 0.2.4 rejected because it pins lsp-types 0.95 |
| Files and search | notify 9.0.0, CC0-1.0; ignore 0.4.35 and grep-searcher 0.1.18, Unlicense/MIT | notify uses FSEvents on macOS |
| Processes | tokio 1.54.2, MIT; process-wrap 11.1.0; libproc 0.15.0, MIT | Process groups and `proc_pid_rusage` |
| Terminal | alacritty\_terminal 0.26.0, Apache-2.0 | VT parser and grid |
| Index | rusqlite 0.44.0 (bundled), MIT; cafebabe 0.9.0, 0BSD; prost 0.14.6, Apache-2.0; zip 9.9.0, MIT | Class files and Kotlin metadata |
| Editor | imara-diff 0.2.0, Apache-2.0; nucleo-matcher 0.3.1, MPL-2.0 (used unmodified); encoding\_rs 0.8.44; chardetng 1.0.0; ec4rs 1.2.0; xxhash-rust 0.8.21 | Diff, fuzzy match, encodings, .editorconfig |
| Ops and tests | tracing 0.1.44; hdrhistogram 7.6.0; insta 1.49.0; proptest 1.12.0; criterion 0.8.2 |  |

Where gpui 0.3.0 already pins a crate (parking\_lot, async-channel, schemars), Rusty Studio uses the same version. gpui 0.3.0 has no tokio dependency, so tokio futures are only polled on tokio (source: its manifest).

### Threading

- **Main thread.** gpui's foreground thread owns every entity and never blocks on I/O or a lock. Debug builds log any frame over 8 ms with the action that caused it.
- **CPU work.** Parsing, highlighting and diffing run on gpui's background executor. Indexing has its own pool of (cores − 2) threads at `QOS_CLASS_UTILITY`.
- **I/O.** One tokio runtime with 2 workers owns pipes, sockets and timers; the UI awaits a JoinHandle or an async-channel.

| Stream | Bound | On overflow |
| --- | --- | --- |
| logcat, terminal | Ring buffer | Drop the oldest; show a marker |
| Build output | Spill file `~/Library/Caches/Kiln/projects/<hash>/build-logs/<ts>.log`; the UI tails it | None: a slow UI never throttles Gradle |
| LSP diagnostics, progress | One slot per URI or token | Latest wins |
| File events | 100 ms batch per root | Above 10k paths, rescan that root |
| LSP requests | One per (kind, buffer) | Cancel the older one |

### Editor core

- **Buffer** `{rope, version, disk {mtime, size, inode, xxh3}, encoding, bom, eol}`. A transaction's list of `Edit {byte_range, new_text}` is the single source for tree-sitter's InputEdit, LSP didChange and anchor shifts.
- **Undo.** Linear stack of `{edits, inverse, sel_before, sel_after, source: user | agent | external}`. Typing within 1 s on one line coalesces. Cap 1,000 transactions or 32 MB (target). An external reload is one undoable step, so an agent's edit can be undone like the user's.
- **Multi-cursor.** A sorted list of selections, merged after every command; edits apply last to first in one transaction.
- **Limits (target).** Over 1 MB (owner decision, 2026-12-15; was 16 MB) or a line over 64 KB: large-file mode without tree-sitter, LSP or wrapping. Over 256 MB: refuse. A NUL byte in the first 8 KB: binary.
- **Encoding.** A BOM wins, then UTF-8, then chardetng's guess decoded with encoding\_rs. A save that cannot encode a character is blocked. Line endings are never normalised; new lines take the file's dominant ending.
- **Save.** Re-stat first; if the disk state differs from the recorded one (an agent or the terminal wrote it), offer Reload, Keep mine or Compare. Otherwise write a temp file in the same directory, copy metadata, fsync, rename, fsync the directory. Files with more than one hard link are backed up and written in place.
- **External change.** Same stat as Rusty Studio's last save: ignore. Same hash: refresh the stat. Clean buffer: reload and map cursors through a line diff. Dirty buffer: conflict banner. Changes from an agent touching many files arrive as one batch and one dialog.

### Syntax

- `tree.edit()` runs on the main thread; the reparse runs in the background with `parse_with_options` over rope chunks, and its progress callback aborts when a newer version exists ([source](https://docs.rs/tree-sitter/0.27.3/tree_sitter/struct.ParseOptions.html)).
- At most one parse in flight and one pending per buffer. Until it lands, old highlights stay on screen, shifted by the edits.
- Highlight queries run over the viewport plus one screen either side, invalidated by `changed_ranges`. A theme switch only recolours.

### Rust Kotlin and Java index

- **Stores.** `~/Library/Caches/Kiln/index/jars.sqlite`, keyed by jar SHA-1 and shared by every project; per project, `projects/<hash>/index.sqlite`, which attaches the jars database and filters to its classpath. WAL mode, 16 MB page cache.
- **Schema.** `files(id, unit, path, xxh3, mtime, lang)`; `symbols(id, file_id, name, name_lc, humps, kind, flags, owner_fqn, pkg, sig, start_byte, end_byte)`, indexed on `name_lc`, `humps` and `owner_fqn`.
- **Classpath.** From the synced model only: the init script also writes `build/kiln/classpath-<variant>.json` with the resolved `<variant>CompileClasspath` files (inferred, M0 check). Before the first sync: project sources plus `android.jar` for compileSdk. Generated sources and `R.jar` are re-indexed after each build. AARs are read through their `classes.jar`.
- **Class files.** Flags, supertypes, fields, methods with their Signature attribute, InnerClasses and RuntimeVisibleAnnotations; Code and synthetic members are skipped.
- **Kotlin metadata.** Decoded per JetBrains' Apache-2.0 reader (`BitEncoding.java`, `JvmProtoBufUtil.kt`): unpack `d1` from modified UTF-8, read the string table, then `ProtoBuf.Class` or `ProtoBuf.Package` by kind `k`; `d2` holds the strings. Members are matched by name because prost drops the proto2 extensions (inferred).
- **Merge with an LSP.** A ready LSP (initialised, import progress ended) wins. The index answers when the LSP is off, importing, returns nothing, or a definition request passes 500 ms; its answers carry an "approximate" badge and usages by name say "name matches". Rename, imports and type diagnostics come only from an LSP.
- **Size (inferred, G5).** About 32 MB resident per 10k files; cold index of 10k files ≤ 20 s; android.jar ≤ 3 s (target).

### LSP client

- **Capabilities.** positionEncodings utf-8 and utf-16, incremental sync, completion with snippets and resolve, pull and push diagnostics with versions, semantic tokens (full, delta, range), workspaceFolders, didChangeWatchedFiles fed by Rusty Studio's own watcher, workDoneProgress, applyEdit with documentChanges (LSP 3.17).
- **Timing (target).** didChange flushes before any request or after 50 ms idle. Completion: immediately on a trigger character, else after 30 ms; highlights and semantic tokens 150 ms; pull diagnostics and hover 300 ms. Timeouts: completion 2 s, definition 5 s, references and rename 30 s. Superseded requests get `$/cancelRequest`; late replies are dropped.
- **Diagnostics** are keyed by (uri, source: lsp, build or syntax). Build items dim once their file is edited; duplicates prefer the LSP.
- **Lifecycle.** `initialize` sends Rusty Studio's pid. JVM servers get an explicit `-Xmx`. After a crash: back off, restart, re-send didOpen for every open buffer. A server silent for 30 s shows Restart and falls back to the index.

### File watching

- One notify stream per project root, batched every 100 ms, fanned out to buffers, Git, the index, sync staleness and LSP watch globs.
- Always ignored: `.git/objects`, `build/`, `.gradle/`, `.kiln/`, `.idea/`, `.cxx/`, `node_modules/`, and `.dart_tool/` except `package_config.json`. `.gitignore` filters the tree and search but never staleness: `local.properties` is usually ignored and still matters.
- A rescan or dropped-events flag stats only that subtree, and breaks the skip-Gradle key until the next build.

### Process supervisor

- **States.** Starting → Ready ⇄ Busy or Idle → Stopping → Exited or Crashed → Backoff, plus Failed. Each record: `{kind, owners, argv, cwd, env_diff, pid, pgid, start_time, exe}`.
- **Spawn.** Each child leads its own process group with a stdin pipe, so it sees EOF if Rusty Studio dies. Exit is watched with kqueue `EVFILT_PROC`.
- **Stop ladders.** LSP: shutdown 3 s, exit 2 s, SIGTERM to the group 3 s, SIGKILL. gradlew: SIGINT 10 s, then SIGKILL. Terminal: SIGHUP 3 s, then SIGKILL. On quit all stop in parallel within 5 s.
- **Backoff.** 1 s doubling to 60 s, reset after 10 healthy minutes; 5 crashes in 10 minutes moves the child to Failed with its stderr tail shown.
- **Ledger.** `Application Support/Kiln/ledger.json` is written before a spawn is acknowledged: pid, start time (`PROC_PIDTBSDINFO`), exe, instance id. On the next launch a full match is adopted if it is an emulator and stopped otherwise; anything that does not match stays unknown. A pid alone never proves ownership.
- **Gradle daemons.** They leave gradlew's process group (inferred). Rusty Studio records a daemon as its own only when its build printed "Starting a Gradle Daemon", then reads the new pid from `gradlew --status`. Daemons Rusty Studio did not start are shown, and stopping one needs a confirm.
- **adb.** Only `$SDK/platform-tools/adb`; the adb server is never killed. On EOF: "reconnecting" with 0.5, 1, 2, 4 s backoff; on a version clash Rusty Studio names the other adb from `lsof -i :5037`. Logcat resumes with `-T <last epoch>` and drops duplicates.
- **Memory.** `proc_pid_rusage` phys\_footprint summed over descendants, every 2 s while a chip is visible and every 10 s otherwise.
- **Environment and JDK.** A Finder launch gets launchd's PATH (inferred), so Rusty Studio runs `$SHELL -l -i -c '/usr/bin/env -0'` once per launch with a 5 s timeout and passes the result to children, never storing or logging it. Rusty Studio assumes JDK 21 as the project JDK, because most Android projects build on it (owner decision, 2026-12-15). Gradle's JDK, first hit wins: `gradle/gradle-daemon-jvm.properties`, `org.gradle.java.home`, `.idea/gradle.xml` `gradleJvm`, `/usr/libexec/java_home -v 21`, then `-v 17` with a warning, then ask. Rusty Studio always passes `JAVA_HOME` and shows the JDK on the build chip. SDK: `local.properties` `sdk.dir`, then the environment, then `~/Library/Android/sdk`.

### Persistence and recovery

- **Per project.** `<root>/.kiln/` holds a `.gitignore` containing `*`, so it never shows in Git changes. It keeps layout, session and the cached model; shelves (v1.5) live under Application Support so git clean -fdx cannot delete them; settings meant for the team are un-ignored by the team. Rebuildable caches live in `~/Library/Caches/Kiln/projects/<hash>/`.
- **App.** `~/Library/Application Support/Kiln/`: settings, keymap, themes, ledger, crash journal, `kiln.sock`.
- **Settings.** JSONC layered default, user, project; schema from schemars; unknown keys warn; a version field drives migrations; writes go to a temp file then a rename.
- **Crash journal.** One second after the last edit, each dirty buffer is written to `backups/<project>/<buffer>.json` `{path, encoding, eol, base_xxh3, text}`. Rusty Studio builds with panic=abort, because a caught panic could leave shared state half-changed; the journal is what protects the user's work, and the indexer runs as a separate child. After an unclean exit, recovered buffers reopen dirty with a diff against disk.
- **Session restore.** Windows, splits, tabs and cursors come back; only visible tabs load their text. `rusty <path>` hands the path to a running instance over `kiln.sock`.

### Git write safety

- Hunk commits never touch the real index. Rusty Studio copies `.git/index` to a temporary file, stages the chosen hunks there with `GIT_INDEX_FILE` set, runs `git write-tree` and `git commit-tree`, then moves the branch with `git update-ref <ref> <new> <old>`, which fails if anything else moved it. A Git command running in the terminal, such as Claude Code's, can then never be overwritten (inferred, CI data gate).
- Shelve writes the patch and its JSON, fsyncs both and the directory, checks `git apply --check -R`, then reverts the working tree.
- `index.lock` (another tool, such as Claude Code in the terminal, running Git): retry 5 times at 200 ms, then show "Git busy (pid)". Rusty Studio never deletes the lock.

### Commands, terminal and packaging

- **Commands.** One registry `{id, title, mcp_exposed}` serves menus, the command palette (nucleo ranking plus recency) and agents. Keymaps: Android Studio for macOS by default (its double-Shift needs a 300 ms tap window), VS Code as an alternative.
- **Terminal.** alacritty\_terminal, one repaint per frame, `$SHELL -l`, 10k lines of scrollback; `path:line:col` opens in the editor.
- **Diagnostics.** No telemetry. Daily log files kept for 7 days, a panic file per crash, and "Export diagnostics" builds a local zip of logs, versions, the ledger and frame histograms with tokens redacted and no environment.
- **Testing.** gpui's TestAppContext for UI; golden captures per tool version in `tests/captures/<tool>/<version>/` with insta snapshots; a fake adb server selected through `ANDROID_ADB_SERVER_PORT`; a scripted LSP that stalls, crashes mid-request and sends applyEdit; a fake gradlew that honours SIGINT; proptest for undo and UTF-16 offsets; cargo-fuzz for binary XML, arsc, class files, metadata and adb; lifecycle tests that SIGKILL Rusty Studio and check the reap on relaunch. A nightly macOS arm64 job runs the pinned real tools against every command-contract row.
- **Packaging.** `Rusty Studio.app` holds `rusty` (UI plus `mcp` and `open` modes) and `kiln-git-helper`. Sign inside out with `codesign --options runtime --timestamp` (never `--deep`), notarise with `xcrun notarytool submit --wait`, staple, and keep every dSYM. Updates through Sparkle 2.11.0 (MIT) with an EdDSA-signed appcast and a daily check the user can turn off.

### Failure modes

| Subsystem | Failure | Detection | Recovery |
| --- | --- | --- | --- |
| Rusty Studio core | A panic in one project | Panic hook | Abort, relaunch, and the crash journal restores dirty buffers |
| Repository | `.kiln/` shows as changes | Git status | `.kiln/.gitignore` with `*`; caches outside the repo |
| File watcher | A build writes 100k files | FSEvents MustScanSubDirs | Ignored dirs; rescan only that subtree, at most once a second |
| Agent edits | Claude rewrites 40 files while buffers are dirty | Stat and hash | Clean buffers reload; dirty ones get one batched dialog |
| Gradle | Studio and Rusty Studio build the same project | "Timeout waiting to lock" | Show the holder; offer cancel |
| Gradle | Daemon expires on heap exhaustion | Output line | Show the `-Xmx` in effect and where it was set; retry once |
| Emulator | Boot never completes | No `boot_completed` in 180 s | Offer a cold boot (`-no-snapshot-load`); stop by pid |
| Emulator | Stale lock files after a crash | "multiple emulators" on stderr | If no live process owns the AVD, offer to delete the locks |
| Install | Split or multi-ABI outputs | More than one output element | Match ABIs to the device; `adb install-multiple` |
| Device | `emulator-5554` reused by another AVD | `adb emu avd name` | Key device state by serial plus AVD name and boot id |
| Flutter (v3) | "Waiting for another flutter command to release the startup lock" | stderr | Show the holder; never delete the lock |
| LSP | Alive but silent for 30 s | Timeout | Restart once, then mark unresponsive and fall back to the index |

### Performance targets

| Measure | Target | How measured |
| --- | --- | --- |
| Main-thread work per keystroke, 10k-line file | ≤ 2 ms | Frame timing log |
| Keystroke to pixels | p99 ≤ 16 ms | NSEvent timestamp to Metal presented time, hdrhistogram |
| Incremental reparse, 10k-line file | p95 ≤ 5 ms | tracing span histogram |
| Index completion, 1M symbols | p99 ≤ 30 ms | criterion |
| Logcat ring | ≤ 16 MB per device | dhat peak over a 10-minute replay at 10k lines/s |
| Idle project, 50 modules | ≤ 20 MB (the Goals figure), 0 wakeups per minute | `footprint`, `powermetrics --samplers tasks` |
| Git status, 100k-file repo | p95 ≤ 150 ms with `-unormal` and the untracked cache | hyperfine |
| Quit until owned children are gone | ≤ 5 s | Ledger check |

Rusty Studio reports `footprint` (phys\_footprint, what Activity Monitor shows) beside RSS in every measurement.

## Performance and memory budgets

On a one-screen app, Android Studio's own process held 2.2 GB and its sync helpers peaked at 1.8 GB more. Rusty Studio replaces that with a native process (target ≤ 150 MB) plus language servers. The Gradle daemon and the emulator cost about 1.7 GB each in either IDE. The size of the saving on Kotlin projects is not yet shown: kotlin-lsp is itself built on IntelliJ and is unmeasured, so milestone M0 measures it before any saving is claimed.

*Chart: Studio itself holds 2.2 GB; Gradle and the emulator need about 1.7 GB each in either IDE (ps RSS samples, Hello sample project, 2026-12-14 · Studio sampled every 30 s for 4 min)*

The Studio figures are from Android Studio Preview AI-253 (a canary build) and one small project. Larger projects will raise Studio's numbers and Gradle's together. The Dart server was measured on the Flutter template (observed): `dart language-server` answered `initialize` in 0.11 s and held 269 MB RSS, flat from 3 s to 60 s, as a single process. kotlin-lsp and jdtls were not measured: both need JDK 25, which this machine lacks.

### Targets for Rusty Studio (targets, not measurements)

| Measure | Target | How it is measured |
| --- | --- | --- |
| Rusty Studio process RSS, project open, idle | ≤ 150 MB | `ps -o rss` on the Rusty Studio pid |
| Rusty Studio process RSS, 20 files open, logcat streaming | ≤ 300 MB | Same |
| Cold start to first frame | ≤ 500 ms | Timestamp from exec to first presented frame |
| Open a 10,000-line Kotlin file | First paint ≤ 50 ms | Highlighting by tree-sitter, before any LSP reply |
| Keystroke to glyph on screen | p99 ≤ 16 ms with every child busy | Frame timing log |
| Logcat throughput | 10,000 lines/s with no dropped frames | Synthetic `logcat` replay |
| Idle JVM children | Stopped after 15 min (user setting) | Supervisor log |
| Process family at idle after a build | Gradle daemon + LSPs + Rusty Studio only, each shown in the status bar | Process tree sum |

### Measurement protocol

- Compare Rusty Studio and Android Studio on the same projects: Hello, a Flutter template app, a KMP Compose template, and one large real project.
- Sample the whole process family (`ps -axo pid,ppid,rss` from the IDE's pid down) every 30 s for 4 minutes after open, and again after build and run. This is the method used for the chart.
- Report cold (fresh daemons) and warm runs separately, with elapsed time and CPU time next to RSS.

## Panel decision: how to build Rusty Studio

Three reviewers argued the risks in two rounds: a senior Android developer (would a team switch, and what sends it back to Studio), a systems and reliability engineer (stability, memory, crash recovery), and a delivery and risk lead (small-team scope, upstream churn, licences). The release order v1 Android, v2 KMP, v3 Flutter was fixed by the product owner and not debated. By the end of round 2 all three agreed on kotlin-lsp's bounds, skipping Gradle, Apply Changes, UI components, Git, SDK tools, Java and agents. They still differed on three points, recorded where they arise: the debugger (two of three chose v1.5; the delivery lead's condition is kept as the trigger), the G1 memory threshold (2.5 GB against 1.5 GB), and the launch criterion (the delivery lead would block launch on 14 of 20 pilots retained rather than 8 of 10 design partners).

**Owner confirmation needed.** Three of these decisions narrow what the product owner asked for, and stand only once the owner confirms them:

- kotlin-lsp on by default (if G1 passes) puts a JVM in the editing loop, against "use the JVM as little as possible".
- Git, SDK installs and AVD creation stay on their command-line tools instead of Rust (gix and the Rust SDK and AVD writers are cut), against "use Rust wherever possible".
- Skipping Gradle and Apply Changes are cut from v1, against "faster hot refresh". What v1 keeps for a fast rerun: the configuration cache (no-op 0.38–0.42 s), the build cache, the Kotlin daemon (one-line edit 0.60–0.71 s against 2.16–2.27 s in-process), and the install skip by APK checksum.

**Positioning.** v1 is Studio's companion for the daily loop (edit, build, run, logcat, Git, agents), not a full replacement. Preview, profilers and lint stay in Studio. First users: Kotlin-first Android developers on Apple silicon who already drive Claude Code from a terminal, on Compose apps under about 100 modules. Not NDK-heavy, Java-heavy or design-heavy teams.

| Question | Decision | What reopens it |
| --- | --- | --- |
| Kotlin intelligence | kotlin-lsp on by default for Kotlin projects if G1 passes, for one active project at a time (least recently used stops), with Rusty Studio-set `-Xmx` and uncommit flags, its Gradle daemons in Rusty Studio's ledger, stopped after 15 idle minutes, downloaded on consent and never bundled. The Rust index always runs, as a child process, for instant open and as the fallback; its answers are badged | G1 over 2.5 GB (the delivery lead argued for 1.5 GB) or unaccounted daemons: the index becomes the default and v1 is not pitched at Kotlin teams |
| Debugger | v1.5, before KMP. v1 launches with `am start -D` and an `adb forward` that Rusty Studio owns and removes, so Studio's "Attach debugger" bridges the gap. No Debug button until it works | The M0 DAP spike: if kotlin-lsp's debug attach works on the large app with no new child process, a minimal debugger (attach, line breakpoints, step, threads, locals) ships in v1 |
| Skipping Gradle | Cut from v1. KILN-TASK lines record how often every task was already up to date | Pilot data shows more than 30% all-up-to-date runs and more than 1 s saved per run |
| Apply Changes | No Rust device agent. After v3, reuse AOSP's deployer if it is built. `android run --use-delta-install` may be a v2 opt-in after a stale-install test | Rerun time is the pilots' top complaint |
| UI components | Gate G0 first: a 3 engineer-week editor spike on the pinned gpui that must reach keystroke p99 ≤ 16 ms on a 10k-line file under a child-output flood. gpui-component (Apache-2.0) supplies docks, trees and tables. Buffer, undo, save and the crash journal are always Rusty Studio's | gpui-component's editor view passes G0 over Rusty Studio's buffer model: it may supply the view too |
| Git | git CLI only, no gix. v1: status, hunk commit, branches, fetch, pull, push, log, blame, stash, 3-way merge. v1.5: shelf and rebase editor. Hunk commits go through a temporary `GIT_INDEX_FILE`, then `commit-tree` and `git update-ref <ref> <new> <old>` as a compare-and-swap, so a git command in the terminal can never be overwritten | none |
| SDK and AVDs | Rust lists packages and AVDs from files; `sdkmanager` installs and `avdmanager` creates. Rust writers wait for v2 | none |
| Java | Tree-sitter plus the index in v1; jdtls in v1.5 if G4 passes | G4 |
| Agents | v1: Claude Code in the terminal plus Rusty Studio's MCP server. v2: the ACP panel | none |
| First release | M1 ships a headless `rusty` CLI plus MCP (sync, build and parse, run, logcat, emulator, screenshot) to design partners only. It is also the fallback product if G0 fails | Fewer than 5 of 10 partners' agents use it weekly: drop the fallback claim |

**Two gates added to M0.** G0, the editor spike above. G6, the sync init script and `android describe` on AGP N and N−1 (8.x and 9.x); if both break on AGP 9, a Tooling API helper of about 6 engineer-weeks is built, or the project stops.

**Build order.** The process supervisor and its ledger come first, because every later subsystem is a child process; the headless golden path follows, driven through the command registry and MCP, which double as the integration-test surface. The editor shell, language, Git, debugger and the pilot follow. M0 runs in parallel from week one.

| Milestone | Content | Engineer-weeks (estimate) |
| --- | --- | --- |
| M0 Measure | G0, G1, G2, G5, G6 and the DAP spike on a 50-module KSP, Hilt and Compose corpus | 12 |
| M1 Toolbelt | Supervisor, ledger, fake adb, fake gradlew and scripted LSP; headless build, run and logcat through the CLI and MCP; partner preview | 14 |
| M2 Editor shell | Buffer, atomic save, crash journal, docks, terminal, themes, search | 24 |
| M3 Language | LSP client, kotlin-lsp per G1, index child, auto-import, res/values index | 16 |
| M4 Git | Git CLI, temporary-index hunk commit, 3-way merge | 12 |
| M5 Loop parity | Logcat parity (`package:mine` across restarts, saved filters, clickable stack traces); the debugger only if the DAP spike passed | 10–16 |
| M6 Beta and pilot | Soak CI, notarisation, Sparkle, a 20-developer pilot | 12 |

v1 totals about 100–106 engineer-weeks, or about 135 with 30% contingency: roughly 6.5 months for 5 engineers plus half a release and QA person. These are the delivery lead's estimates for a v1 that includes a minimal debugger; with the debugger in v1.5, M5 shrinks and v1.5 grows by the same 6–12 engineer-weeks (inferred). Afterwards: v1.5 about 20 plus the debugger (tests, lint, rebase, shelf, jdtls), v2 KMP about 35 (capture the iOS build sequence first, then the ACP panel), v3 Flutter about 20.

**CI gates that fail the build.**

- Orphans: SIGKILL Rusty Studio mid-build, mid-import and mid-boot, relaunch, and no Rusty Studio-caused process is alive 10 s later.
- Soak, nightly, 4 hours: 10 projects, edits, 50 fake builds, logcat at 10k lines/s; footprint grows at most 5 MB/h, and file descriptors, threads and zombies stay flat.
- Frames: keystroke p99 ≤ 16 ms under a child-output flood; no main-thread stall over 8 ms.
- Data: random kills lose no edit older than 1 s; a full disk during save never truncates the original; a hunk commit racing a terminal git loop leaves `git fsck` clean.
- Contracts: nightly on pinned and latest tools; a failed build with zero parsed problems shows the raw output tail and counts as a parser miss.
- Budgets: any regression over 10% against main.

**Launch criteria.**

1. Beta entry: an 8-hour scripted session on the 50-module app (100 build-run cycles, a SIGKILL every 2 hours) ends with zero lost edits, zero Rusty Studio-caused processes outside the ledger, footprint ≤ 300 MB and keystroke p99 ≤ 16 ms. Contract tests are green on AGP N and N−1.
2. v1 launch: 8 of 10 design-partner developers do edit, build, run and logcat in Rusty Studio on their own projects of 20+ modules for 10 consecutive working days, without opening Studio for that loop, with zero lost-work and zero orphan incidents.
3. General-availability goal: at least 14 of 20 pilot developers still use Rusty Studio as their primary editor on day 14. Rusty Studio has no telemetry, so Studio hand-offs are counted only from the pilots' local diagnostic exports.

**Launch is blocked by** any lost edit or Git data loss; any process Rusty Studio started still alive 10 s after Rusty Studio quits or crashes; memory growth above 5 MB/h or keystroke p99 above 16 ms while children are busy; definition and usages agreeing with Studio on fewer than 99% of 500 sampled references on the large app (with kotlin-lsp on); and any stale run, meaning a Run on a stale model without a re-sync, or an install skip that compared fewer APKs than `pm path` lists.

## Risks, open questions and roadmap

The biggest risk is Kotlin intelligence: kotlin-lsp is alpha, its Android support is experimental, and it is partly closed-source. Rusty Studio's editing quality depends on it more than on anything Rusty Studio builds itself.

### Risks

| Risk | Effect | Mitigation |
| --- | --- | --- |
| kotlin-lsp is alpha; AGP import experimental; partly closed-source | Kotlin completion and navigation weaker than Android Studio's | Pin a tested version per release; report gaps upstream; tree-sitter keeps highlighting and folding working without it |
| kotlin-lsp and jdtls need JDK 25 to launch, while most projects use JDK 21 | Extra install step; this machine has none | Analyse against the project's JDK 21; launch servers on a JDK 25 Rusty Studio detects or downloads with confirmation, or pin kotlin-lsp to a release that runs on 21 |
| No language server for Android XML and resources | XML editing weaker than Studio's | Schema completion from `attrs.xml` plus aapt2 errors; an own resource index in v2 |
| The sync init script uses AGP's tooling registry from inside a task. The Android CLI's own script says this "is problematic because it uses the project instance" | May break with Gradle's configuration cache or a future AGP | Test matrix across AGP 8.x and 9.x; fall back to `android describe`; a JVM Tooling API helper if both fail |
| gpui is pre-1.0 | UI rework on upgrades | Pin the version; keep UI code in one module; Iced is the fallback |
| Toolchain churn: `emulator` deprecated in favour of `android emulator`; Xcode 27.2 has no `Simulator.app`; Flutter's iOS template target 13.0 is rejected by Xcode 27.2 | Commands that worked stop working | A contract test per external tool and version, run in CI against pinned SDK versions |
| Children dominate memory (Gradle daemon and emulator about 1.7 GB each) | Users still see large totals | Per-child RSS in the status bar, idle stop, and a hint to set `org.gradle.jvmargs` |
| The Android CLI created `~/.android/cli/analytics` in a session where one call omitted `--no-metrics` | Usage data may be collected. Whether --no-metrics alone prevents the directory is untested | Rusty Studio always passes `--no-metrics`, and uses the raw tools by default |

### Open questions

- Which header carries `grpc.token` on emulator gRPC calls?
- Do kotlin-lsp, jdtls and the Dart server handle many LSP workspace folders in one process, and how does memory grow per folder?
- How much memory do kotlin-lsp and jdtls use on Hello and on a large project? (Dart: 269 MB on the Flutter template.)
- What does Android Studio's process family use with two and with five projects open?
- Can `VariantDependencies` be built from an init script with a hand-made `ModelBuilderParameter`?
- Does the KMP init-script dump work on a real KMP project, and do AGP models cover `com.android.kotlin.multiplatform.library`? (v2)
- What exact `xcodebuild` and `simctl` sequence does JetBrains' KMP plugin run for an iOS target? (v2)
- Does `DeviceHub.app` show one udid's screen through `open -b com.apple.dt.Devices` or a `devices:` URL? (v2)
- Does `git apply --3way` unshelve Android Studio's `.idea/shelf/*/shelved.patch` files cleanly, so a user's existing shelves carry over?
- Does `--no-metrics` on every call stop the Android CLI from creating `~/.android/cli/analytics`?
- Product name: may "Android" appear in it under Google's brand guidelines?

### Roadmap

*Diagram: v1 is seven milestones, about 105 engineer-weeks; KMP and Flutter follow (Rusty Studio roadmap · 7 v1 milestones, a launch gate, then v1.5, v2 KMP and v3 Flutter)*

The roadmap follows the panel decision above. M0 measures first, because every memory claim in this spec needs a Studio baseline and a kotlin-lsp figure on the same large project. v1 ships Android only, as seven milestones; v1.5 adds the debugger, tests, lint, rebase, shelf and jdtls; v2 adds Kotlin Multiplatform with iOS simulators; v3 adds Flutter. Embedded emulator, Compose preview, Apply Changes and named changelists stay after v3.

**M0 gates.** Each gate runs on Hello and on one open-source app with 50+ modules, KSP and Compose, cold and warm, summing the whole process family with `footprint`. A gate that fails changes the plan instead of slipping it.

| Gate | Measures | If it fails |
| --- | --- | --- |
| G1 kotlin-lsp | Footprint after import and after 30 minutes of edits; extra Gradle daemons it starts; which JDK its Gradle import uses (it needs JDK 25, while Gradle 8.14 runs only up to Java 24, [source](https://docs.gradle.org/current/userguide/compatibility.html)); redistribution terms | Over 2.5 GB, or the import fails on Gradle 8.x: v1 ships the Rust index only and kotlin-lsp waits |
| G2 Rusty Studio vs Studio | Process-family memory with 1, 2 and 5 projects open, same daemon `-Xmx` | Under 25% saving: memory stops being the headline; speed and agent tools lead |
| G3 Up-to-date rate | Share of runs where KILN-TASK shows every task up to date, and the time those runs take (measured through the pilot) | Under 30% or under 1 s saved: skipping Gradle is never built |
| G4 jdtls | jdtls with its Gradle import off and Rusty Studio's classpath | jdtls skips v1.5 and Java stays on the index |
| G5 Index | Rust index footprint, cold-index time and definition accuracy against kotlin-lsp on the large app | Over 64 MB per project or under 90% agreement: index answers stay badged approximate and the index is narrowed to navigation |
| G0 Editor spike | 3 engineer-weeks on the pinned gpui: keystroke p99 on a 10k-line file under a child-output flood; gpui churn cost per month | p99 over 16 ms or churn over 1 engineer-week a month: M1's command-line and MCP toolbelt becomes the product |
| G6 AGP versions | The sync init script and android describe on AGP N and N−1 (8.x and 9.x) | Both break on AGP 9: build a Tooling API helper (about 6 engineer-weeks) or stop |

The Kotlin compile strategy no longer needs a gate: the Gradle study measured the daemon at 0.60–0.71 s and in-process at 2.16–2.27 s per one-line edit, so the daemon is the default.

## Sources

Raw command output and protocol samples: Captures

- [platform/tools/adt/idea](https://android.googlesource.com/platform/tools/adt/idea/): Android Studio's Android plugin source
- [platform/tools/base, mirror-goog-studio-main](https://android.googlesource.com/platform/tools/base/+/refs/heads/mirror-goog-studio-main/): adblib, builder-model v2, deployer, `InjectedProperties`
- [adb docs/dev/services.md](https://android.googlesource.com/platform/packages/modules/adb/+/refs/heads/main/docs/dev/services.md) and [overview.md](https://android.googlesource.com/platform/packages/modules/adb/+/refs/heads/main/docs/dev/overview.md)
- [emulator\_controller.proto](https://android.googlesource.com/platform/external/qemu/+/refs/heads/emu-master-dev/android/android-grpc/services/emulator-controller/proto/emulator_controller.proto)
- [Start the emulator from the command line](https://developer.android.com/studio/run/emulator-commandline)
- [Android CLI](https://developer.android.com/tools/agents/android-cli) and its [commands](https://developer.android.com/tools/agents/android-cli/commands)
- [logcat](https://developer.android.com/tools/logcat)
- [Gradle Tooling API](https://docs.gradle.org/current/userguide/tooling_api.html)
- [kotlin-lsp](https://github.com/Kotlin/kotlin-lsp) and its [releases](https://github.com/Kotlin/kotlin-lsp/releases)
- [Eclipse JDT LS](https://github.com/eclipse-jdtls/eclipse.jdt.ls)
- [flutter daemon protocol](https://github.com/flutter/flutter/blob/master/packages/flutter_tools/doc/daemon.md) and [Flutter debug adapters](https://github.com/flutter/flutter/blob/master/packages/flutter_tools/lib/src/debug_adapters/README.md)
- [flutter-intellij](https://github.com/flutter/flutter-intellij): `FlutterUtils.java`, `FlutterSdk.java`, `DaemonApi.java`
- [Dart LSP server README](https://github.com/dart-lang/sdk/blob/main/pkg/analysis_server/tool/lsp_spec/README.md)
- [intellij-community](https://github.com/JetBrains/intellij-community): `plugins/git4idea`, `platform/vcs-impl` shelf, `platform/vcs-log`
- [Resolve conflicts (IntelliJ IDEA help)](https://www.jetbrains.com/help/idea/resolve-conflicts.html) and [Shelve changes](https://www.jetbrains.com/help/idea/shelving-and-unshelving-changes.html)
- [Kotlin Multiplatform hierarchy](https://kotlinlang.org/docs/multiplatform/multiplatform-hierarchy.html), [direct integration](https://kotlinlang.org/docs/multiplatform/multiplatform-direct-integration.html), [Compose Hot Reload](https://kotlinlang.org/docs/multiplatform/compose-hot-reload.html)
- [Android KMP library plugin](https://developer.android.com/kotlin/multiplatform/plugin)
- [gpui](https://github.com/zed-industries/gpui), [Zed](https://github.com/zed-industries/zed), [Zed extensions](https://zed.dev/docs/extensions)
