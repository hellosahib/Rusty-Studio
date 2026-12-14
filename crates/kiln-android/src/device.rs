//! Device interaction over adb: screenshot, UI tree, input, and a screencap frame source.

use std::fs;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail, ensure};
use serde::Serialize;

use crate::{adb, cache_dir, env::Env, output_timeout};

const TIMEOUT: Duration = Duration::from_secs(30);

/// `adb -s <serial> <args…>`; a non-zero exit or anything on stderr is an error. Returns stdout.
fn adb_out(env: &Env, serial: &str, args: &[&str]) -> anyhow::Result<Vec<u8>> {
    let mut cmd = env.command(env.adb());
    cmd.args(["-s", serial]).args(args);
    let out =
        output_timeout(&mut cmd, TIMEOUT).with_context(|| format!("adb {}", args.join(" ")))?;
    let err = String::from_utf8_lossy(&out.stderr);
    ensure!(
        out.status.success() && err.trim().is_empty(),
        "adb {} failed: {}",
        args.join(" "),
        err.trim()
    );
    Ok(out.stdout)
}

/// `serial` if given, else the only online device.
pub fn pick_serial(env: &Env, serial: Option<&str>) -> anyhow::Result<String> {
    let online: Vec<_> = adb::devices(env)?
        .into_iter()
        .filter(|d| d.state == "device")
        .map(|d| d.serial)
        .collect();
    if let Some(s) = serial {
        // adb waits forever for a serial that isn't there; say so instead.
        ensure!(online.iter().any(|o| o == s), "{s} is not online");
        return Ok(s.to_string());
    }
    match online.as_slice() {
        [one] => Ok(one.clone()),
        [] => bail!("no device online: start an emulator or connect a phone"),
        many => bail!(
            "{} devices online ({}); pick one with --serial",
            many.len(),
            many.join(", ")
        ),
    }
}

/// `adb exec-out screencap -p`: the PNG bytes and its size from the IHDR chunk.
pub fn screencap(env: &Env, serial: &str) -> anyhow::Result<(Vec<u8>, u32, u32)> {
    let png = adb_out(env, serial, &["exec-out", "screencap", "-p"])?;
    let (w, h) = png_size(&png).with_context(|| {
        format!(
            "screencap gave no PNG: {}",
            String::from_utf8_lossy(&png[..png.len().min(200)])
        )
    })?;
    Ok((png, w, h))
}

fn png_size(png: &[u8]) -> Option<(u32, u32)> {
    if !png.starts_with(b"\x89PNG\r\n\x1a\n") || png.get(12..16)? != b"IHDR" {
        return None;
    }
    let be = |r: std::ops::Range<usize>| Some(u32::from_be_bytes(png.get(r)?.try_into().ok()?));
    Some((be(16..20)?, be(20..24)?))
}

#[derive(Clone, Debug, Serialize)]
pub struct Screenshot {
    /// A JPEG in ~/Library/Caches/Kiln/screens.
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub scaled_width: u32,
    pub scaled_height: u32,
}

/// Keep this many screenshots in the cache.
const KEEP_SCREENS: usize = 50;

/// Spec "Default output caps": JPEG quality 70, at most 1,280 px on the long side, made with
/// macOS's own `sips`.
pub fn screenshot(env: &Env, serial: &str) -> anyhow::Result<Screenshot> {
    let (png, width, height) = screencap(env, serial)?;
    let dir = cache_dir().join("screens");
    fs::create_dir_all(&dir)?;
    let ms = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    let safe: String = serial
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let stem = dir.join(format!("{ms}-{safe}"));
    let (src, path) = (stem.with_extension("png"), stem.with_extension("jpg"));
    fs::write(&src, &png)?;
    let out = output_timeout(
        std::process::Command::new("/usr/bin/sips")
            .args([
                "-Z",
                "1280",
                "-s",
                "format",
                "jpeg",
                "-s",
                "formatOptions",
                "70",
            ])
            .arg(&src)
            .arg("--out")
            .arg(&path),
        TIMEOUT,
    );
    let _ = fs::remove_file(&src);
    let out = out?;
    ensure!(
        out.status.success(),
        "sips failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    prune(&dir);
    let (scaled_width, scaled_height) = scaled(width, height, 1280);
    Ok(Screenshot {
        path,
        width,
        height,
        scaled_width,
        scaled_height,
    })
}

/// What `sips -Z max` produces: the long side becomes `max` (never upscaled), aspect kept,
/// the short side truncated (1440 x 3120 gives 590 x 1280).
fn scaled(w: u32, h: u32, max: u32) -> (u32, u32) {
    let long = w.max(h);
    if long <= max {
        return (w, h);
    }
    let f = |x: u32| (x as u64 * max as u64 / long as u64) as u32;
    (f(w), f(h))
}

/// Delete all but the newest KEEP_SCREENS files (names start with the epoch in ms).
fn prune(dir: &std::path::Path) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut files: Vec<PathBuf> = rd.filter_map(|e| Some(e.ok()?.path())).collect();
    files.sort();
    let old = files.len().saturating_sub(KEEP_SCREENS);
    for f in &files[..old] {
        let _ = fs::remove_file(f);
    }
}

