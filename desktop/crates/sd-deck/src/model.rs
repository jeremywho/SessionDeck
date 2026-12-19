use std::collections::{HashMap, HashSet, VecDeque};

use crate::geometry::{self, DividerDrag, DropColumn, DropSide, DropTarget};
use crate::layout::{DeckColumn, DeckLayout, DeckTab, HostRef, PR_PANEL};

/// A column's identity for as long as the model holds it. Indices shift as columns come and go;
/// this does not.
pub type GroupId = u64;

/// A column: its tabs, the one it shows, and its share of the width.
#[derive(Debug, Clone)]
pub struct DeckGroup<T> {
    id: GroupId,
    tabs: Vec<T>,
    active: Option<String>,
    fraction: f64,
    is_spacer: bool,
    is_pr_pane: bool,
    is_unpinned: bool,
    unpin_order: i32,
}

impl<T: DeckTab> DeckGroup<T> {
    fn new(id: GroupId) -> Self {
        Self {
            id,
            tabs: Vec::new(),
            active: None,
            fraction: 1.0,
            is_spacer: false,
            is_pr_pane: false,
            is_unpinned: false,
            unpin_order: 0,
        }
    }

    pub fn id(&self) -> GroupId {
        self.id
    }

    pub fn tabs(&self) -> &[T] {
        &self.tabs
    }

    /// The host id of the tab this column shows.
    pub fn active_id(&self) -> Option<&str> {
        self.active.as_deref()
    }

    pub fn active(&self) -> Option<&T> {
        self.active_index().map(|i| &self.tabs[i])
    }

    pub fn active_index(&self) -> Option<usize> {
        self.active.as_deref().and_then(|id| self.index_of(id))
    }

    pub fn is_active(&self, host_id: &str) -> bool {
        self.active.as_deref() == Some(host_id)
    }

    pub fn fraction(&self) -> f64 {
        self.fraction
    }

    /// An empty column kept on purpose, to push the others sideways. Never removed for being empty;
    /// a tab dropped in makes it a session column.
    pub fn is_spacer(&self) -> bool {
        self.is_spacer
    }

    /// The pull requests column: holds no tabs, is never removed for being empty, and never takes a tab.
    pub fn is_pr_pane(&self) -> bool {
        self.is_pr_pane
    }

    /// Hidden to the deck's right edge. It keeps its place in the list and its width, so pinning it
    /// back restores both.
    pub fn is_unpinned(&self) -> bool {
        self.is_unpinned
    }

    pub fn unpin_order(&self) -> i32 {
        self.unpin_order
    }

    pub fn holds_tabs(&self) -> bool {
        !self.is_spacer && !self.is_pr_pane
    }

    pub fn index_of(&self, host_id: &str) -> Option<usize> {
        self.tabs.iter().position(|t| t.host_id() == host_id)
    }

    fn show_last(&mut self) {
        self.active = self.tabs.last().map(|t| t.host_id().to_owned());
    }
}

#[derive(Debug, Clone)]
struct ClosedSlot<H> {
    host: H,
    group: Option<GroupId>,
    index: i32,
}

/// The deck's columns with no view attached: which tab sits in which column at which index, which
/// tab each column shows, which column has focus, and which hosts have had their tab closed.
///
/// Every `usize` column argument is an index into [`DeckModel::groups`] unless its name says pinned.
#[derive(Debug, Clone)]
pub struct DeckModel<T: DeckTab> {
    groups: Vec<DeckGroup<T>>,
    focused: usize,
    closed: Vec<ClosedSlot<T::Host>>,
    next_id: GroupId,
}

impl<T: DeckTab> Default for DeckModel<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: DeckTab> DeckModel<T> {
    pub fn new() -> Self {
        Self { groups: Vec::new(), focused: 0, closed: Vec::new(), next_id: 1 }
    }

    pub fn groups(&self) -> &[DeckGroup<T>] {
        &self.groups
    }

