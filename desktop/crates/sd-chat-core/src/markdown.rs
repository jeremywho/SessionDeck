//! What `chat.js` did to a model's text before `marked` drew it, for a renderer that follows CommonMark.
//!
//! `marked` ran with `breaks: true`, so a single newline inside a paragraph was a line break; CommonMark reads it as
//! a space. Its image renderer wrote an image's words instead of loading it. And its scrub kept only links a click
//! could safely open.

/// A single newline in prose becomes a hard break, and an image becomes its words. Code (fenced or indented),
/// tables, lists, headings and thematic breaks are left as they are.
pub fn prepare_markdown(text: &str) -> String {
    let text = text.replace("\r\n", "\n");
    let lines: Vec<&str> = text.split('\n').collect();
    let kinds = classify(&lines);
    let mut out = String::with_capacity(text.len() + lines.len() * 2);
    for (ix, line) in lines.iter().enumerate() {
        let kind = kinds[ix];
        if kind.is_code() {
            out.push_str(line);
        } else {
            out.push_str(&images_as_words(line));
        }
        if ix + 1 < lines.len() {
            if breaks_after(line, kind, lines[ix + 1], kinds[ix + 1]) {
                out.push_str("  ");
            }
            out.push('\n');
        }
    }
    out
}

/// Text that has a fenced code block or a table, which need the column's full width rather than a reading measure.
pub fn has_wide_blocks(text: &str) -> bool {
    let lines: Vec<&str> = text.lines().collect();
    classify(&lines).iter().any(|k| matches!(k, Kind::Fence | Kind::FencedCode | Kind::Table | Kind::IndentedCode))
}

/// `chat.js` `scrub`: a link survives only to the web, to mail, or to a file on this computer.
pub fn safe_link(url: &str) -> bool {
    let url = url.trim();
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("http:") || lower.starts_with("https:") || lower.starts_with("mailto:") {
        return true;
    }
    if let Some(rest) = lower.strip_prefix("file:///") {
        return drive_path(rest);
    }
    drive_path(&lower)
}

fn drive_path(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'/' || b[2] == b'\\')
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Blank,
    Prose,
    Quote,
    Heading,
    Rule,
    /// A setext heading's `===` or `---` under a line of prose.
    Underline,
    Fence,
    FencedCode,
    IndentedCode,
    Table,
    List,
}

impl Kind {
    fn is_code(self) -> bool {
        matches!(self, Kind::Fence | Kind::FencedCode | Kind::IndentedCode)
    }
}

fn indent_of(line: &str) -> usize {
    let mut n = 0;
    for c in line.chars() {
        match c {
            ' ' => n += 1,
            '\t' => n += 4 - n % 4,
            _ => break,
        }
    }
    n
}

/// The opening fence's character and length, when `line` opens or closes one.
fn fence_of(line: &str) -> Option<(char, usize, &str)> {
    if indent_of(line) > 3 {
        return None;
    }
    let t = line.trim_start();
    let c = t.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let n = t.chars().take_while(|x| *x == c).count();
    if n < 3 {
        return None;
    }
    let info = &t[n..];
    if c == '`' && info.contains('`') {
        return None;
    }
    Some((c, n, info))
}

fn is_heading(line: &str) -> bool {
    if indent_of(line) > 3 {
        return false;
    }
    let t = line.trim_start();
    let n = t.chars().take_while(|c| *c == '#').count();
    (1..=6).contains(&n) && t[n..].chars().next().is_none_or(|c| c == ' ' || c == '\t')
}

fn is_rule(line: &str) -> bool {
    if indent_of(line) > 3 {
        return false;
    }
    let t: String = line.chars().filter(|c| !c.is_whitespace()).collect();
    let Some(c) = t.chars().next() else { return false };
    matches!(c, '-' | '*' | '_') && t.len() >= 3 && t.chars().all(|x| x == c)
}

fn is_underline(line: &str) -> bool {
    if indent_of(line) > 3 {
        return false;
    }
    let t = line.trim();
    !t.is_empty() && (t.chars().all(|c| c == '=') || t.chars().all(|c| c == '-'))
}

