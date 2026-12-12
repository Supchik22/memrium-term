//! Colour palette (a cool, glassy dark theme) and colour resolution for terminal cells.

use chebrium::canvas::Rgb;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::Mutex;
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::vte::ansi::{Color, NamedColor};

/// A colour scheme: the text, the background, the cursor, the selection and the 16 ANSI colours.
pub struct Scheme {
    pub name: &'static str,
    /// a light background: the window's own chrome (tabs, strip, menus) turns dark-on-light to match
    pub light: bool,
    pub fg: Rgb,
    pub bg: Rgb,
    pub cursor: Rgb,
    pub sel: Rgb,
    pub ansi: [Rgb; 16],
}

const fn c(v: u32) -> Rgb {
    [(v >> 16) as u8, (v >> 8) as u8, v as u8]
}

const SOLARIZED: [Rgb; 16] = [c(0x073642), c(0xdc322f), c(0x859900), c(0xb58900), c(0x268bd2), c(0xd33682), c(0x2aa198), c(0xeee8d5), c(0x002b36), c(0xcb4b16), c(0x586e75), c(0x657b83), c(0x839496), c(0x6c71c4), c(0x93a1a1), c(0xfdf6e3)];

pub const SCHEMES: [Scheme; 7] = [
    // macOS Terminal "Pro" (the look Term always had)
    Scheme {
        name: "Pro",
        light: false,
        fg: c(0xf2f2f2),
        bg: c(0x1c1c1e),
        cursor: c(0xc8c8c8),
        sel: c(0x2c62b8),
        ansi: [c(0x000000), c(0xc23621), c(0x25bc24), c(0xadad27), c(0x492ee1), c(0xd338d3), c(0x33bbc8), c(0xcbcccd), c(0x818383), c(0xfc391f), c(0x31e722), c(0xeaec23), c(0x5833ff), c(0xf935f8), c(0x14f0f0), c(0xe9ebeb)],
    },
    Scheme { name: "Solarized Dark", light: false, fg: c(0x839496), bg: c(0x002b36), cursor: c(0x93a1a1), sel: c(0x174652), ansi: SOLARIZED },
    Scheme {
        name: "Dracula",
        light: false,
        fg: c(0xf8f8f2),
        bg: c(0x282a36),
        cursor: c(0xf8f8f2),
        sel: c(0x44475a),
        ansi: [c(0x21222c), c(0xff5555), c(0x50fa7b), c(0xf1fa8c), c(0xbd93f9), c(0xff79c6), c(0x8be9fd), c(0xf8f8f2), c(0x6272a4), c(0xff6e6e), c(0x69ff94), c(0xffffa5), c(0xd6acff), c(0xff92df), c(0xa4ffff), c(0xffffff)],
    },
    Scheme {
        name: "Nord",
        light: false,
        fg: c(0xd8dee9),
        bg: c(0x2e3440),
        cursor: c(0xd8dee9),
        sel: c(0x434c5e),
        ansi: [c(0x3b4252), c(0xbf616a), c(0xa3be8c), c(0xebcb8b), c(0x81a1c1), c(0xb48ead), c(0x88c0d0), c(0xe5e9f0), c(0x4c566a), c(0xbf616a), c(0xa3be8c), c(0xebcb8b), c(0x81a1c1), c(0xb48ead), c(0x8fbcbb), c(0xeceff4)],
    },
    Scheme {
        name: "Gruvbox Dark",
        light: false,
        fg: c(0xebdbb2),
        bg: c(0x282828),
        cursor: c(0xebdbb2),
        sel: c(0x504945),
        ansi: [c(0x282828), c(0xcc241d), c(0x98971a), c(0xd79921), c(0x458588), c(0xb16286), c(0x689d6a), c(0xa89984), c(0x928374), c(0xfb4934), c(0xb8bb26), c(0xfabd2f), c(0x83a598), c(0xd3869b), c(0x8ec07c), c(0xebdbb2)],
    },
    Scheme { name: "Solarized Light", light: true, fg: c(0x657b83), bg: c(0xfdf6e3), cursor: c(0x586e75), sel: c(0xd9d2b6), ansi: SOLARIZED },
    // Terminal.app "Basic"
    Scheme {
        name: "Basic Light",
        light: true,
        fg: c(0x262626),
        bg: c(0xffffff),
        cursor: c(0x404040),
        sel: c(0xb3d7ff),
        ansi: [c(0x000000), c(0xc91b00), c(0x00a600), c(0x999900), c(0x0225c7), c(0xc930c7), c(0x00a5b2), c(0xbfbfbf), c(0x666666), c(0xe50000), c(0x00d900), c(0xe5e500), c(0x0000ff), c(0xe500e5), c(0x00e5e5), c(0xe5e5e5)],
    },
];

static CURRENT: AtomicUsize = AtomicUsize::new(0);
/// The terminal text size in logical px, as f32 bits.
static FONT: AtomicU32 = AtomicU32::new(0x4150_0000); // 13.0

/// The scheme that follows the desktop: its background and text are the style's tones, its cursor the accent.
pub const FOLLOW: &str = "Follow style";

