//! `~/Library/Application Support/Kiln/settings.json`: written with the defaults on first run,
//! read again when saved from the editor or when the window comes back to the front. An invalid
//! file keeps the last good values, and the error shows in the footer. Keys are listed in the
//! README (JSON has no comments, though the reader tolerates them).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Editor font size in points, 9 to 24.
    pub font_size: f32,
    /// Spaces that Tab inserts, 1 to 8.
    pub tab_width: usize,
    /// "auto" (follows macOS), "light", "dark", or an imported theme's name (themes/<name>.json).
    pub theme: String,
    /// Stop a language server after this many idle minutes.
    pub lsp_idle_minutes: u32,
    /// kotlin-lsp's -Xmx in MB.
    pub kotlin_lsp_heap_mb: u32,
    /// kotlin-lsp hands idle heap back to the OS (G1 periodic collections, tighter free ratios).
    pub kotlin_lsp_shrink_heap: bool,
    /// Stop the Gradle daemons a language server's import started once imports have been quiet
    /// for 30 s; the next import or build starts one cold.
    pub lsp_stop_import_daemons: bool,
    /// Windows whose language servers may run at once (D12's cap): 2 (the focused window and
    /// one more) or 1 (the focused window only).
    pub lsp_live_windows: usize,
    /// Save every changed file when the window loses focus.
    pub autosave: bool,
    /// Lines the terminal keeps above the screen, 100 to 100,000.
    pub terminal_scrollback: usize,
    /// ⌥ sends ESC + the key in the terminal (Meta), instead of the character macOS composes.
    pub terminal_option_as_meta: bool,
    /// Run the symbol index (`rusty index serve`) for the open project.
    pub index_enabled: bool,
    /// Running Devices: "auto" (emulator gRPC when Kiln started the emulator, else screencap),
    /// "grpc" or "screencap".
    pub emulator_stream: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            font_size: 13.,
            tab_width: 4,
            theme: "auto".into(),
            lsp_idle_minutes: 15,
            kotlin_lsp_heap_mb: 1536,
            kotlin_lsp_shrink_heap: false,
            lsp_stop_import_daemons: false,
            lsp_live_windows: 2,
            autosave: false,
            terminal_scrollback: 5000,
            terminal_option_as_meta: false,
            index_enabled: true,
            emulator_stream: "auto".into(),
        }
    }
}

impl gpui::Global for Settings {}

impl Settings {
    fn clamped(mut self) -> Self {
        self.font_size = if self.font_size.is_finite() { self.font_size.clamp(9., 24.) } else { 13. };
        self.tab_width = self.tab_width.clamp(1, 8);
        self.lsp_idle_minutes = self.lsp_idle_minutes.max(1);
        self.kotlin_lsp_heap_mb = self.kotlin_lsp_heap_mb.clamp(256, 16384);
        self.lsp_live_windows = self.lsp_live_windows.clamp(1, 2);
        self.terminal_scrollback = self.terminal_scrollback.clamp(100, 100_000);
        if !["auto", "grpc", "screencap"].contains(&self.emulator_stream.as_str()) {
            self.emulator_stream = "auto".into();
        }
        self
    }

    /// The text JSON parses to; missing keys take their defaults, unknown keys are ignored.
    pub fn parse(text: &str) -> Result<Self, String> {
        let v = crate::jsonc::parse(text)?;
        if !v.is_object() {
            return Err("expected a JSON object".into());
        }
        serde_json::from_value::<Settings>(v).map(Settings::clamped).map_err(|e| e.to_string())
    }
}

/// `~/Library/Application Support/Kiln`.
pub fn support_dir() -> PathBuf {
    // `KILN_SUPPORT_DIR`: a Kiln of its own (settings, recent, windows, kiln.sock), for checks
    // that must not hand off to, or be found by, the user's running Kiln.
    if let Some(d) = std::env::var_os("KILN_SUPPORT_DIR") {
        return PathBuf::from(d);
    }
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join("Library/Application Support/Kiln")
}

/// The file, its last good values, and the error from the last read if it didn't parse.
pub struct Store {
    pub path: PathBuf,
    pub values: Settings,
    pub error: Option<String>,
    stamp: Option<SystemTime>,
}

impl Store {
    /// Read `path`, writing the defaults first if it doesn't exist.
    pub fn open(path: PathBuf) -> Self {
        if !path.exists()
            && let Err(e) = write_defaults(&path)
        {
            eprintln!("kiln-app: {}: {e}", path.display());
        }
        let mut s = Store { path, values: Settings::default(), error: None, stamp: None };
        s.reload();
        s
    }

    /// Read the file again if it changed since the last read; true if the values or the error
    /// changed.
    pub fn reload_if_changed(&mut self) -> bool {
        if mtime(&self.path) == self.stamp {
            return false;
        }
        self.reload()
    }