/// A bullet (`-`, `*`, `+`) or an ordered marker (`1.`, `2)`) followed by a space or the end of the line.
fn is_list_item(line: &str) -> bool {
    if indent_of(line) > 3 {
        return false;
    }
    let t = line.trim_start();
    let mut chars = t.chars();
    match chars.next() {
        Some('-' | '*' | '+') => chars.next().is_none_or(|c| c == ' ' || c == '\t'),
        Some(c) if c.is_ascii_digit() => {
            let digits = t.chars().take_while(char::is_ascii_digit).count();
            if digits > 9 {
                return false;
            }
            let rest = &t[digits..];
            let mut rest = rest.chars();
            matches!(rest.next(), Some('.' | ')')) && rest.next().is_none_or(|c| c == ' ' || c == '\t')
        }
        _ => false,
    }
}

fn is_quote(line: &str) -> bool {
    indent_of(line) <= 3 && line.trim_start().starts_with('>')
}

/// A GFM table's delimiter row: `| --- | :-: |`.
fn is_delimiter_row(line: &str) -> bool {
    let t = line.trim();
    if !t.contains('|') || !t.contains('-') {
        return false;
    }
    t.trim_start_matches('|').trim_end_matches('|').split('|').all(|cell| {
        let c = cell.trim();
        let c = c.strip_prefix(':').unwrap_or(c);
        let c = c.strip_suffix(':').unwrap_or(c);
        !c.is_empty() && c.chars().all(|x| x == '-')
    })
}

fn classify(lines: &[&str]) -> Vec<Kind> {
    let mut kinds = vec![Kind::Prose; lines.len()];
    let mut fence: Option<(char, usize)> = None;
    let mut in_table = false;
    let mut in_list = false;
    let mut ix = 0;
    while ix < lines.len() {
        let line = lines[ix];
        if let Some((c, n)) = fence {
            kinds[ix] = Kind::FencedCode;
            if let Some((cc, nn, info)) = fence_of(line)
                && cc == c
                && nn >= n
                && info.trim().is_empty()
            {
                kinds[ix] = Kind::Fence;
                fence = None;
            }
            ix += 1;
            continue;
        }
        if line.trim().is_empty() {
            kinds[ix] = Kind::Blank;
            in_table = false;
            ix += 1;
            continue;
        }
        let prev_blank = ix == 0 || kinds[ix - 1] == Kind::Blank;
        if let Some((c, n, _)) = fence_of(line) {
            kinds[ix] = Kind::Fence;
            fence = Some((c, n));
            in_table = false;
            ix += 1;
            continue;
        }
        if in_list && (indent_of(line) >= 2 || !prev_blank) && !is_heading(line) && !is_rule(line) {
            kinds[ix] = Kind::List;
            ix += 1;
            continue;
        }
        in_list = false;
        if indent_of(line) >= 4 && prev_blank {
            kinds[ix] = Kind::IndentedCode;
            ix += 1;
            while ix < lines.len() && (lines[ix].trim().is_empty() || indent_of(lines[ix]) >= 4) {
                kinds[ix] = if lines[ix].trim().is_empty() { Kind::Blank } else { Kind::IndentedCode };
                ix += 1;
            }
            continue;
        }
        if in_table && line.contains('|') {
            kinds[ix] = Kind::Table;
            ix += 1;
            continue;
        }
        in_table = false;
        if line.contains('|') && lines.get(ix + 1).is_some_and(|next| is_delimiter_row(next)) {
            kinds[ix] = Kind::Table;
            kinds[ix + 1] = Kind::Table;
            in_table = true;
            ix += 2;
            continue;
        }
        kinds[ix] = if is_heading(line) {
            Kind::Heading
        } else if is_underline(line) && ix > 0 && kinds[ix - 1] == Kind::Prose {
            Kind::Underline
        } else if is_rule(line) {
            Kind::Rule
        } else if is_list_item(line) {
            in_list = true;
            Kind::List
        } else if is_quote(line) {
            Kind::Quote
        } else {
            Kind::Prose
        };
        ix += 1;
    }
    kinds
}

/// The words of a quote line, without its `>` markers.
fn quote_content(line: &str) -> &str {
    let mut t = line.trim_start();
    while let Some(rest) = t.strip_prefix('>') {
        t = rest.trim_start();
    }
    t
}

fn ends_in_break(line: &str) -> bool {
    line.ends_with("  ") || line.ends_with('\\') || line.ends_with('\t')
}

