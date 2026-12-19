/// A key press as the terminal sees it. `key` uses GPUI's names (`"enter"`, `"pageup"`, `"f13"`, a lower-case
/// letter for letter keys); `key_char` is what the layout would have typed, if anything.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyInput<'a> {
    pub key: &'a str,
    pub key_char: Option<&'a str>,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub meta: bool,
}

impl<'a> KeyInput<'a> {
    pub fn new(key: &'a str) -> Self {
        Self {
            key,
            ..Default::default()
        }
    }

    pub fn char(mut self, key_char: &'a str) -> Self {
        self.key_char = Some(key_char);
        self
    }

    pub fn ctrl(mut self) -> Self {
        self.ctrl = true;
        self
    }

    pub fn alt(mut self) -> Self {
        self.alt = true;
        self
    }

    pub fn shift(mut self) -> Self {
        self.shift = true;
        self
    }

    /// xterm's modifier parameter: 1 + shift(1) + alt(2) + ctrl(4) + meta(8).
    fn modifier_param(&self) -> u8 {
        1 + self.shift as u8 + 2 * self.alt as u8 + 4 * self.ctrl as u8 + 8 * self.meta as u8
    }

    fn has_modifiers(&self) -> bool {
        self.shift || self.alt || self.ctrl || self.meta
    }
}

/// What the terminal needs to answer a key with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyModes {
    pub has_selection: bool,
    pub app_cursor: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalKeyAction {
    WriteBytes(Vec<u8>),
    /// Copies the selection if there is one; the key is the terminal's either way, as deck.html swallows it.
    CopySelection,
    /// The caller reads the clipboard: text goes through [`encode_paste`]; anything else (an image) is a bare
    /// `0x16`, so the CLI reads the clipboard itself.
    RequestPaste,
    ListKey(String),
    ScrollPages(i32),
    /// Not the terminal's: the caller lets the key go on (to the window, or the OS for Alt+F4 and Alt+Space).
    Ignored,
}

const ESC: u8 = 0x1b;
const CR: u8 = b'\r';
const DEL: u8 = 0x7f;
pub const PASTE_FALLBACK: u8 = 0x16;

fn write(bytes: &[u8]) -> TerminalKeyAction {
    TerminalKeyAction::WriteBytes(bytes.to_vec())
}

fn write_string(s: String) -> TerminalKeyAction {
    TerminalKeyAction::WriteBytes(s.into_bytes())
}

/// Whether the key is a plain character a text-input path delivers (IME, dictation, AltGr), so the key
/// handler can leave it alone and avoid typing it twice.
pub fn is_text_input(input: &KeyInput) -> bool {
    let Some(text) = input.key_char else {
        return false;
    };
    if text.is_empty() || text.chars().any(char::is_control) || input.meta {
        return false;
    }
    // Ctrl+Alt is AltGr on Windows layouts: the character it typed is the input.
    (!input.ctrl && !input.alt) || (input.ctrl && input.alt)
}

/// Alt+F4 closes the window and Alt+Space opens its system menu; both have to reach the OS, as they do from
/// deck.html's browser and Windows Terminal.
fn is_system_chord(input: &KeyInput, key: &str) -> bool {
    input.alt && !input.ctrl && !input.meta && (key == "f4" || (key == "space" && !input.shift))
}

/// Encodes a key the way deck.html's xterm.js panes do: the Windows Terminal bindings deck.html adds first,
/// then xterm.js's own encoding.
pub fn encode_key(input: &KeyInput, modes: KeyModes) -> TerminalKeyAction {
    let key = input.key.to_ascii_lowercase();
    let key = key.as_str();

    if let Some(n) = key.strip_prefix('f')
        && matches!(n, "13" | "14" | "15" | "16")
    {
        return TerminalKeyAction::ListKey(format!("F{n}"));
    }

    if is_system_chord(input, key) {
        return TerminalKeyAction::Ignored;
    }

    let is_paste =
        (input.ctrl && !input.alt && key == "v") || (input.shift && !input.ctrl && key == "insert");
    if is_paste {
        return TerminalKeyAction::RequestPaste;
    }

    let is_copy = (input.ctrl && !input.alt && key == "c" && (input.shift || modes.has_selection))
        || (input.ctrl && !input.shift && key == "insert");
    if is_copy {
        return TerminalKeyAction::CopySelection;
    }

    if input.alt && !input.ctrl && key == "v" {
        return write(&[ESC, b'v']);
    }
    if key == "enter" && (input.shift || input.ctrl) && !input.alt {
        return write(&[ESC, CR]);
    }
    if key == "backspace" && input.ctrl && !input.alt {
        return write(&[ESC, DEL]);
    }

    xterm_key(input, key, modes)
}

