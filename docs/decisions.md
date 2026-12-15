# Decisions

Each entry records a choice made while building the v1 slice: what was chosen, why, and what
would reopen it.

## D1. gpui 0.3.0 with `runtime_shaders`

gpui 0.3.0 and `gpui_platform` 0.3.0 from crates.io build on this Mac. The default build compiles
Metal shaders offline with `xcrun metal`, which fails here with "missing Metal Toolchain" (Xcode
now downloads it separately, and installing it is outside this task's approved installs). The
`runtime_shaders` feature compiles the same shaders when the app starts.

- Cost: a few milliseconds at the first frame.
- Reopen: when the Metal Toolchain is installed, drop the feature and measure the difference.
- Measured: a probe window idles at 91 MB RSS (76 MB footprint) in release.
- The spec's fallback, Iced, was not needed.

## D2. No async runtime

The spec proposes a tokio runtime with two workers. This slice has a handful of pipes: gradlew
output, logcat and adb one-shots. `std::process` with a reader thread each is simpler, and avoids
the runtime's threads and memory. gpui's own executors drive the UI.

- Reopen: the LSP client and the adb socket protocol, which need many concurrent streams and
  timers.

**D2 exception: emulator gRPC (`crates/kiln-emu`).** The emulator's control API is gRPC, which
is HTTP/2, and Rust's HTTP/2 client (`h2`) needs tokio. tokio lives only in `kiln-emu`, which is
the only crate that depends on it (`cargo tree -i tokio` on macOS shows `h2`, `tokio-util` and
`kiln-emu`, used only by `kiln-app`). Each Running Devices stream owns one current-thread
runtime on its own thread (`kiln-emu-grpc`). The rest of Rusty Studio talks to it through std types: a
latest-frame slot behind a `Mutex` and `Condvar`, and a `send(Input)` call. Dropping the stream
(the panel is hidden) ends the thread, drops the runtime and closes the connection, so no tokio
thread exists while Running Devices is closed. tonic was not used: gRPC framing is a 5-byte
prefix, and `h2` + `prost` add 4 crates where tonic would add hyper, tower and more.

## D3. Crates split by service

The spec says to keep one crate until compile times force a split. The team brief splits by crate
(`kiln-proc`, `kiln-android`, `kiln-trace`, `kiln-mcp`, `kiln-cli`, `kiln-app`), so several
people can work in parallel without touching the same files. The split also keeps gpui out of the
`rusty` CLI binary.

## D4. adb CLI instead of the socket protocol

The spec's v1 contract uses the adb server socket for `track-devices` and `shell,v2`. This slice
uses `adb` one-shot commands for everything. The steps match the spec's traced golden path, and
every step stays a command a user could run by hand.

- Reopen: device hotplug in the UI, and a faster logcat path.

## D5. Android Studio's bundled JBR 21 is a rung of the JDK ladder

On this Mac, `/usr/libexec/java_home -v 21` exits 0 and prints a JDK 17 home. Rusty Studio reads each
candidate's `release` file and accepts only the version it asked for.

- Owner decision (2026-12-15): use Android Studio's JBR 21. It sits after `java_home -v 21` and
  before the JDK 17 fallback.
- Rusty Studio looks in `/Applications` and `~/Applications` for `Android Studio*.app`, stable Studio
  first, then other channels by name, and takes the first JBR whose `release` says 21.
- `rusty env` names the rung as "Android Studio JBR". On this Mac it picks the Preview's JBR 21.0.10,
  and the fixture builds with it.

## D6. MCP hand-rolled over JSON-RPC

The spec names rmcp, but whether rmcp speaks the negotiated revision is unverified. Rusty Studio needs
only `initialize`, `tools/list` and `tools/call`, so it uses `serde_json` and a small HTTP
listener. This keeps Origin and Host validation in plain view.

## D7. Gradle daemons Rusty Studio starts expire after 15 idle minutes

Rusty Studio passes `-Dorg.gradle.daemon.idletimeout=900000` on every build.

- Observed: with the value set to 30000, the daemon that build started exited 31 s after the
  build.
- The timeout looks not to be part of daemon compatibility: a build with the flag reused an
  existing daemon rather than starting a new one. Inferred, not confirmed: I didn't establish
  whether that daemon had been started without the flag. If it holds, the terminal's daemon is
  never replaced or cut short. `org.gradle.jvmargs` stays untouched either way.
- Configuration-cache reuse still works with the flag.
- This uses Gradle's own idleness, which counts terminal builds too, rather than a Rusty Studio timer that
  could stop a daemon in the middle of someone else's build.
- Partly verified: whether the Kotlin compile daemon exits with its Gradle daemon. Right after
  `rusty daemons stop` stopped the Gradle daemon, no Kotlin daemon was running, but when it exited
  wasn't observed. The Kotlin daemon has its own idle shutdown, and Rusty Studio stops ledger daemons by
  pid with `rusty daemons stop`.

## D8. The Logcat console ring is bounded by memory first

The spec asks for 200,000 entries per device and ≤ 16 MB for the ring. Real emulator lines
average about 110 bytes of tag and message, so 200,000 lines need about 22 MB of text alone, and
both can't hold.

- The ring keeps at most 200,000 rows and 16 MB, counting the queue's capacity at 40 bytes a row
  plus each line's text rounded to malloc's 16-byte quantum.
- Measured, synthetic 110-byte lines:

  | Ring | Rows kept | Footprint |
  |---|---|---|
  | Before: `Entry` | 200,000 | 46.1 MB |
  | After: `LogRow` | 103k | 17.5 MB (16 MB live) |

- Decided by the owner on 2026-12-15: keep it (about 100k lines within 16 MB).

## D9. Syntax highlighting stops at 1 MB

Decided by the owner on 2026-12-15. The spec said 16 MB. The tree-sitter tree costs about 40
bytes per source byte, so a 50k-line file took 210 ms to open and +68 MB at the larger limit,
and 16 MB would mean seconds and about 650 MB. Files over 1 MB (or with a line over 64 KB) open
as plain text. Reopen if highlighting moves to a background parse with a smaller tree.

## D10. The symbol index reads library jars' declarations only

Decided by the owner on 2026-12-15, under the rule against decompiling Google SDK jars. For
android.jar and every library jar, `kiln-index` reads the class file's declaration metadata:
constant pool, access flags, supertypes, field and method names, descriptors and `Signature`.
Code attributes (method bodies) are skipped by length and never read, and javap is never run.

## D11. The app is named Rusty Studio, the command `rusty`; internal names stay kiln

Decided by the owner on 2026-12-15: "Also change the name of the app to Rusty Studio", then, on
the command line tool, "Rename to rusty". Everything a user reads says Rusty Studio: the bundle
(`Rusty Studio.app`, `CFBundleName` and `CFBundleDisplayName`), the DMG
(`Rusty-Studio-<version>-arm64.dmg`) and its volume, window and menu titles, the start screen,
dialogs, messages, MCP tool descriptions and the docs. The CLI binary is `rusty`
(`Rusty Studio.app/Contents/MacOS/rusty`), and so is the MCP server id agents configure (its own
commit, so it can be reverted alone). Internal names unchanged; revisit if the owner wants a full
rename: the `kiln-*` crates, the bundle ID `dev.kiln.Kiln` (changing it resets macOS
permissions), `~/Library/Application Support/Kiln` and `~/Library/Caches/kiln` (moving them needs
a migration), the ledger and `kiln.sock`, `KILN_*` variables, `.kiln/` project folders,
`TERM_PROGRAM=Rusty Studio` in the terminal, and the app's executable `kiln-app` (what `ps` and crash
reports show). Flutter's client id, when v3 adds it, is `FLUTTER_HOST=RustyStudio` (no space).

