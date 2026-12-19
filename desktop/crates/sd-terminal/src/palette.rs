use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::vte::ansi::{Color, NamedColor, Rgb};
use gpui_kit::{Hsla, Rgba};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TerminalScheme {
    Campbell,
    OneHalfDark,
    Deck,
    DeckLight,
}

impl TerminalScheme {
    pub const ALL: [TerminalScheme; 4] = [
        TerminalScheme::Campbell,
        TerminalScheme::OneHalfDark,
        TerminalScheme::Deck,
        TerminalScheme::DeckLight,
    ];

    /// Unknown names fall back to the app theme's own scheme, as `baseOf()` in deck.html does.
    pub fn from_name(name: &str, dark: bool) -> Self {
        match name {
            "Campbell" => TerminalScheme::Campbell,
            "One Half Dark" => TerminalScheme::OneHalfDark,
            "Deck" => TerminalScheme::Deck,
            "Deck Light" => TerminalScheme::DeckLight,
            _ if dark => TerminalScheme::Deck,
            _ => TerminalScheme::DeckLight,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            TerminalScheme::Campbell => "Campbell",
            TerminalScheme::OneHalfDark => "One Half Dark",
            TerminalScheme::Deck => "Deck",
            TerminalScheme::DeckLight => "Deck Light",
        }
    }

    pub fn palette(self) -> TerminalPalette {
        let spec = match self {
            TerminalScheme::Campbell => &CAMPBELL,
            TerminalScheme::OneHalfDark => &ONE_HALF_DARK,
            TerminalScheme::Deck => &DECK_DARK,
            TerminalScheme::DeckLight => &DECK_LIGHT,
        };
        TerminalPalette::from_spec(spec)
    }
}

struct SchemeSpec {
    background: u32,
    foreground: u32,
    cursor: u32,
    selection_rgba: u32,
    ansi: [u32; 16],
}

const CAMPBELL: SchemeSpec = SchemeSpec {
    background: 0x0c0c0c,
    foreground: 0xcccccc,
    cursor: 0xffffff,
    selection_rgba: 0xffffff40,
    ansi: [
        0x0c0c0c, 0xc50f1f, 0x13a10e, 0xc19c00, 0x0037da, 0x881798, 0x3a96dd, 0xcccccc, 0x767676,
        0xe74856, 0x16c60c, 0xf9f1a5, 0x3b78ff, 0xb4009e, 0x61d6d6, 0xf2f2f2,
    ],
};

const ONE_HALF_DARK: SchemeSpec = SchemeSpec {
    background: 0x282c34,
    foreground: 0xdcdfe4,
    cursor: 0xdcdfe4,
    selection_rgba: 0xffffff40,
    ansi: [
        0x282c34, 0xe06c75, 0x98c379, 0xe5c07b, 0x61afef, 0xc678dd, 0x56b6c2, 0xdcdfe4, 0x5a6374,
        0xe06c75, 0x98c379, 0xe5c07b, 0x61afef, 0xc678dd, 0x56b6c2, 0xdcdfe4,
    ],
};

const DECK_DARK: SchemeSpec = SchemeSpec {
    background: 0x1d1e21,
    foreground: 0xe8e9eb,
    cursor: 0xe8e9eb,
    selection_rgba: 0x3a3d45ff,
    ansi: [
        0x1d1e21, 0xf2555a, 0x5bc46b, 0xe5b84f, 0x5c9cf5, 0xc678dd, 0x56b6c2, 0xd0d2d6, 0x6b6f78,
        0xff7b80, 0x7ed88b, 0xf0cd6f, 0x7fb3ff, 0xd89bf0, 0x79d0db, 0xffffff,
    ],
};

const DECK_LIGHT: SchemeSpec = SchemeSpec {
    background: 0xffffff,
    foreground: 0x1a1c1f,
    cursor: 0x1a1c1f,
    selection_rgba: 0xcfd6e2ff,
    ansi: [
        0x1a1c1f, 0xc62828, 0x2e7d32, 0x9a6b00, 0x1e5bc6, 0x8e24aa, 0x00838f, 0x5f6368, 0x80868b,
        0xe53935, 0x43a047, 0xc28a00, 0x3b7be0, 0xab47bc, 0x00acc1, 0x1a1c1f,
    ],
};

/// xterm.js draws SGR 2 (faint) at half opacity.
pub const DIM_ALPHA: f32 = 0.5;

/// Colours as 0xRRGGBB; the selection keeps its alpha as 0xRRGGBBAA.
#[derive(Clone, Debug, PartialEq)]
pub struct TerminalPalette {
    pub indexed: [u32; 256],
    pub foreground: u32,
    pub background: u32,
    pub cursor: u32,
    pub selection_rgba: u32,
}