    pub fn group(&self, index: usize) -> Option<&DeckGroup<T>> {
        self.groups.get(index)
    }

    pub fn index_of_group(&self, id: GroupId) -> Option<usize> {
        self.groups.iter().position(|g| g.id == id)
    }

    /// The focused column as last set; it may lie past the end, and [`DeckModel::focused_group`] clamps it.
    pub fn focused(&self) -> usize {
        self.focused
    }

    pub fn set_focused(&mut self, focused: usize) {
        self.focused = focused;
    }

    pub fn focused_index(&self) -> Option<usize> {
        if self.groups.is_empty() { None } else { Some(self.focused.min(self.groups.len() - 1)) }
    }

    pub fn focused_group(&self) -> Option<&DeckGroup<T>> {
        self.focused_index().map(|i| &self.groups[i])
    }

    fn focused_id(&self) -> Option<GroupId> {
        self.focused_group().map(|g| g.id)
    }

    fn refocus(&mut self, focused: Option<GroupId>) {
        if let Some(i) = focused.and_then(|id| self.index_of_group(id)) {
            self.focused = i;
        }
    }

    fn clamped_focus(&self) -> usize {
        self.focused.min(self.groups.len().saturating_sub(1))
    }

    /// The index of the pull requests column.
    pub fn pr_pane(&self) -> Option<usize> {
        self.groups.iter().position(|g| g.is_pr_pane)
    }

    /// The columns laid out side by side, with their index in [`DeckModel::groups`]. Every column
    /// index the view draws or hit-tests is a position in this list.
    pub fn pinned(&self) -> Vec<(usize, &DeckGroup<T>)> {
        self.groups.iter().enumerate().filter(|(_, g)| !g.is_unpinned).collect()
    }

    fn pinned_indices(&self) -> Vec<usize> {
        self.groups.iter().enumerate().filter(|(_, g)| !g.is_unpinned).map(|(i, _)| i).collect()
    }

    /// The columns hidden to the right edge, in the order they were unpinned, with their index in
    /// [`DeckModel::groups`].
    pub fn unpinned(&self) -> Vec<(usize, &DeckGroup<T>)> {
        let mut hidden: Vec<_> = self.groups.iter().enumerate().filter(|(_, g)| g.is_unpinned).collect();
        hidden.sort_by_key(|(_, g)| g.unpin_order);
        hidden
    }

    /// Hide the column to the deck's right edge, last in line. A spacer has nothing to show, so it
    /// cannot be unpinned.
    pub fn unpin(&mut self, index: usize) -> bool {
        match self.groups.get(index) {
            Some(g) if !g.is_unpinned && !g.is_spacer => {}
            _ => return false,
        }
        let order = self.groups.iter().filter(|g| g.is_unpinned).map(|g| g.unpin_order).max().unwrap_or(0) + 1;
        let g = &mut self.groups[index];
        g.unpin_order = order;
        g.is_unpinned = true;
        if self.focused_index() == Some(index) {
            self.focused = self.nearest_pinned(index);
        }
        true
    }

    pub fn pin(&mut self, index: usize) -> bool {
        match self.groups.get_mut(index) {
            Some(g) if g.is_unpinned => {
                g.is_unpinned = false;
                g.unpin_order = 0;
                true
            }
            _ => false,
        }
    }

    /// A closed slide-out must not keep focus: move it to the nearest pinned column. False when
    /// focus was already pinned.
    pub fn focus_pinned(&mut self) -> bool {
        if !self.focused_group().is_some_and(|g| g.is_unpinned) {
            return false;
        }
        self.focused = self.nearest_pinned(self.focused);
        true
    }

    fn nearest_pinned(&self, i: usize) -> usize {
        let n = self.groups.len();
        if let Some(k) = (0..i.min(n)).rev().find(|&k| !self.groups[k].is_unpinned) {
            return k;
        }
        if let Some(k) = (i + 1..n).find(|&k| !self.groups[k].is_unpinned) {
            return k;
        }
        i.min(n.saturating_sub(1))
    }

