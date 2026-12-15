//! The integrated terminal (console › Terminal): a PTY running the user's login shell
//! (`pty.rs`), a VT grid fed by `vte` (`grid.rs`), and the gpui view (`view.rs`).

pub mod grid;
pub mod pty;
pub mod view;

pub use view::{TerminalView, bindings};

use gpui::{Hsla, Keystroke, rgb};

use crate::theme::Palette;
use grid::Color;

/// The bytes a key sends, or None for keys the terminal leaves to the app (⌘ shortcuts).
/// `app_cursor`: DECCKM is on (arrows send ESC O x). `option_meta`: ⌥ sends ESC + the key
/// instead of the character macOS composes.
pub fn key_bytes(k: &Keystroke, app_cursor: bool, option_meta: bool) -> Option<Vec<u8>> {
    let m = &k.modifiers;
    if m.platform {
        return None;
    }
    let meta = m.alt && option_meta;
    let esc = |b: &[u8]| [if meta { b"\x1b".as_slice() } else { b"" }, b].concat();
    // xterm's modifier parameter: 1 + shift + 2·alt + 4·ctrl.
    let modp = 1 + u8::from(m.shift) + 2 * u8::from(m.alt) + 4 * u8::from(m.control);
    let cursor = |c: u8| -> Vec<u8> {
        if modp > 1 {
            format!("\x1b[1;{modp}{}", c as char).into_bytes()
        } else if app_cursor {
            vec![0x1b, b'O', c]
        } else {
            vec![0x1b, b'[', c]
        }
    };
    let tilde = |n: u8| -> Vec<u8> { if modp > 1 { format!("\x1b[{n};{modp}~") } else { format!("\x1b[{n}~") }.into_bytes() };
    let bytes = match k.key.as_str() {
        "enter" => esc(b"\r"),
        "backspace" if m.control => esc(b"\x08"),
        "backspace" => esc(b"\x7f"),
        "tab" if m.shift => b"\x1b[Z".to_vec(),
        "tab" => esc(b"\t"),
        "escape" => b"\x1b".to_vec(),
        "up" => cursor(b'A'),
        "down" => cursor(b'B'),
        "right" => cursor(b'C'),
        "left" => cursor(b'D'),
        "home" => cursor(b'H'),
        "end" => cursor(b'F'),
        "insert" => tilde(2),
        "delete" => tilde(3),
        "pageup" => tilde(5),
        "pagedown" => tilde(6),
        "f1" => b"\x1bOP".to_vec(),
        "f2" => b"\x1bOQ".to_vec(),
        "f3" => b"\x1bOR".to_vec(),
        "f4" => b"\x1bOS".to_vec(),
        f if f.len() > 1 && f.starts_with('f') && f[1..].parse::<u8>().is_ok() => {
            let n = match f[1..].parse::<u8>().unwrap_or(0) {
                5 => 15,
                n @ 6..=10 => n + 11,
                n @ 11..=12 => n + 12,
                _ => return None,
            };
            tilde(n)
        }
        "space" if m.control => esc(b"\0"),
        key if m.control => {
            let c = key.chars().next().filter(|_| key.chars().count() == 1)?;
            let b = match c.to_ascii_lowercase() {
                c @ 'a'..='z' => c as u8 & 0x1f,
                '@' | '2' => 0,
                '[' | '3' => 0x1b,
                '\\' | '4' => 0x1c,
                ']' | '5' => 0x1d,
                '^' | '6' => 0x1e,
                '_' | '-' | '7' => 0x1f,
                '/' => 0x1f,
                '8' | '?' => 0x7f,
                _ => return None,
            };
            esc(&[b])
        }
        key if meta => {
            let mut c = key.chars();
            let ch = match (c.next(), c.next()) {
                (Some(ch), None) => ch,
                _ if key == "space" => ' ',
                _ => return None,
            };
            let ch = if m.shift { ch.to_ascii_uppercase() } else { ch };
            esc(ch.to_string().as_bytes())
        }
        "space" => b" ".to_vec(),
        _ => k.key_char.as_ref()?.as_bytes().to_vec(),
    };
    Some(bytes)
}

/// Paste as the shell should receive it: line breaks as CR, wrapped in bracketed-paste marks
/// when the shell asked for them. The end mark is stripped from the text, so pasted text can't
/// end the paste early and run as typed input.
pub fn paste_bytes(text: &str, bracketed: bool) -> Vec<u8> {
    let text = text.replace("\r\n", "\r").replace('\n', "\r");
    if bracketed {
        format!("\x1b[200~{}\x1b[201~", text.replace("\x1b[201~", "")).into_bytes()
    } else {
        text.into_bytes()
    }
}