impl TerminalPalette {
    fn from_spec(spec: &SchemeSpec) -> Self {
        let mut indexed = [0u32; 256];
        indexed[..16].copy_from_slice(&spec.ansi);
        for (i, slot) in indexed.iter_mut().enumerate().skip(16) {
            *slot = xterm_256(i as u8);
        }
        Self {
            indexed,
            foreground: spec.foreground,
            background: spec.background,
            cursor: spec.cursor,
            selection_rgba: spec.selection_rgba,
        }
    }

    /// Applies OSC 4 / 10 / 11 / 12 overrides the running program has set.
    pub fn with_overrides(&self, colors: &Colors) -> Self {
        let mut out = self.clone();
        for i in 0..256 {
            if let Some(rgb) = colors[i] {
                out.indexed[i] = rgb_u32(rgb);
            }
        }
        if let Some(rgb) = colors[NamedColor::Foreground] {
            out.foreground = rgb_u32(rgb);
        }
        if let Some(rgb) = colors[NamedColor::Background] {
            out.background = rgb_u32(rgb);
        }
        if let Some(rgb) = colors[NamedColor::Cursor] {
            out.cursor = rgb_u32(rgb);
        }
        out
    }

    pub fn foreground_hsla(&self) -> Hsla {
        hsla_rgb(self.foreground)
    }

    pub fn background_hsla(&self) -> Hsla {
        hsla_rgb(self.background)
    }

    pub fn cursor_hsla(&self) -> Hsla {
        hsla_rgb(self.cursor)
    }

    pub fn selection_hsla(&self) -> Hsla {
        hsla_rgba(self.selection_rgba)
    }

    pub fn is_dark(&self) -> bool {
        let (r, g, b) = split(self.background);
        0.2126 * f32::from(r) + 0.7152 * f32::from(g) + 0.0722 * f32::from(b) < 128.0
    }

    /// The colour a cell's foreground resolves to before any `Flags` are applied, as 0xRRGGBB.
    pub fn rgb_of(&self, color: Color) -> u32 {
        match color {
            Color::Spec(rgb) => rgb_u32(rgb),
            Color::Indexed(i) => self.indexed[i as usize],
            Color::Named(named) => self.named(named),
        }
    }

    fn named(&self, named: NamedColor) -> u32 {
        match named {
            NamedColor::Foreground | NamedColor::BrightForeground | NamedColor::DimForeground => {
                self.foreground
            }
            NamedColor::Background => self.background,
            NamedColor::Cursor => self.cursor,
            NamedColor::DimBlack => self.indexed[0],
            NamedColor::DimRed => self.indexed[1],
            NamedColor::DimGreen => self.indexed[2],
            NamedColor::DimYellow => self.indexed[3],
            NamedColor::DimBlue => self.indexed[4],
            NamedColor::DimMagenta => self.indexed[5],
            NamedColor::DimCyan => self.indexed[6],
            NamedColor::DimWhite => self.indexed[7],
            other => self.indexed[(other as usize) & 0xff],
        }
    }
}

/// The 6x6x6 cube (16..=231) and 24-step greyscale (232..=255) as xterm and xterm.js define them.
pub fn xterm_256(index: u8) -> u32 {
    const STEPS: [u32; 6] = [0x00, 0x5f, 0x87, 0xaf, 0xd7, 0xff];
    match index {
        0..=15 => CAMPBELL.ansi[index as usize],
        16..=231 => {
            let i = (index - 16) as usize;
            (STEPS[i / 36] << 16) | (STEPS[(i / 6) % 6] << 8) | STEPS[i % 6]
        }
        _ => {
            let v = 8 + 10 * (index as u32 - 232);
            (v << 16) | (v << 8) | v
        }
    }
}

/// Promotes a bold standard colour (0..=7, named or indexed) to its bright twin, as xterm.js does with
/// `drawBoldTextInBrightColors` (its default).
fn bold_bright(color: Color, flags: Flags) -> Color {
    if !flags.contains(Flags::BOLD) {
        return color;
    }
    match color {
        Color::Named(named) if (named as usize) < 8 => Color::Indexed(named as u8 + 8),
        Color::Indexed(i) if i < 8 => Color::Indexed(i + 8),
        other => other,
    }
}

