# Backlog

Open work found while building v1: bugs, gaps and checks not done yet. Each item says what is
wrong or missing and, where known, the way to fix it. Remove an item when its fix is on main
(name the commit in the commit message); add new ones as they are found.

What is in progress and the order of the queue are in [worktasks.md](worktasks.md); this file
holds the open items in detail.

## Queued (owner-approved), after multi-project and G2

## Compose previews (D13)

- Seen on screen (review session): tabs, render on opening, picker (one `--fqn`), banner above
  the old image during an update (e2309f1), the cached image with no render on switching back
  to an unchanged file, a stale image with the compiler error, "No previews in this file",
  close stopping every child, no command text. Seen (bff2080): the Light/Dark toggle on
  a `@PreviewLightDark` file (Light first, Dark shows the dark image, the choice stays across
  files) and none on a plain `@Preview`. Not seen: the "Download renderer" button, Running
  Devices frames under the new tabs (no device).
- A later render can start a second Gradle daemon instead of reusing the first; only the first
  becomes the project's daemon, the second stays in the ledger to Gradle's 3-hour idle stop.
- A Kotlin daemon started by a reused Gradle daemon is not the CLI's descendant, so it is not
  recorded.
- FQN scan gaps: previews in a companion object are skipped; nested classes (`Outer.Inner`) not
  checked against the CLI; custom multi-preview annotations not named `Preview…` are missed; a
  multi-image preview other than a light/dark pair (`@PreviewFontScale`, several devices) shows
  its first image only.
- Light/Dark toggle: built from `@PreviewLightDark`'s `_Light_`/`_Dark_` previewIds (verified by
  the review session). A render's previewId is `<fqn>_<name>_<hash>`, so the toggle shows for
  any pair named Light and Dark. Two `@Preview`s with different `uiMode` (named "Day"/"Night",
  or unnamed) get no toggle: `render` never reports `uiMode`. `preview list --format=json` does
  (`previewParams.uiMode`; night is `uiMode & 0x30 == 0x20`), so covering them means one more CLI
  run per file, matched to the render results by name (unnamed: by order or hash, unverified).
  A window with nothing in memory restores the newest
  PNG from disk, which for a light/dark pair may be the dark one until the next render.
- Any version's preview pack counts as the renderer being present; renders have no timeout.
- Speed (owner: "updating preview is taking quite a time"): 9.5 s in the app after an edit
  against about 4.0 s from the command line (3.3 s with nothing changed: 1.1 s Gradle, about 2.2 s
  the CLI's and a fresh renderer's JVM start). Likely kotlin-lsp re-analysing the saved file at
  the same moment; unmeasured. A short delay after the save may help. Renders now keep the
  renderer (`--daemon`); the last window to let go stops it by pid (D13). Seen live (bff2080): the
  renderer is a direct child of the CLI, in its process group (adopted; after the CLI exits its
  parent is launchd and the group stays), and one renderer serves every project on the machine.
  Edits rendered in 2.5–2.6 s warm; it stopped 60 s after the last render, at once on hiding the
  tab, and stayed while another window still held it. Open: because it is in the CLI's group,
  cancelling (window close, project switch) the render that started it stops it under another
  window too. Seen (07a8683): with two windows on one renderer, the first window's 60 s passed
  with the renderer still up, and it stopped at the second window's 60 s.
- Previews now pass the 15-minute daemon idle timeout builds use: a quit leaves the daemons a
  render started (Gradle 1,182 MB and Kotlin 405 MB seen), and they lived to Gradle's 3 hours.
- Previewing started a Gradle daemon (1,280 MB) and a Kotlin compile daemon (1,045 MB), both
  stopped with the project; count them in the memory work.

## Flaky tests

- kiln-android `logcat::live_binary_matches_text` runs whenever a device is online and compares
  two logcat reads taken a moment apart; it failed once during the D13 merge's run (a device was
  briefly attached) and passed on rerun.

## Waiting on the owner