    pub fn reload(&mut self) -> bool {
        self.stamp = mtime(&self.path);
        let (values, error) = match fs::read_to_string(&self.path) {
            Ok(t) => match Settings::parse(&t) {
                Ok(v) => (v, None),
                Err(e) => (self.values.clone(), Some(e)),
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => (Settings::default(), None),
            Err(e) => (self.values.clone(), Some(e.to_string())),
        };
        let changed = values != self.values || error != self.error;
        (self.values, self.error) = (values, error);
        changed
    }

    /// Set one key, keeping the others (unknown ones included). Refused while the file doesn't
    /// parse, so a typo isn't overwritten.
    pub fn set(&mut self, key: &str, value: serde_json::Value) -> Result<(), String> {
        let mut v = match fs::read_to_string(&self.path) {
            Ok(t) => crate::jsonc::parse(&t).map_err(|e| format!("settings.json doesn't parse, so it wasn't changed: {e}"))?,
            Err(_) => serde_json::to_value(Settings::default()).expect("plain struct"),
        };
        let obj = v.as_object_mut().ok_or("settings.json isn't a JSON object")?;
        obj.insert(key.into(), value);
        write(&self.path, &v).map_err(|e| e.to_string())?;
        self.reload();
        Ok(())
    }
}

fn mtime(p: &Path) -> Option<SystemTime> {
    fs::metadata(p).and_then(|m| m.modified()).ok()
}

fn write_defaults(path: &Path) -> io::Result<()> {
    write(path, &serde_json::to_value(Settings::default()).expect("plain struct"))
}

fn write(path: &Path, v: &serde_json::Value) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut text = serde_json::to_string_pretty(v)?;
    text.push('\n');
    crate::buffer::write_atomic(path, text.as_bytes())
}

/// `--settings <file>`: the values Kiln would use, as JSON; the parse error on stderr.
pub fn print(path: &Path) -> bool {
    let mut s = Store { path: path.to_path_buf(), values: Settings::default(), error: None, stamp: None };
    s.reload();
    println!("{}", serde_json::to_string_pretty(&s.values).expect("plain struct"));
    match s.error {
        Some(e) => {
            eprintln!("kiln-app: {}: {e} (using the defaults)", path.display());
            false
        }
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_defaults_clamps_and_fallback() {
        let dir = std::env::temp_dir().join(format!("kiln-settings-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("Kiln/settings.json");
        // First run writes the defaults.
        let mut s = Store::open(path.clone());
        assert_eq!((s.values.clone(), s.error.clone()), (Settings::default(), None));
        assert_eq!(Settings::parse(&fs::read_to_string(&path).unwrap()).unwrap(), Settings::default());
        // Partial file: missing keys default, unknown keys ignored, ranges clamped.
        fs::write(&path, "{\"font_size\": 40, \"tab_width\": 2, \"terminal_scrollback\": 9, \"future\": 1, // ok\n}").unwrap();
        assert!(s.reload());
        assert_eq!((s.values.font_size, s.values.tab_width, s.values.theme.as_str()), (24., 2, "auto"));
        assert_eq!((s.values.terminal_scrollback, s.values.terminal_option_as_meta), (100, false));
        assert_eq!(Settings::parse("{\"emulator_stream\": \"grpc\"}").unwrap().emulator_stream, "grpc");
        assert_eq!(Settings::parse("{\"emulator_stream\": \"vnc\"}").unwrap().emulator_stream, "auto");
        assert_eq!(Settings::parse("{\"lsp_live_windows\": 5}").unwrap().lsp_live_windows, 2);
        assert_eq!(Settings::parse("{\"lsp_live_windows\": 0}").unwrap().lsp_live_windows, 1);
        // Invalid JSON keeps the last good values and reports the line.
        fs::write(&path, "{\n  \"tab_width\": 3,\n  \"font_size\": oops\n}").unwrap();
        assert!(s.reload());
        assert_eq!(s.values.tab_width, 2);
        assert!(s.error.as_deref().unwrap().contains("line 3"), "{:?}", s.error);
        // A wrong type is an error too, not a silent default.
        fs::write(&path, "{\"tab_width\": \"wide\"}").unwrap();
        s.reload();
        assert!(s.error.is_some() && s.values.tab_width == 2);
        // set() refuses to overwrite a broken file, then keeps unknown keys once it parses.
        fs::write(&path, "{\"tab_width\": 3,").unwrap();
        assert!(s.set("theme", "dark".into()).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"tab_width\": 3,");
        fs::write(&path, "{\"future\": [1], \"font_size\": 15}").unwrap();
        s.set("theme", "dark".into()).unwrap();
        let v = crate::jsonc::parse(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!((v["future"].clone(), v["theme"].clone()), (serde_json::json!([1]), serde_json::json!("dark")));
        assert_eq!((s.values.font_size, s.values.theme.as_str(), s.error.is_none()), (15., "dark", true));
        let _ = fs::remove_dir_all(&dir);
    }
}
