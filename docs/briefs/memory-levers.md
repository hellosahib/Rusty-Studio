# Brief: memory levers MVP

Read AGENTS.md first, then docs/report.md "G2, many projects" and docs/decisions.md D12. You are
a slice agent: own worktree and branch, WIP commits, never touch `main`, never push.

## What the owner asked for (quoted)

"Give all 5 to an agent, do an MVP and see how much we can save without affecting functionality
or usability of the app".

## Where the memory goes (G2, 5 projects, cap with two servers live: 2,665 MB footprint)

Two kotlin-lsp about 1,520 MB; kotlin-lsp's import Gradle daemon 730; kiln-app 379 (about 150
MB of it GPU per window, +38 MB per window); index children about 50. Inside one settled
kotlin-lsp (740 MB footprint): G1 heap committed 347 MB, used 241, about 147 after a full GC;
metaspace 206 MB (36,499 classes); code cache 44 MB; malloc about 150 MB. G2 ran with the
default kotlin-lsp heap, `-Xmx1536m` (`kotlin_lsp_heap_mb`; each run had its own support folder).

## The five levers

1. **Stop kotlin-lsp's import daemon once the import is done.** Today (5c8101b) the client adopts
   a server's Gradle and Kotlin daemon descendants before the server stops and stops them with
   the last server. Instead, stop them once the server's import has finished and it has been
   idle a short while (say 30 s with no import progress); a later re-import (a build-file
   change) may start one again. Only daemons adopted as that server's descendants, by pid; never
   one it merely reused (a daemon with parent 1, such as a build's). Never edit
   `~/.gradle/gradle.properties`. Quote the cost: the next Gradle start (re-import, build) is cold.
2. **kotlin-lsp gives back idle heap.** Add `-XX:MinHeapFreeRatio=10 -XX:MaxHeapFreeRatio=20
   -XX:G1PeriodicGCInterval=<ms>` to its `IJ_JAVA_OPTIONS` (`kiln-lsp/src/servers.rs`). Measured
   once by hand (`jcmd VM.set_flag` plus one `GC.run`): committed 347 → 147 MB, footprint
   741 → 538 MB. Show the shrink happens by itself after idle, with no manual GC; until then
   −200 MB per server is an upper bound.
3. **One live kotlin-lsp instead of two, as a setting.** D12's cap is the owner's ("the cap",
   two live). Add a setting for the live count (1 or 2), default 2; measure 1 and its usability
   cost: time from focusing a window whose server stopped to its first diagnostics and hover,
   warm. Do not change the default.
4. **Spike: feed kotlin-lsp Rusty Studio's model instead of its own Gradle import.** kotlin-lsp
   271's README lists "JSON-based build system agnostic import"; its issues #85 and #88 mention
   `workspace.json`. Find the schema from docs, issues and files the server itself writes. No
   decompiling, no javap, no reading class files. If it works from sync's classpath JSON, the
   import daemon and the 19–41 s import go away: measure both, behind a setting, default off.
   If it can't be done that way, report what's missing and stop.
5. **kiln-app GPU memory per window.** Find out whether each gpui window has its own atlas and
   drawables, and whether background or hidden windows can release them or share the atlas,
   through gpui's public API. If it needs a gpui fork, report the size of the change and stop.

Levers 1 and 2 may be on by default if every gate below holds; 3 and 4 stay behind settings.

## Usability gates (before and after, for each lever)

- `rusty lsp bench kotlin-lsp` (first diagnostics, hover, completion) on hello and multi;
- `rusty index agree` (G5 accuracy);
- first diagnostics on a warm open (G1-style);
- window switching under the cap;
- build and run still work, with the warm no-op build time, and the cold-start penalty lever 1
  adds.

## Measurement

- G2's method: `/private/tmp/claude-502/s/693436545425/scratchpad/g2/g2.py` (copy it into your
  scratch folder; it sums the app's process tree plus daemons new since its start, footprint
  and RSS, and stops only daemons it saw start). Five copies of the fixtures (hello, multi, hello,
  multi, hello), each synced once, `MainActivity.kt` open. Use a support folder of your own
  (`KILN_SUPPORT_DIR`) so the user's settings are not read or changed.
- Measure a baseline on your branch's base first, then each lever alone, then all together; at
  least 2 samples per row (single samples drift by about 300 MB); footprint the headline, RSS
  beside it. Compare with Android Studio's rows: 3,273 / 3,389 / 4,037 MB at 1 / 2 / 5 projects.
- **Quiet machine:** another slice agent may be building or rendering. Before each sample, list
  `GradleDaemon`, `KotlinCompileDaemon`, `kotlin-server`, `android` and `kiln-app` processes;
  if any are not yours, wait and retry later rather than measure.

## Files

Another agent is building Compose previews in `kiln-app/src/workspace/devices.rs`, a new
`workspace/preview.rs`, a new `kiln-android` preview module and a new kiln-proc `Kind`. Stay out
of those. Your area: `kiln-lsp` (client, servers.rs), `kiln-app/src/lsp.rs`, `settings.rs`,
`workspace/lifecycle.rs`.

## Report

Branch and commits; per lever: what was built or found, MB saved (footprint and RSS, samples),
the gates before and after; the all-together rows against Studio; what you recommend keeping
on by default; anything not done.
