//! `Host/TitleMarks.cs`: Claude leads its terminal title with a mark that doubles as a spinner while it works
//! (✳ ◐ ◑ ◒ …), Codex with ◆. The mark is not part of the name: the name is what is left after it.

/// The title without a leading mark and the space after it; a bare exe path becomes its file name.
pub fn strip_title_marks(title: &str) -> String {
    let t = title.trim();
    let mut chars = t.chars();
    if let Some(first) = chars.next()
        && !first.is_alphanumeric()
        && chars.next() == Some(' ')
    {
        return t[first.len_utf8() + 1..].trim_start().to_string();
    }
    if is_exe_path(t) {
        let name = t.rsplit('\\').next().unwrap_or(t);
        return name[..name.len() - ".exe".len()].to_string();
    }
    t.to_string()
}

/// A shell announcing itself by its executable path, which says nothing about what runs in it.
pub fn is_exe_path(title: &str) -> bool {
    let t = title.trim();
    t.contains('\\') && t.len() >= 4 && t.get(t.len() - 4..).is_some_and(|ext| ext.eq_ignore_ascii_case(".exe"))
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
            ("C:\\Program Files\\PowerShell\\7\\pwsh.exe", "pwsh"),
            ("R16 build", "R16 build"),
        ] {
            assert_eq!(strip_title_marks(title), name, "{title}");
        }
    }

    #[test]
    fn a_shells_own_path_is_recognised_as_no_name() {
        for (title, exe_path) in [
            ("C:\\Program Files\\PowerShell\\7\\pwsh.exe", true),
            ("C:\\Windows\\system32\\cmd.exe", true),
            ("✳ local chess", false),
            ("AGY", false),
            ("", false),
        ] {
            assert_eq!(is_exe_path(title), exe_path, "{title}");
        }
    }

    #[test]
    fn marks_are_stripped_once_and_odd_titles_are_kept_whole() {
        assert_eq!(strip_title_marks("✳ ✳ doubled"), "✳ doubled", "only the leading mark goes, as in C#");
        assert_eq!(strip_title_marks("  ◑   spaced  "), "spaced");
        assert_eq!(strip_title_marks("✳"), "✳", "a mark alone is not stripped to nothing");
        assert_eq!(strip_title_marks("✳x"), "✳x", "a mark with no space after it is part of the name");
        assert_eq!(strip_title_marks("C:\\Windows\\CMD.EXE"), "CMD");
        assert_eq!(strip_title_marks("notes.exe"), "notes.exe", "no folder, no path");
    }
}
