use std::sync::OnceLock;

use regex::Regex;

/// An OSC 8 hyperlink under a cell, with the columns its run of cells covers (`start..end`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Osc8<'a> {
    pub uri: &'a str,
    pub start: usize,
    pub end: usize,
}

fn url_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?i)\bhttps?://[^\s"'<>`{}|\\^]+"#).expect("url regex"))
}

/// Drops what a sentence or a bracket wrapped around a URL: trailing `.,;:!?'"` and closing brackets that the
/// URL itself did not open.
fn trim_url(url: &str) -> &str {
    let mut end = url.len();
    loop {
        let s = &url[..end];
        let Some(last) = s.chars().last() else {
            break;
        };
        let strip = match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '"' | '*' | '~' => true,
            ')' => s.matches('(').count() < s.matches(')').count(),
            ']' => s.matches('[').count() < s.matches(']').count(),
            _ => false,
        };
        if !strip {
            break;
        }
        end -= last.len_utf8();
    }
    &url[..end]
}

/// Every web URL in a line, as `(start_col, end_col, url)` with `end_col` exclusive.
///
/// `line_text` must hold exactly one `char` per terminal column (a wide character's spacer cell included as a
/// placeholder), so character indices are columns.
pub fn find_urls(line_text: &str) -> Vec<(usize, usize, String)> {
    let mut out = Vec::new();
    for m in url_regex().find_iter(line_text) {
        let url = trim_url(m.as_str());
        if url
            .split_once("://")
            .is_none_or(|(_, rest)| rest.is_empty())
        {
            continue;
        }
        let start = line_text[..m.start()].chars().count();
        let end = start + url.chars().count();
        out.push((start, end, url.to_string()));
    }
    out
}

/// The link under `col`: an OSC 8 hyperlink on the cell wins over a URL found in the text.
pub fn link_at_cell(
    line_text: &str,
    col: usize,
    cell_hyperlink: Option<Osc8<'_>>,
) -> Option<(usize, usize, String)> {
    if let Some(link) = cell_hyperlink
        && !link.uri.is_empty()
        && (link.start..link.end).contains(&col)
    {
        return Some((link.start, link.end, link.uri.to_string()));
    }
    find_urls(line_text)
        .into_iter()
        .find(|(start, end, _)| (*start..*end).contains(&col))
}

/// The run of columns around `col` that carries the same value (an OSC 8 link id), as `start..end`.
pub fn run_extent<T: PartialEq>(cells: &[Option<T>], col: usize) -> Option<(usize, usize)> {
    let target = cells.get(col)?.as_ref()?;
    let mut start = col;
    while start > 0 && cells[start - 1].as_ref() == Some(target) {
        start -= 1;
    }
    let mut end = col + 1;
    while end < cells.len() && cells[end].as_ref() == Some(target) {
        end += 1;
    }
    Some((start, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_plain_urls() {
        let urls = find_urls("see https://example.com/a?b=1 and http://x.io");
        assert_eq!(urls.len(), 2);
        assert_eq!(urls[0], (4, 29, "https://example.com/a?b=1".to_string()));
        assert_eq!(urls[1].2, "http://x.io");
    }

    #[test]
    fn strips_trailing_punctuation() {
        assert_eq!(
            find_urls("go to https://example.com.")[0].2,
            "https://example.com"
        );
        assert_eq!(
            find_urls("https://example.com/x, then")[0].2,
            "https://example.com/x"
        );
        assert_eq!(
            find_urls("(https://example.com/x)")[0].2,
            "https://example.com/x"
        );
        assert_eq!(
            find_urls("[https://example.com/x];")[0].2,
            "https://example.com/x"
        );
        assert_eq!(
            find_urls("\"https://example.com/q?\"")[0].2,
            "https://example.com/q"
        );
    }

    #[test]
    fn keeps_balanced_brackets() {
        let u = find_urls("https://en.wikipedia.org/wiki/Rust_(programming_language).");
        assert_eq!(
            u[0].2,
            "https://en.wikipedia.org/wiki/Rust_(programming_language)"
        );
    }

    #[test]
    fn ignores_non_web_and_bare_schemes() {
        assert!(find_urls("ftp://example.com file:///c:/x").is_empty());
        assert!(find_urls("https://").is_empty());
        assert!(find_urls("nothing here").is_empty());
    }

    #[test]
    fn columns_follow_characters_not_bytes() {
        let line = "é→ https://a.b/c";
        let urls = find_urls(line);
        assert_eq!(urls[0].0, 3);
        assert_eq!(urls[0].1, 3 + "https://a.b/c".len());
    }

    #[test]
    fn link_at_cell_hits_only_inside_the_url() {
        let line = "open https://example.com now";
        assert_eq!(link_at_cell(line, 3, None), None);
        assert_eq!(
            link_at_cell(line, 5, None).unwrap(),
            (5, 24, "https://example.com".to_string())
        );
        assert_eq!(
            link_at_cell(line, 23, None).unwrap().2,
            "https://example.com"
        );
        assert_eq!(link_at_cell(line, 24, None), None);
    }

    #[test]
    fn osc8_wins_over_text() {
        let line = "click https://text.example here";
        let osc = Osc8 {
            uri: "https://osc8.example/target",
            start: 6,
            end: 26,
        };
        assert_eq!(
            link_at_cell(line, 10, Some(osc)).unwrap(),
            (6, 26, "https://osc8.example/target".to_string())
        );
        let label = Osc8 {
            uri: "file:///C:/notes.md",
            start: 0,
            end: 5,
        };
        assert_eq!(
            link_at_cell("click", 2, Some(label)).unwrap().2,
            "file:///C:/notes.md"
        );
    }

    #[test]
    fn run_extent_spans_matching_cells() {
        let cells = [None, Some(1), Some(1), Some(1), Some(2), None];
        assert_eq!(run_extent(&cells, 2), Some((1, 4)));
        assert_eq!(run_extent(&cells, 4), Some((4, 5)));
        assert_eq!(run_extent(&cells, 0), None);
        assert_eq!(run_extent(&cells, 9), None);
    }
}