/// One `<node>` of `uiautomator dump`, kept when it is clickable or carries text.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Node {
    /// `resource-id`.
    pub id: String,
    pub text: String,
    /// `content-desc`.
    pub desc: String,
    pub class: String,
    pub package: String,
    pub clickable: bool,
    /// `[x1, y1, x2, y2]`.
    pub bounds: [i32; 4],
}

impl Node {
    pub fn center(&self) -> (i32, i32) {
        let [x1, y1, x2, y2] = self.bounds;
        ((x1 + x2) / 2, (y1 + y2) / 2)
    }
}

/// Spec "Default output caps": at most 300 nodes.
pub const MAX_NODES: usize = 300;

/// `adb exec-out uiautomator dump /dev/tty`, parsed.
pub fn ui_tree(env: &Env, serial: &str) -> anyhow::Result<Vec<Node>> {
    let out = adb_out(
        env,
        serial,
        &["exec-out", "uiautomator", "dump", "/dev/tty"],
    )?;
    let xml = String::from_utf8_lossy(&out);
    ensure!(
        xml.contains("<hierarchy"),
        "uiautomator gave no hierarchy: {}",
        xml.trim()
    );
    Ok(parse_nodes(&xml, MAX_NODES))
}

/// Every `<node … />` or `<node …>` start tag; the trailing "UI hierchary dumped to" text and
/// the nesting are ignored.
fn parse_nodes(xml: &str, max: usize) -> Vec<Node> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(i) = rest.find("<node ") {
        rest = &rest[i + 6..];
        let mut n = Node::default();
        // name="value" pairs until the tag closes. Attribute values never hold a raw `"`.
        loop {
            rest = rest.trim_start();
            if rest.is_empty() || rest.starts_with('>') || rest.starts_with("/>") {
                break;
            }
            let Some((name, after)) = rest.split_once("=\"") else {
                break;
            };
            let Some((value, after)) = after.split_once('"') else {
                break;
            };
            rest = after;
            let value = unescape(value);
            match name.trim() {
                "resource-id" => n.id = value,
                "text" => n.text = value,
                "content-desc" => n.desc = value,
                "class" => n.class = value,
                "package" => n.package = value,
                "clickable" => n.clickable = value == "true",
                "bounds" => n.bounds = parse_bounds(&value).unwrap_or_default(),
                _ => {}
            }
        }
        if n.clickable || !n.text.is_empty() || !n.desc.is_empty() {
            out.push(n);
            if out.len() == max {
                break;
            }
        }
    }
    out
}

/// `[0,84][1440,3120]`.
fn parse_bounds(s: &str) -> Option<[i32; 4]> {
    let v: Vec<i32> = s
        .split(['[', ']', ','])
        .filter(|p| !p.is_empty())
        .map(|p| p.parse().ok())
        .collect::<Option<_>>()?;
    v.try_into().ok()
}

