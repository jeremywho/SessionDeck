use crate::{
    Board, DeckLayout, DesktopSessionEntry, DesktopSessionsPayload, DeviceInfo, ExternalSessionEntry, MachineLoad,
    ProfilesResult, ProtocolError, RelayStatus, SessionGroup, Settings, UsageSnapshot,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// `GET /desktop/snapshot`: everything a desktop needs to draw before the first event.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DesktopSnapshot {
    pub sessions: Vec<DesktopSessionEntry>,
    pub external: Vec<ExternalSessionEntry>,
    pub external_count: i32,
    pub groups: Vec<SessionGroup>,
    pub deck: DeckLayout,
    pub settings: Settings,
    pub usage: UsageSnapshot,
    /// The PR board, under `prs` here and under `board` in events and toggle responses.
    pub prs: Board,
    pub machine: Option<MachineLoad>,
    pub relay: Option<RelayStatus>,
    pub profiles: ProfilesResult,
    pub folders: Vec<String>,
    pub devices: Vec<DeviceInfo>,
}

/// A `WS /desktop/events` frame of a type this build knows. Use [`parse_desktop_event`] to read a
/// frame, so a type added by a newer daemon is reported instead of failing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
#[allow(clippy::large_enum_variant)]
pub enum DesktopEvent {
    Sessions(DesktopSessionsPayload),
    Usage {
        usage: UsageSnapshot,
    },
    Prs {
        board: Board,
    },
    /// The board changed only in when it was fetched or its last error; update those in place.
    PrsFetched {
        #[serde(default)]
        fetched_at: Option<String>,
        #[serde(default)]
        error: String,
    },
    Machine {
        #[serde(default)]
        machine: Option<MachineLoad>,
    },
    Relay {
        #[serde(default)]
        relay: Option<RelayStatus>,
    },
    Settings {
        settings: Settings,
    },
    /// A host was restarted, asked for or unattended. `host` is null when no scan has found the new
    /// host yet; the next `sessions` frame carries it.
    HostReplaced {
        old_host_id: String,
        new_host_id: String,
        #[serde(default)]
        host: Option<DesktopSessionEntry>,
    },
    /// The paired phones, whole, after one paired or was revoked.
    Devices {
        #[serde(default)]
        devices: Vec<DeviceInfo>,
    },
}

impl DesktopEvent {
    pub const KNOWN_TYPES: [&'static str; 9] =
        ["sessions", "usage", "prs", "prsFetched", "machine", "relay", "settings", "hostReplaced", "devices"];
}

/// A frame read off `WS /desktop/events`.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum IncomingDesktopEvent {
    Known(DesktopEvent),
    /// A `type` this build does not know, kept whole.
    Unknown { event_type: String, raw: Value },
}