- **Developer ID signing and notarization.** This Mac has only Apple Development and Apple
  Distribution identities, so the DMG is ad hoc signed and Gatekeeper asks once on other Macs.
  Needs a "Developer ID Application" certificate and a notarytool profile; the release workflow
  takes them as repository secrets (README, "Releases on GitHub").
- **"Allow for This Session" scope.** Offered only for tap, swipe and type_text; Gradle tasks,
  create_project and the first build ask every time (spec, click-to-approve gate).
- **Forwarded side effects while Rusty Studio runs another project.** Refused today; multi-project may
  settle this by routing to the matching window.

## Editor

- While a string's closing quote is not typed yet, the parser may not see a string, so
  completion can open there (a864746 skips strings and comments; both seen on screen).
- Completion before kotlin-lsp is first ready comes from the index (about 20 s after a start,
  and after a 2-minute background stop). Since 32f1c0c a good sync records the classpath, so
  the index has the library jars (76 on the Compose template) and Compose `Text` first when
  imported (ec69a49); seen on screen, accept inserts plain `Text`. Before the first sync it has
  android.jar only. kotlin-lsp reports a burst of Indexing after every edit, so typed completion
  never reached it while it was Ready-only; now a server that has been ready once answers
  through those bursts (Lsp::answers); seen on screen (673c28b), members after `.` too. Since
  then "has been ready" means it has published diagnostics, not a settled gap: kotlin-lsp settles
  between its first Indexing runs, then imports Gradle and cancels completions for ~15 s, which
  left no popup at all. Since e0dfb78 typing during the import gets the index's list (seen on
  screen), and after first diagnostics kotlin-lsp answers. Still unseen: the index list for a
  completion the server cancels or times out on (no cancel happened). The
  server's own order put `Context.TEXT_*` constants above Compose `Text`; the popup now ranks
  names the file imports, then the typed case's prefix, first; seen on screen (e5428e6).
- Completion hides `jdk.*`, `sun.*`, `com.sun.*` and any `internal` package (library classes in
  the index; in kotlin-lsp's list all but the open file's own root, e.g. `com.example`), and on
  Android projects kotlin-lsp's `java.awt` and `javax.swing`; index suggestions show Kotlin
  source signatures from `@kotlin.Metadata` (`Text (text: String, modifier: Modifier = ...,
  color: Color = ..., …)`). All seen on screen at d169264. Left, the owner's call: other
  desktop-JDK packages kotlin-lsp offers (`javax.security.auth.callback`, `javax.print`,
  `com.jetbrains.desktop.image` from its JBR). Property getters and setters (a value-class
  setter still reads `long`), enum `values()` and annotation members keep the descriptor form (no
  function metadata), and so do overloads the metadata names without a descriptor
  (`println(Int)`, `maxOf(Int, Int)`): mapping Kotlin types to the default descriptor (kotlinc's
  ClassMapperLite) would label those too.