fn csi_mod(input: &KeyInput, plain: &str, final_byte: char) -> TerminalKeyAction {
    if input.has_modifiers() {
        write_string(format!("\x1b[1;{}{final_byte}", input.modifier_param()))
    } else {
        write_string(plain.to_string())
    }
}

fn cursor_key(input: &KeyInput, modes: KeyModes, final_byte: char) -> TerminalKeyAction {
    if input.has_modifiers() {
        write_string(format!("\x1b[1;{}{final_byte}", input.modifier_param()))
    } else if modes.app_cursor {
        write_string(format!("\x1bO{final_byte}"))
    } else {
        write_string(format!("\x1b[{final_byte}"))
    }
}

fn tilde(input: &KeyInput, code: u8) -> TerminalKeyAction {
    if input.has_modifiers() {
        write_string(format!("\x1b[{code};{}~", input.modifier_param()))
    } else {
        write_string(format!("\x1b[{code}~"))
    }
}

fn xterm_key(input: &KeyInput, key: &str, modes: KeyModes) -> TerminalKeyAction {
    match key {
        "backspace" => {
            let base = if input.ctrl { 0x08 } else { DEL };
            if input.alt {
                write(&[ESC, base])
            } else {
                write(&[base])
            }
        }
        "tab" => {
            if input.shift {
                write(b"\x1b[Z")
            } else {
                write(b"\t")
            }
        }
        "enter" => {
            if input.alt {
                write(&[ESC, CR])
            } else {
                write(&[CR])
            }
        }
        "escape" => {
            if input.alt {
                write(&[ESC, ESC])
            } else {
                write(&[ESC])
            }
        }
        "left" => cursor_key(input, modes, 'D'),
        "right" => cursor_key(input, modes, 'C'),
        "up" => cursor_key(input, modes, 'A'),
        "down" => cursor_key(input, modes, 'B'),
        "home" => {
            if input.has_modifiers() {
                csi_mod(input, "", 'H')
            } else if modes.app_cursor {
                write(b"\x1bOH")
            } else {
                write(b"\x1b[H")
            }
        }
        "end" => {
            if input.has_modifiers() {
                csi_mod(input, "", 'F')
            } else if modes.app_cursor {
                write(b"\x1bOF")
            } else {
                write(b"\x1b[F")
            }
        }
        "insert" => {
            if input.shift || input.ctrl {
                TerminalKeyAction::Ignored
            } else {
                tilde(input, 2)
            }
        }
        "delete" => tilde(input, 3),
        "pageup" => {
            if input.shift {
                TerminalKeyAction::ScrollPages(-1)
            } else if input.ctrl {
                tilde(input, 5)
            } else {
                write(b"\x1b[5~")
            }
        }
        "pagedown" => {
            if input.shift {
                TerminalKeyAction::ScrollPages(1)
            } else if input.ctrl {
                tilde(input, 6)
            } else {
                write(b"\x1b[6~")
            }
        }
        "f1" => csi_mod(input, "\x1bOP", 'P'),
        "f2" => csi_mod(input, "\x1bOQ", 'Q'),
        "f3" => csi_mod(input, "\x1bOR", 'R'),
        "f4" => csi_mod(input, "\x1bOS", 'S'),
        "f5" => tilde(input, 15),
        "f6" => tilde(input, 17),
        "f7" => tilde(input, 18),
        "f8" => tilde(input, 19),
        "f9" => tilde(input, 20),
        "f10" => tilde(input, 21),
        "f11" => tilde(input, 23),
        "f12" => tilde(input, 24),
        "space" => {
            if input.ctrl && input.alt {
                write(&[ESC, 0])
            } else if input.ctrl {
                write(&[0])
            } else if input.alt {
                write(&[ESC, b' '])
            } else {
                write(b" ")
            }
        }
        _ => character_key(input, key),
    }
}