/// Reads one event frame. An unknown `type` is returned as [`IncomingDesktopEvent::Unknown`]; a
/// known type whose payload does not parse is an error.
pub fn parse_desktop_event(text: &str) -> Result<IncomingDesktopEvent, ProtocolError> {
    let raw: Value = serde_json::from_str(text)?;
    let event_type = raw.get("type").and_then(Value::as_str).ok_or(ProtocolError::MissingType)?.to_owned();
    if DesktopEvent::KNOWN_TYPES.contains(&event_type.as_str()) {
        Ok(IncomingDesktopEvent::Known(serde_json::from_value(raw)?))
    } else {
        Ok(IncomingDesktopEvent::Unknown { event_type, raw })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pr_board::tests::BOARD_JSON;
    use crate::session::tests::ENTRY_JSON;
    use crate::test_util::{normalize, round_trip};
    use serde_json::json;

    const USAGE_JSON: &str = r#"{"source":"cpa","email":"someone@example.com","organization":"","accountUuid":"acct-1","stateLabel":"","isStale":false,"proxyUp":true,"fetchedAtUtc":"2026-12-18T09:00:00Z","meters":[{"label":"Weekly","percent":12,"severity":"normal","resetsAtUtc":"2026-12-22T00:00:00Z","note":"","readAtUtc":null,"tooltip":""}]}"#;
    const MACHINE_JSON: &str = r#"{"cpuPercent":9,"memoryPercent":55,"memoryUsedGb":35.2,"memoryTotalGb":64,"gpuPercent":1,"sampledAtUtc":"2026-12-18T09:00:00Z"}"#;
    const RELAY_JSON: &str = r#"{"state":"connected","reason":null,"connectedSinceUtc":"2026-12-18T07:00:00Z","lastProbeUtc":"2026-12-18T09:00:00Z"}"#;
    const SETTINGS_JSON: &str = r#"{"theme":"Dark","alwaysOnTop":false,"windowWidth":0,"windowHeight":0,"columnVisible":{},"columnOrder":{},"columnWidth":{},"layoutVersion":0,"resumeFlags":"--dangerously-skip-permissions","codexFlags":"--dangerously-bypass-approvals-and-sandbox","flagsVersion":2,"dockPosition":"Free","windowLeft":null,"windowTop":null,"windowMaximized":false,"zoom":1,"sidebarWidth":0,"chatZoom":1,"chatColumnWidth":null,"showInTaskbar":true,"terminalFont":"CaskaydiaCove NF","terminalFontSize":12,"terminalOpacity":100,"windowBackdrop":"None","terminalScheme":"Campbell","recentFolders":[],"lastClaudeModel":"","lastClaudeEffort":"","lastCodexModel":"","lastCodexEffort":"","autoRestartOnUpdate":true,"hibernateIdleHours":24,"rowOrder":"State","readAt":null,"sessionGroups":[{"name":"G","collapsed":false,"members":["s1"]}],"deck":{"columns":[],"focused":0,"closedHosts":[],"closedSessions":[],"closedColumns":[],"closedIndexes":[]},"prPaneIntroduced":true,"prRepoRoots":["C:\\Repos","C:\\Data\\Repos"],"prExpandedSeries":[],"prCollapsedSections":[],"runOnLogin":true,"gateway":{"enabled":false,"port":7420,"relay":{"enabled":false,"sshHost":"0a.gg","sshPort":2222,"sshUser":"sdtunnel","remotePort":8103,"publicUrl":"https://sessiondeck.0a.gg","key":""}},"Experimental":{"on":true}}"#;

    fn known(text: &str) -> DesktopEvent {
        match parse_desktop_event(text).unwrap() {
            IncomingDesktopEvent::Known(e) => {
                let written = serde_json::to_value(&e).unwrap();
                let original: Value = serde_json::from_str(text).unwrap();
                assert_eq!(normalize(written), normalize(original), "event does not serialize back to the C# frame");
                e
            }
            other => panic!("expected a known event, got {other:?}"),
        }
    }

    #[test]
    fn sessions_event() {
        let text = format!(r#"{{"type":"sessions","sessions":[{ENTRY_JSON}],"external":[],"externalCount":0}}"#);
        match known(&text) {
            DesktopEvent::Sessions(p) => {
                assert_eq!(p.sessions[0].host_id, "a1b2c3d4");
                assert_eq!(p.external_count, 0);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn usage_event() {
        match known(&format!(r#"{{"type":"usage","usage":{USAGE_JSON}}}"#)) {
            DesktopEvent::Usage { usage } => assert!(usage.proxy_up),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn prs_event() {
        match known(&format!(r#"{{"type":"prs","board":{BOARD_JSON}}}"#)) {
            DesktopEvent::Prs { board } => assert_eq!(board.total, 5),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn prs_fetched_event() {
        match known(r#"{"type":"prsFetched","fetchedAt":"2026-12-18T09:01:00Z","error":""}"#) {
            DesktopEvent::PrsFetched { fetched_at, error } => {
                assert_eq!(fetched_at.as_deref(), Some("2026-12-18T09:01:00Z"));
                assert!(error.is_empty());
            }
            other => panic!("{other:?}"),
        }
        match known(r#"{"type":"prsFetched","fetchedAt":null,"error":"gh: rate limited"}"#) {
            DesktopEvent::PrsFetched { fetched_at: None, error } => assert_eq!(error, "gh: rate limited"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn machine_event_with_value_and_null() {
        match known(&format!(r#"{{"type":"machine","machine":{MACHINE_JSON}}}"#)) {
            DesktopEvent::Machine { machine: Some(m) } => assert_eq!(m.cpu_percent, 9),
            other => panic!("{other:?}"),
        }
        assert_eq!(known(r#"{"type":"machine","machine":null}"#), DesktopEvent::Machine { machine: None });
    }

    #[test]
    fn relay_event_with_value_and_null() {
        match known(&format!(r#"{{"type":"relay","relay":{RELAY_JSON}}}"#)) {
            DesktopEvent::Relay { relay: Some(r) } => assert_eq!(r.state, "connected"),
            other => panic!("{other:?}"),
        }
        assert_eq!(known(r#"{"type":"relay","relay":null}"#), DesktopEvent::Relay { relay: None });
    }

    #[test]
    fn settings_event_keeps_unknown_keys() {
        match known(&format!(r#"{{"type":"settings","settings":{SETTINGS_JSON}}}"#)) {
            DesktopEvent::Settings { settings } => {
                assert!(!settings.gateway.enabled);
                assert_eq!(settings.unknown["Experimental"], json!({"on": true}));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn host_replaced_with_host_and_with_null() {
        match known(&format!(r#"{{"type":"hostReplaced","oldHostId":"h1","newHostId":"a1b2c3d4","host":{ENTRY_JSON}}}"#)) {
            DesktopEvent::HostReplaced { old_host_id, new_host_id, host: Some(host) } => {
                assert_eq!(old_host_id, "h1");
                assert_eq!(new_host_id, host.host_id);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            known(r#"{"type":"hostReplaced","oldHostId":"h1","newHostId":"h2","host":null}"#),
            DesktopEvent::HostReplaced { old_host_id: "h1".into(), new_host_id: "h2".into(), host: None }
        );
    }

    #[test]
    fn devices_event_lists_every_paired_phone() {
        let text = r#"{"type":"devices","devices":[{"id":"abc123def456","name":"iPhone","pairedAtUtc":"2026-12-01T00:00:00Z","lastSeenUtc":"2026-12-18T08:00:00Z"}]}"#;
        match known(text) {
            DesktopEvent::Devices { devices } => {
                assert_eq!(devices.len(), 1);
                assert_eq!((devices[0].id.as_str(), devices[0].name.as_str()), ("abc123def456", "iPhone"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(known(r#"{"type":"devices","devices":[]}"#), DesktopEvent::Devices { devices: Vec::new() });
    }

    #[test]
    fn unknown_type_is_returned_not_failed() {
        let text = r#"{"type":"toast","message":"Update ready","level":2}"#;
        match parse_desktop_event(text).unwrap() {
            IncomingDesktopEvent::Unknown { event_type, raw } => {
                assert_eq!(event_type, "toast");
                assert_eq!(raw["message"], "Update ready");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn known_type_with_bad_payload_and_malformed_frames_are_errors() {
        assert!(matches!(parse_desktop_event(r#"{"type":"usage","usage":"nope"}"#), Err(ProtocolError::Json(_))));
        assert!(matches!(parse_desktop_event(r#"{"type":"hostReplaced"}"#), Err(ProtocolError::Json(_))));
        assert!(matches!(parse_desktop_event(r#"{"usage":{}}"#), Err(ProtocolError::MissingType)));
        assert!(matches!(parse_desktop_event(r#"{"type":5}"#), Err(ProtocolError::MissingType)));
        assert!(matches!(parse_desktop_event("not json"), Err(ProtocolError::Json(_))));
    }

    #[test]
    fn known_types_cover_every_variant() {
        let samples = [
            r#"{"type":"sessions","sessions":[],"external":[],"externalCount":0}"#.to_string(),
            format!(r#"{{"type":"usage","usage":{USAGE_JSON}}}"#),
            format!(r#"{{"type":"prs","board":{BOARD_JSON}}}"#),
            r#"{"type":"prsFetched","fetchedAt":null,"error":""}"#.to_string(),
            r#"{"type":"machine","machine":null}"#.to_string(),
            r#"{"type":"relay","relay":null}"#.to_string(),
            format!(r#"{{"type":"settings","settings":{SETTINGS_JSON}}}"#),
            r#"{"type":"hostReplaced","oldHostId":"a","newHostId":"b","host":null}"#.to_string(),
            r#"{"type":"devices","devices":[]}"#.to_string(),
        ];
        assert_eq!(samples.len(), DesktopEvent::KNOWN_TYPES.len());
        for (sample, ty) in samples.iter().zip(DesktopEvent::KNOWN_TYPES) {
            let e = known(sample);
            assert_eq!(serde_json::to_value(&e).unwrap()["type"], ty);
        }
    }

    #[test]
    fn desktop_snapshot_round_trips() {
        let text = format!(
            r#"{{
  "sessions": [{ENTRY_JSON}],
  "external": [{{"sessionId":"x1","provider":"Codex","pid":12,"name":"n","cwd":"C:\\","state":"Idle","modelChip":"","kind":"tui","transcriptPath":""}}],
  "externalCount": 1,
  "groups": [{{"name":"G","collapsed":false,"members":["s1"]}}],
  "deck": {{"columns":[{{"hosts":["a1b2c3d4"],"sessions":["0b341f64-fa57-447d-9714-69ffdcf01e2d"],"active":"a1b2c3d4","fraction":1,"spacer":false,"panel":"","unpinned":false,"unpinOrder":0}}],"focused":0,"closedHosts":[],"closedSessions":[],"closedColumns":[],"closedIndexes":[]}},
  "settings": {SETTINGS_JSON},
  "usage": {USAGE_JSON},
  "prs": {BOARD_JSON},
  "machine": {MACHINE_JSON},
  "relay": null,
  "profiles": {{"hereticAvailable":false,"accounts":[]}},
  "folders": ["C:\\Data\\Repos\\SessionDeck"],
  "devices": [{{"id":"abc123def456","name":"iPhone","pairedAtUtc":"2026-12-01T00:00:00Z","lastSeenUtc":"2026-12-18T08:00:00Z"}}]
}}"#
        );
        let s: DesktopSnapshot = round_trip(&text);
        assert_eq!(s.sessions.len(), 1);
        assert_eq!(s.external_count, 1);
        assert_eq!(s.deck.columns[0].active, "a1b2c3d4");
        assert_eq!(s.prs.total, 5);
        assert!(s.machine.is_some());
        assert!(s.relay.is_none());
        assert_eq!(s.devices[0].name, "iPhone");
        assert_eq!(s.settings.unknown["Experimental"], json!({"on": true}));
    }
}
