use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

pub const DEFAULT_CLAUDE_FLAGS: &str = "--dangerously-skip-permissions";
pub const DEFAULT_CODEX_FLAGS: &str = "--dangerously-bypass-approvals-and-sandbox";
pub const DEFAULT_HIBERNATE_IDLE_HOURS: i32 = 24;
pub const ROW_ORDER_STATE: &str = "State";
pub const ROW_ORDER_NAME: &str = "Name";
pub const PR_PANEL: &str = "prs";

/// The daemon's settings as `/desktop/*` sends them: camelCase (`DesktopJson.Options`). The
/// PascalCase aliases let a `settings.json` read from disk parse too, but serialization is always
/// camelCase. Keys this build does not know, like C#'s `JsonExtensionData`, are kept verbatim in
/// `unknown`; dictionary keys are never re-cased.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    #[serde(alias = "Theme")]
    pub theme: String,
    #[serde(alias = "AlwaysOnTop")]
    pub always_on_top: bool,
    #[serde(alias = "WindowWidth")]
    pub window_width: f64,
    #[serde(alias = "WindowHeight")]
    pub window_height: f64,
    #[serde(alias = "ColumnVisible")]
    pub column_visible: BTreeMap<String, bool>,
    #[serde(alias = "ColumnOrder")]
    pub column_order: BTreeMap<String, i32>,
    #[serde(alias = "ColumnWidth")]
    pub column_width: BTreeMap<String, f64>,
    #[serde(alias = "LayoutVersion")]
    pub layout_version: i32,
    /// The "Claude flags" box; the key predates Codex support.
    #[serde(alias = "ResumeFlags")]
    pub resume_flags: String,
    #[serde(alias = "CodexFlags")]
    pub codex_flags: String,
    #[serde(alias = "FlagsVersion")]
    pub flags_version: i32,
    #[serde(alias = "DockPosition")]
    pub dock_position: String,
    #[serde(alias = "WindowLeft")]
    pub window_left: Option<f64>,
    #[serde(alias = "WindowTop")]
    pub window_top: Option<f64>,
    #[serde(alias = "WindowMaximized")]
    pub window_maximized: bool,
    #[serde(alias = "Zoom")]
    pub zoom: f64,
    /// 0 is unset: the deck's default width.
    #[serde(alias = "SidebarWidth")]
    pub sidebar_width: f64,
    #[serde(alias = "ChatZoom")]
    pub chat_zoom: f64,
    /// The chat column's chosen width before zoom; null is the stylesheet's.
    #[serde(alias = "ChatColumnWidth")]
    pub chat_column_width: Option<f64>,
    #[serde(alias = "ShowInTaskbar")]
    pub show_in_taskbar: bool,
    #[serde(alias = "TerminalFont")]
    pub terminal_font: String,
    #[serde(alias = "TerminalFontSize")]
    pub terminal_font_size: f64,
    #[serde(alias = "TerminalOpacity")]
    pub terminal_opacity: i32,
    #[serde(alias = "WindowBackdrop")]
    pub window_backdrop: String,
    #[serde(alias = "TerminalScheme")]
    pub terminal_scheme: String,
    #[serde(alias = "RecentFolders")]
    pub recent_folders: Vec<String>,
    #[serde(alias = "LastClaudeModel")]
    pub last_claude_model: String,
    #[serde(alias = "LastClaudeEffort")]
    pub last_claude_effort: String,
    #[serde(alias = "LastCodexModel")]
    pub last_codex_model: String,
    #[serde(alias = "LastCodexEffort")]
    pub last_codex_effort: String,
    #[serde(alias = "AutoRestartOnUpdate")]
    pub auto_restart_on_update: bool,
    /// Unload idle chat processes after this many hours without activity or viewing; 0 disables auto-hibernation.
    #[serde(alias = "HibernateIdleHours")]
    pub hibernate_idle_hours: i32,
    #[serde(alias = "RowOrder")]
    pub row_order: String,
    /// Session id -> unix ms last in view; null until the first launch with the feature seeds it.
    #[serde(alias = "ReadAt")]
    pub read_at: Option<BTreeMap<String, i64>>,
    #[serde(alias = "SessionGroups")]
    pub session_groups: Vec<SessionGroup>,
    #[serde(alias = "Deck")]
    pub deck: DeckLayout,
    #[serde(alias = "PrPaneIntroduced")]
    pub pr_pane_introduced: bool,
    #[serde(alias = "PrRepoRoots")]
    pub pr_repo_roots: Vec<String>,
    #[serde(alias = "PrExpandedSeries")]
    pub pr_expanded_series: Vec<String>,
    #[serde(alias = "PrCollapsedSections")]
    pub pr_collapsed_sections: Vec<String>,
    #[serde(alias = "RunOnLogin")]
    pub run_on_login: bool,
    #[serde(alias = "Gateway")]
    pub gateway: GatewaySettings,
    #[serde(flatten)]
    pub unknown: Map<String, Value>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: "Dark".into(),
            always_on_top: false,
            window_width: 0.0,
            window_height: 0.0,
            column_visible: BTreeMap::new(),
            column_order: BTreeMap::new(),
            column_width: BTreeMap::new(),
            layout_version: 0,
            resume_flags: DEFAULT_CLAUDE_FLAGS.into(),
            codex_flags: DEFAULT_CODEX_FLAGS.into(),
            flags_version: 0,
            dock_position: "Free".into(),
            window_left: None,
            window_top: None,
            window_maximized: false,
            zoom: 1.0,
            sidebar_width: 0.0,
            chat_zoom: 1.0,
            chat_column_width: None,
            show_in_taskbar: true,
            terminal_font: "CaskaydiaCove NF".into(),
            terminal_font_size: 12.0,
            terminal_opacity: 100,
            window_backdrop: "None".into(),
            terminal_scheme: "Campbell".into(),
            recent_folders: Vec::new(),
            last_claude_model: String::new(),
            last_claude_effort: String::new(),
            last_codex_model: String::new(),
            last_codex_effort: String::new(),
            auto_restart_on_update: true,
            hibernate_idle_hours: DEFAULT_HIBERNATE_IDLE_HOURS,
            row_order: ROW_ORDER_STATE.into(),
            read_at: None,
            session_groups: Vec::new(),
            deck: DeckLayout::default(),
            pr_pane_introduced: false,
            pr_repo_roots: vec![r"C:\Repos".into(), r"C:\Data\Repos".into()],
            pr_expanded_series: Vec::new(),
            pr_collapsed_sections: Vec::new(),
            run_on_login: true,
            gateway: GatewaySettings::default(),
            unknown: Map::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GatewaySettings {
    #[serde(alias = "Enabled")]
    pub enabled: bool,
    #[serde(alias = "Port")]
    pub port: u16,
    #[serde(alias = "Relay")]
    pub relay: RelaySettings,
    #[serde(flatten)]
    pub unknown: Map<String, Value>,
}