    /// The pinned column to the left of `at`, else the first pinned one from `at` on.
    fn pinned_neighbour(&self, at: usize) -> Option<usize> {
        let n = self.groups.len();
        (0..at.min(n))
            .rev()
            .find(|&k| !self.groups[k].is_unpinned)
            .or_else(|| (at..n).find(|&k| !self.groups[k].is_unpinned))
    }

    pub fn group_of(&self, host_id: &str) -> Option<usize> {
        self.groups.iter().position(|g| g.index_of(host_id).is_some())
    }

    pub fn all_tabs(&self) -> impl Iterator<Item = &T> {
        self.groups.iter().flat_map(|g| g.tabs.iter())
    }

    pub fn find_by_host(&self, host_id: &str) -> Option<&T> {
        self.all_tabs().find(|t| t.host_id() == host_id)
    }

    pub fn is_closed(&self, host_id: &str) -> bool {
        self.closed.iter().any(|c| c.host.host_id() == host_id)
    }

    fn take_closed(&mut self, host_id: &str) -> Option<ClosedSlot<T::Host>> {
        let i = self.closed.iter().position(|c| c.host.host_id() == host_id)?;
        Some(self.closed.remove(i))
    }

    fn remember_closed(&mut self, slot: ClosedSlot<T::Host>) {
        match self.closed.iter_mut().find(|c| c.host.host_id() == slot.host.host_id()) {
            Some(existing) => *existing = slot,
            None => self.closed.push(slot),
        }
    }

    fn new_group(&mut self) -> DeckGroup<T> {
        let id = self.next_id;
        self.next_id += 1;
        DeckGroup::new(id)
    }

    /// A tab closed earlier goes back to its column and index while that column exists; anything
    /// else goes into the focused column.
    pub fn add(&mut self, tab: T, activate: bool) {
        let host_id = tab.host_id().to_owned();
        let slot = self.take_closed(&host_id);
        let back = slot.and_then(|s| s.group.and_then(|id| self.index_of_group(id)).map(|gi| (gi, s.index)));
        let gi = match back {
            Some((gi, index)) => {
                let tabs = &mut self.groups[gi].tabs;
                let at = (index.max(0) as usize).min(tabs.len());
                tabs.insert(at, tab);
                gi
            }
            None => {
                let gi = self.landing_group();
                self.groups[gi].tabs.push(tab);
                gi
            }
        };
        let g = &mut self.groups[gi];
        if activate || g.active.is_none() {
            g.active = Some(host_id);
            self.focused = gi;
        }
    }

    /// The focused column when it holds tabs, else the first column that does, made if there is none.
    fn landing_group(&mut self) -> usize {
        if let Some(i) = self.focused_index().filter(|&i| self.groups[i].holds_tabs() && !self.groups[i].is_unpinned) {
            return i;
        }
        if let Some(i) = self.groups.iter().position(|g| g.holds_tabs() && !g.is_unpinned) {
            return i;
        }
        let g = self.new_group();
        self.groups.push(g);
        self.groups.len() - 1
    }

    /// Insert an empty spacer column at `at`, taking half the width of the pinned column to its
    /// left (or right, at the far left). Returns its index.
    pub fn add_spacer(&mut self, at: usize) -> usize {
        let i = self.insert_empty(at);
        self.groups[i].is_spacer = true;
        i
    }

    /// Insert the pull requests column at `at` the way a spacer is inserted. None when one exists.
    pub fn add_pr_pane(&mut self, at: usize) -> Option<usize> {
        if self.pr_pane().is_some() {
            return None;
        }
        let i = self.insert_empty(at);
        self.groups[i].is_pr_pane = true;
        Some(i)
    }

