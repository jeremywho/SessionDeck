
use std::sync::{OnceLock, RwLock};

use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::{App, Global, Hsla, SharedString, Window, rgb};

/// The WPF deck's and the WebView chat's families, best first; the last of each is bundled and always loaded.
pub const UI_FONT_CHAIN: [&str; 3] = ["Segoe UI Variable Text", "Segoe UI", BUNDLED_UI_FONT];
pub const MONO_FONT_CHAIN: [&str; 4] = ["Cascadia Code", "Cascadia Mono", "Consolas", BUNDLED_MONO_FONT];
pub const BUNDLED_UI_FONT: &str = "Inter";
pub const BUNDLED_MONO_FONT: &str = "JetBrains Mono";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeckFonts {
    pub ui: &'static str,
    pub mono: &'static str,
}

static FONTS: OnceLock<DeckFonts> = OnceLock::new();

/// GPUI panics laying out a family it cannot find, so a family is taken only when the text system lists it.
pub fn pick_font(chain: &[&'static str], installed: &[String]) -> &'static str {
    chain
        .iter()
        .copied()
        .find(|family| installed.iter().any(|name| name == family))
        .or_else(|| chain.last().copied())
        .unwrap_or(BUNDLED_UI_FONT)
}

pub fn pick_fonts(installed: &[String]) -> DeckFonts {
    DeckFonts { ui: pick_font(&UI_FONT_CHAIN, installed), mono: pick_font(&MONO_FONT_CHAIN, installed) }
}

/// Settles the families once per process, after the bundled fonts are added; the system's fonts do not change
/// while it runs.
pub fn resolve_fonts(cx: &App) -> DeckFonts {
    *FONTS.get_or_init(|| pick_fonts(&cx.text_system().all_font_names()))
}

pub fn ui_font() -> &'static str {
    FONTS.get().map_or(BUNDLED_UI_FONT, |f| f.ui)
}

pub fn mono_font() -> &'static str {
    FONTS.get().map_or(BUNDLED_MONO_FONT, |f| f.mono)
}

static CHAT_MONO: RwLock<Option<SharedString>> = RwLock::new(None);

/// The settings' terminal font when the text system has it, as the WebView chat drew code in the terminal's font;
/// `None` (the deck's own mono family) for a blank or missing one, since GPUI panics on a family it cannot find.
pub fn pick_chat_mono(preferred: &str, installed: &[String]) -> Option<String> {
    let preferred = preferred.trim();
    (!preferred.is_empty() && installed.iter().any(|name| name == preferred)).then(|| preferred.to_string())
}

/// Takes the settings' terminal font for code in chats, checked against the installed families.
pub fn set_chat_mono(preferred: &str, cx: &App) {
    let picked = pick_chat_mono(preferred, &cx.text_system().all_font_names()).map(SharedString::from);
    if let Ok(mut font) = CHAT_MONO.write() {
        *font = picked;
    }
}

/// The family code is drawn in inside a chat.
pub fn chat_mono_font() -> SharedString {
    CHAT_MONO.read().ok().and_then(|font| font.clone()).unwrap_or_else(|| mono_font().into())
}

fn hex(v: u32) -> Hsla {
    rgb(v).into()
}

