# Android feature scope (v1, v1.5, v2, v3)

The owner asked for every Android feature the spec places in v1, v1.5, v2 or v3. This file is the
working list, taken from the spec's prose (feature inventory, non-goals, subsystem specs, panel
decision, roadmap). The status column is kept current as work lands.

Legend: **built** (verified by running it), **built, unverified** (code and unit tests only; why
is given), **todo**, **deferred** (the spec puts it after v3 or rules it out).

## v1

| # | Feature | Spec contract | Status |
|---|---|---|---|
| A1 | Project sync and model | Init script dumps AGP v2 models (BasicAndroidProject, AndroidProject, AndroidDsl, Versions) to `build/kiln/<Model>.json`, prints `KILN-MODEL` / `KILN-MODEL-ERROR`; states never-synced, syncing, synced, failed, stale; build-file edits make it stale; a failed sync keeps the last good model | built (sync 1.6 s on the multi fixture; stale and failed states checked) |
| A2 | Variants and run configurations | Module + variant picked from the model; build.api / build.abi from the device | built (CLI `--module`/`--variant`; device API/ABI passed) |
| A3 | Build APK and AAB | `assembleTaskName` / `bundleInfo.bundleTaskName`, outputs through each redirect file | built (`--aab` read through the bundle redirect) |
| A4 | Projects without a wrapper | Never writes one silently: use a Gradle the user picks, or `gradle wrapper` after confirmation | built: error lists Gradle installs; `rusty wrapper` only when asked. Building with a picked Gradle directly is not built |
| A5 | Install failures | `INSTALL_FAILED_*` shown with a fix; signature mismatch → uninstall and retry, with confirmation | built (signature mismatch classified; `--reinstall` opt-in) |
| A6 | No launcher activity | Says so and offers a component picker | built (activities from dumpsys; `--activity`). Activities with no intent filter are missed |
| A7 | adb socket client | `host:version`, `host:track-devices` (hotplug), `host-serial:<s>:features`, `shell,v2:` with exit codes, `adb start-server` once on failure; device states | built (std socket client; hotplug, shell v2 exit codes) |
| A8 | Process tracking | Socket `track-app` (protobuf AppProcesses), `pidof` fallback | built (track-app matched by uid, pidof fallback) |
| A9 | AVDs and emulator | AVD list from `.ini` + `config.ini` keys; boot flags `-netdelay none -netspeed full -grpc-use-token`; discovery file `pid_<pid>.ini` matched by `avd.id`; ready check; `emu kill` | built (`rusty avds`; AVD home honours `ANDROID_AVD_HOME`). Discovery file and `-grpc-use-token` unit-tested only: this emulator wrote no `pid_*.ini`, so boot keeps the `-port` serial as fallback |
| A10 | Create AVD | `avdmanager create avd` | built (`rusty avd create|delete`, dry run unless `--yes`); verified only against a temp AVD home |
| A11 | Device interaction | screenshot (`screencap -p`, JPEG q70, ≤1280 px), UI tree (`uiautomator dump`, clickable/text nodes ≤300), tap, swipe, type text | built (`rusty screenshot|ui|tap|swipe|type|key`; 590×1280 JPEG in 0.3 s; tap reached the app) |
| A12 | Logcat parity | filters (done), stack-trace continuation lines, "N lines dropped" marker, package:mine across restarts (done), saved filters, clickable stack traces | built (CLI `rusty logcat --filter`; app console with query box, saved filters, dropped marker, clickable stack frames). Stack-trace joining is a heuristic, not seen on a real crash |
| A13 | SDK manager | list from `package.xml`; `sdkmanager` install / uninstall / update; licences shown and accepted one by one; outdated cmdline-tools detected | built (`rusty sdk list|install|uninstall|update|licenses`; list matches `sdkmanager --list_installed`). Installs verified only on temp SDK roots, decline path only; see question Q3 |
| A14 | Debug launch | `am start -D` plus an adb forward `tcp:<n> jdwp:<pid>` that Rusty Studio owns and removes | built (`rusty run --debug`; jdb attached; forward removed) |
| A15 | MCP Android tools | `start_emulator`, `stop_emulator`, `screenshot`, `ui_tree`, `tap`/`swipe`/`type_text`, `build {module, variant, kind}`, `install_and_run {module, variant, serial}`, `logcat {level, since}`, `sync_project`, `run_gradle_task`; read-only / side-effecting annotations; destructive steps gated | built (20 tools with annotations, `--allow-create-project` too; `--allow-device-input`, `--allow-gradle-tasks`, `--allow-first-build`; command log). Emulator start/stop success paths not run |
| A16 | App UI | variant picker, Build APK / AAB, sync banner, device manager, Gradle tasks, problems click-through, logcat filters, SDK manager | built (variant picker, Build APK/AAB, sync banner, device manager, SDK Manager panel with licence dialog, tests, lint, problems click-through, logcat filters, debug launch). Seen on screen in later visual passes; what is still unseen is listed in report.md, "What does not work" |
| A17 | Android XML | syntax highlighting, schema completion from `attrs.xml`, aapt2 errors after build (done) | built (XML highlighting; completion of attributes, values and `@string/…` from `res::Schema` and `res::ResIndex`; aapt2 errors) |