    /// First-launch placement: rightmost, taking half the width of the rightmost pinned tab column.
    /// None when one exists.
    pub fn introduce_pr_pane(&mut self) -> Option<usize> {
        if self.pr_pane().is_some() {
            return None;
        }
        let donor = self.groups.iter().rposition(|g| g.holds_tabs() && !g.is_unpinned);
        let mut pane = self.new_group();
        pane.is_pr_pane = true;
        if let Some(d) = donor {
            pane.fraction = self.groups[d].fraction / 2.0;
            self.groups[d].fraction /= 2.0;
        }
        let focused = self.focused_id();
        self.groups.push(pane);
        self.refocus(focused);
        Some(self.groups.len() - 1)
    }

    fn insert_empty(&mut self, at: usize) -> usize {
        let at = at.min(self.groups.len());
        let mut column = self.new_group();
        if let Some(n) = self.pinned_neighbour(at) {
            column.fraction = self.groups[n].fraction / 2.0;
            self.groups[n].fraction /= 2.0;
        }
        let focused = self.focused_id();
        self.groups.insert(at, column);
        self.refocus(focused);
        at
    }

    /// Swap the column with its neighbour `delta` places over. Focus stays on the same column.
    pub fn move_group(&mut self, index: usize, delta: isize) -> bool {
        let n = self.groups.len() as isize;
        let i = index as isize;
        let j = i + delta;
        if index >= self.groups.len() || delta == 0 || j < 0 || j >= n {
            return false;
        }
        self.move_group_to(index, if delta > 0 { j as usize + 1 } else { j as usize })
    }

    /// Move the column so it sits just before the column now at `at` (`groups().len()` puts it
    /// last). Dropping it beside itself changes nothing. Focus stays on the same column.
    pub fn move_group_to(&mut self, index: usize, at: usize) -> bool {
        if index >= self.groups.len() {
            return false;
        }
        let at = at.min(self.groups.len());
        if at == index || at == index + 1 {
            return false;
        }
        let focused = self.focused_id();
        let g = self.groups.remove(index);
        self.groups.insert(if at > index { at - 1 } else { at }, g);
        self.refocus(focused);
        true
    }

    /// Take a spacer out; its width joins the pinned column to its left (or right, at the far left).
    pub fn remove_spacer(&mut self, index: usize) -> bool {
        self.groups.get(index).is_some_and(|g| g.is_spacer) && self.remove_empty(index)
    }

    pub fn remove_pr_pane(&mut self) -> bool {
        self.pr_pane().is_some_and(|i| self.remove_empty(i))
    }

    fn remove_empty(&mut self, index: usize) -> bool {
        if self.groups.get(index).is_none_or(|g| g.holds_tabs()) {
            return false;
        }
        let focused = self.focused_id();
        let column = self.groups.remove(index);
        self.give_width(&column, index);
        self.focus_after_removing(focused, column.id);
        true
    }

    fn give_width(&mut self, removed: &DeckGroup<T>, at: usize) {
        if removed.is_unpinned {
            return;
        }
        if let Some(heir) = self.pinned_neighbour(at) {
            self.groups[heir].fraction += removed.fraction;
        }
    }

    fn focus_after_removing(&mut self, focused: Option<GroupId>, removed: GroupId) {
        self.focused = match focused.filter(|&f| f != removed).and_then(|f| self.index_of_group(f)) {
            Some(i) => i,
            None => self.clamped_focus(),
        };
    }

    pub fn activate(&mut self, host_id: &str) -> bool {
        let Some(gi) = self.group_of(host_id) else { return false };
        self.groups[gi].active = Some(host_id.to_owned());
        self.focused = gi;
        true
    }

