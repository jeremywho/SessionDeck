use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The deck's columns as last laid out: which hosts each held, which was showing, its share of the width.
///
/// Written camelCase (the daemon's `PUT /desktop/layout` shape) and read in either camelCase or the
/// PascalCase `settings.json` uses. Keys this build does not know are kept in `unknown` and written back.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DeckLayout {
    #[serde(alias = "Columns")]
    pub columns: Vec<DeckColumn>,
    #[serde(alias = "Focused")]
    pub focused: i32,
    /// Hosts still running whose tab was closed, and their sessions (same index).
    #[serde(alias = "ClosedHosts")]
    pub closed_hosts: Vec<String>,
    #[serde(alias = "ClosedSessions")]
    pub closed_sessions: Vec<String>,
    /// Where each closed tab sat (same index): its column in `columns` (-1 once that column is gone) and its index there.
    #[serde(alias = "ClosedColumns")]
    pub closed_columns: Vec<i32>,
    #[serde(alias = "ClosedIndexes")]
    pub closed_indexes: Vec<i32>,
    #[serde(flatten)]
    pub unknown: Map<String, Value>,
}

impl Default for DeckLayout {
    fn default() -> Self {
        Self {
            columns: Vec::new(),
            focused: 0,
            closed_hosts: Vec::new(),
            closed_sessions: Vec::new(),
            closed_columns: Vec::new(),
            closed_indexes: Vec::new(),
            unknown: Map::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DeckColumn {
    #[serde(alias = "Hosts")]
    pub hosts: Vec<String>,
    /// The session each host in `hosts` runs (same index), so a slot outlives its host id.
    #[serde(alias = "Sessions")]
    pub sessions: Vec<String>,
    #[serde(alias = "Active")]
    pub active: String,
    #[serde(alias = "Fraction")]
    pub fraction: f64,
    #[serde(alias = "Spacer")]
    pub spacer: bool,
    /// [`DeckColumn::PR_PANEL`] for the pull requests column, which is also saved with `spacer` set so
    /// a build that predates it keeps the slot.
    #[serde(alias = "Panel")]
    pub panel: String,
    #[serde(alias = "Unpinned")]
    pub unpinned: bool,
    #[serde(alias = "UnpinOrder")]
    pub unpin_order: i32,
    #[serde(flatten)]
    pub unknown: Map<String, Value>,
}

impl DeckColumn {
    pub const PR_PANEL: &'static str = PR_PANEL;
}

pub const PR_PANEL: &str = "prs";

impl Default for DeckColumn {
    fn default() -> Self {
        Self {
            hosts: Vec::new(),
            sessions: Vec::new(),
            active: String::new(),
            fraction: 1.0,
            spacer: false,
            panel: String::new(),
            unpinned: false,
            unpin_order: 0,
            unknown: Map::new(),
        }
    }
}

/// What the deck needs of a host: the id its tab is keyed by, and the session it runs, which
/// survives a restart under a new host id.
pub trait HostRef: Clone {
    fn host_id(&self) -> &str;
    fn session_id(&self) -> &str;
}

/// The plain host the deck works with when the caller has nothing richer.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct DeckHost {
    pub id: String,
    pub session_id: String,
}

impl DeckHost {
    pub fn new(id: impl Into<String>, session_id: impl Into<String>) -> Self {
        Self { id: id.into(), session_id: session_id.into() }
    }
}

impl HostRef for DeckHost {
    fn host_id(&self) -> &str {
        &self.id
    }

    fn session_id(&self) -> &str {
        &self.session_id
    }
}

/// A tab the deck can hold. Its host is kept by the model after the tab is closed, so a host that
/// comes back finds its slot.
pub trait DeckTab {
    type Host: HostRef;

    fn host(&self) -> &Self::Host;

    fn host_id(&self) -> &str {
        self.host().host_id()
    }
}

impl DeckTab for DeckHost {
    type Host = DeckHost;

    fn host(&self) -> &DeckHost {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample() -> DeckLayout {
        DeckLayout {
            columns: vec![
                DeckColumn {
                    hosts: vec!["a".into(), "b".into()],
                    sessions: vec!["s-a".into(), "s-b".into()],
                    active: "b".into(),
                    fraction: 0.6,
                    ..Default::default()
                },
                DeckColumn { spacer: true, panel: PR_PANEL.into(), fraction: 0.4, unpinned: true, unpin_order: 2, ..Default::default() },
            ],
            focused: 1,
            closed_hosts: vec!["c".into()],
            closed_sessions: vec!["s-c".into()],
            closed_columns: vec![-1],
            closed_indexes: vec![3],
            unknown: Map::new(),
        }
    }

    #[test]
    fn serializes_camel_case_with_every_field_present() {
        let v = serde_json::to_value(sample()).unwrap();
        assert_eq!(v["focused"], json!(1));
        assert_eq!(v["closedHosts"], json!(["c"]));
        assert_eq!(v["closedSessions"], json!(["s-c"]));
        assert_eq!(v["closedColumns"], json!([-1]));
        assert_eq!(v["closedIndexes"], json!([3]));
        let col = &v["columns"][0];
        assert_eq!(col["hosts"], json!(["a", "b"]));
        assert_eq!(col["sessions"], json!(["s-a", "s-b"]));
        assert_eq!(col["active"], json!("b"));
        assert_eq!(col["fraction"], json!(0.6));
        assert_eq!(col["spacer"], json!(false));
        assert_eq!(col["panel"], json!(""));
        assert_eq!(col["unpinned"], json!(false));
        assert_eq!(col["unpinOrder"], json!(0));
        assert_eq!(v["columns"][1]["unpinOrder"], json!(2));
        assert!(v.get("Columns").is_none());
    }

    #[test]
    fn camel_case_round_trips() {
        let text = serde_json::to_string(&sample()).unwrap();
        let back: DeckLayout = serde_json::from_str(&text).unwrap();
        assert_eq!(sample(), back);
    }

    #[test]
    fn pascal_case_from_settings_json_reads_and_writes_back_camel_case() {
        let pascal = json!({
            "Columns": [
                { "Hosts": ["a", "b"], "Sessions": ["s-a", "s-b"], "Active": "b", "Fraction": 0.6,
                  "Spacer": false, "Panel": "", "Unpinned": false, "UnpinOrder": 0 },
                { "Hosts": [], "Sessions": [], "Active": "", "Fraction": 0.4,
                  "Spacer": true, "Panel": "prs", "Unpinned": true, "UnpinOrder": 2 }
            ],
            "Focused": 1,
            "ClosedHosts": ["c"],
            "ClosedSessions": ["s-c"],
            "ClosedColumns": [-1],
            "ClosedIndexes": [3]
        });
        let layout: DeckLayout = serde_json::from_value(pascal).unwrap();
        assert_eq!(sample(), layout);
        let again: DeckLayout = serde_json::from_str(&serde_json::to_string(&layout).unwrap()).unwrap();
        assert_eq!(sample(), again);
    }

    #[test]
    fn missing_keys_take_the_csharp_defaults() {
        let layout: DeckLayout = serde_json::from_value(json!({ "columns": [{ "hosts": ["a"] }] })).unwrap();
        assert_eq!(layout.focused, 0);
        assert!(layout.closed_hosts.is_empty() && layout.closed_columns.is_empty());
        let col = &layout.columns[0];
        assert_eq!(col.fraction, 1.0);
        assert_eq!(col.active, "");
        assert_eq!(col.panel, "");
        assert!(!col.spacer && !col.unpinned);
        assert_eq!(col.unpin_order, 0);

        let empty: DeckLayout = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, DeckLayout::default());
    }

    #[test]
    fn unknown_keys_survive_a_round_trip_at_both_levels() {
        let raw = json!({
            "Columns": [{ "Hosts": ["a"], "Fraction": 1, "Future": { "x": 1 } }],
            "Focused": 0,
            "LaterField": [1, 2]
        });
        let layout: DeckLayout = serde_json::from_value(raw).unwrap();
        assert_eq!(layout.unknown.get("LaterField"), Some(&json!([1, 2])));
        assert_eq!(layout.columns[0].unknown.get("Future"), Some(&json!({ "x": 1 })));
        assert!(!layout.unknown.contains_key("Focused"));
        let v = serde_json::to_value(&layout).unwrap();
        assert_eq!(v["LaterField"], json!([1, 2]));
        assert_eq!(v["columns"][0]["Future"], json!({ "x": 1 }));
        assert_eq!(v["columns"][0]["fraction"], json!(1.0));
    }

    #[test]
    fn the_pr_panel_name_matches_the_csharp_constant() {
        assert_eq!(PR_PANEL, "prs");
        assert_eq!(DeckColumn::PR_PANEL, "prs");
    }
}