## v1.5

| # | Feature | Spec contract | Status |
|---|---|---|---|
| B1 | Debugger | JDWP over the adb forward: attach, line breakpoints, step, threads, locals | built (`rusty debug`, and in the app: gutter breakpoints with Pending / NoCode / Set, threads, frames, locals, resume and step; hit at `Counter.next` with `n = 1`, step over `m = 2`) |
| B2 | Unit tests | `test<Variant>UnitTest`, JUnit XML results | built (JUnit XML; pass and fail runs checked) |
| B3 | Instrumented tests | `connected<Variant>AndroidTest`, JUnit XML | built, unverified (no androidTest in the fixture; would install a .test package) |
| B4 | Lint | `lint<Variant>`, report parsed into problems | built (lint XML into problems; 2 warnings on the fixture) |

## v2 (Android depth)

| # | Feature | Spec contract | Status |
|---|---|---|---|
| C1 | Session install | `abb_exec package install-create / install-write / install-commit` with Studio's flags | built (`--session-install`, 72–75 ms vs 81–96 ms for adb install) |
| C2 | Binary logcat | `logcat -B` (`logger_entry`) | built (`logcat --binary`; 0 of 5,361 lines missing vs text) |
| C3 | Delta install | `android run --use-delta-install`, opt-in, only after a stale-install test | built (`rusty run --delta`; 16 KB patch for a 20 MB APK, new code ran) |
| C4 | Wireless pairing | mDNS `_adb-tls-pairing._tcp` / `_adb-tls-connect._tcp`, six-digit code | built, unverified (no phone; `adb mdns check` works) |
| C5 | Signing wizard | Writes a `signingConfig`; keystore through `keytool` | built (`rusty signing init`: keytool keystore, `signingConfigs` patch for Kotlin and Groovy DSL; signed release verified with apksigner; password only via env) |
| C6 | Dependencies view | `VariantDependencies` through a `ModelBuilderParameter` | built (`rusty deps [--runtime]`: VariantDependencies through a proxy `ModelBuilderParameter` from the init script; conflicts `a -> b` from Gradle's resolution result; a subtree shown before is cut to `(*)`). Every good sync records the default variant's, for the symbol index's library jars. Reaches AGP's builder through a Gradle internal wrapper field; tried on AGP 8.13 / Gradle 9.0 only |
| C7 | Rust SDK and AVD writers | Replace `sdkmanager` / `avdmanager` | built (zip installer with repository checksum, licence hashes; Rust AVD writer). Temp roots only; Rust-written AVDs never booted |
| C8 | Running Devices | Embedded device screen; spec: gRPC `streamScreenshot` | built: emulator gRPC frames and input (`kiln-emu`, about 18 fps animating, 150 ms key to frame) for Rusty Studio-started emulators with a token, `screencap` fallback otherwise; Back, Home, Overview; taps seen on screen, a real-pointer drag not yet (report "Q1, Running Devices") |
| C9 | Resource index | Own `res/values` index for XML intelligence | built (`res::ResIndex`, used by XML completion) |

## v3

Flutter on Android devices runs through `flutter run --machine`; it belongs with the Flutter
work, not here.

## Deferred by the spec

Apply Changes (after v3), Compose Live Edit (not planned), full Compose and XML preview (a light
form, PNGs from `android preview`, is queued by the owner), profilers,
App Inspection, Layout and Database Inspector (non-goals), Firebase and Play integrations.

## Questions for the owner

- **Q1. Embedded emulator timing and transport. Decided by the owner: gRPC if faster; it is.**
  Running Devices streams over the emulator's gRPC (`kiln-emu`, the one crate with tokio, D2
  exception), with `screencap` as the fallback.
- **Q2. NDK and C++** (clangd, LLDB) has no release in the spec. Default: not built.
- **Q3. Which tool installs SDK packages.** The brief prefers the Android CLI, but its 1.1 jar
  writes licence files itself, with no per-licence prompt, against the spec's "licences shown
  and accepted one by one". Default: `sdkmanager` for install and update, with Rusty Studio showing each
  licence; the Android CLI only for uninstall, or (after a warning) when there is no
  `sdkmanager`.
