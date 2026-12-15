//! The Apple-style palette from reference/design/apple_states.py (`APPLE`, plus its extras).

use gpui::{BoxShadow, Hsla, Rgba, point, px, rgb, rgba};

pub const UI_FONT: &str = ".SystemUIFont";
pub const MONO_FONT: &str = "Menlo";

#[derive(Clone, Copy)]
pub struct Palette {
    pub dark: bool,
    pub win: Hsla,
    pub glass: Hsla,
    pub editor: Hsla,
    pub ctl: Hsla,
    pub hair: Hsla,
    pub text: Hsla,
    pub muted: Hsla,
    pub accent: Hsla,
    pub accent_tint: Hsla,
    pub ok: Hsla,
    pub git: Hsla,
    pub kw: Hsla,
    pub str_: Hsla,
    pub ty: Hsla,
    pub fn_: Hsla,
    pub cur: Hsla,
    pub logbg: Hsla,
    pub err: Hsla,
    pub err_tint: Hsla,
    pub warn_tint: Hsla,
    pub hov: Hsla,
    pub on_accent: Hsla,
    /// Editor and field selections while the window is active, and the unemphasized grey
    /// macOS uses while it isn't.
    pub sel: Hsla,
    pub sel_inactive: Hsla,
    /// Line numbers.
    pub gutter: Hsla,
    pub comment: Hsla,
    pub num: Hsla,
    /// true, false, null.
    pub cnst: Hsla,
    /// Declared variable and property names.
    pub var_: Hsla,
}

fn c(hex: u32) -> Hsla {
    rgb(hex).into()
}

impl Palette {
    pub fn light() -> Self {
        Self {
            dark: false,
            win: c(0xF2F2F5),
            glass: c(0xFBFBFD),
            editor: c(0xFFFFFF),
            ctl: c(0xE6E6EB),
            hair: c(0xDCDCE1),
            text: c(0x1D1D1F),
            muted: c(0x6B6B70),
            accent: c(0x0066CC),
            accent_tint: c(0xDCEAFB),
            ok: c(0x248A3D),
            git: c(0xB25000),
            kw: c(0x9B2393),
            str_: c(0xC41A16),
            ty: c(0x0B4F79),
            fn_: c(0x326D74),
            cur: c(0xF1F6FD),
            logbg: c(0xE3F1E6),
            err: c(0xD70015),
            err_tint: c(0xFDE7E9),
            warn_tint: c(0xFFF1DE),
            hov: c(0xDADADF),
            on_accent: c(0xF8F8FA),
            sel: c(0xDCEAFB),
            sel_inactive: c(0xDCDCDC),
            gutter: c(0x6B6B70),
            comment: c(0x6B6B70),
            num: c(0x1D1D1F),
            cnst: c(0x9B2393),
            var_: c(0x1D1D1F),
        }
    }

    pub fn dark() -> Self {
        Self {
            dark: true,
            win: c(0x1C1C1E),
            glass: c(0x2A2A2D),
            editor: c(0x232325),
            ctl: c(0x3A3A3D),
            hair: c(0x3A3A3E),
            text: c(0xF2F2F7),
            muted: c(0xACACB2),
            accent: c(0x4DA3FF),
            accent_tint: c(0x1F3A5C),
            ok: c(0x32D74B),
            git: c(0xFF9F0A),
            kw: c(0xFF7AB2),
            str_: c(0xFF8170),
            ty: c(0x6BDFFF),
            fn_: c(0x67B7A4),
            cur: c(0x2B2F36),
            logbg: c(0x1F3A27),
            err: c(0xFF6961),
            err_tint: c(0x4A1F22),
            warn_tint: c(0x47331A),
            hov: c(0x46464A),
            on_accent: c(0x0E1A2A),
            sel: c(0x1F3A5C),
            sel_inactive: c(0x464646),
            gutter: c(0xACACB2),
            comment: c(0xACACB2),
            num: c(0xF2F2F7),
            cnst: c(0xFF7AB2),
            var_: c(0xF2F2F7),
        }
    }

    /// The selection colour for the window's state.
    pub fn selection(&self, active: bool) -> Hsla {
        if active { self.sel } else { self.sel_inactive }
    }

    /// The colour a Kiln theme file names `key` (the field's name), for themes to override.
    pub fn slot(&mut self, key: &str) -> Option<&mut Hsla> {
        Some(match key {
            "win" => &mut self.win,
            "glass" => &mut self.glass,
            "editor" => &mut self.editor,
            "ctl" => &mut self.ctl,
            "hair" => &mut self.hair,
            "text" => &mut self.text,
            "muted" => &mut self.muted,
            "accent" => &mut self.accent,
            "accent_tint" => &mut self.accent_tint,
            "cur" => &mut self.cur,
            "sel" => &mut self.sel,
            "sel_inactive" => &mut self.sel_inactive,
            "gutter" => &mut self.gutter,
            "kw" => &mut self.kw,
            "str" => &mut self.str_,
            "ty" => &mut self.ty,
            "fn" => &mut self.fn_,
            "comment" => &mut self.comment,
            "num" => &mut self.num,
            "const" => &mut self.cnst,
            "var" => &mut self.var_,
            _ => return None,
        })
    }

    /// `0 1px 2px rgba(30,30,40,.06), 0 8px 24px rgba(30,30,40,.06)` (dark: .3 and .28 black).
    pub fn shadow(&self) -> Vec<BoxShadow> {
        let (a, b): (Rgba, Rgba) = if self.dark { (rgba(0x0000004D), rgba(0x00000047)) } else { (rgba(0x1E1E280F), rgba(0x1E1E280F)) };
        vec![shadow(a, 1., 2.), shadow(b, 8., 24.)]
    }

    /// The segmented control's selected pill: `0 1px 2px rgba(0,0,0,.12)`.
    pub fn seg_shadow(&self) -> Vec<BoxShadow> {
        vec![shadow(rgba(0x0000001F), 1., 2.)]
    }
}

fn shadow(color: Rgba, y: f32, blur: f32) -> BoxShadow {
    BoxShadow { color: color.into(), offset: point(px(0.), px(y)), blur_radius: px(blur), spread_radius: px(0.), inset: false }
}

/// The active palette, as a gpui global so every view reads the same one.
pub struct Theme(pub Palette);

impl gpui::Global for Theme {}