/// Whether the newline after `line` is a line break `marked` would have drawn.
fn breaks_after(line: &str, kind: Kind, next: &str, next_kind: Kind) -> bool {
    if ends_in_break(line) {
        return false;
    }
    match (kind, next_kind) {
        (Kind::Prose, Kind::Prose) => true,
        (Kind::Quote, Kind::Quote) => {
            let (a, b) = (quote_content(line), quote_content(next));
            let plain = |s: &str| !s.is_empty() && !is_heading(s) && !is_rule(s) && !is_list_item(s) && fence_of(s).is_none();
            plain(a) && plain(b)
        }
        _ => false,
    }
}

/// `![alt](href)` becomes `alt` (or `href` when it has none) as plain text, outside code spans: the pane does not load
/// images, and an image it cannot load would otherwise draw as nothing at all.
fn images_as_words(line: &str) -> String {
    if !line.contains("![") {
        return line.to_string();
    }
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '`' {
            let run = chars[i..].iter().take_while(|c| **c == '`').count();
            if let Some(close) = closing_backticks(&chars, i + run, run) {
                out.extend(&chars[i..close + run]);
                i = close + run;
            } else {
                out.extend(&chars[i..i + run]);
                i += run;
            }
            continue;
        }
        if chars[i] == '\\' && i + 1 < chars.len() {
            out.push(chars[i]);
            out.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if chars[i] == '!'
            && chars.get(i + 1) == Some(&'[')
            && let Some((alt, href, end)) = image_at(&chars, i)
        {
            let words = if alt.trim().is_empty() { href } else { alt };
            out.push_str(&escape_markdown(words.trim()));
            i = end;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn closing_backticks(chars: &[char], from: usize, run: usize) -> Option<usize> {
    let mut j = from;
    while j < chars.len() {
        if chars[j] == '`' {
            let n = chars[j..].iter().take_while(|c| **c == '`').count();
            if n == run {
                return Some(j);
            }
            j += n;
        } else {
            j += 1;
        }
    }
    None
}

/// An inline image starting at `start` (the `!`): its alt text, its destination, and where it ends.
fn image_at(chars: &[char], start: usize) -> Option<(String, String, usize)> {
    let mut i = start + 2;
    let mut depth = 1;
    let mut alt = String::new();
    while i < chars.len() {
        match chars[i] {
            '\\' if i + 1 < chars.len() => {
                alt.push(chars[i + 1]);
                i += 2;
                continue;
            }
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            _ => {}
        }
        alt.push(chars[i]);
        i += 1;
    }
    if i >= chars.len() || chars.get(i + 1) != Some(&'(') {
        return None;
    }
    i += 2;
    let mut depth = 1;
    let mut dest = String::new();
    while i < chars.len() {
        match chars[i] {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            _ => {}
        }
        dest.push(chars[i]);
        i += 1;
    }
    if i >= chars.len() {
        return None;
    }
    let dest = dest.trim();
    let href = if let Some(rest) = dest.strip_prefix('<') {
        rest.split('>').next().unwrap_or("").to_string()
    } else {
        dest.split_whitespace().next().unwrap_or("").to_string()
    };
    Some((alt, href, i + 1))
}

/// Text that reads as itself in markdown: every ASCII punctuation mark is escaped.
fn escape_markdown(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        if c.is_ascii_punctuation() {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_single_newline_in_prose_is_a_line_break_and_a_blank_line_is_a_paragraph() {
        assert_eq!(prepare_markdown("one\ntwo\nthree"), "one  \ntwo  \nthree");
        assert_eq!(prepare_markdown("one\n\ntwo"), "one\n\ntwo");
        assert_eq!(prepare_markdown("ends with break  \nnext"), "ends with break  \nnext");
        assert_eq!(prepare_markdown("backslash\\\nnext"), "backslash\\\nnext");
        assert_eq!(prepare_markdown("single line"), "single line");
    }

    #[test]
    fn windows_line_endings_are_read_as_newlines() {
        assert_eq!(prepare_markdown("one\r\ntwo\r\n\r\nthree"), "one  \ntwo\n\nthree");
    }

    #[test]
    fn fenced_code_is_left_exactly_as_written() {
        let src = "Before\n```rust\nlet a = 1;\nlet b = ![x](y);\n```\nAfter\nmore";
        assert_eq!(prepare_markdown(src), "Before\n```rust\nlet a = 1;\nlet b = ![x](y);\n```\nAfter  \nmore");
        let tilde = "~~~\na\nb\n~~~";
        assert_eq!(prepare_markdown(tilde), tilde);
        let longer = "````\n```\ninside\n```\n````\nx\ny";
        assert_eq!(prepare_markdown(longer), "````\n```\ninside\n```\n````\nx  \ny");
        let unclosed = "```\na\nb";
        assert_eq!(prepare_markdown(unclosed), unclosed);
    }

    #[test]
    fn indented_code_after_a_blank_line_is_left_alone() {
        let src = "Text\n\n    code one\n    code two\n\nback\nhere";
        assert_eq!(prepare_markdown(src), "Text\n\n    code one\n    code two\n\nback  \nhere");
    }

    #[test]
    fn tables_keep_their_rows() {
        let src = "Intro\n| a | b |\n|---|:-:|\n| 1 | 2 |\n| 3 | 4 |\n\nafter\nline";
        assert_eq!(prepare_markdown(src), "Intro\n| a | b |\n|---|:-:|\n| 1 | 2 |\n| 3 | 4 |\n\nafter  \nline");
        let bare = "a | b\n--- | ---\n1 | 2";
        assert_eq!(prepare_markdown(bare), bare);
    }

    #[test]
    fn lists_headings_and_rules_are_not_joined_by_breaks() {
        let list = "Steps:\n- one\n- two\n  more of two\n1. first\n2) second";
        assert_eq!(prepare_markdown(list), list);
        assert_eq!(prepare_markdown("# Title\nbody\ntext"), "# Title\nbody  \ntext");
        assert_eq!(prepare_markdown("para\n# Heading"), "para\n# Heading");
        assert_eq!(prepare_markdown("above\n---\nbelow"), "above\n---\nbelow");
        assert_eq!(prepare_markdown("Title\n===\nbody"), "Title\n===\nbody");
        assert_eq!(prepare_markdown("a\n***\nb"), "a\n***\nb");
        assert_eq!(prepare_markdown("- item\n\nThen prose\nand more"), "- item\n\nThen prose  \nand more");
        assert_eq!(prepare_markdown("-notalist\nnext"), "-notalist  \nnext");
    }

    #[test]
    fn a_quote_breaks_its_own_lines() {
        assert_eq!(prepare_markdown("> one\n> two\n\nout"), "> one  \n> two\n\nout");
        assert_eq!(prepare_markdown("> one\n> - item"), "> one\n> - item");
        assert_eq!(prepare_markdown("prose\n> quote"), "prose\n> quote");
    }

    #[test]
    fn an_image_is_drawn_as_its_words() {
        assert_eq!(prepare_markdown("see ![a chart](http://x/c.png) here"), "see a chart here");
        assert_eq!(prepare_markdown("![](C:/shots/one.png)"), "C\\:\\/shots\\/one\\.png");
        assert_eq!(prepare_markdown("![*bold* alt](u)"), "\\*bold\\* alt");
        assert_eq!(prepare_markdown("![nested [b]](u (x)) after"), "nested \\[b\\] after");
        assert_eq!(prepare_markdown("![alt](<a b.png> \"t\")"), "alt");
        assert_eq!(prepare_markdown("`![code](x)` and ![img](y)"), "`![code](x)` and img");
        assert_eq!(prepare_markdown("``a ` ![in](x) ``"), "``a ` ![in](x) ``");
        assert_eq!(prepare_markdown("\\![not](x)"), "\\![not](x)");
        assert_eq!(prepare_markdown("![unclosed](x"), "![unclosed](x");
        assert_eq!(prepare_markdown("a [link](u) stays"), "a [link](u) stays");
    }

    #[test]
    fn only_web_mail_and_local_file_links_are_followed() {
        for ok in ["https://example.com", "HTTP://x", " mailto:a@b.c", "file:///C:/x/y.txt", "C:/a.png", "d:\\docs\\a.pdf"] {
            assert!(safe_link(ok), "{ok}");
        }
        for bad in ["javascript:alert(1)", "JaVaScRiPt:x", "data:text/html,x", "vbscript:x", "file://server/share/x", "file:///etc/passwd", "relative/path", "", "ftp://x"] {
            assert!(!safe_link(bad), "{bad}");
        }
    }

    #[test]
    fn wide_blocks_are_code_and_tables() {
        assert!(has_wide_blocks("x\n```\ncode\n```"));
        assert!(has_wide_blocks("| a | b |\n|---|---|\n| 1 | 2 |"));
        assert!(!has_wide_blocks("Just prose\nwith `inline code` and a | pipe."));
    }
}
