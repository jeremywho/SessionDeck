//! What the bars above the message box say: the goal, the step checklist, context use and rate limits.

use crate::gist::{Step, StepStatus};
use crate::model::Steps;
use crate::wire::{Goal, RateLimits, Usage};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarTone {
    Ok,
    Warn,
    Bad,
    Info,
    Muted,
    Active,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalStatusInfo {
    pub label: String,
    pub tone: BarTone,
    pub can_resume: bool,
    pub can_pause: bool,
}

pub fn goal_status_info(status: &str) -> GoalStatusInfo {
    let info = |label: &str, tone, can_resume, can_pause| GoalStatusInfo { label: label.into(), tone, can_resume, can_pause };
    match status {
        "active" => info("Active", BarTone::Ok, false, true),
        "paused" => info("Paused", BarTone::Warn, true, false),
        "blocked" => info("Blocked", BarTone::Bad, true, false),
        "usageLimited" => info("Usage limited", BarTone::Warn, true, false),
        "budgetLimited" => info("Budget limited", BarTone::Warn, true, false),
        "complete" => info("Complete", BarTone::Ok, false, false),
        "" => info("Goal", BarTone::Muted, false, false),
        other => info(other, BarTone::Muted, false, false),
    }
}

/// `x.toFixed(1)` for the positive numbers these are.
fn fixed1(x: f64) -> String {
    format!("{:.1}", (x * 10.0).round() / 10.0)
}

pub fn format_tokens(n: f64) -> String {
    if !n.is_finite() || n <= 0.0 {
        return String::new();
    }
    if n >= 1e9 {
        format!("{}B", fixed1(n / 1e9))
    } else if n >= 1e6 {
        format!("{}M", fixed1(n / 1e6))
    } else if n >= 1e3 {
        format!("{}k", (n / 1e3).round())
    } else {
        format!("{}", n.round())
    }
}

pub fn format_duration(seconds: f64) -> String {
    if !seconds.is_finite() || seconds <= 0.0 {
        return String::new();
    }
    let total_min = (seconds / 60.0).floor() as i64;
    if total_min < 1 {
        return format!("{}s", seconds.round());
    }
    if total_min < 60 {
        return format!("{total_min}m");
    }
    let (hours, mins) = (total_min / 60, total_min % 60);
    if hours >= 24 || mins == 0 { format!("{hours}h") } else { format!("{hours}h {mins}m") }
}

pub fn format_goal_meta(goal: &Goal) -> String {
    let mut parts = Vec::new();
    let used = format_tokens(goal.tokens_used);
    let budget = goal.token_budget.map(format_tokens).unwrap_or_default();
    if !used.is_empty() && !budget.is_empty() {
        parts.push(format!("{used} / {budget} tokens"));
    } else if !used.is_empty() {
        parts.push(format!("{used} tokens"));
    }
    let dur = format_duration(goal.time_used_seconds);
    if !dur.is_empty() {
        parts.push(dur);
    }
    parts.join(" · ")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepsSummary {
    pub total: usize,
    pub done: usize,
    pub in_progress: usize,
    pub failed: usize,
    pub skipped: usize,
    pub pending: usize,
    pub finished: bool,
    /// A finished list hides once the turn is over, unless a step failed.
    pub visible: bool,
    pub badge: String,
    pub headline: String,
    pub tone: BarTone,
}

pub fn steps_summary(steps: Option<&Steps>, busy: bool) -> Option<StepsSummary> {
    let items: &[Step] = &steps?.items;
    let first = items.first()?;
    let count = |s: StepStatus| items.iter().filter(|x| x.status == s).count();
    let (done, in_progress, failed, skipped, pending) =
        (count(StepStatus::Done), count(StepStatus::InProgress), count(StepStatus::Failed), count(StepStatus::Skipped), count(StepStatus::Pending));
    let total = items.len();
    let finished = pending == 0 && in_progress == 0;
    let mut parts = vec![format!("{done}/{total} steps")];
    if failed > 0 {
        parts.push(format!("{failed} failed"));
    }
    if skipped > 0 {
        parts.push(format!("{skipped} skipped"));
    }
    let find = |s: StepStatus| items.iter().find(|x| x.status == s);
    let headline = if let Some(cur) = find(StepStatus::InProgress) {
        if cur.active_form.is_empty() { cur.title.clone() } else { cur.active_form.clone() }
    } else if failed > 0 {
        find(StepStatus::Failed).map_or_else(|| "Step failed".into(), |s| s.title.clone())
    } else if finished {
        "All steps complete".into()
    } else {
        find(StepStatus::Pending).unwrap_or(first).title.clone()
    };
    let tone = if failed > 0 {
        BarTone::Bad
    } else if finished {
        BarTone::Ok
    } else if in_progress > 0 {
        BarTone::Active
    } else {
        BarTone::Muted
    };
    Some(StepsSummary { total, done, in_progress, failed, skipped, pending, finished, visible: !finished || busy || failed > 0, badge: parts.join(" · "), headline, tone })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pill {
    pub text: String,
    pub title: String,
    pub tone: BarTone,
}

pub fn format_context_pill(usage: Option<&Usage>) -> Option<Pill> {
    let u = usage.filter(|u| u.context_tokens > 0.0)?;
    let used = format_tokens(u.context_tokens);
    if u.context_window > 0.0 {
        let pct = ((u.context_tokens * 100.0 / u.context_window).round()).min(100.0) as i64;
        let tone = if pct >= 90 {
            BarTone::Bad
        } else if pct >= 75 {
            BarTone::Warn
        } else {
            BarTone::Muted
        };
        let mut parts = vec![format!("Context: {pct}% ({used} / {})", format_tokens(u.context_window))];
        if u.cached_input_tokens > 0.0 {
            parts.push(format!("Cached: {}", format_tokens(u.cached_input_tokens)));
        }
        if u.total_tokens > 0.0 {
            parts.push(format!("Session total: {}", format_tokens(u.total_tokens)));
        }
        return Some(Pill { text: format!("{pct}% ctx"), title: parts.join(" · "), tone });
    }
    Some(Pill { text: format!("{used} ctx"), title: format!("Context tokens: {used}"), tone: BarTone::Muted })
}

pub fn format_window_span(mins: f64) -> String {
    if !mins.is_finite() || mins <= 0.0 {
        return String::new();
    }
    let m = mins as i64;
    if mins.fract() == 0.0 && m >= 1440 && m % 1440 == 0 {
        format!("{}d", m / 1440)
    } else if mins.fract() == 0.0 && m >= 60 && m % 60 == 0 {
        format!("{}h", m / 60)
    } else {
        format!("{}m", crate::js::js_number(mins))
    }
}

/// The rate-limit pill. `reset_time` words a reset instant (seconds since the epoch) as a local clock time.
pub fn format_rate_limits_pill(rl: Option<&RateLimits>, reset_time: impl Fn(f64) -> String) -> Option<Pill> {
    let rl = rl?;
    let mut windows: Vec<(i64, String, f64)> = Vec::new();
    for w in [rl.primary.as_ref(), rl.secondary.as_ref()].into_iter().flatten() {
        let Some(used) = w.used_percent else { continue };
        let pct = used.round().clamp(0.0, 100.0) as i64;
        let span = format_window_span(w.window_duration_mins);
        let span = if !span.is_empty() {
            span
        } else if windows.is_empty() {
            "5h".into()
        } else {
            "7d".into()
        };
        windows.push((pct, span, w.resets_at));
    }
    let first = windows.first()?;
    let top = windows.iter().fold(first, |best, w| if w.0 > best.0 { w } else { best });
    let tone = if top.0 >= 90 {
        BarTone::Bad
    } else if top.0 >= 75 {
        BarTone::Warn
    } else {
        BarTone::Muted
    };
    let title = windows
        .iter()
        .map(|(pct, span, resets)| {
            let reset = if *resets > 0.0 { format!(" (resets {})", reset_time(*resets)) } else { String::new() };
            format!("{span}: {pct}% used{reset}")
        })
        .collect::<Vec<_>>()
        .join(" · ");
    let lead = if rl.limit_name.is_empty() { String::new() } else { format!("{} — ", rl.limit_name) };
    Some(Pill { text: format!("{} {}%", top.1, top.0), title: format!("{lead}{title}"), tone })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::RateWindow;

    #[test]
    fn goal_states_and_meta_read_cleanly() {
        assert_eq!(goal_status_info("paused"), GoalStatusInfo { label: "Paused".into(), tone: BarTone::Warn, can_resume: true, can_pause: false });
        assert_eq!(goal_status_info("active"), GoalStatusInfo { label: "Active".into(), tone: BarTone::Ok, can_resume: false, can_pause: true });
        assert_eq!(goal_status_info("blocked").tone, BarTone::Bad);
        assert!(!goal_status_info("complete").can_resume);
        assert_eq!(goal_status_info("mystery").label, "mystery");
        let g = |used: f64, budget: Option<f64>, secs: f64| Goal { tokens_used: used, token_budget: budget, time_used_seconds: secs, ..Default::default() };
        assert_eq!(format_goal_meta(&g(48_436_545.0, None, 366_186.0)), "48.4M tokens · 101h");
        assert_eq!(format_goal_meta(&g(1_200_000.0, Some(5_000_000.0), 5400.0)), "1.2M / 5.0M tokens · 1h 30m");
        assert_eq!(format_tokens(1_250_000.0), "1.3M");
        assert_eq!(format_tokens(1500.0), "2k");
        assert_eq!(format_duration(30.0), "30s");
    }

    #[test]
    fn context_and_rate_limit_pills_say_how_full_they_are() {
        let u = Usage { context_tokens: 160_000.0, context_window: 200_000.0, total_tokens: 320_000.0, cached_input_tokens: 90_000.0, ..Default::default() };
        let ctx = format_context_pill(Some(&u)).unwrap();
        assert_eq!((ctx.text.as_str(), ctx.tone), ("80% ctx", BarTone::Warn));
        assert_eq!(ctx.title, "Context: 80% (160k / 200k) · Cached: 90k · Session total: 320k");
        assert_eq!(format_context_pill(None), None);
        let w = |pct: f64, mins: f64| Some(RateWindow { used_percent: Some(pct), window_duration_mins: mins, resets_at: 0.0 });
        let rl = RateLimits { limit_name: "Codex".into(), primary: w(92.0, 300.0), secondary: w(40.0, 10080.0), ..Default::default() };
        let pill = format_rate_limits_pill(Some(&rl), |_| String::new()).unwrap();
        assert_eq!((pill.text.as_str(), pill.tone), ("5h 92%", BarTone::Bad));
        assert_eq!(pill.title, "Codex — 5h: 92% used · 7d: 40% used");
        let unnamed = RateLimits { primary: w(10.0, 0.0), secondary: w(80.0, 0.0), ..Default::default() };
        assert_eq!(format_rate_limits_pill(Some(&unnamed), |_| String::new()).unwrap().text, "7d 80%");
    }
}