    /// Move the tab into a new column inserted at `insert_at`, taking half the width of the column
    /// at `take_from`. A tab that was alone in its column just gets focus.
    pub fn split_at(&mut self, host_id: &str, insert_at: usize, take_from: usize) -> bool {
        let Some(from_i) = self.group_of(host_id) else { return false };
        let from = self.groups[from_i].id;
        let donor = self.groups.get(take_from).map_or(from, |g| g.id);
        if self.groups[from_i].tabs.len() == 1 && donor == from {
            return self.activate(host_id);
        }
        let from_fraction = self.groups[from_i].fraction;
        let to_group = self.new_group();
        let to = to_group.id;
        let at = insert_at.min(self.groups.len());
        self.groups.insert(at, to_group);
        let tab = self.detach_host(from, host_id);
        let to_i = self.index_of_group(to).expect("the new column is never detached");
        if let Some(d) = self.index_of_group(donor).filter(|_| donor != from) {
            self.groups[to_i].fraction = self.groups[d].fraction / 2.0;
            self.groups[d].fraction /= 2.0;
        } else if let Some(f) = self.index_of_group(from) {
            self.groups[to_i].fraction = self.groups[f].fraction / 2.0;
            self.groups[f].fraction /= 2.0;
        } else {
            self.groups[to_i].fraction = from_fraction;
        }
        let g = &mut self.groups[to_i];
        g.tabs.push(tab);
        g.active = Some(host_id.to_owned());
        self.focused = to_i;
        true
    }

    /// Move the tab into column `to` at `index` and show it there. A spacer that takes it becomes a
    /// session column; the PR column refuses it.
    pub fn move_to(&mut self, host_id: &str, to: usize, index: usize) -> bool {
        match self.groups.get(to) {
            Some(g) if !g.is_pr_pane => {}
            _ => return false,
        }
        let Some(from_i) = self.group_of(host_id) else { return false };
        let to_id = self.groups[to].id;
        if from_i == to {
            let tabs = &mut self.groups[to].tabs;
            let cur = tabs.iter().position(|t| t.host_id() == host_id).expect("group_of found it");
            let index = index.min(tabs.len() - 1);
            if cur != index {
                let tab = tabs.remove(cur);
                tabs.insert(index, tab);
            }
        } else {
            let from = self.groups[from_i].id;
            let tab = self.detach_host(from, host_id);
            let to_i = self.index_of_group(to_id).expect("only the source column is detached");
            let g = &mut self.groups[to_i];
            let at = index.min(g.tabs.len());
            g.tabs.insert(at, tab);
            g.is_spacer = false;
        }
        let to_i = self.index_of_group(to_id).expect("the target column stays");
        self.groups[to_i].active = Some(host_id.to_owned());
        self.focused = to_i;
        true
    }

    /// Take the tab out and remember where it was, so reopening it puts it back. Returns the tab.
    pub fn close(&mut self, host_id: &str) -> Option<T> {
        let gi = self.group_of(host_id)?;
        let g = &self.groups[gi];
        let ti = g.index_of(host_id).expect("group_of found it");
        let id = g.id;
        let slot = ClosedSlot { host: g.tabs[ti].host().clone(), group: Some(id), index: ti as i32 };
        self.remember_closed(slot);
        Some(self.detach_host(id, host_id))
    }

    fn detach_host(&mut self, group: GroupId, host_id: &str) -> T {
        let gi = self.index_of_group(group).expect("detached from a live column");
        let ti = self.groups[gi].index_of(host_id).expect("detached a tab the column holds");
        self.detach(gi, ti)
    }

    /// A session column left empty goes away and its width joins a pinned neighbour. A spacer stays.
    fn detach(&mut self, gi: usize, ti: usize) -> T {
        let g = &mut self.groups[gi];
        let tab = g.tabs.remove(ti);
        if g.is_active(tab.host_id()) {
            g.show_last();
        }
        if g.tabs.is_empty() && g.holds_tabs() && self.groups.len() > 1 {
            let focused = self.focused_id();
            let from = self.groups.remove(gi);
            self.give_width(&from, gi);
            self.focus_after_removing(focused, from.id);
        }
        tab
    }