impl Default for GatewaySettings {
    fn default() -> Self {
        Self { enabled: true, port: 7420, relay: RelaySettings::default(), unknown: Map::new() }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RelaySettings {
    #[serde(alias = "Enabled")]
    pub enabled: bool,
    #[serde(alias = "SshHost")]
    pub ssh_host: String,
    #[serde(alias = "SshPort")]
    pub ssh_port: u16,
    #[serde(alias = "SshUser")]
    pub ssh_user: String,
    #[serde(alias = "RemotePort")]
    pub remote_port: u16,
    #[serde(alias = "PublicUrl")]
    pub public_url: String,
    #[serde(alias = "Key")]
    pub key: String,
    #[serde(flatten)]
    pub unknown: Map<String, Value>,
}

impl Default for RelaySettings {
    fn default() -> Self {
        Self {
            enabled: false,
            ssh_host: "0a.gg".into(),
            ssh_port: 2222,
            ssh_user: "sdtunnel".into(),
            remote_port: 8103,
            public_url: "https://sessiondeck.0a.gg".into(),
            key: String::new(),
            unknown: Map::new(),
        }
    }
}

/// A named, collapsible set of sessions in the list. Members are session ids, or a host id for a
/// session that has not reported one yet.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SessionGroup {
    #[serde(alias = "Name")]
    pub name: String,
    #[serde(alias = "Collapsed")]
    pub collapsed: bool,
    #[serde(alias = "Members")]
    pub members: Vec<String>,
    #[serde(flatten)]
    pub unknown: Map<String, Value>,
}

/// `PUT /desktop/groups` body and response.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GroupsEnvelope {
    pub groups: Vec<SessionGroup>,
}