fn ctrl_byte(key: &str) -> Option<u8> {
    let mut chars = key.chars();
    let c = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    match c {
        'a'..='z' => Some(c as u8 - b'a' + 1),
        '2' | '@' => Some(0x00),
        '3' | '[' => Some(ESC),
        '4' | '\\' => Some(0x1c),
        '5' | ']' => Some(0x1d),
        '6' | '^' => Some(0x1e),
        '7' | '/' | '_' => Some(0x1f),
        '8' => Some(DEL),
        _ => None,
    }
}

fn character_key(input: &KeyInput, key: &str) -> TerminalKeyAction {
    if input.meta {
        return TerminalKeyAction::Ignored;
    }
    if input.ctrl && !input.alt {
        if input.shift {
            return match (key, input.key_char) {
                (_, Some("_")) | ("-" | "_", _) => write(&[0x1f]),
                (_, Some("@")) | ("2" | "@", _) => write(&[0x00]),
                (_, Some("^")) | ("6" | "^", _) => write(&[0x1e]),
                _ => TerminalKeyAction::Ignored,
            };
        }
        return ctrl_byte(key).map_or(TerminalKeyAction::Ignored, |b| write(&[b]));
    }
    if input.alt && input.ctrl {
        if let Some(text) = input.key_char.filter(|t| !t.chars().any(char::is_control)) {
            return write_string(text.to_string());
        }
        return ctrl_byte(key).map_or(TerminalKeyAction::Ignored, |b| write(&[ESC, b]));
    }
    if input.alt {
        let text = match input.key_char.filter(|t| t.chars().count() == 1) {
            Some(t) => t.to_string(),
            None if key.chars().count() == 1 => {
                if input.shift {
                    key.to_uppercase()
                } else {
                    key.to_string()
                }
            }
            None => return TerminalKeyAction::Ignored,
        };
        let mut bytes = vec![ESC];
        bytes.extend_from_slice(text.as_bytes());
        return TerminalKeyAction::WriteBytes(bytes);
    }
    match input.key_char {
        Some(text) if !text.is_empty() && !text.chars().any(char::is_control) => {
            write_string(text.to_string())
        }
        _ => TerminalKeyAction::Ignored,
    }
}

