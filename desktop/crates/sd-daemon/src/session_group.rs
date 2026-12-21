//! Named, collapsible sets of sessions in the list (`SessionGroup.cs`). Members are session ids (the
//! CLI's own id, which survives a restart), or a host id for a session that has not reported one
//! yet. Ungrouped sessions sort above every group.

use sd_protocol::SessionGroup;

use crate::session_row::SessionRow;

/// Stamp every row with its group. A row whose key changed since the last pass (a /resume or /clear
/// inside the session, a fresh session learning its id, a restart that came back under another id)
/// takes its membership to the new key. Returns whether any membership was rewritten.
pub fn apply<'a>(groups: &mut [SessionGroup], rows: impl IntoIterator<Item = &'a mut SessionRow>) -> bool {
    let mut moved = false;
    for row in rows {
        let key = row.group_key();
        let was = if row.grouped_as.is_empty() { row.host_group_key() } else { row.grouped_as.clone() };
        if was != key {
            for g in groups.iter_mut() {
                let Some(at) = g.members.iter().position(|m| *m == was) else {
                    continue;
                };
                if g.members.contains(&key) {
                    g.members.remove(at);
                } else {
                    g.members[at] = key.clone();
                }
                moved = true;
            }
        }
        let index = groups.iter().position(|g| g.members.contains(&key));
        match index {
            Some(i) => row.set_group(&groups[i].name, i as i32 + 1),
            None => row.set_group("", 0),
        };
        row.grouped_as = key;
    }
    moved
}

/// Drop the group `dragged` into the slot of `target`: dragging down lands it below that group,
/// dragging up lands it above. A drop with no group under it goes to the top when `to_top` (the
/// ungrouped rows), otherwise to the bottom. Returns whether the order changed.
pub fn reorder(groups: &mut Vec<SessionGroup>, dragged: &str, target: Option<&str>, to_top: bool) -> bool {
    let Some(from) = groups.iter().position(|g| g.name == dragged) else {
        return false;
    };
    if target == Some(dragged) {
        return false;
    }
    let to = match target {
        None => {
            if to_top {
                Some(0)
            } else {
                groups.len().checked_sub(1)
            }
        }
        Some(t) => groups.iter().position(|g| g.name == t),
    };
    let Some(to) = to else {
        return false;
    };
    if to == from {
        return false;
    }
    let g = groups.remove(from);
    groups.insert(to, g);
    true
}