    /// The host `old_host_id` was replaced by `host` (a restart). Its tab is swapped in place: same
    /// column, same index, same shown tab, same focus. A host whose tab was closed stays closed,
    /// keeping its way back. Returns the tab swapped out, or None when no tab moved.
    pub fn replace_host(&mut self, old_host_id: &str, host: T::Host, tab_for: impl FnOnce(T::Host) -> T) -> Option<T> {
        let Some(gi) = self.group_of(old_host_id) else {
            if let Some(mut slot) = self.take_closed(old_host_id) {
                slot.host = host;
                self.remember_closed(slot);
            }
            return None;
        };
        let g = &mut self.groups[gi];
        let ti = g.index_of(old_host_id).expect("group_of found it");
        let tab = tab_for(host);
        let new_id = tab.host_id().to_owned();
        let old = std::mem::replace(&mut g.tabs[ti], tab);
        if g.is_active(old_host_id) {
            g.active = Some(new_id);
        }
        Some(old)
    }

    /// The tab `delta` places from the focused column's shown tab, wrapping.
    pub fn cycle_target(&self, delta: isize) -> Option<&T> {
        let g = self.focused_group()?;
        if g.tabs.is_empty() {
            return None;
        }
        let idx = match g.active.as_deref() {
            None => 0,
            Some(id) => g.index_of(id).map_or(-1, |i| i as isize),
        };
        Some(&g.tabs[(idx + delta).rem_euclid(g.tabs.len() as isize) as usize])
    }

    pub fn pinned_fractions(&self) -> Vec<f64> {
        self.groups.iter().filter(|g| !g.is_unpinned).map(|g| g.fraction).collect()
    }

    /// Fractions the view reports for the pinned columns, in order. Extra values or columns are left alone.
    pub fn apply_pinned_fractions(&mut self, fractions: &[f64]) {
        for (gi, &f) in self.pinned_indices().into_iter().zip(fractions) {
            self.groups[gi].fraction = f;
        }
    }

    /// Start dragging the divider right of pinned column `left_pinned`.
    pub fn begin_divider_drag(&self, left_pinned: usize) -> Option<DividerDrag> {
        DividerDrag::begin(&self.pinned_fractions(), left_pinned)
    }

    /// Set the dragged pair's fractions for a pointer at `pointer` (a share of the deck's width).
    pub fn drag_divider(&mut self, drag: &DividerDrag, pointer: f64) -> bool {
        let pinned = self.pinned_indices();
        let (Some(&l), Some(&r)) = (pinned.get(drag.left()), pinned.get(drag.left() + 1)) else { return false };
        let (a, b) = drag.fractions_at(pointer);
        self.groups[l].fraction = a;
        self.groups[r].fraction = b;
        true
    }

    /// Move the divider right of pinned column `left_pinned` by `delta_ratio` of the deck's width,
    /// clamped so each side keeps 15% to 85% of the pair.
    pub fn resize_divider(&mut self, left_pinned: usize, delta_ratio: f64) -> bool {
        let Some(drag) = self.begin_divider_drag(left_pinned) else { return false };
        self.drag_divider(&drag, drag.boundary() + delta_ratio)
    }

    /// The pinned columns as the drop geometry sees them.
    pub fn drop_columns(&self) -> Vec<DropColumn> {
        self.groups
            .iter()
            .filter(|g| !g.is_unpinned)
            .map(|g| DropColumn { fraction: g.fraction, is_pr_pane: g.is_pr_pane })
            .collect()
    }

    pub fn drop_target(&self, x: f64, width: f64) -> DropTarget {
        geometry::drop_target(&self.drop_columns(), x, width)
    }

