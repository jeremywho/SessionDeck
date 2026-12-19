use sd_deck::{DeckColumn, DeckHost, DeckLayout, DeckModel, DeckTab, DropSide, GroupId};

#[derive(Debug, Clone)]
struct Tab {
    host: DeckHost,
}

impl DeckTab for Tab {
    type Host = DeckHost;

    fn host(&self) -> &DeckHost {
        &self.host
    }
}

fn tab(host: DeckHost) -> Tab {
    Tab { host }
}

fn h(id: &str) -> DeckHost {
    DeckHost::new(id, format!("s-{id}"))
}

fn hs(id: &str, session: &str) -> DeckHost {
    DeckHost::new(id, session)
}

fn new_model() -> DeckModel<Tab> {
    DeckModel::new()
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn col(hosts: &[&str], sessions: &[&str], active: &str, fraction: f64) -> DeckColumn {
    DeckColumn { hosts: strings(hosts), sessions: strings(sessions), active: active.into(), fraction, ..Default::default() }
}

/// Three columns as Jeremy arranges them: widths .5/.3/.2, a shown tab in each, focus on the middle one.
fn three_columns() -> DeckLayout {
    DeckLayout {
        focused: 1,
        columns: vec![
            col(&["a", "b", "c"], &["s-a", "s-b", "s-c"], "b", 0.5),
            col(&["d", "e"], &["s-d", "s-e"], "e", 0.3),
            col(&["f"], &["s-f"], "f", 0.2),
        ],
        ..Default::default()
    }
}

const ALL_IDS: [&str; 6] = ["a", "b", "c", "d", "e", "f"];

fn all_hosts() -> Vec<DeckHost> {
    ALL_IDS.iter().map(|id| h(id)).collect()
}

fn resumed_hosts<'a>(ids: impl IntoIterator<Item = &'a str>) -> Vec<DeckHost> {
    ids.into_iter().map(|id| hs(&format!("{id}2"), &format!("s-{id}"))).collect()
}

fn arranged() -> (DeckModel<Tab>, Vec<DeckHost>) {
    let hosts = all_hosts();
    let mut m = new_model();
    m.restore(&three_columns(), &hosts, tab);
    (m, hosts)
}

fn fmt2(f: f64) -> String {
    format!("{:.2}", (f * 100.0).round() / 100.0)
}