## D12. Language servers: one per project, with a live cap

Decided by the owner on 2026-12-15, after the full measurements: "the cap". Each project window
runs its own servers; only the focused window starts one, the focused window and the most
recently focused other window keep theirs, and a background window's servers stop after 2 unused
minutes. It costs about 0.5–0.7 GB more than one shared server with 2–5 projects open, and avoids
a 19–41 s re-import of every project whenever one opens or closes. Revisit if a kotlin-lsp
handles `didChangeWorkspaceFolders`. Figures in
report.md, "Many projects: kotlin-lsp, one server or several". In short:

- kotlin-lsp 271 ignores `workspace/didChangeWorkspaceFolders` ("Notification handler … is not
  found"): a folder added to a running server never imports. Folders listed in `initialize` do.
- One server with the folders in `initialize`: footprint 580, 610 and 772 MB for 1, 2 and 5
  folders (about 30–50 MB per extra folder). Two servers, one per project: 581 + 730 MB.
- Isolation held (completion and definition stay in their own project, even with the same class
  name in three projects), and a broken Gradle import in one folder left the others working.
- The cost of sharing is restarts: every window opened or closed means restarting the shared
  server with the new list, which re-imports every folder (19–41 s until the last answers,
  warm). A one-project server restarts warm in 1.1 s.
- Options: (a) one server per project with a live cap (focused window plus one more, LRU, a
  background window's servers stop after 2 unused minutes): chosen by the owner; (b) one shared server, restarted with the folder list whenever a
  Kotlin project opens or closes; (c) a hybrid: (a) now, (b) if a later kotlin-lsp handles
  `didChangeWorkspaceFolders`.

## D13. Light Compose previews, after G2

Decided by the owner on 2026-12-15: "Yes, light previews". The spec keeps Compose preview after
v3; this pulls a light form forward: PNGs rendered out of process by `android --no-metrics preview`
on save, shown in the right panel, with no resident JVM and no layoutlib inside Rusty Studio.
Queued after G2, behind a feasibility check reported before anything is built (backlog.md).

The check passed (report "D13 feasibility"). The owner's design, 2026-12-15: "Only build what is
shown and not all. Also when user switches between .kt files show the last cached image ASAP and
then update in background while showing updating preview banner. Keep a cache of 10MB in memory
for compose previews", then "Build D13". So: render only the preview on screen; on switching to a
Kotlin file show its cached image at once, then re-render in the background under an "Updating
preview" banner; an in-memory image cache capped at 10 MB. Brief: docs/briefs/compose-preview.md.
After the on-screen check the owner removed the render command from under the image: "why we
are showing text below preview we shouldnt". The Preview tab shows the image, the picker, the
banner and a failed render's compiler error; the command goes to the app log.
Speed: a renderer kept between renders (`--daemon`) takes an edit from about 4 s to 1.7 s but
holds about 440 MB. The owner: "Cant we keep only a part running since keeping it always running
is waste of memory when image is already shown". So renders keep it, and a window lets it go 60 s
after its last render, when its Preview tab is hidden, or when it closes: it lives only while the
user is editing. The renderer may be shared machine-wide, so Rusty Studio never runs
`android preview release` (like `gradlew --stop`, it could stop another tool's). It records the
renderer in the ledger only when it is a descendant of its own render (the executable
`.../preview/renderer`), counts the windows holding it, and stops it by pid when the last lets go;
the app-quit sweep stops it too.
Light and dark: the owner, asked whether to generate a dark version of a plain `@Preview` so a
toggle works for it, answered "Only declared ones". A Light/Dark toggle shows only for a preview
whose render returns both (`@PreviewLightDark`); nothing is generated for a plain `@Preview`.

## D14. kotlin-lsp heap: 1,536 MB

Decided by the owner on 2026-12-15: "1,536 MB - use this as default". kotlin-lsp runs with
`-Xmx1536m` (`kotlin_lsp_heap_mb`, the code default), as G2 measured it. A user may still change
the setting.