static FOLLOWED: Mutex<Option<([f32; 3], bool, &'static Scheme)>> = Mutex::new(None);
/// Counts the followed scheme's changes, so the window knows to paint itself anew.
static CHANGES: AtomicUsize = AtomicUsize::new(0);

/// Tell the followed scheme the desktop's accent and whether it is dark.
pub fn follow(accent: [f32; 3], dark: bool) {
    let Ok(mut last) = FOLLOWED.lock() else { return };
    if last.is_some_and(|(a, d, _)| a == accent && d == dark) {
        return;
    }
    let t = chebrium::design::Tonal::new(accent, dark);
    let rgb = |v: [f32; 3]| v.map(|x| (x * 255.0).round().clamp(0.0, 255.0) as u8);
    let base = &SCHEMES[if dark { 0 } else { SCHEMES.len() - 1 }];
    // (kept for as long as the program runs; the desktop's colours change rarely)
    let made = Box::leak(Box::new(Scheme { name: FOLLOW, light: !dark, fg: rgb(t.on_surface), bg: rgb(t.surface), cursor: rgb(accent), sel: rgb(t.primary_container), ansi: base.ansi }));
    *last = Some((accent, dark, made));
    CHANGES.fetch_add(1, Ordering::Relaxed);
}

pub fn changes() -> usize {
    CHANGES.load(Ordering::Relaxed)
}

/// The names to choose from.
pub fn names() -> impl Iterator<Item = &'static str> {
    SCHEMES.iter().map(|s| s.name).chain([FOLLOW])
}

pub fn set_scheme(name: &str) {
    if let Some(i) = names().position(|n| n == name) {
        CURRENT.store(i, Ordering::Relaxed);
    }
}

pub fn scheme() -> &'static Scheme {
    let at = CURRENT.load(Ordering::Relaxed);
    if at >= SCHEMES.len() {
        if let Some((_, _, made)) = FOLLOWED.lock().ok().and_then(|f| *f) {
            return made;
        }
    }
    &SCHEMES[at.min(SCHEMES.len() - 1)]
}

pub fn fg() -> Rgb {
    scheme().fg
}

pub fn bg() -> Rgb {
    scheme().bg
}

pub fn cursor() -> Rgb {
    scheme().cursor
}

pub fn sel() -> Rgb {
    scheme().sel
}

pub const FONT_MIN: f32 = 8.0;
pub const FONT_MAX: f32 = 28.0;
pub const FONT_DEFAULT: f32 = 13.0;

pub fn set_font_px(px: f32) {
    FONT.store(px.clamp(FONT_MIN, FONT_MAX).to_bits(), Ordering::Relaxed);
}

pub fn font_px() -> f32 {
    f32::from_bits(FONT.load(Ordering::Relaxed))
}

fn indexed(i: usize) -> Rgb {
    match i {
        0..=15 => scheme().ansi[i],
        16..=231 => {
            let n = i - 16;
            let lvl = |v: usize| if v == 0 { 0 } else { (55 + 40 * v) as u8 };
            [lvl(n / 36), lvl((n / 6) % 6), lvl(n % 6)]
        }
        232..=255 => {
            let v = (8 + 10 * (i - 232)) as u8;
            [v, v, v]
        }
        _ => fg(),
    }
}

fn dim(c: Rgb) -> Rgb {
    [(c[0] as f32 * 0.66) as u8, (c[1] as f32 * 0.66) as u8, (c[2] as f32 * 0.66) as u8]
}

/// Resolve a terminal colour to RGB, honouring palette overrides set by the program (OSC 4/10/11).
pub fn resolve(color: Color, colors: &Colors) -> Rgb {
    match color {
        Color::Spec(rgb) => [rgb.r, rgb.g, rgb.b],
        Color::Indexed(i) => colors[i as usize].map(|c| [c.r, c.g, c.b]).unwrap_or_else(|| indexed(i as usize)),
        Color::Named(n) => {
            if let Some(c) = colors[n] {
                return [c.r, c.g, c.b];
            }
            match n {
                NamedColor::Foreground | NamedColor::BrightForeground => fg(),
                NamedColor::DimForeground => dim(fg()),
                NamedColor::Background => bg(),
                NamedColor::Cursor => cursor(),
                NamedColor::DimBlack => dim(scheme().ansi[0]),
                NamedColor::DimRed => dim(scheme().ansi[1]),
                NamedColor::DimGreen => dim(scheme().ansi[2]),
                NamedColor::DimYellow => dim(scheme().ansi[3]),
                NamedColor::DimBlue => dim(scheme().ansi[4]),
                NamedColor::DimMagenta => dim(scheme().ansi[5]),
                NamedColor::DimCyan => dim(scheme().ansi[6]),
                NamedColor::DimWhite => dim(scheme().ansi[7]),
                other => scheme().ansi[(other as usize).min(15)],
            }
        }
    }
}

pub fn dimmed(c: Rgb) -> Rgb {
    dim(c)
}

/// Foreground colour; bold text uses the bright variant of the 8 base colours (as Terminal.app does).
pub fn resolve_fg(color: Color, colors: &Colors, bold: bool) -> Rgb {
    let color = match color {
        Color::Named(n) if bold && (n as usize) < 8 => Color::Indexed(n as u8 + 8),
        Color::Indexed(i) if bold && i < 8 => Color::Indexed(i + 8),
        c => c,
    };
    resolve(color, colors)
}
