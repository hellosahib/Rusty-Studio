<!-- The brief given to the multi-project agent on 2026-12-15 (worktree branch worktree-agent-a9d5838305bcbe1b4), kept so a new agent can resume it. -->

# Brief: many projects open at once

Owner (relayed, verbatim): "yes, build multi-project support first".
Spec: docs/spec.md "### Many projects open at once" (line 353) and the Goals line on many projects.

Build in one Rusty Studio process:
- One window per project (spec allows tabs or windows; windows reuse Workspace as is). `rusty open <path>` /
  single-instance hand-off opens a NEW window for a project not open, or brings its window forward if
  already open; it no longer replaces the current project. File > Open / Open Recent / New Project
  open a new window too (unless the current window is the empty start screen — reuse it).
- Window menu lists open projects (switch = bring window forward; starts nothing).
- Closing a window closes only that project: its save prompt, its language servers, index child,
  logcat stream, terminal(s) and its Gradle daemons Rusty Studio started (per-project supervisor/ledger as
  today) stop; other windows untouched. The app quits when the last window closes (or keeps the start
  screen — pick what macOS apps with a start window do; document).
- Shared, not duplicated: adb/device registry, emulators (a device is not tied to a project; Run
  installs the active window's app), Gradle daemons when compatible (Gradle decides), the login env
  capture (once per process), settings, theme, the JDK/server caches.
- Language servers: test whether kotlin-lsp and jdtls accept several workspaceFolders in one process
  without per-folder memory growth (spec's open question). Measure: RSS with 1 vs 2 folders. If yes,
  share one server per language per JDK; if no or unclear, one server per active project, stopped after
  lsp_idle_minutes when its project is in the background. Record the finding in report.md.
- MCP and the kiln.sock forward: route a forwarded call to the window whose project matches
  (today: "Rusty Studio is running another project" refusal goes away for open projects).
- Memory chips: per window show its own project's children plus shared ones marked shared.
- Budgets to measure: each additional idle project ≤ 20 MB of Rusty Studio RSS; opening a previously synced
  project to an interactive tree ≤ 300 ms; no JVM starts until build/run/sync/language server use.
- Session restore: reopening Rusty Studio restores all windows that were open (if cheap; else the last one,
  and say so).
Tests: gpui tests with two workspaces (open, switch, close one → its ledger empty, other alive);
instance hand-off opens a second window; MCP routing by project. Live check with two fixture copies.
Visual checks the parent will do: switching, per-project servers/index/console, closing one window
while another stays, servers and daemons stopping per project.

## Phase 1, before any app code: kotlin-lsp across projects (owner wants its memory optimised)

Owner suggestion (relayed): one server with a queue or pipeline on top. The ~2 GB is the loaded
model and indices, not concurrency, so a queue only helps (a) serialising imports (add folders one
at a time, so five Gradle imports don't start several daemons at once) and (b) a "swap mode" where one
server holds only the focused project, worth it only if a swap beats a warm restart (8–14 s measured).
Known: kotlin-lsp 271 advertises workspace.workspaceFolders {supported, changeNotifications}.
That proves it accepts the list, not shared memory or isolation.

Matrix (scratch copies of the fixtures plus `rusty new` projects, at least one on a different Kotlin
or AGP version; Gradle offline; check free memory first; the emulator holds about 5.2 GB; never 5
servers at once):
1. Memory: one server with 1, 2 and 5 folders, versus 2 separate servers once. Footprint and RSS.
2. Isolation: completion and definition in A never offer B's symbols; diagnostics arrive for both.
3. Removing a folder (didChangeWorkspaceFolders): does memory drop? If not, restart the server
   when idle and the folder count has fallen.
4. A broken import in one project: does it poison the others?
5. Gradle daemons started per folder, and whether serialised imports bound them. Stop only yours,
   by pid.
6. Swap: remove A, add B, time to first diagnostics, versus a warm restart.
Decision rule:
- Shared server if the added memory per project is well under a full server and isolation holds.
- Otherwise a live cap: the focused project plus at most one more, LRU eviction, stopped soon after
  its window loses focus (not 15 min). The Rust index covers completion, definition and outline
  while a server is down.
- Swap mode only if it beats a restart.
- Idle-heap JVM flags via IJ_JAVA_OPTIONS are an experiment only (-Xmx changed nothing before).
If shared wins: the app owns the server, not a window; diagnostics and server requests route by URI
to the right window; closing a window removes its folder; the server stops after the last Kotlin
project closes; a crash restart re-adds every folder.
Write the matrix results and the decision into report.md before building on them.
Same question for jdtls (smaller; one quick 1-vs-2 folder check is enough).
For G2 later: at 2 and 5 projects report both "all servers live" and "focused project only".

## Owner decision (relayed, verbatim): "go with the shared server if the numbers hold"
Shared kotlin-lsp if phase 1 shows BOTH: each added project costs well under a full server's memory,
AND isolation holds (no cross-project symbols, diagnostics for both, one broken import doesn't affect
the others). Then build it as above (app-owned, folders added one at a time, URI routing, close removes
folder, last close stops it, crash restart re-adds all). If not, the live cap (focused + at most one
more, LRU) and report the figures so the owner can see them.
Record as owner-decided in docs/decisions.md (new D-entry) with the measured numbers.