    /// A tab dropped on pinned column `pinned_group`: a side opens a new column there, the middle
    /// moves it in at the end. The PR column takes no tab, so its middle opens a column to its right.
    pub fn drop_tab(&mut self, host_id: &str, pinned_group: usize, side: DropSide) -> bool {
        let pinned = self.pinned_indices();
        let Some(&last) = pinned.last() else { return false };
        let target = pinned.get(pinned_group).copied().unwrap_or(last);
        let side = if self.groups[target].is_pr_pane && side == DropSide::Center { DropSide::Right } else { side };
        match side {
            DropSide::Left => self.split_at(host_id, target, target),
            DropSide::Right => self.split_at(host_id, target + 1, target),
            DropSide::Center => self.move_to(host_id, target, self.groups[target].tabs.len()),
        }
    }

    /// A spacer or PR column (pinned position `from_pinned`) dropped beside pinned column
    /// `pinned_group`: left lands before it, anything else after it.
    pub fn drop_spacer(&mut self, from_pinned: usize, pinned_group: usize, side: DropSide) -> bool {
        let pinned = self.pinned_indices();
        let Some(&from) = pinned.get(from_pinned) else { return false };
        if self.groups[from].holds_tabs() {
            return false;
        }
        let at = pinned.get(pinned_group).copied().unwrap_or(pinned[pinned.len() - 1]);
        self.move_group_to(from, if side == DropSide::Left { at } else { at + 1 })
    }

    /// The columns for saving. Every slot, and every closed tab of a host still alive, also names its
    /// session, so a host that comes back under a new id (restart, reboot resume) finds its place.
    pub fn snapshot(&self, session_of: impl Fn(&T::Host) -> String, is_live: impl Fn(&T::Host) -> bool) -> DeckLayout {
        let slots: Vec<&ClosedSlot<T::Host>> = self.closed.iter().filter(|c| is_live(&c.host)).collect();
        DeckLayout {
            closed_columns: slots
                .iter()
                .map(|c| c.group.and_then(|id| self.index_of_group(id)).map_or(-1, |i| i as i32))
                .collect(),
            closed_indexes: slots.iter().map(|c| c.index).collect(),
            focused: i32::try_from(self.focused).unwrap_or(i32::MAX),
            columns: self
                .groups
                .iter()
                .map(|g| DeckColumn {
                    hosts: g.tabs.iter().map(|t| t.host_id().to_owned()).collect(),
                    sessions: g.tabs.iter().map(|t| session_of(t.host())).collect(),
                    active: g.active.clone().unwrap_or_default(),
                    fraction: g.fraction,
                    spacer: g.is_spacer || g.is_pr_pane,
                    panel: if g.is_pr_pane { PR_PANEL.to_owned() } else { String::new() },
                    unpinned: g.is_unpinned,
                    unpin_order: g.unpin_order,
                    ..Default::default()
                })
                .collect(),
            closed_hosts: slots.iter().map(|c| c.host.host_id().to_owned()).collect(),
            closed_sessions: slots.iter().map(|c| session_of(&c.host)).collect(),
            ..Default::default()
        }
    }

