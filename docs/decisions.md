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

## D3. Crates split by service

The spec says to keep one crate until compile times force a split. The team brief splits by crate
(`kiln-proc`, `kiln-android`, `kiln-trace`, `kiln-mcp`, `kiln-cli`, `kiln-app`), so several
people can work in parallel without touching the same files. The split also keeps gpui out of the
`kiln` CLI binary.

## D4. adb CLI instead of the socket protocol

The spec's v1 contract uses the adb server socket for `track-devices` and `shell,v2`. This slice
uses `adb` one-shot commands for everything. The steps match the spec's traced golden path, and
every step stays a command a user could run by hand.

- Reopen: device hotplug in the UI, and a faster logcat path.

## D5. Studio's bundled JBR 21 is not in the JDK ladder

On this Mac, `/usr/libexec/java_home -v 21` exits 0 and prints a JDK 17 home. Kiln reads each
candidate's `release` file and accepts only the version it asked for. Android Studio ships a
JBR 21, but the spec's ladder does not include it, so Kiln does not use it silently: it falls back
to JDK 17 with a warning.

- Owner question: should the ladder include Android Studio's bundled JBR?

## D6. MCP hand-rolled over JSON-RPC

The spec names rmcp, but whether rmcp speaks the negotiated revision is unverified. Kiln needs
only `initialize`, `tools/list` and `tools/call`, so it uses `serde_json` and a small HTTP
listener. This keeps Origin and Host validation in plain view.
