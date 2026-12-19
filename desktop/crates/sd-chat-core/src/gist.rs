//! Short forms: the gist of a thought, a model's short name, the modes a plan can be approved into, and the
//! window of a step checklist that is shown.

use crate::js::{collapse_ws, utf16_len, utf16_prefix};

const GIST_LEAST: usize = 40;
const GIST_MOST: usize = 120;
const GIST_READ: usize = 600;
const POST_FOLD_CHARS: usize = 700;
const POST_FOLD_LINES: usize = 12;

fn is_fence_or_rule(line: &str) -> bool {
    let run = |c: char| line.chars().count() >= 3 && line.chars().all(|x| x == c);
    line.starts_with("```") || line.starts_with("~~~") || run('-') || run('*') || run('_')
}

/// A line without what marks it as a heading, a quote or a list item, or sets all of it in bold.
fn bare(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let marker_end = match chars.first() {
        Some(&c @ ('#' | '>')) => Some(chars.iter().take_while(|&&x| x == c).count()),
        Some('-' | '*' | '+') => Some(1),
        Some(c) if c.is_ascii_digit() => {
            let n = chars.iter().take_while(|c| c.is_ascii_digit()).count();
            matches!(chars.get(n), Some('.' | ')')).then_some(n + 1)
        }
        _ => None,
    };
    let mut rest: &[char] = &chars;
    if let Some(end) = marker_end {
        let spaces = chars[end..].iter().take_while(|c| c.is_whitespace()).count();
        if spaces > 0 {
            rest = &chars[end + spaces..];
        }
    }
    let text: String = rest.iter().collect();
    for marker in ["**", "__", "*", "_"] {
        let m = marker.chars().count();
        if rest.len() > 2 * m && text.starts_with(marker) && text.ends_with(marker) {
            return rest[m..rest.len() - m].iter().collect();
        }
    }
    text
}

/// `s.replace(/\*\*([^*]+)\*\*/g, '$1').replace(/`([^`]*)`/g, '$1')`
fn strip_inline_marks(s: &str) -> String {
    let c: Vec<char> = s.chars().collect();
    let mut bold = Vec::with_capacity(c.len());
    let mut i = 0;
    while i < c.len() {
        if c[i] == '*' && c.get(i + 1) == Some(&'*') {
            let mut j = i + 2;
            while j < c.len() && c[j] != '*' {
                j += 1;
            }
            if j > i + 2 && c.get(j + 1) == Some(&'*') {
                bold.extend_from_slice(&c[i + 2..j]);
                i = j + 2;
                continue;
            }
        }
        bold.push(c[i]);
        i += 1;
    }
    let mut out = String::with_capacity(bold.len());
    let mut i = 0;
    while i < bold.len() {
        if bold[i] == '`' {
            if let Some(off) = bold[i + 1..].iter().position(|&x| x == '`') {
                out.extend(&bold[i + 1..i + 1 + off]);
                i += off + 2;
                continue;
            }
        }
        out.push(bold[i]);
        i += 1;
    }
    out
}

/// `/(?:^|[\s(.])(?:[A-Za-z]|vs|etc|cf|approx)$/i`: a stop after an initial or a short form.
fn ends_in_short_form(prefix: &[char]) -> bool {
    let before_ok = |at: usize| at == 0 || matches!(prefix[at - 1], c if c.is_whitespace() || c == '(' || c == '.');
    for word in ["approx", "etc", "vs", "cf"] {
        let n = word.len();
        if prefix.len() >= n {
            let tail: String = prefix[prefix.len() - n..].iter().collect();
            if tail.eq_ignore_ascii_case(word) && before_ok(prefix.len() - n) {
                return true;
            }
        }
    }
    matches!(prefix.last(), Some(c) if c.is_ascii_alphabetic()) && before_ok(prefix.len() - 1)
}