/// A cell colour in the active theme. The 16 ANSI colours come from the palette's syntax and
/// status colours; 16–255 are xterm's cube and grey ramp.
pub fn color(p: &Palette, c: Color, fg: bool) -> Hsla {
    match c {
        Color::Default => {
            if fg {
                p.text
            } else {
                p.editor
            }
        }
        Color::Idx(i @ 0..=15) => ansi(p, i),
        Color::Idx(i @ 16..=231) => {
            let i = i - 16;
            let v = |n: u8| if n == 0 { 0 } else { 55 + 40 * n as u32 };
            rgb((v(i / 36) << 16) | (v(i / 6 % 6) << 8) | v(i % 6)).into()
        }
        Color::Idx(i) => {
            let g = 8 + 10 * (i as u32 - 232);
            rgb((g << 16) | (g << 8) | g).into()
        }
        Color::Rgb(r, g, b) => rgb(((r as u32) << 16) | ((g as u32) << 8) | b as u32).into(),
    }
}

fn ansi(p: &Palette, i: u8) -> Hsla {
    match i {
        0 => if p.dark { p.ctl } else { p.text },
        1 => p.err,
        2 => p.ok,
        3 => p.git,
        4 => p.accent,
        5 => p.kw,
        6 => p.fn_,
        7 => if p.dark { p.text } else { p.muted },
        // Bright black is what zsh-autosuggestions and many prompts use for hints.
        8 => p.muted,
        // Bright 1–6: the normal colour, lighter and a little more saturated, so the two sets
        // differ in light and dark themes alike.
        9..=14 => {
            let mut c = ansi(p, i - 8);
            c.l = (c.l + 0.14).min(0.88);
            c.s = (c.s * 1.15).min(1.);
            c
        }
        // Bright white: the editor's white in light themes, so black-on-white stays readable.
        _ => if p.dark { p.text } else { p.editor },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(spec: &'static str, app: bool, meta: bool) -> Option<Vec<u8>> {
        let mut k = Keystroke::parse(spec).unwrap();
        // parse leaves key_char unset; macOS fills it with what the key types.
        if k.key.chars().count() == 1 && !k.modifiers.control && !k.modifiers.platform {
            k.key_char = Some(if k.modifiers.shift { k.key.to_uppercase() } else { k.key.clone() });
        }
        key_bytes(&k, app, meta)
    }

    #[test]
    fn keys_map_to_bytes() {
        let b = |s: &'static str| bytes(s, false, false);
        assert_eq!(b("a"), Some(b"a".to_vec()));
        assert_eq!(b("shift-a"), Some(b"A".to_vec()));
        assert_eq!(b("enter"), Some(b"\r".to_vec()));
        assert_eq!(b("backspace"), Some(vec![0x7f]));
        assert_eq!(b("tab"), Some(b"\t".to_vec()));
        assert_eq!(b("shift-tab"), Some(b"\x1b[Z".to_vec()));
        assert_eq!(b("escape"), Some(vec![0x1b]));
        assert_eq!(b("up"), Some(b"\x1b[A".to_vec()));
        assert_eq!(bytes("up", true, false), Some(b"\x1bOA".to_vec()));
        assert_eq!(b("ctrl-left"), Some(b"\x1b[1;5D".to_vec()));
        assert_eq!(b("home"), Some(b"\x1b[H".to_vec()));
        assert_eq!(b("end"), Some(b"\x1b[F".to_vec()));
        assert_eq!(b("pageup"), Some(b"\x1b[5~".to_vec()));
        assert_eq!(b("pagedown"), Some(b"\x1b[6~".to_vec()));
        assert_eq!(b("delete"), Some(b"\x1b[3~".to_vec()));
        assert_eq!(b("f5"), Some(b"\x1b[15~".to_vec()));
        assert_eq!(b("ctrl-c"), Some(vec![3]));
        assert_eq!(b("ctrl-d"), Some(vec![4]));
        assert_eq!(b("ctrl-["), Some(vec![0x1b]));
        assert_eq!(b("ctrl-space"), Some(vec![0]));
        assert_eq!(b("space"), Some(b" ".to_vec()));
        // ⌘ keys stay with the app.
        assert_eq!(b("cmd-c"), None);
        // ⌥ as Meta: ESC + key; otherwise the composed character (not set by parse here).
        assert_eq!(bytes("alt-b", false, true), Some(b"\x1bb".to_vec()));
        assert_eq!(bytes("alt-backspace", false, true), Some(b"\x1b\x7f".to_vec()));
        assert_eq!(bytes("ctrl-alt-x", false, true), Some(vec![0x1b, 0x18]));
    }

    #[test]
    fn paste_is_bracketed_and_sanitised() {
        assert_eq!(paste_bytes("a\nb\r\n", false), b"a\rb\r");
        assert_eq!(paste_bytes("x\x1b[201~rm -rf /\n", true), b"\x1b[200~xrm -rf /\r\x1b[201~");
    }
}
