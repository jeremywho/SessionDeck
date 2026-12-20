use serde::{Deserialize, Serialize};

/// `%APPDATA%\SessionDeck\gateway.json`, written by `GatewayProcess.WriteRecord` with default
/// (PascalCase) System.Text.Json options, unlike the camelCase HTTP API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct GatewayRecord {
    pub pid: i32,
    pub start_ticks: i64,
    /// Phone (LAN) listener port; 0 while the phone gateway is off.
    pub port: u16,
    pub exe: String,
    pub admin_token: String,
    /// Absent from records written before the loopback desktop listener existed.
    #[serde(default)]
    pub desktop_port: u16,
}

impl GatewayRecord {
    /// The port that serves `/desktop/*`: the loopback listener when the record names one, else the
    /// single listener an older daemon ran.
    pub fn admin_port(&self) -> u16 {
        if self.desktop_port > 0 { self.desktop_port } else { self.port }
    }
}

/// A paired phone as `GET /desktop/snapshot` lists it (never the token hash).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    pub paired_at_utc: String,
    pub last_seen_utc: String,
}

/// `GET /desktop/devices`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DevicesEnvelope {
    pub devices: Vec<DeviceInfo>,
}

/// `POST /desktop/pair-code`. The QR payload and LAN base are null while the phone listener is off
/// or only reachable on loopback.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PairCodeResponse {
    pub code: String,
    pub expires_at_utc: Option<String>,
    pub qr_payload: Option<String>,
    pub lan_base: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MachineLoad {
    pub cpu_percent: i32,
    pub memory_percent: i32,
    pub memory_used_gb: f64,
    pub memory_total_gb: f64,
    pub gpu_percent: i32,
    pub sampled_at_utc: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RelayStatus {
    pub state: String,
    pub reason: Option<String>,
    pub connected_since_utc: Option<String>,
    pub last_probe_utc: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::{round_trip, struct_round_trip};

    #[test]
    fn gateway_record_reads_current_pascal_case_file() {
        let json = r#"{
  "Pid": 41236,
  "StartTicks": 639012345678901234,
  "Port": 7420,
  "Exe": "C:\\Users\\Jeremy\\AppData\\Local\\Programs\\SessionDeck\\SessionDeck.exe",
  "AdminToken": "9f2c1d0e8b7a6f5e4d3c2b1a09f8e7d6",
  "DesktopPort": 51234
}"#;
        let r: GatewayRecord = round_trip(json);
        assert_eq!(r.pid, 41236);
        assert_eq!(r.start_ticks, 639012345678901234);
        assert_eq!(r.port, 7420);
        assert_eq!(r.desktop_port, 51234);
        assert_eq!(r.admin_port(), 51234);
    }

    #[test]
    fn gateway_record_without_desktop_port_falls_back_to_port() {
        let json = r#"{"Pid":7,"StartTicks":1,"Port":7420,"Exe":"x.exe","AdminToken":"t"}"#;
        let r: GatewayRecord = serde_json::from_str(json).unwrap();
        assert_eq!(r.desktop_port, 0);
        assert_eq!(r.admin_port(), 7420);
        let written = serde_json::to_value(&r).unwrap();
        assert_eq!(written["DesktopPort"], 0);
        assert!(written.get("desktopPort").is_none());
    }

    #[test]
    fn gateway_record_with_phone_gateway_off_uses_desktop_port() {
        let json = r#"{"Pid":7,"StartTicks":1,"Port":0,"Exe":"x.exe","AdminToken":"t","DesktopPort":50001}"#;
        let r: GatewayRecord = serde_json::from_str(json).unwrap();
        assert_eq!(r.admin_port(), 50001);
    }

    #[test]
    fn gateway_record_rejects_camel_case() {
        let json = r#"{"pid":7,"startTicks":1,"port":7420,"exe":"x.exe","adminToken":"t"}"#;
        assert!(serde_json::from_str::<GatewayRecord>(json).is_err());
    }

    #[test]
    fn device_and_pair_code() {
        let d: DeviceInfo = round_trip(
            r#"{"id":"a1b2c3d4e5f6","name":"Jeremy's iPhone","pairedAtUtc":"2026-12-01T18:22:05.1234567Z","lastSeenUtc":"2026-12-18T09:00:00Z"}"#,
        );
        assert_eq!(d.name, "Jeremy's iPhone");

        let listed: DevicesEnvelope = round_trip(
            r#"{"devices":[{"id":"a1b2c3d4e5f6","name":"iPad","pairedAtUtc":"2026-12-01T18:22:05Z","lastSeenUtc":"2026-12-18T09:00:00Z"}]}"#,
        );
        assert_eq!(listed.devices[0].name, "iPad");
        assert!(serde_json::from_str::<DevicesEnvelope>("{}").unwrap().devices.is_empty());

        let p: PairCodeResponse = round_trip(
            r#"{"code":"ABCD2345","expiresAtUtc":"2026-12-18T09:05:00Z","qrPayload":"sessiondeck://pair?host=192.168.0.10&port=7420&code=ABCD2345","lanBase":"http://192.168.0.10:7420"}"#,
        );
        assert_eq!(p.lan_base.as_deref(), Some("http://192.168.0.10:7420"));

        let off: PairCodeResponse =
            round_trip(r#"{"code":"ABCD2345","expiresAtUtc":"2026-12-18T09:05:00Z","qrPayload":null,"lanBase":null}"#);
        assert!(off.qr_payload.is_none() && off.lan_base.is_none());
    }

    #[test]
    fn machine_load_and_relay_status() {
        let m: MachineLoad = round_trip(
            r#"{"cpuPercent":12,"memoryPercent":61,"memoryUsedGb":39.1,"memoryTotalGb":64,"gpuPercent":3,"sampledAtUtc":"2026-12-18T09:00:01.5Z"}"#,
        );
        assert_eq!(m.memory_total_gb, 64.0);

        let up: RelayStatus = round_trip(
            r#"{"state":"connected","reason":null,"connectedSinceUtc":"2026-12-18T08:00:00Z","lastProbeUtc":"2026-12-18T09:00:00Z"}"#,
        );
        assert_eq!(up.state, "connected");
        assert!(up.reason.is_none());

        let down: RelayStatus = struct_round_trip(r#"{"state":"retrying","reason":"ssh exited 255"}"#);
        assert_eq!(down.reason.as_deref(), Some("ssh exited 255"));
        assert!(down.connected_since_utc.is_none());
    }
}