pub(crate) fn with_alpha(c: Hsla, a: f32) -> Hsla {
    Hsla { a, ..c }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DeckPalette {
    pub is_dark: bool,

    pub window_bg: Hsla,
    pub sidebar_bg: Hsla,
    pub surface2: Hsla,
    pub titlebar_bg: Hsla,
    pub chat_bg: Hsla,
    pub chat_raised: Hsla,
    pub chat_over: Hsla,
    pub terminal_bg: Hsla,
    pub input_bg: Hsla,
    pub track_bg: Hsla,

    pub border: Hsla,
    pub border2: Hsla,
    pub focus_ring: Hsla,

    pub fg: Hsla,
    pub fg2: Hsla,
    pub fg3: Hsla,

    pub accent: Hsla,
    pub unread: Hsla,
    pub unread_tint: Hsla,
    pub row_front: Hsla,
    pub row_hover: Hsla,
    pub blue: Hsla,
    pub green: Hsla,
    pub amber: Hsla,
    pub red: Hsla,
    pub slate: Hsla,
    pub claude_mark: Hsla,
    pub codex_mark: Hsla,
    pub diff_add_bg: Hsla,
    pub diff_del_bg: Hsla,
    pub badge_bg: Hsla,

    pub chat_fg: Hsla,
    pub chat_fg2: Hsla,
    pub chat_fg3: Hsla,
    pub chat_line: Hsla,
    pub chat_edge: Hsla,
    pub chat_accent: Hsla,
    pub chat_onaccent: Hsla,
    pub chat_red: Hsla,
    pub chat_amber: Hsla,
    pub chat_green: Hsla,
    pub chat_tint: Hsla,
    pub chat_tint_strong: Hsla,

    pub pr_red: Hsla,
    pub pr_amber: Hsla,
    pub pr_green: Hsla,
    pub pr_blue: Hsla,
    pub pr_line: Hsla,
}

impl Global for DeckPalette {}

impl DeckPalette {
    pub fn dark() -> Self {
        let chat_fg = hex(0xdcdfe4);
        let chat_red = hex(0xf08a8c);
        let chat_green = hex(0x72c784);
        let chat_raised = hex(0x272a30);
        let chat_accent = hex(0x7fadf8);
        let track = hex(0x26282D);
        Self {
            is_dark: true,
            window_bg: hex(0x101113),
            sidebar_bg: hex(0x1D1E21),
            surface2: hex(0x23252A),
            titlebar_bg: hex(0x1A1B1E),
            chat_bg: hex(0x1c1e22),
            chat_raised,
            chat_over: hex(0x33373e),
            terminal_bg: hex(0x1d1e21),
            input_bg: chat_raised,
            track_bg: track,
            border: hex(0x2A2C31),
            border2: hex(0x3A3D44),
            focus_ring: chat_accent,
            fg: hex(0xE8E9EB),
            fg2: hex(0xA4A8AF),
            fg3: hex(0x6E7178),
            accent: hex(0x4F9BF0),
            unread: hex(0xB388FF),
            unread_tint: hex(0x2A2440),
            row_front: hex(0x1E2A3C),
            row_hover: hex(0x26303F),
            blue: hex(0x4F9BF0),
            green: hex(0x47B56E),
            amber: hex(0xD6A23C),
            red: hex(0xE2664E),
            slate: hex(0x828892),
            claude_mark: hex(0xE08463),
            codex_mark: hex(0x2AC79E),
            diff_add_bg: with_alpha(chat_green, 0.12),
            diff_del_bg: with_alpha(chat_red, 0.12),
            badge_bg: track,
            chat_fg,
            chat_fg2: hex(0xadb2bb),
            chat_fg3: hex(0x969ca6),
            chat_line: hex(0x353941),
            chat_edge: hex(0x7a808a),
            chat_accent,
            chat_onaccent: hex(0x10141b),
            chat_red,
            chat_amber: hex(0xe2b55a),
            chat_green,
            chat_tint: with_alpha(chat_fg, 0.09),
            chat_tint_strong: with_alpha(chat_fg, 0.16),
            pr_red: hex(0xf2555a),
            pr_amber: hex(0xe5b84f),
            pr_green: hex(0x5bc46b),
            pr_blue: hex(0x7fb3ff),
            pr_line: with_alpha(hex(0x8a8d93), 0.22),
        }
    }

    pub fn light() -> Self {
        let chat_fg = hex(0x1f2328);
        let chat_red = hex(0xb3261e);
        let chat_green = hex(0x1f7a35);
        let chat_raised = hex(0xf0f1f4);
        let chat_accent = hex(0x1f5fd1);
        let track = hex(0xE9EBEE);
        Self {
            is_dark: false,
            window_bg: hex(0xE7E8EC),
            sidebar_bg: hex(0xFFFFFF),
            surface2: hex(0xF2F3F5),
            titlebar_bg: hex(0xECEEF0),
            chat_bg: hex(0xfbfbfc),
            chat_raised,
            chat_over: hex(0xffffff),
            terminal_bg: hex(0xffffff),
            input_bg: chat_raised,
            track_bg: track,
            border: hex(0xE3E5E9),
            border2: hex(0xD2D5DB),
            focus_ring: chat_accent,
            fg: hex(0x1A1C1F),
            fg2: hex(0x585C64),
            fg3: hex(0x888D96),
            accent: hex(0x2F7FE0),
            unread: hex(0x6E3BD6),
            unread_tint: hex(0xEFE8FC),
            row_front: hex(0xE2ECFA),
            row_hover: hex(0xE8F0FC),
            blue: hex(0x2F7FE0),
            green: hex(0x1F9D57),
            amber: hex(0xB9811A),
            red: hex(0xCF4B32),
            slate: hex(0x6C727C),
            claude_mark: hex(0xB45430),
            codex_mark: hex(0x0B7D60),
            diff_add_bg: with_alpha(chat_green, 0.12),
            diff_del_bg: with_alpha(chat_red, 0.12),
            badge_bg: track,
            chat_fg,
            chat_fg2: hex(0x4a505a),
            chat_fg3: hex(0x666c77),
            chat_line: hex(0xdcdfe4),
            chat_edge: hex(0x7f8590),
            chat_accent,
            chat_onaccent: hex(0xffffff),
            chat_red,
            chat_amber: hex(0x8a5a00),
            chat_green,
            chat_tint: with_alpha(chat_fg, 0.09),
            chat_tint_strong: with_alpha(chat_fg, 0.16),
            pr_red: hex(0xc62828),
            pr_amber: hex(0x9a6b00),
            pr_green: hex(0x2e7d32),
            pr_blue: hex(0x1e5bc6),
            pr_line: with_alpha(hex(0x000000), 0.12),
        }
    }

    pub fn for_mode(dark: bool) -> Self {
        if dark { Self::dark() } else { Self::light() }
    }

    pub fn get(cx: &App) -> Self {
        cx.try_global::<DeckPalette>().copied().unwrap_or_else(Self::dark)
    }
}

pub fn is_dark_theme(name: &str) -> bool {
    !name.eq_ignore_ascii_case("light")
}

pub fn terminal_scheme_background(scheme: &str) -> Hsla {
    match scheme {
        "One Half Dark" => hex(0x282c34),
        "Deck" => hex(0x1d1e21),
        "Deck Light" => hex(0xffffff),
        _ => hex(0x0c0c0c),
    }
}

pub fn apply_theme(dark: bool, window: Option<&mut Window>, cx: &mut App) -> DeckPalette {
    let p = DeckPalette::for_mode(dark);
    Theme::change(if dark { ThemeMode::Dark } else { ThemeMode::Light }, window, cx);
    Theme::update(cx, |theme| {
        theme.font_family = ui_font().into();
        theme.mono_font_family = mono_font().into();
        let c = &mut theme.colors;
        c.background = p.window_bg;
        c.foreground = p.fg;
        c.muted = p.surface2;
        c.muted_foreground = p.fg2;
        c.border = p.border;
        c.input = p.border2;
        c.ring = p.focus_ring;
        c.primary = p.accent;
        c.primary_foreground = if dark { p.window_bg } else { hex(0xFFFFFF) };
        c.accent = p.row_hover;
        c.accent_foreground = p.fg;
        c.popover = p.chat_over;
        c.popover_foreground = p.fg;
        c.sidebar = p.sidebar_bg;
        c.sidebar_foreground = p.fg;
        c.title_bar = p.titlebar_bg;
        c.title_bar_border = p.border;
        c.list_hover = p.row_hover;
        c.list_active = p.row_front;
        c.selection = with_alpha(p.chat_accent, 0.38);
        c.link = p.chat_accent;
        c.table_head = gpui_kit::transparent_black();
        c.table_head_foreground = p.chat_fg2;
        c.table_hover = p.chat_tint;
        c.scrollbar_thumb = with_alpha(p.fg, 0.22);
    });
    cx.set_global(p);
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channel(c: f32) -> f64 {
        let c = f64::from(c);
        if c <= 0.03928 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
    }

    fn luminance(c: Hsla) -> f64 {
        let rgba = c.to_rgb();
        0.2126 * channel(rgba.r) + 0.7152 * channel(rgba.g) + 0.0722 * channel(rgba.b)
    }

    fn ratio(a: Hsla, b: Hsla) -> f64 {
        let (la, lb) = (luminance(a), luminance(b));
        let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
        (hi + 0.05) / (lo + 0.05)
    }

    fn assert_pairs(name: &str, pairs: &[(&str, Hsla, &str, Hsla, f64)]) {
        let failures: Vec<String> = pairs
            .iter()
            .filter_map(|&(f, fg, b, bg, least)| {
                let r = ratio(fg, bg);
                (r < least).then(|| format!("{name}: {f} on {b} is {r:.2}, needs {least}"))
            })
            .collect();
        assert!(failures.is_empty(), "{failures:#?}");
    }

    fn chat_pairs(p: &DeckPalette) -> Vec<(&'static str, Hsla, &'static str, Hsla, f64)> {
        vec![
            ("fg", p.chat_fg, "bg", p.chat_bg, 4.5),
            ("fg", p.chat_fg, "raised", p.chat_raised, 4.5),
            ("fg", p.chat_fg, "over", p.chat_over, 4.5),
            ("fg2", p.chat_fg2, "bg", p.chat_bg, 4.5),
            ("fg2", p.chat_fg2, "raised", p.chat_raised, 4.5),
            ("fg2", p.chat_fg2, "over", p.chat_over, 4.5),
            ("fg3", p.chat_fg3, "bg", p.chat_bg, 4.5),
            ("fg3", p.chat_fg3, "raised", p.chat_raised, 4.5),
            ("amber", p.chat_amber, "over", p.chat_over, 4.5),
            ("edge", p.chat_edge, "bg", p.chat_bg, 3.0),
            ("edge", p.chat_edge, "raised", p.chat_raised, 3.0),
            ("accent", p.chat_accent, "bg", p.chat_bg, 4.5),
            ("accent", p.chat_accent, "raised", p.chat_raised, 4.5),
            ("onaccent", p.chat_onaccent, "accent", p.chat_accent, 4.5),
            ("red", p.chat_red, "bg", p.chat_bg, 4.5),
            ("red", p.chat_red, "raised", p.chat_raised, 4.5),
            ("amber", p.chat_amber, "bg", p.chat_bg, 4.5),
            ("amber", p.chat_amber, "raised", p.chat_raised, 4.5),
            ("green", p.chat_green, "bg", p.chat_bg, 4.5),
        ]
    }

    /// `fg3` is decorative (about 3.4:1 on the list in both themes), so it is not held to 4.5.
    fn shell_pairs(p: &DeckPalette) -> Vec<(&'static str, Hsla, &'static str, Hsla, f64)> {
        let surfaces = [
            ("window_bg", p.window_bg),
            ("sidebar_bg", p.sidebar_bg),
            ("surface2", p.surface2),
            ("titlebar_bg", p.titlebar_bg),
            ("row_hover", p.row_hover),
            ("row_front", p.row_front),
            ("unread_tint", p.unread_tint),
        ];
        let mut pairs = Vec::new();
        for (b, bg) in surfaces {
            pairs.push(("fg", p.fg, b, bg, 4.5));
            pairs.push(("fg2", p.fg2, b, bg, 4.5));
            pairs.push(("unread", p.unread, b, bg, 4.5));
        }
        pairs
    }

    #[test]
    fn dark_text_meets_wcag_aa_on_every_surface_it_sits_on() {
        let p = DeckPalette::dark();
        assert_pairs("dark chat", &chat_pairs(&p));
        assert_pairs("dark shell", &shell_pairs(&p));
    }

    #[test]
    fn light_text_meets_wcag_aa_on_every_surface_it_sits_on() {
        let p = DeckPalette::light();
        assert_pairs("light chat", &chat_pairs(&p));
        assert_pairs("light shell", &shell_pairs(&p));
    }

    #[test]
    fn the_contrast_check_can_fail() {
        let p = DeckPalette::dark();
        assert!(ratio(p.fg3, p.sidebar_bg) < 4.5);
        assert!((ratio(hex(0x000000), hex(0xFFFFFF)) - 21.0).abs() < 0.01);
    }

    #[test]
    fn tokens_are_the_source_hex_values() {
        let to_hex = |c: Hsla| {
            let r = c.to_rgb();
            let b = |v: f32| (v * 255.0).round() as u32;
            (b(r.r) << 16) | (b(r.g) << 8) | b(r.b)
        };
        let d = DeckPalette::dark();
        assert_eq!(to_hex(d.chat_bg), 0x1c1e22);
        assert_eq!(to_hex(d.window_bg), 0x101113);
        assert_eq!(to_hex(d.unread), 0xB388FF);
        let l = DeckPalette::light();
        assert_eq!(to_hex(l.chat_accent), 0x1f5fd1);
        assert_eq!(to_hex(l.row_hover), 0xE8F0FC);
        assert!((d.chat_tint.a - 0.09).abs() < f32::EPSILON);
        assert!((l.diff_add_bg.a - 0.12).abs() < f32::EPSILON);
    }

    #[test]
    fn rich_text_takes_the_chat_link_and_a_header_row_with_no_fill() {
        let app = gpui_test::TestAppContext::single();
        app.update(gpui_kit::init);
        for dark in [true, false] {
            let (p, colors) = app.update(|cx| {
                let p = apply_theme(dark, None, cx);
                (p, Theme::global(cx).colors)
            });
            assert_eq!(colors.link, p.chat_accent);
            assert_eq!(colors.table_head, gpui_kit::transparent_black());
            assert_eq!(colors.table_head_foreground, p.chat_fg2);
            assert_eq!(colors.table_hover, p.chat_tint);
        }
    }

    #[test]
    fn theme_names_follow_the_wpf_app() {
        assert!(is_dark_theme("Dark"));
        assert!(!is_dark_theme("Light"));
        assert!(is_dark_theme(""));
        assert_eq!(terminal_scheme_background("Campbell"), hex(0x0c0c0c));
        assert_eq!(terminal_scheme_background("Deck Light"), hex(0xffffff));
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn windows_11_gets_the_wpf_and_webview_families() {
        let installed = names(&["Cascadia Code", "Cascadia Mono", "Consolas", "Inter", "JetBrains Mono", "Segoe UI", "Segoe UI Variable Text"]);
        assert_eq!(pick_fonts(&installed), DeckFonts { ui: "Segoe UI Variable Text", mono: "Cascadia Code" });
    }

    #[test]
    fn each_family_falls_back_in_chain_order() {
        let older = names(&["Consolas", "Inter", "JetBrains Mono", "Segoe UI"]);
        assert_eq!(pick_fonts(&older), DeckFonts { ui: "Segoe UI", mono: "Consolas" });
        let mono_only = names(&["Cascadia Mono", "Segoe UI Variable Display"]);
        assert_eq!(pick_fonts(&mono_only), DeckFonts { ui: BUNDLED_UI_FONT, mono: "Cascadia Mono" });
    }

    #[test]
    fn nothing_listed_is_the_bundled_pair_never_a_missing_family() {
        assert_eq!(pick_fonts(&[]), DeckFonts { ui: BUNDLED_UI_FONT, mono: BUNDLED_MONO_FONT });
        assert_eq!(UI_FONT_CHAIN.last(), Some(&BUNDLED_UI_FONT));
        assert_eq!(MONO_FONT_CHAIN.last(), Some(&BUNDLED_MONO_FONT));
    }

    #[test]
    fn chat_code_takes_the_terminal_font_only_when_it_is_installed() {
        let installed = names(&["Cascadia Code", "CaskaydiaCove NF", "JetBrains Mono"]);
        assert_eq!(pick_chat_mono("CaskaydiaCove NF", &installed).as_deref(), Some("CaskaydiaCove NF"));
        assert_eq!(pick_chat_mono("  JetBrains Mono ", &installed).as_deref(), Some("JetBrains Mono"), "the setting is trimmed");
        assert_eq!(pick_chat_mono("Fira Code", &installed), None, "a family that is not there would panic GPUI");
        assert_eq!(pick_chat_mono("", &installed), None);
        assert_eq!(pick_chat_mono("cascadia code", &installed), None, "names match as the text system lists them");
    }
}
