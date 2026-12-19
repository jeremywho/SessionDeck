//! What an edit took out and put in, line by line, and what a unified diff adds up to.

/// Lines past this are counted, not drawn.
pub const DIFF_SHOWN: usize = 400;
/// Past this many line pairs a full comparison would stall a frame: the old text is shown going and the new coming.
pub const LCS_CELLS: usize = 400_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiffKind {
    Same,
    Add,
    Del,
}

impl DiffKind {
    pub fn op(self) -> char {
        match self {
            DiffKind::Same => ' ',
            DiffKind::Add => '+',
            DiffKind::Del => '-',
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: DiffKind,
    pub text: String,
}

impl DiffLine {
    fn new(kind: DiffKind, text: &str) -> Self {
        Self { kind, text: text.to_string() }
    }
}

/// A diff as drawn: at most [`DIFF_SHOWN`] lines, the count of those left out, and the totals of the whole.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DiffResult {
    pub lines: Vec<DiffLine>,
    pub truncated: usize,
    pub added: usize,
    pub removed: usize,
}

/// `chat.js` `lineDiff`: lines the two share stay in place between the changes, removals before additions.
pub fn line_diff(before: &str, after: &str) -> Vec<DiffLine> {
    let a: Vec<&str> = before.split('\n').collect();
    let b: Vec<&str> = after.split('\n').collect();
    let mut head = 0;
    while head < a.len() && head < b.len() && a[head] == b[head] {
        head += 1;
    }
    let mut tail = 0;
    while tail < a.len() - head && tail < b.len() - head && a[a.len() - 1 - tail] == b[b.len() - 1 - tail] {
        tail += 1;
    }
    let x = &a[head..a.len() - tail];
    let y = &b[head..b.len() - tail];
    let mut out: Vec<DiffLine> = a[..head].iter().map(|t| DiffLine::new(DiffKind::Same, t)).collect();
    if x.len().saturating_mul(y.len()) > LCS_CELLS {
        out.extend(x.iter().map(|t| DiffLine::new(DiffKind::Del, t)));
        out.extend(y.iter().map(|t| DiffLine::new(DiffKind::Add, t)));
    } else {
        let width = y.len() + 1;
        let mut table = vec![0u32; (x.len() + 1) * width];
        for i in (0..x.len()).rev() {
            for j in (0..y.len()).rev() {
                table[i * width + j] = if x[i] == y[j] {
                    table[(i + 1) * width + j + 1] + 1
                } else {
                    table[(i + 1) * width + j].max(table[i * width + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < x.len() && j < y.len() {
            if x[i] == y[j] {
                out.push(DiffLine::new(DiffKind::Same, x[i]));
                i += 1;
                j += 1;
            } else if table[(i + 1) * width + j] >= table[i * width + j + 1] {
                out.push(DiffLine::new(DiffKind::Del, x[i]));
                i += 1;
            } else {
                out.push(DiffLine::new(DiffKind::Add, y[j]));
                j += 1;
            }
        }
        out.extend(x[i..].iter().map(|t| DiffLine::new(DiffKind::Del, t)));
        out.extend(y[j..].iter().map(|t| DiffLine::new(DiffKind::Add, t)));
    }
    out.extend(a[a.len() - tail..].iter().map(|t| DiffLine::new(DiffKind::Same, t)));
    out
}

fn capped(all: Vec<DiffLine>, added: usize, removed: usize) -> DiffResult {
    let truncated = all.len().saturating_sub(DIFF_SHOWN);
    let mut lines = all;
    lines.truncate(DIFF_SHOWN);
    DiffResult { lines, truncated, added, removed }
}

/// [`line_diff`] as drawn: capped at [`DIFF_SHOWN`] lines, with the totals of the whole.
pub fn edit_diff(before: &str, after: &str) -> DiffResult {
    let all = line_diff(before, after);
    let added = all.iter().filter(|l| l.kind == DiffKind::Add).count();
    let removed = all.iter().filter(|l| l.kind == DiffKind::Del).count();
    capped(all, added, removed)
}

/// What a line of a unified diff is: a file header is neither added nor removed.
pub fn diff_kind(line: &str) -> DiffKind {
    if line.starts_with("+++") || line.starts_with("---") {
        DiffKind::Same
    } else if line.starts_with('+') {
        DiffKind::Add
    } else if line.starts_with('-') {
        DiffKind::Del
    } else {
        DiffKind::Same
    }
}

/// `+N -M · K files`, as the turn-diff pill says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiffSummary {
    pub files: usize,
    pub added: usize,
    pub removed: usize,
}

impl DiffSummary {
    pub fn label(&self) -> String {
        format!("+{} -{} · {} {}", self.added, self.removed, self.files, if self.files == 1 { "file" } else { "files" })
    }
}

/// `chat.js` `diffSummary`; `None` for a diff with nothing in it.
pub fn diff_summary(diff: &str) -> Option<DiffSummary> {
    if diff.trim().is_empty() {
        return None;
    }
    let (mut files, mut added, mut removed) = (0, 0, 0);
    let mut seen: Vec<String> = Vec::new();
    for raw in diff.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some(rest) = line.strip_prefix("diff --git ") {
            let name = rest.split(' ').next_back().filter(|n| !n.is_empty()).unwrap_or(line).to_string();
            if !seen.contains(&name) {
                seen.push(name);
                files += 1;
            }
        } else if line.starts_with("+++ ") && seen.is_empty() {
            let name = line[4..].trim();
            if !name.is_empty() && name != "/dev/null" && !seen.iter().any(|s| s == name) {
                seen.push(name.to_string());
                files += 1;
            }
        } else if line.starts_with('+') && !line.starts_with("+++") {
            added += 1;
        } else if line.starts_with('-') && !line.starts_with("---") {
            removed += 1;
        }
    }
    if files == 0 && added == 0 && removed == 0 {
        return None;
    }
    Some(DiffSummary { files: files.max(1), added, removed })
}

/// A unified diff (Codex's `input.diff`, the turn-diff drawer): its lines as drawn and what it adds up to.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UnifiedDiffSummary {
    pub view: DiffResult,
    pub summary: Option<DiffSummary>,
}

pub fn parse_unified_diff(diff: &str) -> UnifiedDiffSummary {
    let all: Vec<DiffLine> = diff.split('\n').map(|l| DiffLine::new(diff_kind(l), l)).collect();
    let summary = diff_summary(diff);
    let (added, removed) = summary.map_or((0, 0), |s| (s.added, s.removed));
    UnifiedDiffSummary { view: capped(all, added, removed), summary }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show(d: &[DiffLine]) -> Vec<String> {
        d.iter().map(|l| format!("{}{}", l.kind.op(), l.text)).collect()
    }

    #[test]
    fn an_edit_reads_as_the_lines_that_went_and_came_around_those_that_stayed() {
        assert_eq!(show(&line_diff("a\nb\nc", "a\nB\nc")), [" a", "-b", "+B", " c"]);
        assert_eq!(show(&line_diff("hello", "goodbye")), ["-hello", "+goodbye"]);
        assert_eq!(show(&line_diff("a\nb", "a\nb")), [" a", " b"]);
        assert_eq!(show(&line_diff("a\nb\nc\nd", "a\nd")), [" a", "-b", "-c", " d"]);
        assert_eq!(show(&line_diff("a\nd", "a\nb\nc\nd")), [" a", "+b", "+c", " d"]);
        assert_eq!(
            show(&line_diff("one\ntwo\nthree\nfour", "zero\ntwo\nthree\nfive")),
            ["-one", "+zero", " two", " three", "-four", "+five"]
        );
        assert_eq!(show(&line_diff("", "new")), ["-", "+new"]);
    }

    #[test]
    fn every_line_of_both_texts_is_accounted_for_in_order() {
        let before = (0..60).map(|i| format!("line {}", i % 7)).collect::<Vec<_>>().join("\n");
        let after = (0..55).map(|i| format!("line {}", i % 5)).collect::<Vec<_>>().join("\n");
        let d = line_diff(&before, &after);
        let kept = |skip: DiffKind| d.iter().filter(|l| l.kind != skip).map(|l| l.text.as_str()).collect::<Vec<_>>().join("\n");
        assert_eq!(kept(DiffKind::Add), before);
        assert_eq!(kept(DiffKind::Del), after);
    }

    #[test]
    fn past_the_comparison_limit_it_is_still_a_true_account() {
        let big = (0..700).map(|i| format!("x{i}")).collect::<Vec<_>>().join("\n");
        let other = (0..700).map(|i| format!("y{i}")).collect::<Vec<_>>().join("\n");
        let coarse = line_diff(&big, &other);
        assert_eq!(coarse.iter().filter(|l| l.kind == DiffKind::Del).count(), 700);
        assert_eq!(coarse.iter().filter(|l| l.kind == DiffKind::Add).count(), 700);
        let drawn = edit_diff(&big, &other);
        assert_eq!(drawn.lines.len(), DIFF_SHOWN);
        assert_eq!(drawn.truncated, 1000);
        assert_eq!((drawn.added, drawn.removed), (700, 700));
    }

    #[test]
    fn a_diff_line_is_told_by_its_first_character_and_a_header_is_neither() {
        let kinds: Vec<DiffKind> = ["+new", "-old", " same", "@@ -1 +1 @@", "+++ b/file", "--- a/file", ""].iter().map(|l| diff_kind(l)).collect();
        use DiffKind::*;
        assert_eq!(kinds, [Add, Del, Same, Same, Same, Same, Same]);
    }

    #[test]
    fn a_unified_diff_adds_up_its_files_and_lines() {
        let ds = diff_summary("diff --git a/a.cs b/a.cs\n--- a/a.cs\n+++ b/a.cs\n@@ -1 +1,2 @@\n-old\n+new1\n+new2\ndiff --git a/b.cs b/b.cs\n+x");
        assert_eq!(ds, Some(DiffSummary { files: 2, added: 3, removed: 1 }));
        assert_eq!(ds.unwrap().label(), "+3 -1 · 2 files");
        assert_eq!(diff_summary(""), None);
        assert_eq!(diff_summary("--- a\n+++ b/only.txt\n+one"), Some(DiffSummary { files: 1, added: 1, removed: 0 }));
        assert_eq!(diff_summary("context only"), None);
        let parsed = parse_unified_diff(&(0..450).map(|i| format!("+l{i}")).collect::<Vec<_>>().join("\n"));
        assert_eq!(parsed.view.lines.len(), DIFF_SHOWN);
        assert_eq!(parsed.view.truncated, 50);
        assert_eq!(parsed.summary.map(|s| s.added), Some(450));
    }
}