/// What a thought is about, for the line that stands for it while it is folded: its first sentence, or its
/// heading, between 40 and 120 UTF-16 units where it can be.
pub fn thought_gist(text: &str) -> String {
    let lines: Vec<&str> = utf16_prefix(text, GIST_READ)
        .split('\n')
        .map(str::trim)
        .filter(|l| !l.is_empty() && !is_fence_or_rule(l))
        .collect();
    let first = if lines.len() > 1 && lines[0].ends_with(':') {
        format!("{} {}", bare(lines[0]), bare(lines[1]))
    } else {
        bare(lines.first().copied().unwrap_or(""))
    };
    let s = collapse_ws(&strip_inline_marks(&first)).trim().to_string();
    let c: Vec<char> = s.chars().collect();
    let mut at16 = 0;
    let mut cut: Option<usize> = None;
    for k in 0..c.len() {
        let here = at16;
        at16 += c[k].len_utf16();
        if !matches!(c[k], '.' | '!' | '?') {
            continue;
        }
        let spaces = c[k + 1..].iter().take_while(|x| x.is_whitespace()).count();
        let next = c.get(k + 1 + spaces);
        if spaces == 0 || !matches!(next, Some(n) if n.is_ascii_uppercase() || matches!(n, '"' | '\'' | '(' | '[')) {
            continue;
        }
        if here < GIST_LEAST || (c[k] == '.' && ends_in_short_form(&c[..k])) {
            continue;
        }
        cut = Some(k + 1);
        break;
    }
    let s: String = match cut {
        Some(end) => c[..end].iter().collect(),
        None => s,
    };
    if utf16_len(&s) <= GIST_MOST {
        return s;
    }
    format!("{}…", utf16_prefix(&s, GIST_MOST - 1).trim_end())
}

/// Whether a swarm board post is long enough to be folded to its gist.
pub fn post_folds(text: &str) -> bool {
    utf16_len(text) > POST_FOLD_CHARS || text.split('\n').count() > POST_FOLD_LINES
}

/// "Claude Fable 5.2" -> "Fable 5.2", "Default (recommended)" -> "Default".
pub fn short_model(name: &str) -> String {
    let mut s = name;
    if let Some(rest) = s.strip_prefix("Claude") {
        let trimmed = rest.trim_start();
        if trimmed.len() < rest.len() {
            s = trimmed;
        }
    }
    let mut out = s.to_string();
    let end = s.trim_end();
    if end.ends_with(')') {
        let close = end.len() - 1;
        if let Some(open) = s[..close].find('(').filter(|&o| !s[o..close].contains('\n')) {
            out = s[..open].trim_end().to_string();
        }
    }
    if out.is_empty() { name.to_string() } else { out }
}

/// A model listed as `provider/Name` shows as the name, under its provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelLabel {
    pub group: String,
    pub label: String,
}

pub fn model_label(value: &str, name: &str) -> ModelLabel {
    let text = if name.is_empty() { value } else { name };
    let provider = match value.find('/') {
        Some(cut) if cut > 0 => &value[..cut],
        _ => "",
    };
    if !provider.is_empty() && text.len() > provider.len() + 1 && text.starts_with(provider) && text[provider.len()..].starts_with('/') {
        return ModelLabel { group: provider.into(), label: text[provider.len() + 1..].into() };
    }
    ModelLabel { group: String::new(), label: text.into() }
}