/// Resolves a cell's foreground colour: bold promotion to bright, then half alpha for `DIM`.
/// `INVERSE` and `HIDDEN` need both colours; see [`resolve_cell`].
pub fn resolve_color(color: Color, flags: Flags, palette: &TerminalPalette) -> Hsla {
    let mut out = hsla_rgb(palette.rgb_of(bold_bright(color, flags)));
    if flags.contains(Flags::DIM) {
        out.a *= DIM_ALPHA;
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CellColors {
    pub fg: Hsla,
    /// `None` is the pane's own background: nothing is painted for the cell.
    pub bg: Option<Hsla>,
}

pub fn resolve_cell(fg: Color, bg: Color, flags: Flags, palette: &TerminalPalette) -> CellColors {
    let fg_rgb = palette.rgb_of(bold_bright(fg, flags));
    let bg_default = matches!(bg, Color::Named(NamedColor::Background));
    let bg_rgb = palette.rgb_of(bg);
    let (fg_rgb, bg) = if flags.contains(Flags::INVERSE) {
        (bg_rgb, Some(hsla_rgb(fg_rgb)))
    } else {
        (
            fg_rgb,
            if bg_default {
                None
            } else {
                Some(hsla_rgb(bg_rgb))
            },
        )
    };
    let mut fg = hsla_rgb(fg_rgb);
    if flags.contains(Flags::DIM) {
        fg.a *= DIM_ALPHA;
    }
    if flags.contains(Flags::HIDDEN) {
        fg.a = 0.0;
    }
    CellColors { fg, bg }
}

pub fn hsla_rgb(rgb: u32) -> Hsla {
    hsla_rgba((rgb << 8) | 0xff)
}

pub fn hsla_rgba(rgba: u32) -> Hsla {
    Hsla::from(Rgba {
        r: ((rgba >> 24) & 0xff) as f32 / 255.0,
        g: ((rgba >> 16) & 0xff) as f32 / 255.0,
        b: ((rgba >> 8) & 0xff) as f32 / 255.0,
        a: (rgba & 0xff) as f32 / 255.0,
    })
}

pub fn rgb_u32(rgb: Rgb) -> u32 {
    ((rgb.r as u32) << 16) | ((rgb.g as u32) << 8) | rgb.b as u32
}

pub fn split(rgb: u32) -> (u8, u8, u8) {
    ((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgb_back(h: Hsla) -> u32 {
        let c = Rgba::from(h);
        let to = |v: f32| (v * 255.0).round() as u32;
        (to(c.r) << 16) | (to(c.g) << 8) | to(c.b)
    }

    #[test]
    fn scheme_names_round_trip_and_fall_back_to_theme() {
        for s in TerminalScheme::ALL {
            assert_eq!(TerminalScheme::from_name(s.name(), true), s);
            assert_eq!(TerminalScheme::from_name(s.name(), false), s);
        }
        assert_eq!(
            TerminalScheme::from_name("Solarized", true),
            TerminalScheme::Deck
        );
        assert_eq!(
            TerminalScheme::from_name("", false),
            TerminalScheme::DeckLight
        );
    }

    #[test]
    fn campbell_matches_deck_html() {
        let p = TerminalScheme::Campbell.palette();
        assert_eq!(p.background, 0x0c0c0c);
        assert_eq!(p.foreground, 0xcccccc);
        assert_eq!(p.cursor, 0xffffff);
        assert_eq!(p.selection_rgba, 0xffffff40);
        assert_eq!(p.indexed[1], 0xc50f1f);
        assert_eq!(p.indexed[4], 0x0037da);
        assert_eq!(p.indexed[11], 0xf9f1a5);
        assert_eq!(p.indexed[15], 0xf2f2f2);
        assert!(p.is_dark());
    }

    #[test]
    fn one_half_dark_matches_deck_html() {
        let p = TerminalScheme::OneHalfDark.palette();
        assert_eq!(p.background, 0x282c34);
        assert_eq!(p.foreground, 0xdcdfe4);
        assert_eq!(p.indexed[8], 0x5a6374);
        assert_eq!(p.indexed[9], 0xe06c75);
        assert!(p.is_dark());
    }

    #[test]
    fn deck_schemes_match_deck_html_themes() {
        let d = TerminalScheme::Deck.palette();
        assert_eq!(d.background, 0x1d1e21);
        assert_eq!(d.foreground, 0xe8e9eb);
        assert_eq!(d.selection_rgba, 0x3a3d45ff);
        assert_eq!(d.indexed[9], 0xff7b80);
        assert_eq!(d.indexed[15], 0xffffff);
        assert!(d.is_dark());

        let l = TerminalScheme::DeckLight.palette();
        assert_eq!(l.background, 0xffffff);
        assert_eq!(l.foreground, 0x1a1c1f);
        assert_eq!(l.selection_rgba, 0xcfd6e2ff);
        assert_eq!(l.indexed[7], 0x5f6368);
        assert_eq!(l.indexed[15], 0x1a1c1f);
        assert!(!l.is_dark());
    }

    #[test]
    fn xterm_cube_and_greyscale() {
        assert_eq!(xterm_256(16), 0x000000);
        assert_eq!(xterm_256(21), 0x0000ff);
        assert_eq!(xterm_256(196), 0xff0000);
        assert_eq!(xterm_256(208), 0xff8700);
        assert_eq!(xterm_256(231), 0xffffff);
        assert_eq!(xterm_256(232), 0x080808);
        assert_eq!(xterm_256(244), 0x808080);
        assert_eq!(xterm_256(255), 0xeeeeee);
        let p = TerminalScheme::Deck.palette();
        assert_eq!(p.indexed[196], 0xff0000);
        assert_eq!(p.indexed[255], 0xeeeeee);
    }

    #[test]
    fn resolves_ansi_16_256_and_truecolor() {
        let p = TerminalScheme::Campbell.palette();
        let none = Flags::empty();
        assert_eq!(
            rgb_back(resolve_color(Color::Named(NamedColor::Red), none, &p)),
            0xc50f1f
        );
        assert_eq!(
            rgb_back(resolve_color(
                Color::Named(NamedColor::BrightBlue),
                none,
                &p
            )),
            0x3b78ff
        );
        assert_eq!(
            rgb_back(resolve_color(Color::Indexed(208), none, &p)),
            0xff8700
        );
        let spec = Color::Spec(Rgb {
            r: 0x12,
            g: 0x34,
            b: 0x56,
        });
        assert_eq!(rgb_back(resolve_color(spec, none, &p)), 0x123456);
        assert_eq!(
            rgb_back(resolve_color(
                Color::Named(NamedColor::Foreground),
                none,
                &p
            )),
            0xcccccc
        );
    }

    #[test]
    fn bold_promotes_standard_colours_only() {
        let p = TerminalScheme::Campbell.palette();
        let bold = Flags::BOLD;
        assert_eq!(
            rgb_back(resolve_color(Color::Named(NamedColor::Red), bold, &p)),
            0xe74856
        );
        assert_eq!(
            rgb_back(resolve_color(Color::Indexed(2), bold, &p)),
            0x16c60c
        );
        assert_eq!(
            rgb_back(resolve_color(Color::Indexed(9), bold, &p)),
            0xe74856
        );
        assert_eq!(
            rgb_back(resolve_color(Color::Indexed(196), bold, &p)),
            0xff0000
        );
        assert_eq!(
            rgb_back(resolve_color(
                Color::Named(NamedColor::Foreground),
                bold,
                &p
            )),
            0xcccccc
        );
    }

    #[test]
    fn dim_halves_alpha() {
        let p = TerminalScheme::Campbell.palette();
        let c = resolve_color(Color::Named(NamedColor::Green), Flags::DIM, &p);
        assert!((c.a - 0.5).abs() < 1e-6);
        assert_eq!(rgb_back(c), 0x13a10e);
    }

    #[test]
    fn inverse_swaps_and_paints_default_background() {
        let p = TerminalScheme::Campbell.palette();
        let plain = resolve_cell(
            Color::Named(NamedColor::Foreground),
            Color::Named(NamedColor::Background),
            Flags::empty(),
            &p,
        );
        assert_eq!(plain.bg, None);
        assert_eq!(rgb_back(plain.fg), 0xcccccc);

        let inv = resolve_cell(
            Color::Named(NamedColor::Foreground),
            Color::Named(NamedColor::Background),
            Flags::INVERSE,
            &p,
        );
        assert_eq!(rgb_back(inv.fg), 0x0c0c0c);
        assert_eq!(rgb_back(inv.bg.unwrap()), 0xcccccc);

        let inv_bold = resolve_cell(
            Color::Named(NamedColor::Red),
            Color::Indexed(4),
            Flags::INVERSE | Flags::BOLD,
            &p,
        );
        assert_eq!(rgb_back(inv_bold.fg), 0x0037da);
        assert_eq!(rgb_back(inv_bold.bg.unwrap()), 0xe74856);
    }

    #[test]
    fn hidden_is_transparent() {
        let p = TerminalScheme::Deck.palette();
        let c = resolve_cell(Color::Indexed(1), Color::Indexed(0), Flags::HIDDEN, &p);
        assert_eq!(c.fg.a, 0.0);
        assert_eq!(rgb_back(c.bg.unwrap()), 0x1d1e21);
    }

    #[test]
    fn overrides_replace_palette_entries() {
        let mut colors = Colors::default();
        colors[1] = Some(Rgb { r: 1, g: 2, b: 3 });
        colors[NamedColor::Background] = Some(Rgb {
            r: 0x10,
            g: 0x20,
            b: 0x30,
        });
        let p = TerminalScheme::Campbell.palette().with_overrides(&colors);
        assert_eq!(p.indexed[1], 0x010203);
        assert_eq!(p.background, 0x102030);
        assert_eq!(p.indexed[2], 0x13a10e);
    }

    #[test]
    fn selection_keeps_alpha() {
        let s = TerminalScheme::Campbell.palette().selection_hsla();
        assert!((s.a - 0x40 as f32 / 255.0).abs() < 1e-3);
    }
}
