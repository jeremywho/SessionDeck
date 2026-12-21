//! Terminal title marks (`Host/TitleMarks.cs`).
//!
//! Claude leads its terminal title with a mark that doubles as a spinner while it works
//! (✳ ◐ ◑ ◒ …), Codex with ◆. The mark is not part of the name: the name is what is left after it.

use std::sync::LazyLock;

use regex::Regex;

fn letter_or_digit(c: char) -> bool {
    static LETTER_OR_DIGIT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[\p{L}\p{Nd}]$").expect("valid class"));
    let mut buf = [0u8; 4];
    LETTER_OR_DIGIT.is_match(c.encode_utf8(&mut buf))
}

/// The title without a leading mark and the space after it; a bare exe path becomes its file name.
pub fn strip(title: &str) -> String {
    let t = title.trim();
    if let Some(first) = t.chars().next() {
        let rest = &t[first.len_utf8()..];
        if !letter_or_digit(first) && rest.starts_with(' ') {
            return rest[1..].trim_start().to_string();
        }
    }
    if is_exe_path(t) {
        let name = t.rsplit(['\\', '/']).next().unwrap_or(t);
        return name[..name.len() - ".exe".len()].to_string();
    }
    t.to_string()
}

/// A shell announcing itself by its executable path, which says nothing about what runs in it.
pub fn is_exe_path(title: &str) -> bool {
    let t = title.trim().as_bytes();
    t.contains(&b'\\') && t.len() >= 4 && t[t.len() - 4..].eq_ignore_ascii_case(b".exe")
}

/// Whether two titles name the same thing, a spinner frame apart.
pub fn same_name(a: &str, b: &str) -> bool {
    strip(a) == strip(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_leading_mark_is_not_part_of_the_name() {
        for (title, name) in [
            ("✳ local chess", "local chess"),
            ("◐ local chess", "local chess"),
            ("✻ Claude Code", "Claude Code"),
            ("◆ codex", "codex"),
            ("🤖 helper", "helper"),
            ("local chess", "local chess"),
            (r"C:\Program Files\PowerShell\7\pwsh.exe", "pwsh"),
            ("R16 build", "R16 build"),
            ("  ✳   padded  ", "padded"),
            (r"C:\Windows\System32\CMD.EXE", "CMD"),
            ("① build", "build"),
            ("Ⓐ task", "task"),
            ("Ⅻ note", "note"),
            ("é clair", "é clair"),
            ("٣ items", "٣ items"),
            ("✳", "✳"),
            ("", ""),
        ] {
            assert_eq!(strip(title), name, "{title:?}");
        }
    }

    #[test]
    fn a_shells_own_path_is_recognised_as_no_name() {
        for (title, exe_path) in [
            (r"C:\Program Files\PowerShell\7\pwsh.exe", true),
            (r"C:\Windows\system32\cmd.exe", true),
            ("✳ local chess", false),
            ("AGY", false),
            ("", false),
            ("pwsh.exe", false),
            ("✳ é", false),
        ] {
            assert_eq!(is_exe_path(title), exe_path, "{title:?}");
        }
    }

    #[test]
    fn spinner_frames_are_the_same_name_and_a_rename_is_not() {
        assert!(same_name("✳ local chess", "◑ local chess"));
        assert!(same_name("✳ local chess", "✳ local chess"));
        assert!(!same_name("✳ local chess", "✳ chess database"));
        assert!(!same_name("✳ local chess", ""));
    }
}