/// Prepares pasted text as xterm.js does: line breaks become CR, and bracketed paste mode wraps it.
pub fn encode_paste(text: &str, bracketed: bool) -> Vec<u8> {
    let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
    if bracketed {
        let mut out = Vec::with_capacity(normalized.len() + 12);
        out.extend_from_slice(b"\x1b[200~");
        out.extend_from_slice(normalized.as_bytes());
        out.extend_from_slice(b"\x1b[201~");
        out
    } else {
        normalized.into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: KeyModes = KeyModes {
        has_selection: false,
        app_cursor: false,
    };
    const SEL: KeyModes = KeyModes {
        has_selection: true,
        app_cursor: false,
    };
    const APP: KeyModes = KeyModes {
        has_selection: false,
        app_cursor: true,
    };

    fn bytes(action: TerminalKeyAction) -> Vec<u8> {
        match action {
            TerminalKeyAction::WriteBytes(b) => b,
            other => panic!("expected bytes, got {other:?}"),
        }
    }

    #[test]
    fn ctrl_c_copies_with_selection_and_interrupts_without() {
        let k = KeyInput::new("c").ctrl();
        assert_eq!(encode_key(&k, SEL), TerminalKeyAction::CopySelection);
        assert_eq!(bytes(encode_key(&k, NONE)), vec![0x03]);
    }

    #[test]
    fn ctrl_shift_c_always_copies_and_never_interrupts() {
        let k = KeyInput::new("c").ctrl().shift();
        assert_eq!(encode_key(&k, SEL), TerminalKeyAction::CopySelection);
        assert_eq!(encode_key(&k, NONE), TerminalKeyAction::CopySelection);
    }

    #[test]
    fn ctrl_insert_copies() {
        let k = KeyInput::new("insert").ctrl();
        assert_eq!(encode_key(&k, SEL), TerminalKeyAction::CopySelection);
        assert_eq!(encode_key(&k, NONE), TerminalKeyAction::CopySelection);
    }

    #[test]
    fn paste_keys_request_paste() {
        assert_eq!(
            encode_key(&KeyInput::new("v").ctrl(), NONE),
            TerminalKeyAction::RequestPaste
        );
        assert_eq!(
            encode_key(&KeyInput::new("v").ctrl().shift(), NONE),
            TerminalKeyAction::RequestPaste
        );
        assert_eq!(
            encode_key(&KeyInput::new("insert").shift(), NONE),
            TerminalKeyAction::RequestPaste
        );
        assert_eq!(
            encode_key(&KeyInput::new("insert").shift(), SEL),
            TerminalKeyAction::RequestPaste
        );
    }

    #[test]
    fn alt_v_is_escape_v() {
        assert_eq!(
            bytes(encode_key(&KeyInput::new("v").alt().char("v"), NONE)),
            b"\x1bv"
        );
        assert_eq!(
            bytes(encode_key(&KeyInput::new("v").alt().shift(), NONE)),
            b"\x1bv"
        );
    }

    #[test]
    fn shift_and_ctrl_enter_are_escape_cr() {
        assert_eq!(
            bytes(encode_key(&KeyInput::new("enter").shift(), NONE)),
            b"\x1b\r"
        );
        assert_eq!(
            bytes(encode_key(&KeyInput::new("enter").ctrl(), NONE)),
            b"\x1b\r"
        );
        assert_eq!(bytes(encode_key(&KeyInput::new("enter"), NONE)), b"\r");
        assert_eq!(
            bytes(encode_key(&KeyInput::new("enter").alt(), NONE)),
            b"\x1b\r"
        );
    }

    #[test]
    fn ctrl_backspace_is_escape_del() {
        assert_eq!(
            bytes(encode_key(&KeyInput::new("backspace").ctrl(), NONE)),
            b"\x1b\x7f"
        );
        assert_eq!(
            bytes(encode_key(&KeyInput::new("backspace"), NONE)),
            b"\x7f"
        );
        assert_eq!(
            bytes(encode_key(&KeyInput::new("backspace").alt(), NONE)),
            b"\x1b\x7f"
        );
        assert_eq!(
            bytes(encode_key(&KeyInput::new("backspace").alt().ctrl(), NONE)),
            b"\x1b\x08"
        );
    }

    #[test]
    fn tab_escape_and_shift_tab() {
        assert_eq!(bytes(encode_key(&KeyInput::new("tab"), NONE)), b"\t");
        assert_eq!(
            bytes(encode_key(&KeyInput::new("tab").shift(), NONE)),
            b"\x1b[Z"
        );
        assert_eq!(bytes(encode_key(&KeyInput::new("escape"), NONE)), b"\x1b");
        assert_eq!(
            bytes(encode_key(&KeyInput::new("escape").alt(), NONE)),
            b"\x1b\x1b"
        );
    }

    #[test]
    fn arrows_follow_decckm_and_modifiers() {
        assert_eq!(bytes(encode_key(&KeyInput::new("up"), NONE)), b"\x1b[A");
        assert_eq!(bytes(encode_key(&KeyInput::new("down"), NONE)), b"\x1b[B");
        assert_eq!(bytes(encode_key(&KeyInput::new("right"), NONE)), b"\x1b[C");
        assert_eq!(bytes(encode_key(&KeyInput::new("left"), NONE)), b"\x1b[D");
        assert_eq!(bytes(encode_key(&KeyInput::new("up"), APP)), b"\x1bOA");
        assert_eq!(bytes(encode_key(&KeyInput::new("left"), APP)), b"\x1bOD");
        assert_eq!(
            bytes(encode_key(&KeyInput::new("left").ctrl(), APP)),
            b"\x1b[1;5D"
        );
        assert_eq!(
            bytes(encode_key(&KeyInput::new("right").shift(), NONE)),
            b"\x1b[1;2C"
        );
        assert_eq!(
            bytes(encode_key(&KeyInput::new("up").alt(), NONE)),
            b"\x1b[1;3A"
        );
        assert_eq!(
            bytes(encode_key(&KeyInput::new("down").ctrl().shift(), NONE)),
            b"\x1b[1;6B"
        );
    }

    #[test]
    fn editing_keys() {
        assert_eq!(bytes(encode_key(&KeyInput::new("home"), NONE)), b"\x1b[H");
        assert_eq!(bytes(encode_key(&KeyInput::new("end"), NONE)), b"\x1b[F");
        assert_eq!(bytes(encode_key(&KeyInput::new("home"), APP)), b"\x1bOH");
        assert_eq!(bytes(encode_key(&KeyInput::new("end"), APP)), b"\x1bOF");
        assert_eq!(
            bytes(encode_key(&KeyInput::new("home").ctrl(), NONE)),
            b"\x1b[1;5H"
        );
        assert_eq!(
            bytes(encode_key(&KeyInput::new("insert"), NONE)),
            b"\x1b[2~"
        );
        assert_eq!(
            bytes(encode_key(&KeyInput::new("delete"), NONE)),
            b"\x1b[3~"
        );
        assert_eq!(
            bytes(encode_key(&KeyInput::new("delete").ctrl(), NONE)),
            b"\x1b[3;5~"
        );
        assert_eq!(
            bytes(encode_key(&KeyInput::new("pageup"), NONE)),
            b"\x1b[5~"
        );
        assert_eq!(
            bytes(encode_key(&KeyInput::new("pagedown"), NONE)),
            b"\x1b[6~"
        );
        assert_eq!(
            bytes(encode_key(&KeyInput::new("pageup").ctrl(), NONE)),
            b"\x1b[5;5~"
        );
    }

    #[test]
    fn shift_page_keys_scroll_the_view() {
        assert_eq!(
            encode_key(&KeyInput::new("pageup").shift(), NONE),
            TerminalKeyAction::ScrollPages(-1)
        );
        assert_eq!(
            encode_key(&KeyInput::new("pagedown").shift(), NONE),
            TerminalKeyAction::ScrollPages(1)
        );
    }

    #[test]
    fn function_keys() {
        assert_eq!(bytes(encode_key(&KeyInput::new("f1"), NONE)), b"\x1bOP");
        assert_eq!(bytes(encode_key(&KeyInput::new("f4"), NONE)), b"\x1bOS");
        assert_eq!(
            bytes(encode_key(&KeyInput::new("f1").shift(), NONE)),
            b"\x1b[1;2P"
        );
        assert_eq!(bytes(encode_key(&KeyInput::new("f5"), NONE)), b"\x1b[15~");
        assert_eq!(bytes(encode_key(&KeyInput::new("f6"), NONE)), b"\x1b[17~");
        assert_eq!(bytes(encode_key(&KeyInput::new("f10"), NONE)), b"\x1b[21~");
        assert_eq!(bytes(encode_key(&KeyInput::new("f11"), NONE)), b"\x1b[23~");
        assert_eq!(bytes(encode_key(&KeyInput::new("f12"), NONE)), b"\x1b[24~");
        assert_eq!(
            bytes(encode_key(&KeyInput::new("f12").ctrl(), NONE)),
            b"\x1b[24;5~"
        );
    }

    #[test]
    fn f13_to_f16_go_to_the_session_list() {
        for (k, name) in [
            ("f13", "F13"),
            ("f14", "F14"),
            ("f15", "F15"),
            ("f16", "F16"),
        ] {
            assert_eq!(
                encode_key(&KeyInput::new(k), NONE),
                TerminalKeyAction::ListKey(name.into())
            );
            assert_eq!(
                encode_key(&KeyInput::new(k).ctrl().shift(), SEL),
                TerminalKeyAction::ListKey(name.into())
            );
        }
        assert_ne!(
            encode_key(&KeyInput::new("f17"), NONE),
            TerminalKeyAction::ListKey("F17".into())
        );
    }

    #[test]
    fn ctrl_letters_are_control_bytes() {
        for (i, c) in ('a'..='z').enumerate() {
            let key = c.to_string();
            if c == 'c' || c == 'v' {
                continue;
            }
            assert_eq!(
                bytes(encode_key(&KeyInput::new(&key).ctrl(), NONE)),
                vec![i as u8 + 1],
                "ctrl+{c}"
            );
        }
        assert_eq!(
            bytes(encode_key(&KeyInput::new("space").ctrl(), NONE)),
            vec![0]
        );
        assert_eq!(
            bytes(encode_key(&KeyInput::new("[").ctrl(), NONE)),
            vec![0x1b]
        );
        assert_eq!(
            bytes(encode_key(&KeyInput::new("\\").ctrl(), NONE)),
            vec![0x1c]
        );
        assert_eq!(
            bytes(encode_key(&KeyInput::new("]").ctrl(), NONE)),
            vec![0x1d]
        );
        assert_eq!(
            bytes(encode_key(&KeyInput::new("8").ctrl(), NONE)),
            vec![0x7f]
        );
        assert_eq!(
            bytes(encode_key(
                &KeyInput::new("-").ctrl().shift().char("_"),
                NONE
            )),
            vec![0x1f]
        );
    }

    #[test]
    fn alt_chars_are_escape_prefixed() {
        assert_eq!(
            bytes(encode_key(&KeyInput::new("b").alt().char("b"), NONE)),
            b"\x1bb"
        );
        assert_eq!(bytes(encode_key(&KeyInput::new("b").alt(), NONE)), b"\x1bb");
        assert_eq!(
            bytes(encode_key(&KeyInput::new("b").alt().shift(), NONE)),
            b"\x1bB"
        );
        assert_eq!(
            bytes(encode_key(&KeyInput::new(".").alt().char("."), NONE)),
            b"\x1b."
        );
        assert_eq!(
            bytes(encode_key(&KeyInput::new("space").alt().shift(), NONE)),
            b"\x1b "
        );
        assert_eq!(
            bytes(encode_key(&KeyInput::new("x").alt().ctrl(), NONE)),
            vec![0x1b, 0x18]
        );
    }

    #[test]
    fn system_chords_go_to_the_os() {
        assert_eq!(
            encode_key(&KeyInput::new("f4").alt(), NONE),
            TerminalKeyAction::Ignored
        );
        assert_eq!(
            encode_key(&KeyInput::new("space").alt(), NONE),
            TerminalKeyAction::Ignored
        );
        assert_eq!(
            encode_key(&KeyInput::new("f4").alt().shift(), SEL),
            TerminalKeyAction::Ignored
        );
        assert_eq!(bytes(encode_key(&KeyInput::new("f4"), NONE)), b"\x1bOS");
        assert_eq!(
            bytes(encode_key(&KeyInput::new("f4").ctrl().alt(), NONE)),
            b"\x1b[1;7S"
        );
        assert_eq!(
            bytes(encode_key(&KeyInput::new("space").ctrl().alt(), NONE)),
            vec![0x1b, 0]
        );
    }

    #[test]
    fn plain_text_is_utf8() {
        assert_eq!(bytes(encode_key(&KeyInput::new("a").char("a"), NONE)), b"a");
        assert_eq!(
            bytes(encode_key(&KeyInput::new("a").shift().char("A"), NONE)),
            b"A"
        );
        assert_eq!(
            bytes(encode_key(&KeyInput::new("e").char("é"), NONE)),
            "é".as_bytes()
        );
        assert_eq!(bytes(encode_key(&KeyInput::new("space"), NONE)), b" ");
        assert_eq!(
            encode_key(&KeyInput::new("shift").shift(), NONE),
            TerminalKeyAction::Ignored
        );
    }

    #[test]
    fn altgr_characters_are_text() {
        let k = KeyInput::new("q").ctrl().alt().char("@");
        assert!(is_text_input(&k));
        assert_eq!(bytes(encode_key(&k, NONE)), b"@");
    }

    #[test]
    fn text_input_detection() {
        assert!(is_text_input(&KeyInput::new("a").char("a")));
        assert!(is_text_input(&KeyInput::new("a").shift().char("A")));
        assert!(!is_text_input(&KeyInput::new("a").ctrl().char("a")));
        assert!(!is_text_input(&KeyInput::new("a").alt().char("a")));
        assert!(!is_text_input(&KeyInput::new("enter")));
        assert!(!is_text_input(&KeyInput::new("tab").char("\t")));
    }

    #[test]
    fn paste_normalizes_newlines() {
        assert_eq!(encode_paste("a\r\nb\nc\rd", false), b"a\rb\rc\rd");
        assert_eq!(
            encode_paste("line1\nline2", true),
            b"\x1b[200~line1\rline2\x1b[201~"
        );
        assert_eq!(encode_paste("", false), b"");
    }
}
