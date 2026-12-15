# Brief: light Compose previews (D13)

Read AGENTS.md first, then docs/decisions.md D13 and docs/report.md "D13 feasibility". You are a
slice agent: build in your own worktree and branch, commit WIP checkpoints, never touch `main`,
never push. Use `CARGO_TARGET_DIR=target` inside the worktree and delete it when done.

## What the owner asked for (quoted)

"Only build what is shown and not all. Also when user switches between .kt files show the last
cached image ASAP and then update in background while showing updating preview banner. Keep a
cache of 10MB in memory for compose previews." Then: "Build D13".

## Behaviour

- **Where:** the right panel gets two tabs, Running Devices and Preview (the panel today holds
  only Running Devices: `workspace/devices.rs`, `right_panel`). Device frames flow only while
  Running Devices is the visible tab; previews render only while the Preview tab is visible and
  the panel is open. With the tab hidden, nothing renders.
- **What is shown:** the active editor tab's Kotlin file. Its `@Preview` functions come from the
  source, not from a build: the package plus `<FileName>Kt.<fun>` for a top-level function
  (honour `@file:JvmName`), `<Class>.<fun>` for a member. A picker when the file has several;
  the picked one is remembered per file for the window's life. A file with none shows "No
  previews in this file".
- **Render only the shown preview:** one `--fqn` per render, never every preview in the file.
- **Switching files:** show the file's last image at once (from the memory cache, else from its
  PNG on disk), then render in the background with an "Updating preview" banner over the image.
  Success swaps the image and removes the banner. Failure keeps the last image, marks it stale,
  and shows the first compiler error line (`e: file:///…:line:col message`) under it.
- **Triggers:** switching to a Kotlin file, saving any Kotlin file of the project while a preview
  is shown, picking another preview, opening the Preview tab. One render at a time per window: a
  request during a render replaces any queued one (latest wins) and runs when the render ends.
- **Memory cache:** decoded images, keyed by (file, fqn), least recently used evicted once the
  total decoded size passes 10 MB (count width × height × 4); evicted images are released with
  `window.drop_image`. PNGs also stay on disk in `<project>/.kiln/previews/` (the `-o` folder;
  `.kiln/` is already git-ignored), which is what a fresh window shows first.
- **Command:** `android --no-metrics preview render --format=json -o <project>/.kiln/previews
  --fqn=<fqn> :<module>[@<variant>] -- -Dorg.gradle.java.home=<JDK>`, from the project root,
  where `<module>` owns the file (sync model, `variants_for`), `<variant>` is the selected one,
  and `<JDK>` is Rusty Studio's detected JDK (`kiln_android::env`, `java_home`); passing it makes
  the build reuse Rusty Studio's Gradle daemon instead of a second 1.1 GB one (measured). Parse
  the JSON (`success`, `results[].imagePath`, `globalError`) and the output's `e:` lines. Show
  the exact command in the panel (spec: Rusty Studio shows the command it ran). No `--daemon`.
- **Processes:** spawn through kiln-proc's Supervisor with a new non-persistent `Kind::Preview`
  (an older Rusty Studio reads it as `Other`), stopped by pid when its window closes or the app
  quits. The CLI's own children (its Gradle client, the renderer JVM) are in its process group.
- **First use:** the Android CLI downloads its renderer (about 295 MB) on its first render. If
  `~/.android/cli` has no preview pack yet, the Preview tab asks first: one button, "Download
  renderer (about 300 MB)", and renders only after a click. The Android CLI missing from PATH
  (`kiln_android::sdk::android_cli`) shows "Android CLI not found" and nothing else breaks.

## Where the code goes

- kiln-proc: `Kind::Preview`.
- kiln-android: a `preview` module: build the command, run it through the Supervisor, parse the
  JSON and errors. Test it against a fake `android` script (like the fake adb and gradlew in
  `crates/kiln-android/tests/`) that writes a PNG and JSON, or fails with an `e:` line.
- kiln-app: `workspace/preview.rs` for the tab, picker, banner, cache and queue; wire the
  triggers (active tab change, the editor's `Saved` event, picker, tab open). Background results
  apply with `update_in` then `window.refresh()` (AGENTS.md).

## Tests (each fails on code without the feature)

- FQN from source: top-level, `@file:JvmName`, member, several previews in one file.
- The 10 MB cache: eviction order and the byte count.
- A gpui test: switching to a file with a cached image shows it at once with the banner, then the
  rendered one without it; a failing render keeps the image and shows the error; a second request
  during a render runs once, with the latest file.
- kiln-android: the fake CLI's success, failure and missing-CLI cases.

## Checks before you report

- `cargo build -p kiln-cli`, `cargo test --workspace`, `cargo clippy --workspace --all-targets --
  -D warnings`, all passing in the worktree.
- One live run: a `rusty new --template compose` project in your worktree's scratch folder (the
  renderer is already downloaded on this Mac), driven through the app's code path or a small
  test binary; record the command, the time, and that no process is left. Stop every process you
  started by pid (write them to `pids.txt`); never `--stop`, `pkill` or `rusty daemons stop`.

## Report

Commits on your branch, what is built against each point above, test counts, the live run's
numbers, and anything you could not do. Visual checks are done later by the review session.