/// Columns as "a b* c | d e* | f*" (a spacer is "_"), then the focused column and the widths.
fn describe(m: &DeckModel<Tab>) -> String {
    let cols: Vec<String> = m
        .groups()
        .iter()
        .map(|g| {
            let body = if g.is_pr_pane() {
                "PR".to_string()
            } else if g.is_spacer() {
                "_".to_string()
            } else {
                g.tabs()
                    .iter()
                    .map(|t| format!("{}{}", t.host.id, if g.is_active(&t.host.id) { "*" } else { "" }))
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            format!("{}{}", if g.is_unpinned() { "~" } else { "" }, body)
        })
        .collect();
    let fracs: Vec<String> = m.groups().iter().map(|g| fmt2(g.fraction())).collect();
    format!("{} @{} {}", cols.join(" | "), m.focused(), fracs.join("/"))
}

const ORIGINAL: &str = "a b* c | d e* | f* @1 0.50/0.30/0.20";

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Every whole-word occurrence of each id renamed to id + "2" (the C# test's `\bid\b` regex).
fn renamed(layout: &str, ids: &[&str]) -> String {
    let mut out = layout.to_string();
    for id in ids {
        let mut next = String::new();
        let mut word = String::new();
        for c in out.chars().chain(std::iter::once('\0')) {
            if is_word(c) {
                word.push(c);
                continue;
            }
            if !word.is_empty() {
                next.push_str(&word);
                if word == *id {
                    next.push('2');
                }
                word.clear();
            }
            if c != '\0' {
                next.push(c);
            }
        }
        out = next;
    }
    out
}

fn restart(m: &mut DeckModel<Tab>, id: &str) {
    m.replace_host(id, hs(&format!("{id}2"), &format!("s-{id}")), tab);
}

fn snap(m: &DeckModel<Tab>) -> DeckLayout {
    m.snapshot(|h| h.session_id.clone(), |_| true)
}

fn ids(m: &DeckModel<Tab>, group: usize) -> Vec<String> {
    m.groups()[group].tabs().iter().map(|t| t.host.id.clone()).collect()
}

fn gidx(m: &DeckModel<Tab>, id: GroupId) -> usize {
    m.index_of_group(id).expect("the column is still there")
}

fn permutations(items: &[&'static str]) -> Vec<Vec<&'static str>> {
    if items.len() <= 1 {
        return vec![items.to_vec()];
    }
    let mut all = Vec::new();
    for i in 0..items.len() {
        let rest: Vec<&str> = items.iter().enumerate().filter(|&(j, _)| j != i).map(|(_, s)| *s).collect();
        for mut tail in permutations(&rest) {
            tail.insert(0, items[i]);
            all.push(tail);
        }
    }
    all
}

#[test]
fn restore_rebuilds_the_columns_as_saved() {
    assert_eq!(ORIGINAL, describe(&arranged().0));
}

#[test]
fn restarting_a_tab_in_every_column_keeps_each_where_it_was() {
    let (mut m, _) = arranged();
    restart(&mut m, "b");
    restart(&mut m, "e");
    restart(&mut m, "f");
    assert_eq!(renamed(ORIGINAL, &["b", "e", "f"]), describe(&m));
}

#[test]
fn restarting_the_last_tab_of_a_column_keeps_the_column() {
    let (mut m, _) = arranged();
    restart(&mut m, "f");
    assert_eq!(renamed(ORIGINAL, &["f"]), describe(&m));
}

#[test]
fn restarting_every_tab_of_a_column_keeps_the_column_its_order_and_its_shown_tab() {
    let (mut m, _) = arranged();
    restart(&mut m, "a");
    restart(&mut m, "b");
    restart(&mut m, "c");
    assert_eq!(renamed(ORIGINAL, &["a", "b", "c"]), describe(&m));
}

/// Twelve restarts were fired at once on 2026-09-25 and finished in whatever order their hosts
/// exited. Every completion order of every tab must leave the same layout.
#[test]
fn concurrent_restarts_finishing_in_any_order_leave_every_tab_in_its_slot() {
    let orders = permutations(&ALL_IDS);
    assert_eq!(orders.len(), 720);
    for order in orders {
        let (mut m, _) = arranged();
        for id in order {
            restart(&mut m, id);
        }
        assert_eq!(renamed(ORIGINAL, &ALL_IDS), describe(&m));
    }
}

#[test]
fn a_restart_finishing_after_its_tab_was_moved_lands_where_the_tab_is_now() {
    let (mut m, _) = arranged();
    assert!(m.move_to("a", 2, 0));
    m.set_focused(0);
    let moved = describe(&m);
    restart(&mut m, "a");
    restart(&mut m, "d");
    assert_eq!(renamed(&moved, &["a", "d"]), describe(&m));
}

#[test]
fn a_restarted_layout_saves_the_new_host_in_the_old_slot() {
    let (mut m, _) = arranged();
    restart(&mut m, "e");
    let saved = snap(&m);
    assert_eq!(strings(&["d", "e2"]), saved.columns[1].hosts);
    assert_eq!(strings(&["s-d", "s-e"]), saved.columns[1].sessions);
    assert_eq!("e2", saved.columns[1].active);
    assert_eq!(1, saved.focused);
}

#[test]
fn restarting_a_session_whose_tab_is_closed_opens_no_tab_and_keeps_its_way_back() {
    let (mut m, _) = arranged();
    m.close("b");
    let closed = describe(&m);
    assert!(m.replace_host("b", hs("b2", "s-b"), tab).is_none());
    assert_eq!(closed, describe(&m));
    assert!(m.is_closed("b2"));
    m.add(tab(hs("b2", "s-b")), false);
    assert_eq!("b2", m.groups()[0].tabs()[1].host.id);
}

#[test]
fn a_closed_tab_reopens_in_its_column_at_its_index() {
    let (mut m, _) = arranged();
    let b = m.close("b").unwrap();
    m.set_focused(2);
    m.add(b, true);
    assert_eq!("a b* c | d e* | f* @0 0.50/0.30/0.20", describe(&m));
}

#[test]
fn a_tab_whose_column_is_gone_reopens_in_the_focused_column() {
    let (mut m, _) = arranged();
    let f = m.close("f").unwrap();
    m.set_focused(0);
    m.add(f, false);
    assert_eq!("a b* c f | d e* @0 0.50/0.50", describe(&m));
}

#[test]
fn closed_tabs_stay_closed_across_an_app_restart() {
    let (mut m, hosts) = arranged();
    m.close("c");
    let saved = snap(&m);

    let mut again = new_model();
    again.restore(&saved, &hosts, tab);
    assert_eq!("a b* | d e* | f* @1 0.50/0.30/0.20", describe(&again));
    assert!(again.is_closed("c"));
}

#[test]
fn a_closed_tab_reopens_in_its_slot_after_an_app_relaunch() {
    let (mut m, hosts) = arranged();
    m.close("b");
    let mut again = new_model();
    again.restore(&snap(&m), &hosts, tab);
    again.set_focused(2);
    again.add(tab(hosts.iter().find(|h| h.id == "b").unwrap().clone()), true);
    assert_eq!("a b* c | d e* | f* @0 0.50/0.30/0.20", describe(&again));
}

#[test]
fn a_closed_tab_reopens_in_its_slot_after_a_reboot_resume() {
    let (mut m, _) = arranged();
    m.close("d");
    let saved = snap(&m);
    let resumed = resumed_hosts(ALL_IDS);
    let mut after = new_model();
    after.restore(&saved, &resumed, tab);
    after.set_focused(0);
    after.add(tab(resumed.iter().find(|h| h.id == "d2").unwrap().clone()), false);
    assert_eq!("a2 b2* c2 | d2 e2* | f2* @0 0.50/0.30/0.20", describe(&after));
}

#[test]
fn a_closed_tab_of_a_host_that_ended_is_not_saved() {
    let (mut m, _) = arranged();
    m.close("c");
    let saved = m.snapshot(|h| h.session_id.clone(), |h| h.id != "c");
    assert!(saved.closed_hosts.is_empty());
}

#[test]
fn an_app_restart_keeps_columns_order_shown_tabs_focus_and_widths() {
    let (m, hosts) = arranged();
    let mut again = new_model();
    again.restore(&snap(&m), &hosts, tab);
    assert_eq!(ORIGINAL, describe(&again));
}

/// After a reboot every session comes back in a new host with a new id.
#[test]
fn a_reboot_resume_puts_every_session_back_in_its_slot() {
    let (mut m, _) = arranged();
    m.close("c");
    let saved = snap(&m);

    let resumed = resumed_hosts(ALL_IDS.iter().rev().copied());
    let mut after = new_model();
    after.restore(&saved, &resumed, tab);
    assert_eq!("a2 b2* | d2 e2* | f2* @1 0.50/0.30/0.20", describe(&after));
    assert!(after.is_closed("c2"));
}

#[test]
fn a_reboot_where_one_session_did_not_come_back_keeps_the_rest_in_place() {
    let saved = snap(&arranged().0);
    let resumed = resumed_hosts(ALL_IDS.iter().copied().filter(|&id| id != "f"));
    let mut after = new_model();
    after.restore(&saved, &resumed, tab);
    assert_eq!("a2 b2* c2 | d2 e2* @1 0.50/0.30", describe(&after));
}

#[test]
fn a_mix_of_surviving_and_resumed_hosts_all_find_their_slots() {
    let saved = snap(&arranged().0);
    let hosts = vec![h("a"), hs("b2", "s-b"), h("c"), hs("d2", "s-d"), h("e"), hs("f2", "s-f"), h("new")];
    let mut after = new_model();
    after.restore(&saved, &hosts, tab);
    assert_eq!("a b2* c | d2 e* | f2* new @1 0.50/0.30/0.20", describe(&after));
}

#[test]
fn a_host_the_layout_names_by_id_is_never_taken_by_another_slot_with_its_session() {
    let layout = DeckLayout {
        columns: vec![col(&["old"], &["s-x"], "old", 1.0), col(&["x"], &["s-x"], "x", 1.0)],
        ..Default::default()
    };
    let mut m = new_model();
    m.restore(&layout, &[hs("x", "s-x")], tab);
    assert_eq!("x* @0 1.00", describe(&m));
}

/// /resume inside a tab changes its session while its host stays; the saved layout must name the new one.
#[test]
fn a_resume_inside_a_tab_is_saved_so_a_later_reboot_finds_the_slot() {
    let (m, _) = arranged();
    let saved = m.snapshot(|h| if h.id == "d" { "s-resumed".into() } else { h.session_id.clone() }, |_| true);
    assert_eq!("s-resumed", saved.columns[1].sessions[0]);

    let resumed: Vec<DeckHost> =
        ALL_IDS.iter().map(|&id| if id == "d" { hs("d2", "s-resumed") } else { hs(&format!("{id}2"), &format!("s-{id}")) }).collect();
    let mut after = new_model();
    after.restore(&saved, &resumed, tab);
    assert_eq!(renamed(ORIGINAL, &ALL_IDS), describe(&after));
}

#[test]
fn a_layout_saved_before_sessions_were_recorded_still_restores_by_host() {
    let old = DeckLayout {
        focused: 1,
        columns: vec![col(&["a", "b"], &[], "a", 0.6), col(&["c"], &[], "c", 0.4)],
        ..Default::default()
    };
    let mut m = new_model();
    m.restore(&old, &[h("a"), h("b"), h("c")], tab);
    assert_eq!("a* b | c* @1 0.60/0.40", describe(&m));
}

// ---------------- spacer columns ----------------

fn with_spacer() -> (DeckModel<Tab>, Vec<DeckHost>) {
    let (mut m, hosts) = arranged();
    m.add_spacer(1);
    (m, hosts)
}

const SPACED: &str = "a b* c | _ | d e* | f* @2 0.25/0.25/0.30/0.20";

#[test]
fn a_spacer_takes_half_the_column_to_its_left_and_focus_stays_on_the_same_column() {
    let (mut m, _) = with_spacer();
    assert_eq!(SPACED, describe(&m));
    m.add_spacer(0);
    assert_eq!("_ | a b* c | _ | d e* | f* @3 0.13/0.13/0.25/0.30/0.20", describe(&m));
}

#[test]
fn a_spacer_survives_an_app_restart_a_reboot_resume_and_a_restart_on_update() {
    let (mut m, hosts) = with_spacer();
    let mut again = new_model();
    again.restore(&snap(&m), &hosts, tab);
    assert_eq!(SPACED, describe(&again));

    let mut rebooted = new_model();
    rebooted.restore(&snap(&m), &resumed_hosts(ALL_IDS), tab);
    assert_eq!(renamed(SPACED, &ALL_IDS), describe(&rebooted));

    for id in ALL_IDS {
        restart(&mut m, id);
    }
    assert_eq!(renamed(SPACED, &ALL_IDS), describe(&m));
}

#[test]
fn a_spacer_stays_when_no_session_came_back_and_when_its_neighbours_empty_out() {
    let (mut m, _) = with_spacer();
    let mut bare = new_model();
    bare.restore(&snap(&m), &[], tab);
    assert_eq!("_ @0 0.25", describe(&bare));

    for id in ids(&m, 0) {
        m.close(&id);
    }
    assert_eq!("_ | d e* | f* @1 0.50/0.30/0.20", describe(&m));
}

#[test]
fn closing_a_column_left_of_the_focused_one_keeps_focus_on_the_same_column() {
    let (mut m, _) = arranged();
    m.set_focused(2);
    for id in ids(&m, 0) {
        m.close(&id);
    }
    assert_eq!("d e* | f* @1 0.80/0.20", describe(&m));
}

#[test]
fn a_tab_dropped_on_a_spacer_makes_it_a_session_column() {
    let (mut m, _) = with_spacer();
    let c = m.groups()[0].tabs()[2].host.id.clone();
    assert!(m.move_to(&c, 1, 0));
    assert_eq!("a b* | c* | d e* | f* @1 0.25/0.25/0.30/0.20", describe(&m));
    assert!(!m.groups()[1].is_spacer());
    m.close(&c);
    assert_eq!("a b* | d e* | f* @1 0.50/0.30/0.20", describe(&m));
}

#[test]
fn a_new_tab_never_lands_in_a_spacer() {
    let (mut m, _) = with_spacer();
    m.set_focused(1);
    m.add(tab(h("g")), true);
    assert_eq!("a b c g* | _ | d e* | f* @0 0.25/0.25/0.30/0.20", describe(&m));

    let mut only = new_model();
    only.add_spacer(0);
    only.add(tab(h("h")), true);
    assert_eq!("_ | h* @1 1.00/1.00", describe(&only));
}

#[test]
fn a_spacer_moves_left_and_right_with_focus_following_its_column_and_stops_at_the_edges() {
    let (mut m, _) = with_spacer();
    assert!(m.move_group(1, 1));
    assert_eq!("a b* c | d e* | _ | f* @1 0.25/0.30/0.25/0.20", describe(&m));
    assert!(m.move_group(2, 1));
    assert_eq!("a b* c | d e* | f* | _ @1 0.25/0.30/0.20/0.25", describe(&m));
    assert!(!m.move_group(3, 1));
    assert!(m.move_group(3, -1));
    assert!(m.move_group(2, -1));
    assert!(m.move_group(1, -1));
    assert_eq!("_ | a b* c | d e* | f* @2 0.25/0.25/0.30/0.20", describe(&m));
    assert!(!m.move_group(0, -1));
}

#[test]
fn a_spacer_dropped_beside_a_column_lands_on_that_side_and_beside_itself_changes_nothing() {
    let (mut m, _) = with_spacer();
    let spacer = m.groups()[1].id();
    assert!(!m.move_group_to(gidx(&m, spacer), 1));
    assert!(!m.move_group_to(gidx(&m, spacer), 2));
    assert_eq!(SPACED, describe(&m));
    assert!(m.move_group_to(gidx(&m, spacer), 3));
    assert_eq!("a b* c | d e* | _ | f* @1 0.25/0.30/0.25/0.20", describe(&m));
    assert!(m.move_group_to(gidx(&m, spacer), 4));
    assert_eq!("a b* c | d e* | f* | _ @1 0.25/0.30/0.20/0.25", describe(&m));
    assert!(m.move_group_to(gidx(&m, spacer), 0));
    assert_eq!("_ | a b* c | d e* | f* @2 0.25/0.25/0.30/0.20", describe(&m));
    assert!(m.move_group_to(gidx(&m, spacer), 2));
    assert_eq!(SPACED, describe(&m));
}

#[test]
fn a_spacer_can_be_added_at_the_far_left() {
    let (mut m, _) = arranged();
    m.add_spacer(0);
    assert_eq!("_ | a b* c | d e* | f* @2 0.25/0.25/0.30/0.20", describe(&m));
}

#[test]
fn removing_a_spacer_gives_its_width_back_to_the_column_on_its_left() {
    let (mut m, _) = with_spacer();
    assert!(m.remove_spacer(1));
    assert_eq!(ORIGINAL, describe(&m));
    m.add_spacer(0);
    assert!(m.remove_spacer(0));
    assert_eq!(ORIGINAL, describe(&m));
    assert!(!m.remove_spacer(0));
    assert_eq!(ORIGINAL, describe(&m));
}

#[test]
fn introducing_the_pr_column_puts_it_rightmost_with_half_the_last_tab_column() {
    let (mut m, _) = arranged();
    assert!(m.introduce_pr_pane().is_some());
    assert_eq!("a b* c | d e* | f* | PR @1 0.50/0.30/0.10/0.10", describe(&m));
}

#[test]
fn there_is_only_ever_one_pr_column() {
    let (mut m, _) = arranged();
    m.introduce_pr_pane();
    assert!(m.add_pr_pane(0).is_none());
    assert!(m.introduce_pr_pane().is_none());
    assert_eq!(1, m.groups().iter().filter(|g| g.is_pr_pane()).count());
}

#[test]
fn adding_the_pr_column_beside_a_column_takes_half_its_width() {
    let (mut m, _) = arranged();
    m.add_pr_pane(1);
    assert_eq!("a b* c | PR | d e* | f* @2 0.25/0.25/0.30/0.20", describe(&m));
}

#[test]
fn a_new_tab_never_lands_in_the_pr_column_even_when_it_has_focus() {
    let (mut m, _) = arranged();
    m.introduce_pr_pane();
    m.set_focused(3);
    m.add(tab(h("g")), true);
    assert_eq!("a b c g* | d e* | f* | PR @0 0.50/0.30/0.10/0.10", describe(&m));
}

#[test]
fn a_tab_cannot_be_moved_into_the_pr_column() {
    let (mut m, _) = arranged();
    let pr = m.introduce_pr_pane().unwrap();
    assert!(!m.move_to("e", pr, 0));
    assert_eq!("a b* c | d e* | f* | PR @1 0.50/0.30/0.10/0.10", describe(&m));
}

#[test]
fn the_pr_column_moves_like_a_spacer() {
    let (mut m, _) = arranged();
    let pr = m.introduce_pr_pane().unwrap();
    assert!(m.move_group_to(pr, 0));
    assert_eq!("PR | a b* c | d e* | f* @2 0.10/0.50/0.30/0.10", describe(&m));
}

#[test]
fn removing_the_pr_column_gives_its_width_to_the_column_on_its_left() {
    let (mut m, _) = arranged();
    m.introduce_pr_pane();
    assert!(m.remove_pr_pane());
    assert_eq!(ORIGINAL, describe(&m));
    assert!(!m.remove_pr_pane());
}

#[test]
fn emptying_the_column_beside_the_pr_column_keeps_the_pr_column() {
    let (mut m, _) = arranged();
    m.introduce_pr_pane();
    m.close("f");
    assert_eq!("a b* c | d e* | PR @1 0.50/0.40/0.10", describe(&m));
}

#[test]
fn the_pr_column_on_an_empty_deck_leaves_room_for_the_first_tab() {
    let mut m = new_model();
    m.introduce_pr_pane();
    m.add(tab(h("a")), true);
    assert_eq!("PR | a* @1 1.00/1.00", describe(&m));
}

#[test]
fn the_pr_column_survives_a_save_and_restore_in_place() {
    let (mut m, hosts) = arranged();
    m.add_pr_pane(1);
    let mut back = new_model();
    back.restore(&snap(&m), &hosts, tab);
    assert_eq!(describe(&m), describe(&back));
}

#[test]
fn the_pr_column_survives_a_restore_under_new_host_ids() {
    let (mut m, hosts) = arranged();
    m.add_pr_pane(1);
    let saved = snap(&m);
    let mut back = new_model();
    let renamed_hosts: Vec<DeckHost> = hosts.iter().map(|h| hs(&format!("{}2", h.id), &h.session_id)).collect();
    back.restore(&saved, &renamed_hosts, tab);
    assert_eq!(renamed(&describe(&m), &ALL_IDS), describe(&back));
}

#[test]
fn restarting_every_tab_keeps_the_pr_column_where_it_was() {
    let (mut m, _) = arranged();
    m.add_pr_pane(1);
    let before = describe(&m);
    for id in ALL_IDS {
        restart(&mut m, id);
    }
    assert_eq!(renamed(&before, &ALL_IDS), describe(&m));
}

/// The C# test reads the default PascalCase serializer; this crate writes the daemon's camelCase.
#[test]
fn the_pr_column_is_saved_as_a_spacer_so_an_older_build_keeps_the_slot() {
    let (mut m, _) = arranged();
    m.introduce_pr_pane();
    let json = serde_json::to_string(&snap(&m)).unwrap();
    let root: serde_json::Value = serde_json::from_str(&json).unwrap();
    let cols = &root["columns"];
    assert_eq!(Some(true), cols[3]["spacer"].as_bool());
    assert_eq!(Some("prs"), cols[3]["panel"].as_str());
    assert_eq!(Some(false), cols[0]["spacer"].as_bool());
    assert_eq!(Some(""), cols[0]["panel"].as_str());
}

#[test]
fn a_saved_layout_with_two_pr_columns_restores_one_and_a_spacer() {
    let mut layout = three_columns();
    let pr = DeckColumn { spacer: true, panel: "prs".into(), fraction: 0.1, ..Default::default() };
    layout.columns.insert(1, pr.clone());
    layout.columns.push(pr);
    layout.focused = 2;
    let mut m = new_model();
    m.restore(&layout, &all_hosts(), tab);
    assert_eq!("a b* c | PR | d e* | f* | _ @2 0.50/0.10/0.30/0.20/0.10", describe(&m));
}

#[test]
fn unpinning_a_column_keeps_its_place_and_width_and_moves_focus_to_a_pinned_neighbour() {
    let (mut m, _) = arranged();
    assert!(m.unpin(1));
    assert_eq!("a b* c | ~d e* | f* @0 0.50/0.30/0.20", describe(&m));
    let pinned: Vec<usize> = m.pinned().into_iter().map(|(i, _)| i).collect();
    assert_eq!(vec![0, 2], pinned);
}

#[test]
fn pinning_puts_the_column_back_as_it_was() {
    let (mut m, _) = arranged();
    m.unpin(1);
    assert!(m.pin(1));
    assert_eq!("a b* c | d e* | f* @0 0.50/0.30/0.20", describe(&m));
    assert!(!m.pin(1));
}

#[test]
fn unpinned_columns_line_up_in_the_order_they_were_unpinned() {
    let (mut m, _) = arranged();
    let f = m.groups()[2].id();
    let a = m.groups()[0].id();
    m.unpin(2);
    m.unpin(0);
    let order: Vec<GroupId> = m.unpinned().into_iter().map(|(_, g)| g.id()).collect();
    assert_eq!(vec![f, a], order);
}

#[test]
fn a_spacer_cannot_be_unpinned_and_the_pr_column_can() {
    let (mut m, _) = arranged();
    let spacer = m.add_spacer(1);
    assert!(!m.unpin(spacer));
    let pr = m.introduce_pr_pane().unwrap();
    assert!(m.unpin(pr));
}

#[test]
fn a_new_tab_never_lands_in_an_unpinned_column_even_when_it_has_focus() {
    let (mut m, _) = arranged();
    m.unpin(1);
    m.set_focused(1);
    m.add(tab(h("g")), true);
    assert_eq!("a b c g* | ~d e* | f* @0 0.50/0.30/0.20", describe(&m));
}

#[test]
fn closing_the_last_tab_of_an_unpinned_column_leaves_the_pinned_widths_alone() {
    let (mut m, _) = arranged();
    m.unpin(2);
    m.close("f");
    assert_eq!("a b* c | d e* @1 0.50/0.30", describe(&m));
}

#[test]
fn closing_the_last_tab_of_a_pinned_column_gives_its_width_to_a_pinned_neighbour() {
    let (mut m, _) = arranged();
    m.unpin(1);
    m.close("f");
    assert_eq!("a b* c | ~d e* @0 0.70/0.30", describe(&m));
}

#[test]
fn a_column_added_beside_an_unpinned_one_takes_its_width_from_a_pinned_neighbour() {
    let (mut m, _) = arranged();
    m.unpin(1);
    m.add_spacer(2);
    assert_eq!("a b* c | ~d e* | _ | f* @0 0.25/0.30/0.25/0.20", describe(&m));
}

#[test]
fn unpinned_columns_and_their_order_survive_a_save_and_restore_under_new_host_ids() {
    let (mut m, hosts) = arranged();
    m.unpin(2);
    m.unpin(0);
    let saved = snap(&m);
    let mut back = new_model();
    let renamed_hosts: Vec<DeckHost> = hosts.iter().map(|h| hs(&format!("{}2", h.id), &h.session_id)).collect();
    back.restore(&saved, &renamed_hosts, tab);
    assert_eq!(renamed(&describe(&m), &ALL_IDS), describe(&back));
    let order: Vec<usize> = back.unpinned().into_iter().map(|(i, _)| i).collect();
    assert_eq!(vec![2, 0], order);
}

#[test]
fn closing_a_slide_out_hands_focus_back_to_a_pinned_column() {
    let (mut m, _) = arranged();
    m.unpin(2);
    m.activate("f");
    assert_eq!(2, m.focused());
    assert!(m.focus_pinned());
    assert_eq!(1, m.focused());
    assert!(!m.focus_pinned());
}

#[test]
fn hosts_nothing_claims_on_restore_join_the_last_pinned_column() {
    let mut layout = three_columns();
    layout.columns[2].unpinned = true;
    layout.columns[2].unpin_order = 1;
    let mut m = new_model();
    let mut hosts = all_hosts();
    hosts.push(h("g"));
    m.restore(&layout, &hosts, tab);
    assert_eq!("a b* c | d e* g | ~f* @1 0.50/0.30/0.20", describe(&m));
}

// ---------------- beyond DeckModelTests.cs ----------------

#[test]
fn replacing_a_host_hands_back_the_old_tab_and_keeps_the_shown_tab() {
    let (mut m, _) = arranged();
    let old = m.replace_host("b", hs("b2", "s-b"), tab).unwrap();
    assert_eq!("a", ids(&m, 0)[0]);
    assert_eq!("b", old.host.id);
    assert_eq!(Some("b2"), m.groups()[0].active_id());
    assert_eq!("b2", m.groups()[0].active().unwrap().host.id);
    assert_eq!(Some(1), m.groups()[0].active_index());
}

#[test]
fn cycling_wraps_within_the_focused_column() {
    let (mut m, _) = arranged();
    m.set_focused(0);
    assert_eq!("c", m.cycle_target(1).unwrap().host.id);
    assert_eq!("a", m.cycle_target(2).unwrap().host.id);
    assert_eq!("a", m.cycle_target(-1).unwrap().host.id);
    assert_eq!("c", m.cycle_target(-2).unwrap().host.id);
    let mut spacer_only = new_model();
    spacer_only.add_spacer(0);
    assert!(spacer_only.cycle_target(1).is_none());
    assert!(new_model().cycle_target(1).is_none());
}

#[test]
fn reordering_within_a_column_keeps_it_and_shows_the_tab() {
    let (mut m, _) = arranged();
    assert!(m.move_to("a", 0, 99));
    assert_eq!("b c a* | d e* | f* @0 0.50/0.30/0.20", describe(&m));
    assert!(m.move_to("a", 0, 0));
    assert_eq!("a* b c | d e* | f* @0 0.50/0.30/0.20", describe(&m));
}

#[test]
fn splitting_takes_half_the_donor_and_a_lone_tab_in_its_own_column_only_gets_focus() {
    let (mut m, _) = arranged();
    assert!(m.split_at("a", 1, 0));
    assert_eq!("b* c | a* | d e* | f* @1 0.25/0.25/0.30/0.20", describe(&m));
    assert!(m.split_at("f", 4, 3));
    assert_eq!("b* c | a* | d e* | f* @3 0.25/0.25/0.30/0.20", describe(&m));
    assert!(!m.split_at("missing", 0, 0));
}

#[test]
fn splitting_a_lone_tab_beside_another_column_moves_its_width_over() {
    let (mut m, _) = arranged();
    assert!(m.split_at("f", 1, 1));
    assert_eq!("a b* c | f* | d e* @1 0.50/0.25/0.25", describe(&m));
}

#[test]
fn a_tab_dropped_on_a_side_splits_and_in_the_middle_moves() {
    let (mut m, _) = arranged();
    assert!(m.drop_tab("a", 2, DropSide::Right));
    assert_eq!("b* c | d e* | f* | a* @3 0.50/0.30/0.10/0.10", describe(&m));
    assert!(m.drop_tab("a", 0, DropSide::Left));
    assert_eq!("a* | b* c | d e* | f* @0 0.25/0.25/0.30/0.20", describe(&m));
    assert!(m.drop_tab("a", 2, DropSide::Center));
    assert_eq!("b* c | d e a* | f* @1 0.50/0.30/0.20", describe(&m));
}

#[test]
fn a_tab_dropped_in_the_middle_of_the_pr_column_opens_a_column_to_its_right() {
    let (mut m, _) = arranged();
    m.introduce_pr_pane();
    assert!(m.drop_tab("a", 3, DropSide::Center));
    assert_eq!("b* c | d e* | f* | PR | a* @4 0.50/0.30/0.10/0.05/0.05", describe(&m));
}

#[test]
fn drop_indices_count_pinned_columns_only() {
    let (mut m, _) = arranged();
    m.unpin(1);
    assert!(m.drop_tab("a", 1, DropSide::Center));
    assert_eq!("b* c | ~d e* | f a* @2 0.50/0.30/0.20", describe(&m));
    assert!(m.drop_tab("b", 99, DropSide::Center), "a column past the end is the last pinned one");
    assert_eq!("c* | ~d e* | f a b* @2 0.50/0.30/0.20", describe(&m));
}

#[test]
fn a_spacer_dropped_beside_a_column_moves_and_a_tab_column_cannot_be_dropped() {
    let (mut m, _) = with_spacer();
    assert!(m.drop_spacer(1, 3, DropSide::Right));
    assert_eq!("a b* c | d e* | f* | _ @1 0.25/0.30/0.20/0.25", describe(&m));
    assert!(m.drop_spacer(3, 0, DropSide::Left));
    assert_eq!("_ | a b* c | d e* | f* @2 0.25/0.25/0.30/0.20", describe(&m));
    assert!(!m.drop_spacer(1, 3, DropSide::Right));
    assert!(!m.drop_spacer(9, 0, DropSide::Left));
}

#[test]
fn reported_fractions_land_on_pinned_columns_in_order() {
    let (mut m, _) = arranged();
    m.unpin(1);
    m.apply_pinned_fractions(&[0.6, 0.4, 0.9]);
    assert_eq!("a b* c | ~d e* | f* @0 0.60/0.30/0.40", describe(&m));
    assert_eq!(vec![0.6, 0.4], m.pinned_fractions());
}

#[test]
fn resizing_a_divider_clamps_each_side_to_15_to_85_percent_of_the_pair() {
    let (mut m, _) = arranged();
    assert!(m.resize_divider(0, 0.1));
    assert_eq!("a b* c | d e* | f* @1 0.60/0.20/0.20", describe(&m));
    assert!(m.resize_divider(0, 1.0));
    assert_eq!("a b* c | d e* | f* @1 0.68/0.12/0.20", describe(&m));
    assert!(m.resize_divider(0, -1.0));
    assert_eq!("a b* c | d e* | f* @1 0.12/0.68/0.20", describe(&m));
    let sum: f64 = m.groups().iter().map(|g| g.fraction()).sum();
    assert!((sum - 1.0).abs() < 1e-9);
    assert!(!m.resize_divider(2, 0.1));
}

#[test]
fn resizing_works_in_shares_when_the_fractions_sum_past_one() {
    let mut m = new_model();
    m.add_spacer(0);
    m.add(tab(h("h")), true);
    assert!(m.resize_divider(0, 0.25));
    assert_eq!("_ | h* @1 1.50/0.50", describe(&m));
    assert!(m.resize_divider(0, 1.0));
    assert_eq!("_ | h* @1 1.70/0.30", describe(&m));
}

#[test]
fn resizing_skips_an_unpinned_column_between_the_pair() {
    let (mut m, _) = arranged();
    m.unpin(1);
    assert!(m.resize_divider(0, 1.0));
    let fr: Vec<f64> = m.groups().iter().map(|g| g.fraction()).collect();
    assert!((fr[0] - 0.595).abs() < 1e-9);
    assert!((fr[1] - 0.3).abs() < 1e-9);
    assert!((fr[2] - 0.105).abs() < 1e-9);
}

#[test]
fn a_divider_drag_follows_the_pointer_from_where_it_began() {
    let (mut m, _) = arranged();
    let drag = m.begin_divider_drag(1).unwrap();
    assert!(m.drag_divider(&drag, 2.0));
    assert!(m.drag_divider(&drag, 0.7));
    assert_eq!("a b* c | d e* | f* @1 0.50/0.20/0.30", describe(&m));
}

#[test]
fn the_drop_target_reads_the_pinned_columns() {
    let (mut m, _) = arranged();
    m.unpin(1);
    let t = m.drop_target(400.0, 1000.0);
    assert_eq!((t.group, t.side), (0, DropSide::Center));
    let t = m.drop_target(990.0, 1000.0);
    assert_eq!((t.group, t.side), (1, DropSide::Right));
}

#[test]
fn a_restored_focus_on_an_unpinned_column_moves_to_a_pinned_one() {
    let mut layout = three_columns();
    layout.columns[1].unpinned = true;
    layout.columns[1].unpin_order = 1;
    let mut m = new_model();
    m.restore(&layout, &all_hosts(), tab);
    assert_eq!("a b* c | ~d e* | f* @0 0.50/0.30/0.20", describe(&m));
}

#[test]
fn session_ids_match_case_insensitively_on_restore() {
    let saved = snap(&arranged().0);
    let hosts: Vec<DeckHost> = ALL_IDS.iter().map(|id| hs(&format!("{id}2"), &format!("S-{}", id.to_uppercase()))).collect();
    let mut after = new_model();
    after.restore(&saved, &hosts, tab);
    assert_eq!(renamed(ORIGINAL, &ALL_IDS), describe(&after));
}

#[test]
fn a_closed_slot_whose_column_was_dropped_reopens_in_the_focused_column() {
    let (mut m, _) = arranged();
    m.close("f");
    let mut saved = snap(&m);
    saved.closed_columns = vec![7];
    let mut after = new_model();
    after.restore(&saved, &all_hosts(), tab);
    assert!(after.is_closed("f"));
    after.set_focused(1);
    after.add(tab(h("f")), false);
    assert_eq!("a b* c | d e* f @1 0.50/0.50", describe(&after));
}
