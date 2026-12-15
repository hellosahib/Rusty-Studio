# Backlog

Open work found while building v1: bugs, gaps and checks not done yet. Each item says what is
wrong or missing and, where known, the way to fix it. Remove an item when its fix is on main
(name the commit in the commit message); add new ones as they are found.

What is in progress and the order of the queue are in [worktasks.md](worktasks.md); this file
holds the open items in detail.

## Queued (owner-approved), after multi-project and G2

- **Light Compose previews.** Owner (2026-12-15): "Yes, light previews". The spec keeps Compose
  preview after v3; this pulls a light form forward. On save of a Kotlin file with `@Preview`
  functions, run the Android CLI's `android --no-metrics preview` out of process and show the
  PNGs in the right panel: static images only, a picker when a file has several previews, and the
  last good render with a "stale" or error note when a render fails. The render process runs only
  while rendering, is in the ledger and is stopped by pid; no resident JVM, no layoutlib inside
  Rusty Studio.
  First a feasibility check, reported before building: does `android preview` exist in the
  installed CLI and what it needs (a build, AGP or Compose versions); whether it works offline on
  a `rusty new --template compose` project; cold and warm render time and peak memory of its
  process family; any downloads (anything beyond sample builds goes to the owner first). No
  decompiling, no javap. If it isn't viable, stop and report the options: no hosted layoutlib.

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
- Not seen on screen: the quit prompt for unsaved files across windows, an MCP call forwarded to
  the right window, and the 2-minute stop of a background window's server. Window positions on
  relaunch are built (d8e1cba, unit test) but not checked: the owner said stacked windows are
  "Fine no issue".
- Focus-driven server starts (and the cap stopping a third window's) can only be checked
  reliably with real clicks or full-screen control: under background control the app never
  becomes active, so no window reports focus. One earlier run passed while the app was active.
- **Leak:** the Gradle daemons kotlin-lsp's own import starts are not in the ledger and outlive
  the server and the app's quit (seen: pid 34240, `-Xmx4g`, parent 1, after a visual check). The
  cap and idle stop make this worse, since each restart can import again. Fix: before stopping a
  kotlin-lsp, adopt its child Gradle and Kotlin daemons into the ledger, and stop them with the
  window unless another window builds on them. Seen in every G2 run: one import daemon (about 540 MB footprint)
  per first window, parent 1 after the quit.
  One such daemon (no idle timeout of ours, so Gradle's 3-hour default) served 48 imports
  across two app sessions, three server stops and two quits. Fix options: record daemons that
  appear in `~/.gradle/daemon/<v>/` during a server's import; give kotlin-lsp's Gradle a short
  idle timeout; stop them when the last kotlin-lsp exits.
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