/// The modes a plan can be approved into: where the session was before it planned, then the two any session may take.
pub fn plan_exits(resume_mode: &str) -> Vec<String> {
    let mut modes: Vec<String> = Vec::new();
    for m in [resume_mode, "acceptEdits", "default"] {
        if !m.is_empty() && m != "plan" && !modes.iter().any(|x| x == m) {
            modes.push(m.to_string());
        }
    }
    modes
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum StepStatus {
    #[default]
    Pending,
    InProgress,
    Done,
    Failed,
    Skipped,
}

impl StepStatus {
    /// `chat.js` `normalizeStepStatus`.
    pub fn parse(raw: &str) -> Self {
        match raw.to_lowercase().as_str() {
            "in_progress" | "inprogress" => StepStatus::InProgress,
            "done" | "completed" => StepStatus::Done,
            "failed" | "error" => StepStatus::Failed,
            "skipped" | "cancelled" | "canceled" => StepStatus::Skipped,
            _ => StepStatus::Pending,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Step {
    /// The task id for steps made by `TaskCreate`; empty for a list given whole.
    pub id: String,
    pub title: String,
    pub active_form: String,
    pub status: StepStatus,
}

/// The part of a checklist shown, centred on the step at work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepWindow {
    pub start: usize,
    pub end: usize,
    pub earlier_count: usize,
    pub more_count: usize,
}

pub fn step_window(items: &[Step], max_visible: usize) -> StepWindow {
    if items.len() <= max_visible {
        return StepWindow { start: 0, end: items.len(), earlier_count: 0, more_count: 0 };
    }
    let find = |s: StepStatus| items.iter().position(|x| x.status == s);
    let anchor = find(StepStatus::InProgress)
        .or_else(|| find(StepStatus::Failed))
        .or_else(|| find(StepStatus::Pending))
        .unwrap_or(items.len() - 1);
    let mut start = anchor.saturating_sub(max_visible / 2);
    if start + max_visible > items.len() {
        start = items.len() - max_visible;
    }
    StepWindow { start, end: start + max_visible, earlier_count: start, more_count: items.len() - (start + max_visible) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_gist_of_a_thought_is_its_first_sentence_short_and_without_markup() {
        let cases = [
            ("Verifying the pull request `TrainerRoadWeb#63059` is green. Then the merge state.", "Verifying the pull request TrainerRoadWeb#63059 is green."),
            ("**Checking the build**\n\nThe build on SQL Server is ready.", "Checking the build"),
            ("  \n\nFirst real line here\nsecond line", "First real line here"),
            ("The file is v1.2.3 of e.g. the reader, as used. Next.", "The file is v1.2.3 of e.g. the reader, as used."),
            ("1. Check the build on the server\n2. Merge it", "Check the build on the server"),
            ("- Reading the deploy log now\n- then the tests", "Reading the deploy log now"),
            ("> Comparing the old reader vs. The new one for the U.S. Navy files. Done.", "Comparing the old reader vs. The new one for the U.S. Navy files."),
            ("Okay. The build is green and the merge can go ahead. Next the deploy.", "Okay. The build is green and the merge can go ahead."),
            ("That timed out. A narrower window should come back. Trying half an hour.", "That timed out. A narrower window should come back."),
            ("Initial thoughts:\nThe review found two blockers. Both are fixed.", "Initial thoughts: The review found two blockers."),
            ("What is left:\n- The deploy has not settled on two of the workers", "What is left: The deploy has not settled on two of the workers"),
            ("Let me check:\n\n```\nnpm test\n```\n", "Let me check: npm test"),
            ("```json\n{ \"a\": 1 }\n```\nThe settings file is small.", "{ \"a\": 1 }"),
            ("---\nReading the settings file\n---", "Reading the settings file"),
            ("*Weighing the two fixes*\n\nThe first is smaller.", "Weighing the two fixes"),
            ("__Plan__\nfailed_parse_closes_the_file is the test to write", "Plan"),
            ("The test failed_parse_closes_the_file is the one to write first", "The test failed_parse_closes_the_file is the one to write first"),
            ("", ""),
        ];
        for (text, gist) in cases {
            assert_eq!(thought_gist(text), gist, "{text:?}");
        }
        assert_eq!(thought_gist(&format!("{}😀😀😀", "a".repeat(118))), format!("{}…", "a".repeat(118)));
        let long = thought_gist(&"word ".repeat(80));
        assert!(utf16_len(&long) <= 120 && long.ends_with('…'), "{long}");
    }

    #[test]
    fn a_long_post_is_folded_and_a_short_one_is_whole() {
        assert!(!post_folds("on it"));
        assert!(!post_folds(&"x".repeat(700)));
        assert!(post_folds(&"x".repeat(701)));
        assert!(!post_folds(&vec!["line"; 12].join("\n")));
        assert!(post_folds(&vec!["line"; 13].join("\n")));
    }

    #[test]
    fn a_model_shows_by_the_part_of_its_name_that_tells_it_apart() {
        assert_eq!(short_model("Claude Fable 5.2"), "Fable 5.2");
        assert_eq!(short_model("Default (recommended)"), "Default");
        assert_eq!(short_model("Haiku"), "Haiku");
        assert_eq!(short_model("Claude"), "Claude");
        assert_eq!(short_model("claude-opus-5-5"), "claude-opus-5-5");
        assert_eq!(short_model("(all)"), "(all)");
    }

    #[test]
    fn a_model_listed_as_provider_name_shows_under_its_provider() {
        let l = |g: &str, t: &str| ModelLabel { group: g.into(), label: t.into() };
        assert_eq!(model_label("swift/swift-1.5", "swift/Swift 1.5 (ultimac)"), l("swift", "Swift 1.5 (ultimac)"));
        assert_eq!(model_label("opencode-go/kimi-k3", "opencode-go/Kimi K3"), l("opencode-go", "Kimi K3"));
        assert_eq!(model_label("fable", "Claude Fable 5.2"), l("", "Claude Fable 5.2"));
        assert_eq!(model_label("swift/swift-1.5", "Swift 1.5"), l("", "Swift 1.5"));
        assert_eq!(model_label("swift/swift-1.5", "swift/"), l("", "swift/"));
        assert_eq!(model_label("/odd", "/odd"), l("", "/odd"));
        assert_eq!(model_label("opencode/big-pickle", ""), l("opencode", "big-pickle"));
        assert_eq!(model_label("haiku", ""), l("", "haiku"));
    }

    #[test]
    fn a_plan_is_approved_into_the_mode_it_left_or_one_any_session_may_take() {
        assert_eq!(plan_exits("bypassPermissions"), ["bypassPermissions", "acceptEdits", "default"]);
        assert_eq!(plan_exits("acceptEdits"), ["acceptEdits", "default"]);
        assert_eq!(plan_exits("default"), ["default", "acceptEdits"]);
        assert_eq!(plan_exits(""), ["acceptEdits", "default"]);
        assert_eq!(plan_exits("plan"), ["acceptEdits", "default"]);
    }

    #[test]
    fn the_step_window_centres_on_the_step_at_work() {
        let steps = |statuses: &[StepStatus]| statuses.iter().map(|&status| Step { status, ..Step::default() }).collect::<Vec<_>>();
        use StepStatus::*;
        let short = steps(&[Done, Pending]);
        assert_eq!(step_window(&short, 7), StepWindow { start: 0, end: 2, earlier_count: 0, more_count: 0 });
        let mut nine = steps(&[Done, Pending, Pending, Pending, InProgress, Pending, Pending, Pending, Pending]);
        assert_eq!(step_window(&nine, 7), StepWindow { start: 1, end: 8, earlier_count: 1, more_count: 1 });
        nine[4].status = Done;
        nine[8].status = Failed;
        assert_eq!(step_window(&nine, 7), StepWindow { start: 2, end: 9, earlier_count: 2, more_count: 0 });
        let all_done = steps(&[Done; 9]);
        assert_eq!(step_window(&all_done, 7).start, 2);
        let first = steps(&[InProgress, Pending, Pending, Pending, Pending, Pending, Pending, Pending]);
        assert_eq!(step_window(&first, 7), StepWindow { start: 0, end: 7, earlier_count: 0, more_count: 1 });
        assert_eq!(StepStatus::parse("Completed"), Done);
        assert_eq!(StepStatus::parse("canceled"), Skipped);
        assert_eq!(StepStatus::parse("whatever"), Pending);
    }
}