- False "Build files changed since the last sync" banner, seen at d169264: every build file had
  its saved hash, but three mtimes had moved by tens of ns (something rewrote them through float
  seconds; kotlin-lsp's Gradle import or Gradle, not pinned down). `sync::state` calls any mtime
  change Stale, and its test says a touch alone is stale. Fix: an mtime change compares the hash.
- Flaky: kiln-app `find_in_project` failed once in 4 full runs at d169264 (project_search.rs
  `assert_eq!(at, …)`: opening a result didn't land on `sub/B.kt` 1:8); it passes alone and in
  the next runs. Probably the walk's real threads against the test clock under load.
- The "kotlin-lsp never settles" loop seen with a trace was the trace itself: a `KILN_LSP_TRACE`
  file inside the project, or beside it in its parent folder, is a write per message, which
  kotlin-lsp re-indexes (inside: 10,067 Indexing runs in 4 minutes; beside: 2,252 in 2 minutes;
  no diagnostics either way). With the trace in a folder that is neither, diagnostics at 16 s.
  Keep traces and `--stderr` out of both.
- `rusty deps` on AGP 9 is untried (no AGP 9 in the Gradle cache): the dump reads the v2 model by
  getter name (`getKey`, `getDependencies`, `getLibraryInfo`, …).
- File > Save is disabled while the app is in the background, so ⌘S sent to a background
  window is refused (on-screen checks need full control for saves).
- A click maps x to a column with one fixed character width: wrong after a tab or a
  double-width character. No horizontal scroll for long lines.
- Git gutter compares the saved file with HEAD; compare the buffer with the HEAD blob on edit.
- Completion: send `completionItem/resolve` for the selected row (kotlin-lsp has
  `resolveProvider: true`) to show its docs.
- Completion kinds: kotlin-lsp class items (e.g. `Lo` → `Log`) may carry a package in
  `labelDetails.description` and show `v`; capture one with `KILN_LSP_TRACE`, then map a dotted
  lowercase description to `C`.
- kotlin-lsp completion inserts the bare name: imports and parentheses come through a command
  Rusty Studio does not run yet.
- A squiggle at 17:17 sat under `=`: Rusty Studio's column mapping is identity (unit test); log
  kotlin-lsp's raw range in a live run to confirm the range is the server's.

## Language servers and the index

- jdtls sees no AAR or Maven jars yet, so real projects show false Java errors; only the
  default variant's sources are fed.
- kotlin-lsp's chip flips Indexing → Ready about 20 times in 100 s (periodic `$/progress`);
  hold Ready for a minimum time or settle longer for kotlin-lsp.
- The CLI's `rusty lsp` keeps a ledger of its own (`lsp_cmds.rs`); move it to the shared ledger
  as the app did.
- Index: no Kotlin metadata, so library properties show as `getX`/`setX`, extension receivers
  as a first parameter, and `apply`/`let` rank last as private. No members of Kotlin built-in
  types; no type inference through call chains.
- Index: no restart after the child crashes (the chip shows "index failed").
- Index: "Indexing… N files" shows no N (the count arrives only in the reply).
- Index: a file edited outside Rusty Studio while its buffer is modified, or any edit in a project that
  is not a Git repository, is picked up only at the next save, sync or HEAD move.
- Index: Java definition agreement is unmeasured (needs jdtls); G5 agreement was measured on
  fixtures plus three written files, not a large app.

## Many projects

- Footprint per extra idle window is about 26 MB against the spec's 20 MB (RSS 2–3 MB, met):
  mostly window drawing surfaces (IOSurface and graphics memory). Measure a release build; look at
  gpui's surface size for hidden windows.
- Reopen (49–55 ms) was timed for model and tree only, not window creation, the first frame or
  services coming up.
- Seen on screen (ec69a49): the quit prompt across two windows with unsaved files (Cancel keeps
  running; Save in one, Don't Save in the other), MCP `open_file` reaching only the named
  project's window, the 2-minute stop of a background window's kotlin-lsp, and both windows
  reopening at their saved bounds with their last tab. Left & Right tiling on a 1512-pt screen
  overlaps the windows by 288 pt: 900 is the minimum width.
- `rusty` (mcp, open) always looks for the app's socket under the home folder, while the app binds
  it in `settings::support_dir()`, which honours `KILN_SUPPORT_DIR`: an app started with that
  variable can't be reached without setting HOME for `rusty` too. Checks only.
- Focus-driven server starts (and the cap stopping a third window's) can only be checked
  reliably with real clicks or full-screen control: under background control the app never
  becomes active, so no window reports focus. One earlier run passed while the app was active.
- Import daemons (kotlin-lsp's and jdtls's own Gradle import) are now adopted before their
  server stops and stopped with the app's last server. Left open: a server that crashes loses
  them (they live to Gradle's 3-hour idle stop), and a compatible Android Studio build could be
  using one when it is stopped.
- Memory levers (report "Memory levers MVP"), all off by default. Before turning L1 and L2 on:
  run the usability gates (`lsp bench`, index agreement, warm `--lsp-check`, window switching,
  build, run), measure L1's cold first build after its daemon stops, confirm L2's flags with
  `jcmd VM.flags`, and take the 1- and 2-project rows. L3 (one live window) stays a setting.
- When the cap stops a server in the middle of another server's Gradle import, that import fails
  with "Gradle build daemon disappeared unexpectedly": it was using the stopped server's daemon
  (seen in the levers' base runs).
- Lever 4 (kotlin-lsp fed `workspace.json`, no Gradle import) needs AGP's `VariantDependencies`
  model in sync, or caching the server's own `exportWorkspace`; the format is undocumented and
  may be dropped. Lever 5 (window GPU memory) needs a gpui fork. Both in the report.
- The cap's two live servers can exceed 2 GB on real projects: multi's kotlin-lsp reached
  1.40 GB RSS once indexed, hello's 528–821 MB (visual check, warm cache). A per-server heap cap
  or a one-server cap for low-memory Macs may be worth a setting.
- jdtls with several workspace folders is unverified (diagnostics arrived for a second folder,
  but not confirmed as a full import).
- Logcat processes can't be attributed to a window: ledger entries carry no project. Add an
  optional project tag to kiln-proc's ledger entries so each window's memory chip can count its
  own logcat.

## Running Devices

- Drag moves go one `sendMouse` at a time, each waiting for its reply. If a round trip ever
  exceeds the move interval (about 8–16 ms) the timing compresses and flings suffer;
  `streamInputEvent` would keep pace. The drawer drag has not been seen with a real pointer.
- Not verified in the app: `emulator_stream` set to `"grpc"` or `"screencap"`, the `"auto"`
  fallback, and a landscape screen.

## Terminal

- `Kind::Terminal` (non-persistent, SIGHUP ladder) in kiln-proc instead of `Kind::Other` via
  adopt; `Supervisor::spawn` forces `process_group(0)`, so it can't `setsid`.
- Shutdown order is load-bearing: `Lsp::shutdown` then `sup.shutdown` SIGTERMs every non-daemon
  entry; give each kind its own ladder.
- No IME or dead keys; no reflow on resize; combining marks dropped; copy joins soft-wrapped
  rows; F7–F9 go to the debugger; one terminal per project.
- The placeholder says "waiting for the environment" when the project failed to open.

## Git

- A hung hook leaves "Committing…" with no way out: add a Cancel that SIGINTs the commit
  (index.lock stays git's to handle).
- The deleted-line gutter tick may clip against the row above (visual check).
- Local branches only.

## Build, Gradle and devices

- Record the Gradle daemon pid per project root (e.g. `.kiln/daemon.json`) so the app stops
  parsing build logs, and CLI or MCP builds update the chip too.
- Kotlin compile daemons are not tracked per project (counted under "other").
- `rusty new` templates are on AGP 8: AGP 9 needs Gradle 9.5.0 or later and no
  `org.jetbrains.kotlin.android` in `:app` (AGP 9 has built-in Kotlin).
- The init script is not configuration-cache-clean (an execution-time Project through a
  captured reference, `ProjectInternal.services`, reflection on a Gradle internal). The risk is a
  future configuration-cache-only Gradle.
- G6 covered two small fixtures only: no KSP, Hilt, Compose or dynamic features on AGP 9.
- Each CLI invocation spends about 1 s capturing the login-shell environment.
- MCP has no request cancellation, and stdio handles one request at a time.

## UI

- Logcat and Build always scroll to the bottom on new output; add "stop following".
- The building spinner doesn't rotate.
- Memory chips show a process but can't stop it.
- Accessibility: VoiceOver sees only the window buttons (gpui).

## Not yet seen on screen or run for real

- The approval card's Allow Once clicked live, and the card in dark mode.
- The window coming forward on a single-instance hand-off.
- Hover popups (the tools can't move the pointer without taking the screen).
- Terminal drag selection and ⌘C/⌘V; glyph alignment, wide characters, vim, less and htop.
- The crash journal's offer after a real crash; VS Code theme import; dragging docks.
- Stop during a real build in the app (the CLI's cancel path is tested).
- JDK ladder rungs 1–3; `install-multiple` for split APKs.
- The index's cold-index restart (95 → 30 MB) and `index_enabled: false` in the app.