    /// Rebuild the columns from a saved layout for the hosts alive now. A slot takes the host it
    /// names, or else a live host running the slot's session under another id. A host whose tab was
    /// closed stays closed. Hosts nothing claims go into the last pinned session column; session
    /// columns left empty are dropped, spacers are kept.
    pub fn restore(&mut self, layout: &DeckLayout, hosts: &[T::Host], mut tab_for: impl FnMut(T::Host) -> T) {
        let mut by_id: HashMap<&str, &T::Host> = HashMap::new();
        for h in hosts {
            by_id.entry(h.host_id()).or_insert(h);
        }
        let named: HashSet<&str> = layout
            .columns
            .iter()
            .flat_map(|c| c.hosts.iter())
            .chain(layout.closed_hosts.iter())
            .map(String::as_str)
            .filter(|id| by_id.contains_key(id))
            .collect();
        let mut by_session: HashMap<String, VecDeque<&T::Host>> = HashMap::new();
        for h in hosts.iter().filter(|h| !named.contains(h.host_id()) && !h.session_id().is_empty()) {
            by_session.entry(session_key(h.session_id())).or_default().push_back(h);
        }
        let mut placed: HashSet<String> = HashSet::new();
        let mut focused: Option<GroupId> = None;
        let mut restored: Vec<Option<GroupId>> = vec![None; layout.columns.len()];
        self.groups.clear();
        self.closed.clear();
        for (c, col) in layout.columns.iter().enumerate() {
            let mut g = self.new_group();
            g.fraction = if col.fraction > 0.0 { col.fraction } else { 1.0 };
            for (i, saved) in col.hosts.iter().enumerate() {
                let Some(host) = claim(&by_id, &mut by_session, saved, at(&col.sessions, i)) else { continue };
                if !placed.insert(host.host_id().to_owned()) {
                    continue;
                }
                let tab = tab_for(host.clone());
                if *saved == col.active {
                    g.active = Some(tab.host_id().to_owned());
                }
                g.tabs.push(tab);
            }
            g.is_pr_pane = col.panel == PR_PANEL && g.tabs.is_empty() && self.pr_pane().is_none();
            g.is_spacer = col.spacer && g.tabs.is_empty() && !g.is_pr_pane;
            g.is_unpinned = col.unpinned && !g.is_spacer;
            g.unpin_order = if g.is_unpinned { col.unpin_order } else { 0 };
            if g.tabs.is_empty() && g.holds_tabs() {
                continue;
            }
            if g.active.is_none() {
                g.show_last();
            }
            restored[c] = Some(g.id);
            if i64::try_from(c).is_ok_and(|c| c == i64::from(layout.focused)) {
                focused = Some(g.id);
            }
            self.groups.push(g);
        }
        for (i, saved) in layout.closed_hosts.iter().enumerate() {
            let Some(host) = claim(&by_id, &mut by_session, saved, at(&layout.closed_sessions, i)) else { continue };
            if !placed.insert(host.host_id().to_owned()) {
                continue;
            }
            let column = layout.closed_columns.get(i).copied().unwrap_or(-1);
            let group = usize::try_from(column).ok().and_then(|c| restored.get(c).copied().flatten());
            let index = layout.closed_indexes.get(i).copied().unwrap_or(0);
            self.remember_closed(ClosedSlot { host: host.clone(), group, index });
        }
        let rest: Vec<&T::Host> = hosts.iter().filter(|h| placed.insert(h.host_id().to_owned())).collect();
        if !rest.is_empty() {
            let gi = match self.groups.iter().rposition(|g| g.holds_tabs() && !g.is_unpinned) {
                Some(gi) => gi,
                None => {
                    let g = self.new_group();
                    self.groups.push(g);
                    self.groups.len() - 1
                }
            };
            let g = &mut self.groups[gi];
            for host in rest {
                g.tabs.push(tab_for(host.clone()));
            }
            if g.active.is_none() {
                g.show_last();
            }
        }
        self.focused = match focused.and_then(|id| self.index_of_group(id)) {
            Some(i) => i,
            None => (layout.focused.max(0) as usize).min(self.groups.len().saturating_sub(1)),
        };
        if self.focused_group().is_some_and(|g| g.is_unpinned) {
            self.focused = self.nearest_pinned(self.focused);
        }
    }
}

/// The host a saved slot names by id, else the next live host running its session.
fn claim<'h, H: HostRef>(
    by_id: &HashMap<&str, &'h H>,
    by_session: &mut HashMap<String, VecDeque<&'h H>>,
    saved: &str,
    session: &str,
) -> Option<&'h H> {
    if let Some(&host) = by_id.get(saved) {
        return Some(host);
    }
    if session.is_empty() {
        return None;
    }
    by_session.get_mut(&session_key(session))?.pop_front()
}

/// Session ids match case-insensitively, as the C# restore's `OrdinalIgnoreCase` does.
fn session_key(session_id: &str) -> String {
    session_id.to_uppercase()
}

fn at(list: &[String], i: usize) -> &str {
    list.get(i).map_or("", String::as_str)
}