fn unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(end) = rest.find(';') else { break };
        let ent = &rest[1..end];
        let c = match ent {
            "lt" => Some('<'),
            "gt" => Some('>'),
            "amp" => Some('&'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => ent
                .strip_prefix("#x")
                .map(|h| u32::from_str_radix(h, 16).ok())
                .or_else(|| ent.strip_prefix('#').map(|d| d.parse().ok()))
                .flatten()
                .and_then(char::from_u32),
        };
        match c {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn input(env: &Env, serial: &str, args: &[&str]) -> anyhow::Result<()> {
    let mut a = vec!["shell", "input"];
    a.extend(args);
    adb_out(env, serial, &a).map(|_| ())
}

/// `input tap x y`.
pub fn tap(env: &Env, serial: &str, x: i32, y: i32) -> anyhow::Result<()> {
    input(env, serial, &["tap", &x.to_string(), &y.to_string()])
}

/// `input swipe x1 y1 x2 y2 ms`.
pub fn swipe(
    env: &Env,
    serial: &str,
    from: (i32, i32),
    to: (i32, i32),
    ms: u32,
) -> anyhow::Result<()> {
    let n = [from.0, from.1, to.0, to.1, ms as i32].map(|v| v.to_string());
    input(env, serial, &["swipe", &n[0], &n[1], &n[2], &n[3], &n[4]])
}

/// `input text`, typed into whatever has focus.
pub fn type_text(env: &Env, serial: &str, text: &str) -> anyhow::Result<()> {
    ensure!(!text.is_empty(), "nothing to type");
    input(env, serial, &["text", &input_text_arg(text)])
}

/// `adb shell` joins its arguments into one device shell command line, so the text is
/// single-quoted (every shell metacharacter is then literal), and `input text` reads `%s` as a
/// space. ponytail: a literal "%s" in the text also becomes a space; `input` has no escape for it.
fn input_text_arg(text: &str) -> String {
    format!("'{}'", text.replace(' ', "%s").replace('\'', r"'\''"))
}

/// `input keyevent <code>`: a number (66) or a name (ENTER, KEYCODE_ENTER).
pub fn key(env: &Env, serial: &str, code: &str) -> anyhow::Result<()> {
    ensure!(
        !code.is_empty() && code.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
        "a key code is a number or a KEYCODE_ name, got `{code}`"
    );
    input(env, serial, &["keyevent", code])
}

/// One screen frame for a Running Devices view.
pub struct Frame {
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// When the capture started, and how long it took.
    pub at: Instant,
    pub took: Duration,
}

/// Pull `screencap -p` frames at up to `fps` on a thread. The channel holds one frame, so a slow
/// reader slows the capture rather than queueing megabytes. The thread ends when the receiver is
/// dropped, or after sending the first error.
pub fn frames(env: Env, serial: String, fps: f64) -> mpsc::Receiver<anyhow::Result<Frame>> {
    let (tx, rx) = mpsc::sync_channel(1);
    let interval = Duration::from_secs_f64(1.0 / fps.max(0.1));
    std::thread::spawn(move || {
        loop {
            let at = Instant::now();
            let frame = screencap(&env, &serial).map(|(png, width, height)| Frame {
                png,
                width,
                height,
                at,
                took: at.elapsed(),
            });
            let failed = frame.is_err();
            if tx.send(frame).is_err() || failed {
                return;
            }
            std::thread::sleep(interval.saturating_sub(at.elapsed()));
        }
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nodes_from_a_dump() {
        // Shaped like a real dump: nested nodes, entities, and adb's trailer on the same stream.
        let xml = r#"<?xml version='1.0' encoding='UTF-8' standalone='yes' ?><hierarchy rotation="0"><node index="0" text="" resource-id="" class="android.widget.FrameLayout" package="dev.kiln.multi" content-desc="" checkable="false" checked="false" clickable="false" bounds="[0,0][1440,3120]"><node index="0" text="Greet" resource-id="" class="android.widget.Button" package="dev.kiln.multi" content-desc="" clickable="true" bounds="[0,84][1440,252]" /><node index="1" text="" resource-id="android:id/navigationBarBackground" class="android.view.View" package="dev.kiln.multi" content-desc="" clickable="false" bounds="[0,2994][1440,3120]" /><node index="2" text="Tom &amp; &quot;Jerry&quot; &lt;3 &#233;" resource-id="a:id/t" class="android.widget.TextView" package="p" content-desc="d &gt; e" clickable="false" bounds="[1,2][3,4]"/></node></hierarchy>UI hierchary dumped to: /dev/tty"#;
        let nodes = parse_nodes(xml, MAX_NODES);
        assert_eq!(nodes.len(), 2, "{nodes:?}");
        let greet = &nodes[0];
        assert_eq!(
            (
                greet.text.as_str(),
                greet.class.as_str(),
                greet.clickable,
                greet.bounds
            ),
            ("Greet", "android.widget.Button", true, [0, 84, 1440, 252])
        );
        assert_eq!(greet.center(), (720, 168));
        assert_eq!(nodes[1].text, "Tom & \"Jerry\" <3 é");
        assert_eq!(
            (nodes[1].desc.as_str(), nodes[1].id.as_str()),
            ("d > e", "a:id/t")
        );
        assert_eq!(parse_nodes(xml, 1).len(), 1);
        assert_eq!(unescape("a &bogus; & b"), "a &bogus; & b");
        assert_eq!(parse_bounds("[0,84][1440,252]"), Some([0, 84, 1440, 252]));
        assert_eq!(parse_bounds("[0,84]"), None);
    }

    #[test]
    fn text_is_quoted_for_the_device_shell() {
        assert_eq!(input_text_arg("hello"), "'hello'");
        assert_eq!(
            input_text_arg(r#"it's a "test" & $HOME; `id` | x"#),
            r#"'it'\''s%sa%s"test"%s&%s$HOME;%s`id`%s|%sx'"#
        );
    }

    #[test]
    fn sizes() {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend(1440u32.to_be_bytes());
        png.extend(3120u32.to_be_bytes());
        assert_eq!(png_size(&png), Some((1440, 3120)));
        assert_eq!(png_size(b"error: device offline"), None);
        assert_eq!(scaled(1440, 3120, 1280), (590, 1280));
        assert_eq!(scaled(800, 600, 1280), (800, 600));
    }

    /// Frames per second `screencap -p` reaches on the online device.
    /// `cargo test -p kiln-android frames_fps -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn frames_fps() {
        let env = crate::env::detect(std::path::Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap();
        let Ok(serial) = pick_serial(&env, None) else {
            eprintln!("skipped: no device online");
            return;
        };
        let rx = frames(env, serial, 30.0);
        let t = Instant::now();
        let mut took = Vec::new();
        for f in rx.iter().take(10) {
            let f = f.unwrap();
            took.push(f.took.as_millis());
            assert!(f.width > 0 && f.png.len() > 1000);
        }
        let fps = took.len() as f64 / t.elapsed().as_secs_f64();
        println!(
            "screencap -p: {fps:.2} fps over {} frames, per frame ms {took:?}",
            took.len()
        );
    }
}