/// The groups as `UpdateGroups` takes them: each a fresh copy, every one named, no name twice (rows
/// find their group by name).
pub fn normalize(groups: &[SessionGroup]) -> Result<Vec<SessionGroup>, String> {
    let copy: Vec<SessionGroup> = groups
        .iter()
        .map(|g| SessionGroup { name: g.name.clone(), collapsed: g.collapsed, members: g.members.clone(), unknown: g.unknown.clone() })
        .collect();
    if copy.iter().any(|g| g.name.trim().is_empty()) {
        return Err("Every group needs a name.".into());
    }
    let mut names: Vec<&str> = copy.iter().map(|g| g.name.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    if names.len() != copy.len() {
        return Err("Group names must be unique.".into());
    }
    Ok(copy)
}

#[cfg(test)]
mod tests {
    use chrono::{DateTime, Local, TimeZone, Utc};
    use sd_host::HostRecord;

    use super::*;
    use crate::session_row::culture_cmp;
    use crate::types::SessionInfo;

    fn at(h: u32, m: u32, s: u32) -> DateTime<Utc> {
        Local.with_ymd_and_hms(2026, 9, 25, h, m, s).unwrap().with_timezone(&Utc)
    }

    fn host(id: &str, session: &str, started: DateTime<Utc>, last_event: &str) -> HostRecord {
        HostRecord { id: id.into(), session_id: session.into(), started_at: started, last_event: last_event.into(), ..Default::default() }
    }

    fn idle(session: &str, status_at: DateTime<Utc>) -> SessionInfo {
        SessionInfo {
            session_id: session.into(),
            status: "idle".into(),
            status_updated_at: Some(status_at),
            updated_at: Some(status_at),
            kind: "interactive".into(),
            name: session.into(),
            ..Default::default()
        }
    }

    fn row(h: HostRecord, info: SessionInfo) -> SessionRow {
        SessionRow::new(h, info)
    }

    /// The grid's default sort: group, then state band, then name. Nothing time-based.
    fn order(rows: &[&SessionRow]) -> Vec<String> {
        let mut v: Vec<&SessionRow> = rows.to_vec();
        v.sort_by(|a, b| {
            a.group_order()
                .cmp(&b.group_order())
                .then(a.sort_priority().cmp(&b.sort_priority()))
                .then_with(|| culture_cmp(&a.name(), &b.name()))
        });
        v.iter().map(|r| r.live_session_id().to_string()).collect()
    }

    fn groups(spec: &[(&str, &[&str])]) -> Vec<SessionGroup> {
        spec.iter()
            .map(|(name, members)| SessionGroup { name: (*name).into(), members: members.iter().map(|m| (*m).to_string()).collect(), ..Default::default() })
            .collect()
    }

    fn names(groups: &[SessionGroup]) -> Vec<&str> {
        groups.iter().map(|g| g.name.as_str()).collect()
    }

    #[test]
    fn a_restart_keeps_each_row_in_its_place_within_its_group() {
        let mut gs = groups(&[("bz", &["s1", "s2", "s3"])]);
        let mut r1 = row(host("h1", "s1", at(9, 0, 0), ""), idle("s1", at(16, 40, 0)));
        let mut r2 = row(host("h2", "s2", at(9, 0, 0), ""), idle("s2", at(16, 30, 0)));
        let mut r3 = row(host("h3", "s3", at(9, 0, 0), ""), idle("s3", at(16, 20, 0)));
        apply(&mut gs, [&mut r1, &mut r2, &mut r3]);
        assert_eq!(order(&[&r1, &r2, &r3]), vec!["s1", "s2", "s3"]);

        let mut n3 = row(host("h3b", "s3", at(16, 59, 36), "SessionStart"), idle("s3", at(16, 59, 40)));
        let mut n1 = row(host("h1b", "s1", at(16, 59, 36), "SessionStart"), idle("s1", at(16, 59, 45)));
        n3.inherit(&r3.grouped_as.clone(), r3.last_changed(), None);
        n1.inherit(&r1.grouped_as.clone(), r1.last_changed(), None);
        apply(&mut gs, [&mut n1, &mut r2, &mut n3]);

        assert_eq!(order(&[&n3, &r2, &n1]), vec!["s1", "s2", "s3"]);
        for r in [&n1, &r2, &n3] {
            assert_eq!(r.group_name(), "bz");
        }
    }

    #[test]
    fn a_restarted_row_takes_its_own_time_once_it_takes_a_turn() {
        let old = row(host("h1", "s1", at(9, 0, 0), ""), idle("s1", at(16, 40, 0)));
        let mut r = row(host("h1b", "s1", at(16, 59, 36), "SessionStart"), idle("s1", at(16, 59, 45)));
        r.inherit(&old.grouped_as, old.last_changed(), None);
        assert_eq!(r.last_changed(), Some(at(16, 40, 0)));

        r.update(idle("s1", at(17, 0, 0)), Some(&host("h1b", "s1", at(16, 59, 36), "Notification")));
        assert_eq!(r.last_changed(), Some(at(16, 40, 0)));

        r.update(idle("s1", at(17, 5, 0)), Some(&host("h1b", "s1", at(16, 59, 36), "Stop")));
        assert_eq!(r.last_changed(), Some(at(17, 5, 0)));
    }

    #[test]
    fn a_host_that_has_worked_since_it_started_is_not_held_back() {
        let mut turned = row(host("h", "s", at(9, 0, 0), "Stop"), idle("s", at(16, 50, 0)));
        turned.hold(Some(at(8, 0, 0)));
        assert_eq!(turned.last_changed(), Some(at(16, 50, 0)));

        let mut since_start = row(host("h", "s", at(9, 0, 0), "SessionStart"), idle("s", at(16, 50, 0)));
        since_start.hold(Some(at(10, 0, 0)));
        assert_eq!(since_start.last_changed(), Some(at(16, 50, 0)));
    }

    #[test]
    fn a_resume_inside_a_session_moves_its_membership_to_the_new_conversation() {
        let mut gs = groups(&[("side", &["fresh"])]);
        let mut r = row(host("h1", "fresh", at(9, 0, 0), ""), idle("fresh", at(9, 1, 0)));
        apply(&mut gs, [&mut r]);
        assert_eq!(r.group_name(), "side");

        r.update(idle("resumed", at(9, 5, 0)), Some(&host("h1", "resumed", at(9, 0, 0), "SessionStart")));
        assert!(apply(&mut gs, [&mut r]));
        assert_eq!(gs[0].members, vec!["resumed"]);
        assert_eq!(r.group_name(), "side");

        let mut after_relaunch = row(host("h1", "resumed", at(9, 0, 0), ""), idle("resumed", at(9, 5, 0)));
        apply(&mut gs, [&mut after_relaunch]);
        assert_eq!(after_relaunch.group_name(), "side");
    }

    #[test]
    fn a_host_record_that_learns_its_session_updates_the_row() {
        let first = host("h1", "", at(9, 0, 0), "");
        let mut r = row(first.clone(), SessionRow::placeholder(&first));
        assert_eq!(r.group_key(), "h1");
        let learned = host("h1", "thread-1", at(9, 0, 0), "SessionStart");
        r.update(SessionRow::placeholder(&learned), Some(&learned));
        assert_eq!(r.group_key(), "thread-1");
        assert_eq!(r.host().session_id, "thread-1");
    }

    #[test]
    fn a_row_is_grouped_by_the_conversation_its_restart_will_resume() {
        let r = row(host("h1", "stale", at(9, 0, 0), ""), idle("live", at(9, 5, 0)));
        assert_eq!(r.live_session_id(), "live");
        assert_eq!(r.group_key(), r.live_session_id());
    }

    #[test]
    fn a_row_grouped_under_its_host_records_id_keeps_its_group_after_the_upgrade() {
        let mut gs = groups(&[("side", &["stale"])]);
        let mut r = row(host("h1", "stale", at(9, 0, 0), ""), idle("live", at(9, 5, 0)));
        apply(&mut gs, [&mut r]);
        assert_eq!(r.group_name(), "side");
        assert_eq!(gs[0].members, vec!["live"]);
    }

    #[test]
    fn a_restarted_session_that_comes_back_under_another_id_keeps_its_group() {
        let mut gs = groups(&[("tr", &["s1"])]);
        let mut old = row(host("h1", "s1", at(9, 0, 0), ""), idle("s1", at(16, 40, 0)));
        apply(&mut gs, [&mut old]);

        let mut next = row(host("h1b", "s1-forked", at(16, 59, 36), "SessionStart"), idle("s1-forked", at(16, 59, 40)));
        next.inherit(&old.grouped_as, old.last_changed(), None);
        apply(&mut gs, [&mut next]);
        assert_eq!(next.group_name(), "tr");
        assert_eq!(gs[0].members, vec!["s1-forked"]);
    }

    #[test]
    fn a_resumed_or_adopted_session_rejoins_its_group_by_session_id() {
        let mut gs = groups(&[("bz", &["s1"]), ("tr", &["s2"])]);
        let mut resumed = row(host("new-host", "s2", at(17, 0, 0), "SessionStart"), idle("s2", at(17, 0, 5)));
        apply(&mut gs, [&mut resumed]);
        assert_eq!(resumed.group_name(), "tr");
        assert_eq!(resumed.group_order(), 2);
    }

    #[test]
    fn applying_groups_never_reorders_renames_or_expands_them() {
        let mut gs = groups(&[("bz", &["s1"]), ("side", &["s2"]), ("spacer", &["s3"]), ("tr", &["s4"])]);
        gs[2].collapsed = true;
        let mut rows = [
            row(host("h4b", "s4", at(17, 0, 0), "SessionStart"), idle("s4", at(17, 0, 3))),
            row(host("h1", "s1", at(9, 0, 0), ""), idle("s1", at(9, 1, 0))),
            row(host("h3b", "s3", at(17, 0, 0), "SessionStart"), idle("s3", at(17, 0, 4))),
        ];
        rows[0].inherit("s4", Some(at(12, 0, 0)), None);
        rows[2].inherit("s3", Some(at(12, 0, 0)), None);
        apply(&mut gs, rows.iter_mut());
        assert_eq!(names(&gs), vec!["bz", "side", "spacer", "tr"]);
        assert_eq!(gs.iter().map(|g| g.collapsed).collect::<Vec<_>>(), vec![false, false, true, false]);
        assert_eq!(rows.iter().map(SessionRow::group_order).collect::<Vec<_>>(), vec![4, 1, 3]);
    }

    #[test]
    fn activity_never_moves_a_row_only_its_state_band_or_name_does() {
        let a = row(host("h1", "s1", at(9, 0, 0), ""), idle("s1", at(16, 40, 0)));
        let b = row(host("h2", "s2", at(9, 0, 0), ""), idle("s2", at(16, 30, 0)));
        let mut c = row(host("h3", "s3", at(9, 0, 0), ""), idle("s3", at(16, 20, 0)));
        assert_eq!(order(&[&c, &b, &a]), vec!["s1", "s2", "s3"]);

        c.update(idle("s3", at(17, 0, 0)), Some(&host("h3", "s3", at(9, 0, 0), "Stop")));
        assert_eq!(order(&[&c, &b, &a]), vec!["s1", "s2", "s3"]);
    }

    #[test]
    fn a_restarted_row_keeps_its_band_until_it_takes_a_turn() {
        let old = row(host("h1", "s1", at(9, 0, 0), ""), idle("s1", at(16, 40, 0)));
        assert_eq!(old.sort_priority(), 4);
        let busy = SessionInfo { status: "busy".into(), ..idle("s1", at(16, 59, 45)) };
        let mut r = row(host("h1b", "s1", at(16, 59, 36), "SessionStart"), busy.clone());
        r.inherit(&old.grouped_as, old.last_changed(), Some(old.sort_priority()));
        assert_eq!(r.sort_priority(), 4);

        r.update(busy, Some(&host("h1b", "s1", at(16, 59, 36), "PreToolUse")));
        assert_eq!(r.sort_priority(), 2);
    }

    #[test]
    fn dragging_a_group_down_lands_it_below_the_target_and_up_lands_it_above() {
        let mut gs = groups(&[("a", &["s1"]), ("b", &["s2"]), ("c", &["s3"]), ("d", &["s4"])]);
        assert!(reorder(&mut gs, "a", Some("c"), false));
        assert_eq!(names(&gs), vec!["b", "c", "a", "d"]);
        assert!(reorder(&mut gs, "d", Some("b"), false));
        assert_eq!(names(&gs), vec!["d", "b", "c", "a"]);
    }

    #[test]
    fn a_group_dropped_on_the_ungrouped_rows_goes_first_and_on_empty_space_last() {
        let mut gs = groups(&[("a", &["s1"]), ("b", &["s2"]), ("c", &["s3"])]);
        assert!(reorder(&mut gs, "c", None, true));
        assert_eq!(names(&gs), vec!["c", "a", "b"]);
        assert!(reorder(&mut gs, "c", None, false));
        assert_eq!(names(&gs), vec!["a", "b", "c"]);
        assert!(!reorder(&mut gs, "c", Some("c"), false));
        assert!(!reorder(&mut gs, "zz", Some("a"), false));
        assert_eq!(names(&gs), vec!["a", "b", "c"]);
    }

    #[test]
    fn a_reordered_group_stamps_its_rows_with_the_new_position() {
        let mut gs = groups(&[("a", &["s1"]), ("b", &["s2"])]);
        let mut r1 = row(host("h1", "s1", at(9, 0, 0), ""), idle("s1", at(9, 1, 0)));
        let mut r2 = row(host("h2", "s2", at(9, 0, 0), ""), idle("s2", at(9, 1, 0)));
        apply(&mut gs, [&mut r1, &mut r2]);
        assert_eq!(order(&[&r2, &r1]), vec!["s1", "s2"]);
        reorder(&mut gs, "b", Some("a"), false);
        apply(&mut gs, [&mut r1, &mut r2]);
        assert_eq!(order(&[&r2, &r1]), vec!["s2", "s1"]);
    }

    #[test]
    fn update_groups_needs_a_name_on_each_and_no_name_twice() {
        assert_eq!(normalize(&groups(&[("a", &[]), ("  ", &[])])).unwrap_err(), "Every group needs a name.");
        assert_eq!(normalize(&groups(&[("a", &[]), ("a", &[])])).unwrap_err(), "Group names must be unique.");
        assert_eq!(names(&normalize(&groups(&[("b", &["s"]), ("A", &[]), ("a", &[])])).unwrap()), vec!["b", "A", "a"]);
    }
}