/// The deck's columns as last laid out (`PUT /desktop/layout`, `snapshot.deck`, `settings.deck`).
/// The closed-tab lists run in parallel: index `i` of each describes one closed tab.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DeckLayout {
    #[serde(alias = "Columns")]
    pub columns: Vec<DeckColumn>,
    #[serde(alias = "Focused")]
    pub focused: i32,
    #[serde(alias = "ClosedHosts", deserialize_with = "nullable_strings")]
    pub closed_hosts: Vec<String>,
    #[serde(alias = "ClosedSessions", deserialize_with = "nullable_strings")]
    pub closed_sessions: Vec<String>,
    /// -1 once the column a closed tab sat in is gone.
    #[serde(alias = "ClosedColumns")]
    pub closed_columns: Vec<i32>,
    #[serde(alias = "ClosedIndexes")]
    pub closed_indexes: Vec<i32>,
    #[serde(flatten)]
    pub unknown: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DeckColumn {
    #[serde(alias = "Hosts", deserialize_with = "nullable_strings")]
    pub hosts: Vec<String>,
    /// The session each entry of `hosts` runs (same index).
    #[serde(alias = "Sessions", deserialize_with = "nullable_strings")]
    pub sessions: Vec<String>,
    #[serde(alias = "Active", deserialize_with = "nullable_string")]
    pub active: String,
    #[serde(alias = "Fraction")]
    pub fraction: f64,
    #[serde(alias = "Spacer")]
    pub spacer: bool,
    /// `"prs"` for the pull requests column, which is also saved with `spacer` set so an older
    /// build keeps the slot.
    #[serde(alias = "Panel", deserialize_with = "nullable_string")]
    pub panel: String,
    #[serde(alias = "Unpinned")]
    pub unpinned: bool,
    #[serde(alias = "UnpinOrder")]
    pub unpin_order: i32,
    #[serde(flatten)]
    pub unknown: Map<String, Value>,
}

fn nullable_string<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(d)?.unwrap_or_default())
}

fn nullable_strings<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    let items = Option::<Vec<Option<String>>>::deserialize(d)?.unwrap_or_default();
    Ok(items.into_iter().map(Option::unwrap_or_default).collect())
}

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

impl DeckColumn {
    pub const PR_PANEL: &'static str = PR_PANEL;

    pub fn is_pr_panel(&self) -> bool {
        self.panel == PR_PANEL
    }
}

/// `PATCH /desktop/settings`: only the keys set here are sent. The daemon merges `gateway` (and
/// `gateway.relay`) into what is there and replaces every other key whole.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SettingsPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub always_on_top: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_width: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_height: Option<f64>,
    /// `Some(None)` sends an explicit null.
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "double_option")]
    pub window_left: Option<Option<f64>>,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "double_option")]
    pub window_top: Option<Option<f64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_maximized: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zoom: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sidebar_width: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat_zoom: Option<f64>,
    /// `Some(None)` sends an explicit null: back to the stylesheet's width.
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "double_option")]
    pub chat_column_width: Option<Option<f64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_in_taskbar: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal_font: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal_font_size: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal_scheme: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_restart_on_update: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hibernate_idle_hours: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row_order: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume_flags: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codex_flags: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_on_login: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column_visible: Option<BTreeMap<String, bool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column_order: Option<BTreeMap<String, i32>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column_width: Option<BTreeMap<String, f64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_repo_roots: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recent_folders: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_pane_introduced: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_expanded_series: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_collapsed_sections: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gateway: Option<GatewayPatch>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GatewayPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay: Option<RelayPatch>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RelayPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssh_host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssh_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssh_user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

fn double_option<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::{normalize, round_trip};
    use serde_json::json;

    const WIRE_SETTINGS: &str = r#"{
  "theme": "Light",
  "alwaysOnTop": true,
  "windowWidth": 1280,
  "windowHeight": 900.5,
  "columnVisible": {"Pid": true, "LastTool": false},
  "columnOrder": {"Pid": 3, "Cwd": 5},
  "columnWidth": {"Cwd": 220.5},
  "layoutVersion": 4,
  "resumeFlags": "--dangerously-skip-permissions",
  "codexFlags": "--dangerously-bypass-approvals-and-sandbox",
  "flagsVersion": 2,
  "dockPosition": "Free",
  "windowLeft": 100,
  "windowTop": null,
  "windowMaximized": false,
  "zoom": 1.25,
  "sidebarWidth": 512.5,
  "chatZoom": 1.3,
  "chatColumnWidth": 900,
  "showInTaskbar": false,
  "terminalFont": "CaskaydiaCove NF",
  "terminalFontSize": 12,
  "terminalOpacity": 100,
  "windowBackdrop": "None",
  "terminalScheme": "Deck",
  "recentFolders": ["C:\\Data\\Repos\\SessionDeck", "C:\\Users\\Jeremy"],
  "lastClaudeModel": "opus",
  "lastClaudeEffort": "high",
  "lastCodexModel": "",
  "lastCodexEffort": "",
  "autoRestartOnUpdate": true,
  "hibernateIdleHours": 24,
  "rowOrder": "State",
  "readAt": {"0b341f64-fa57-447d-9714-69ffdcf01e2d": 1766048400000},
  "sessionGroups": [
    {"name": "SessionDeck", "collapsed": false, "members": ["0b341f64-fa57-447d-9714-69ffdcf01e2d", "h7f3a"], "FutureGroupFlag": "blue"}
  ],
  "deck": {
    "columns": [
      {"hosts": ["h1", "h2"], "sessions": ["s1", "s2"], "active": "h2", "fraction": 0.6, "spacer": false, "panel": "", "unpinned": false, "unpinOrder": 0},
      {"hosts": [], "sessions": [], "active": "", "fraction": 0.4, "spacer": true, "panel": "prs", "unpinned": true, "unpinOrder": 2, "FutureColumnKey": 7}
    ],
    "focused": 1,
    "closedHosts": ["h9"],
    "closedSessions": ["s9"],
    "closedColumns": [-1],
    "closedIndexes": [0],
    "FutureDeckKey": [1, 2]
  },
  "prPaneIntroduced": true,
  "prRepoRoots": ["C:\\Repos", "C:\\Data\\Repos"],
  "prExpandedSeries": ["trainerroad/trainerroadweb|Cleanup wave"],
  "prCollapsedSections": ["Draft"],
  "runOnLogin": true,
  "gateway": {
    "enabled": true,
    "port": 7420,
    "relay": {"enabled": true, "sshHost": "0a.gg", "sshPort": 2222, "sshUser": "sdtunnel", "remotePort": 8103, "publicUrl": "https://sessiondeck.0a.gg", "key": "k3y"},
    "FutureGatewayKey": {"x": 1}
  },
  "FutureTopLevelKey": {"nested": [true, "two", 3]},
  "AnotherNewKey": 42
}"#;

    #[test]
    fn wire_settings_round_trip_preserving_unknown_keys() {
        let s: Settings = round_trip(WIRE_SETTINGS);
        assert_eq!(s.theme, "Light");
        assert_eq!(s.window_left, Some(100.0));
        assert_eq!(s.window_top, None);
        assert_eq!(s.terminal_font_size, 12.0);
        assert_eq!(s.column_visible.get("LastTool"), Some(&false));
        assert_eq!(s.read_at.as_ref().unwrap()["0b341f64-fa57-447d-9714-69ffdcf01e2d"], 1766048400000);
        assert_eq!(s.unknown["FutureTopLevelKey"], json!({"nested": [true, "two", 3]}));
        assert_eq!(s.unknown["AnotherNewKey"], json!(42));
        assert_eq!(s.unknown.len(), 2);
        assert_eq!(s.session_groups[0].unknown["FutureGroupFlag"], json!("blue"));
        assert_eq!(s.deck.unknown["FutureDeckKey"], json!([1, 2]));
        assert!(s.deck.columns[1].is_pr_panel());
        assert_eq!(s.deck.columns[1].unknown["FutureColumnKey"], json!(7));
        assert_eq!(s.deck.closed_columns, vec![-1]);
        assert_eq!(s.gateway.unknown["FutureGatewayKey"], json!({"x": 1}));
        assert_eq!(s.gateway.relay.key, "k3y");
        assert_eq!((s.sidebar_width, s.chat_zoom, s.chat_column_width), (512.5, 1.3, Some(900.0)));
    }

    #[test]
    fn the_deck_view_sizes_default_when_missing_and_read_from_either_casing() {
        let s: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!((s.sidebar_width, s.chat_zoom, s.chat_column_width), (0.0, 1.0, None));

        let disk: Settings =
            serde_json::from_str(r#"{"SidebarWidth": 333, "ChatZoom": 0.8, "ChatColumnWidth": 720.5}"#).unwrap();
        assert_eq!((disk.sidebar_width, disk.chat_zoom, disk.chat_column_width), (333.0, 0.8, Some(720.5)));

        let reset: Settings = serde_json::from_str(r#"{"chatColumnWidth": null}"#).unwrap();
        assert_eq!(reset.chat_column_width, None);
        assert_eq!(serde_json::to_value(&reset).unwrap()["chatColumnWidth"], json!(null));
    }

    #[test]
    fn a_patch_sets_the_chat_width_or_sends_null_to_reset_it() {
        let widened = SettingsPatch {
            sidebar_width: Some(480.0),
            chat_zoom: Some(1.2),
            chat_column_width: Some(Some(960.0)),
            ..Default::default()
        };
        let v = serde_json::to_value(&widened).unwrap();
        assert_eq!(normalize(v), normalize(json!({"sidebarWidth": 480, "chatZoom": 1.2, "chatColumnWidth": 960})));

        let reset = SettingsPatch { chat_column_width: Some(None), ..Default::default() };
        assert_eq!(serde_json::to_value(&reset).unwrap(), json!({"chatColumnWidth": null}));

        let back: SettingsPatch = serde_json::from_str(r#"{"chatColumnWidth":null,"chatZoom":0.9}"#).unwrap();
        assert_eq!((back.chat_column_width, back.chat_zoom, back.sidebar_width), (Some(None), Some(0.9), None));
        let back: SettingsPatch = serde_json::from_str(r#"{"chatColumnWidth":700}"#).unwrap();
        assert_eq!(back.chat_column_width, Some(Some(700.0)));
    }

    #[test]
    fn missing_keys_take_csharp_defaults() {
        let s: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(s, Settings::default());
        assert_eq!(s.theme, "Dark");
        assert_eq!(s.zoom, 1.0);
        assert!(s.show_in_taskbar && s.run_on_login && s.auto_restart_on_update);
        assert_eq!(s.hibernate_idle_hours, DEFAULT_HIBERNATE_IDLE_HOURS);
        assert_eq!(s.terminal_font_size, 12.0);
        assert_eq!(s.terminal_opacity, 100);
        assert_eq!(s.resume_flags, DEFAULT_CLAUDE_FLAGS);
        assert_eq!(s.codex_flags, DEFAULT_CODEX_FLAGS);
        assert_eq!(s.pr_repo_roots, vec![r"C:\Repos".to_string(), r"C:\Data\Repos".to_string()]);
        assert!(s.gateway.enabled);
        assert_eq!(s.gateway.port, 7420);
        assert!(!s.gateway.relay.enabled);
        assert_eq!(s.gateway.relay.ssh_port, 2222);
        assert!(s.read_at.is_none());

        let col: DeckColumn = serde_json::from_str(r#"{"hosts":["h1"]}"#).unwrap();
        assert_eq!(col.fraction, 1.0);
        let g: GatewaySettings = serde_json::from_str(r#"{"port":9000}"#).unwrap();
        assert!(g.enabled);
        assert_eq!(g.relay.public_url, "https://sessiondeck.0a.gg");
    }

    #[test]
    fn pascal_case_disk_file_parses_into_known_fields() {
        let disk = r#"{
  "Theme": "Light",
  "Zoom": 1.5,
  "WindowLeft": null,
  "ReadAt": null,
  "SessionGroups": [{"Name": "G", "Collapsed": true, "Members": ["a"]}],
  "Deck": {"Columns": [{"Hosts": ["h"], "Sessions": ["s"], "Active": "h", "Fraction": 1, "Spacer": false, "Panel": "", "Unpinned": false, "UnpinOrder": 0}], "Focused": 0},
  "Gateway": {"Enabled": false, "Port": 7421, "Relay": {"Enabled": false, "Key": ""}},
  "SomethingNew": true
}"#;
        let s: Settings = serde_json::from_str(disk).unwrap();
        assert_eq!(s.theme, "Light");
        assert_eq!(s.zoom, 1.5);
        assert!(s.session_groups[0].collapsed);
        assert_eq!(s.deck.columns[0].active, "h");
        assert!(!s.gateway.enabled);
        assert_eq!(s.gateway.port, 7421);
        assert_eq!(s.unknown.len(), 1);
        assert_eq!(s.unknown["SomethingNew"], json!(true));
        let written = serde_json::to_value(&s).unwrap();
        assert_eq!(written["theme"], json!("Light"));
        assert!(written.get("Theme").is_none());
    }

    #[test]
    fn groups_envelope_round_trip() {
        let g: GroupsEnvelope = round_trip(
            r#"{"groups":[{"name":"A","collapsed":true,"members":["s1"]},{"name":"B","collapsed":false,"members":[]}]}"#,
        );
        assert_eq!(g.groups.len(), 2);
        assert!(g.groups[0].collapsed);
    }

    #[test]
    fn deck_layout_round_trip() {
        let d: DeckLayout = round_trip(
            r#"{"columns":[{"hosts":["h1"],"sessions":["s1"],"active":"h1","fraction":1,"spacer":false,"panel":"","unpinned":false,"unpinOrder":0}],"focused":0,"closedHosts":[],"closedSessions":[],"closedColumns":[],"closedIndexes":[]}"#,
        );
        assert_eq!(d.columns[0].hosts, vec!["h1"]);
    }

    #[test]
    fn settings_patch_sends_only_set_keys() {
        let patch = SettingsPatch {
            theme: Some("Light".into()),
            window_left: Some(None),
            gateway: Some(GatewayPatch { port: Some(7421), ..Default::default() }),
            ..Default::default()
        };
        let v = serde_json::to_value(&patch).unwrap();
        assert_eq!(normalize(v), normalize(json!({"theme": "Light", "windowLeft": null, "gateway": {"port": 7421}})));

        let back: SettingsPatch = serde_json::from_str(r#"{"windowLeft":null,"windowTop":12}"#).unwrap();
        assert_eq!(back.window_left, Some(None));
        assert_eq!(back.window_top, Some(Some(12.0)));
        assert_eq!(back.theme, None);
        assert_eq!(serde_json::to_string(&SettingsPatch::default()).unwrap(), "{}");
    }
}
