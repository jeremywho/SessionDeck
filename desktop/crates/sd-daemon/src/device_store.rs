//! The phones allowed to talk to the gateway (`Gateway/DeviceStore.cs`).
//!
//! A device is let in with a short code shown on the desktop, good for five minutes and for as many
//! devices as are paired in that time (an iPad and a phone from one code), and from then on by a
//! token only it holds; `devices.json` keeps the token's hash, so reading the file does not give the
//! token away.

use std::path::PathBuf;
use std::sync::Mutex;

use chrono::{DateTime, Duration, Utc};
use sha2::{Digest, Sha256};

use crate::atomic_file;
use crate::types::PairedDevice;

const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
const MAX_PAIR_ATTEMPTS: u32 = 5;

fn code_lifetime() -> Duration {
    Duration::minutes(5)
}

fn last_seen_write_interval() -> Duration {
    Duration::minutes(1)
}

/// `n` bytes from the OS generator: v4 UUIDs hashed, so their fixed version bits never show.
fn random_bytes(n: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(n);
    while out.len() < n {
        let mut h = Sha256::new();
        h.update(uuid::Uuid::new_v4().as_bytes());
        h.update(uuid::Uuid::new_v4().as_bytes());
        out.extend_from_slice(&h.finalize());
    }
    out.truncate(n);
    out
}

fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn hash(token: &str) -> String {
    hex_lower(&Sha256::digest(token.as_bytes()))
}

fn fixed_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

#[derive(Default)]
struct State {
    devices: Vec<PairedDevice>,
    code: Option<String>,
    code_issued_utc: Option<DateTime<Utc>>,
    failed_attempts: u32,
}

pub struct DeviceStore {
    path: PathBuf,
    state: Mutex<State>,
}

impl DeviceStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let devices = load(&path);
        Self { path, state: Mutex::new(State { devices, ..Default::default() }) }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn devices(&self) -> Vec<PairedDevice> {
        self.lock().devices.clone()
    }

    /// A fresh code, replacing any outstanding one; good for five minutes, for every device paired in that time.
    pub fn issue_pairing_code(&self, now_utc: DateTime<Utc>) -> String {
        let code: String = random_bytes(8).iter().map(|b| CODE_ALPHABET[*b as usize % CODE_ALPHABET.len()] as char).collect();
        let mut s = self.lock();
        s.code = Some(code.clone());
        s.code_issued_utc = Some(now_utc);
        s.failed_attempts = 0;
        code
    }

    pub fn code_expires_utc(&self) -> Option<DateTime<Utc>> {
        let s = self.lock();
        s.code.as_ref().and(s.code_issued_utc).map(|at| at + code_lifetime())
    }

    /// The new device's token (shown once, never stored) and its record; `None` for a wrong or expired code.
    pub fn redeem(&self, code: &str, device_name: &str, now_utc: DateTime<Utc>) -> Option<(String, PairedDevice)> {
        let mut s = self.lock();
        let (Some(current), Some(issued)) = (s.code.as_deref(), s.code_issued_utc) else {
            return None;
        };
        if now_utc - issued > code_lifetime() {
            s.code = None;
            s.code_issued_utc = None;
            s.failed_attempts = 0;
            return None;
        }
        let candidate = code.trim().to_ascii_uppercase();
        if !fixed_time_eq(candidate.as_bytes(), current.as_bytes()) {
            s.failed_attempts += 1;
            if s.failed_attempts >= MAX_PAIR_ATTEMPTS {
                s.code = None;
                s.code_issued_utc = None;
                s.failed_attempts = 0;
            }
            return None;
        }
        s.failed_attempts = 0;
        let token = hex_lower(&random_bytes(32));
        let name = device_name.trim();
        let device = PairedDevice {
            id: uuid::Uuid::new_v4().simple().to_string()[..12].to_string(),
            name: if name.is_empty() { "Phone".into() } else { name.into() },
            token_hash: hash(&token),
            paired_at_utc: now_utc,
            last_seen_utc: now_utc,
        };
        s.devices.push(device.clone());
        self.save(&s.devices);
        Some((token, device))
    }

    /// The device holding `token`, its last-seen time saved at most once a minute.
    pub fn authenticate(&self, token: Option<&str>, now_utc: DateTime<Utc>) -> Option<PairedDevice> {
        let token = token.filter(|t| !t.is_empty())?;
        let hashed = hash(token);
        let mut s = self.lock();
        let mut found = None;
        for (i, d) in s.devices.iter().enumerate() {
            if fixed_time_eq(d.token_hash.as_bytes(), hashed.as_bytes()) && found.is_none() {
                found = Some(i);
            }
        }
        let i = found?;
        if now_utc - s.devices[i].last_seen_utc >= last_seen_write_interval() {
            s.devices[i].last_seen_utc = now_utc;
            self.save(&s.devices);
        }
        Some(s.devices[i].clone())
    }

    pub fn revoke(&self, device_id: &str) -> bool {
        let mut s = self.lock();
        let before = s.devices.len();
        s.devices.retain(|d| d.id != device_id);
        let removed = s.devices.len() < before;
        if removed {
            self.save(&s.devices);
        }
        removed
    }

    fn save(&self, devices: &[PairedDevice]) {
        if let Ok(json) = serde_json::to_string_pretty(devices) {
            atomic_file::write(&self.path, &json);
        }
    }
}

fn load(path: &std::path::Path) -> Vec<PairedDevice> {
    if !path.exists() {
        return Vec::new();
    }
    match std::fs::read_to_string(path).map_err(|e| e.to_string()).and_then(|t| serde_json::from_str::<Vec<PairedDevice>>(&t).map_err(|e| e.to_string())) {
        Ok(list) => list,
        Err(e) => {
            crate::paths::log_error(&format!("device store {}: {e}", path.display()));
            Vec::new()
        }
    }
}

/// What the desktop shows as a QR code for a phone to pair with (`QrPayload` in `Gateway/GatewayClient.cs`).
pub mod qr_payload {
    pub fn for_lan(lan: &str, port: u16, code: &str) -> String {
        format!("sessiondeck://pair?host={lan}&port={port}&code={code}")
    }

    /// This machine's address on the LAN: the first IPv4 of an interface that is up and not loopback,
    /// a tunnel or virtual-switch-like; empty when none.
    pub fn lan_address() -> String {
        #[cfg(windows)]
        {
            win::lan_address().unwrap_or_default()
        }
        #[cfg(not(windows))]
        {
            String::new()
        }
    }

    #[cfg(windows)]
    mod win {
        use std::ffi::c_void;

        const AF_INET: u32 = 2;
        const GAA_FLAG_SKIP_ANYCAST: u32 = 0x2;
        const GAA_FLAG_SKIP_MULTICAST: u32 = 0x4;
        const GAA_FLAG_SKIP_DNS_SERVER: u32 = 0x8;
        const ERROR_SUCCESS: u32 = 0;
        const ERROR_BUFFER_OVERFLOW: u32 = 111;
        const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
        const IF_TYPE_TUNNEL: u32 = 131;
        const IF_OPER_STATUS_UP: i32 = 1;
        const IP_PREFIX_ORIGIN_WELL_KNOWN: i32 = 2;

        /// The leading fields of `SOCKET_ADDRESS`.
        #[repr(C)]
        struct SocketAddress {
            sockaddr: *const SockAddrIn,
            length: i32,
        }

        #[repr(C)]
        struct SockAddrIn {
            family: u16,
            port: u16,
            addr: [u8; 4],
        }

        /// The leading fields of `IP_ADAPTER_UNICAST_ADDRESS_LH`; only read through a pointer into the OS buffer.
        #[repr(C)]
        struct UnicastAddress {
            alignment: u64,
            next: *const UnicastAddress,
            address: SocketAddress,
            prefix_origin: i32,
        }

        /// The leading fields of `IP_ADAPTER_ADDRESSES_LH`; only read through a pointer into the OS buffer.
        #[repr(C)]
        struct AdapterAddresses {
            alignment: u64,
            next: *const AdapterAddresses,
            adapter_name: *const u8,
            first_unicast: *const UnicastAddress,
            first_anycast: *const c_void,
            first_multicast: *const c_void,
            first_dns_server: *const c_void,
            dns_suffix: *const u16,
            description: *const u16,
            friendly_name: *const u16,
            physical_address: [u8; 8],
            physical_address_length: u32,
            flags: u32,
            mtu: u32,
            if_type: u32,
            oper_status: i32,
        }

        #[link(name = "iphlpapi")]
        unsafe extern "system" {
            fn GetAdaptersAddresses(family: u32, flags: u32, reserved: *const c_void, addresses: *mut AdapterAddresses, size: *mut u32) -> u32;
        }

        fn wide(p: *const u16) -> String {
            if p.is_null() {
                return String::new();
            }
            let mut len = 0usize;
            // SAFETY: the OS hands back NUL-terminated UTF-16 strings inside its buffer.
            unsafe {
                while *p.add(len) != 0 {
                    len += 1;
                }
                String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
            }
        }

        pub fn lan_address() -> Option<String> {
            let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
            let mut size: u32 = 16 * 1024;
            let mut buf: Vec<u64> = Vec::new();
            for _ in 0..3 {
                buf = vec![0u64; (size as usize).div_ceil(8)];
                // SAFETY: `buf` is `size` bytes, 8-aligned, as the API asks.
                let rc = unsafe { GetAdaptersAddresses(AF_INET, flags, std::ptr::null(), buf.as_mut_ptr().cast(), &mut size) };
                match rc {
                    ERROR_SUCCESS => break,
                    ERROR_BUFFER_OVERFLOW => continue,
                    _ => return None,
                }
            }
            let mut adapter = buf.as_ptr().cast::<AdapterAddresses>();
            // SAFETY: a linked list the API built inside `buf`, which outlives the walk.
            unsafe {
                while !adapter.is_null() {
                    let a = &*adapter;
                    adapter = a.next;
                    if a.oper_status != IF_OPER_STATUS_UP || a.if_type == IF_TYPE_SOFTWARE_LOOPBACK || a.if_type == IF_TYPE_TUNNEL {
                        continue;
                    }
                    let description = wide(a.description).to_lowercase();
                    if ["virtual", "hyper-v", "wsl"].iter().any(|w| description.contains(w)) {
                        continue;
                    }
                    let mut unicast = a.first_unicast;
                    while !unicast.is_null() {
                        let u = &*unicast;
                        unicast = u.next;
                        let sa = u.address.sockaddr;
                        if sa.is_null() || (*sa).family as u32 != AF_INET || u.prefix_origin == IP_PREFIX_ORIGIN_WELL_KNOWN {
                            continue;
                        }
                        let [a0, a1, a2, a3] = (*sa).addr;
                        return Some(format!("{a0}.{a1}.{a2}.{a3}"));
                    }
                }
            }
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 10, 29, 12, 0, 0).unwrap()
    }

    #[test]
    fn a_code_pairs_every_device_within_five_minutes_and_each_token_authenticates_until_revoked() {
        let dir = tempfile::tempdir().unwrap();
        let store = DeviceStore::new(dir.path().join("devices.json"));
        let code = store.issue_pairing_code(t0());
        assert_eq!(code.len(), 8);
        assert!(code.bytes().all(|c| CODE_ALPHABET.contains(&c)));
        assert_eq!(store.code_expires_utc(), Some(t0() + Duration::minutes(5)));

        let (token, device) = store.redeem(&code.to_lowercase(), "Jeremy's iPhone", t0() + Duration::minutes(1)).unwrap();
        assert_eq!(token.len(), 64);
        assert_eq!(device.name, "Jeremy's iPhone");
        let (token2, device2) = store.redeem(&code, "Jeremy's iPad", t0() + Duration::minutes(2)).unwrap();
        assert_ne!(token, token2);
        assert_eq!(store.devices().len(), 2);
        assert!(store.redeem(&code, "late", t0() + Duration::minutes(6)).is_none());
        assert_eq!(store.code_expires_utc(), None);

        assert_eq!(store.authenticate(Some(&token), t0() + Duration::minutes(3)).unwrap().id, device.id);
        assert!(store.authenticate(Some("nope"), t0()).is_none());
        assert!(store.authenticate(Some(""), t0()).is_none());
        assert!(store.authenticate(None, t0()).is_none());

        assert!(store.revoke(&device.id));
        assert!(!store.revoke(&device.id));
        assert!(store.authenticate(Some(&token), t0() + Duration::minutes(4)).is_none());
        assert_eq!(store.authenticate(Some(&token2), t0() + Duration::minutes(4)).unwrap().id, device2.id);
        assert_eq!(store.devices().len(), 1);
    }

    #[test]
    fn an_expired_code_is_refused_and_a_new_code_replaces_the_old_one() {
        let dir = tempfile::tempdir().unwrap();
        let store = DeviceStore::new(dir.path().join("devices.json"));
        assert!(store.code_expires_utc().is_none());
        let code = store.issue_pairing_code(t0());
        assert!(store.redeem(&code, "late", t0() + Duration::minutes(6)).is_none());
        let mut first = store.issue_pairing_code(t0());
        let mut second = store.issue_pairing_code(t0());
        while first == second {
            first = second;
            second = store.issue_pairing_code(t0());
        }
        assert!(store.redeem(&first, "stale", t0() + Duration::seconds(1)).is_none());
        assert!(store.redeem(&second, "fresh", t0() + Duration::seconds(1)).is_some());
        assert_eq!(store.devices()[0].name, "fresh");
        assert_eq!(store.redeem(&second, "  ", t0() + Duration::seconds(2)).unwrap().1.name, "Phone");
    }

    #[test]
    fn the_store_survives_a_reload_holds_hashes_not_tokens_and_updates_last_seen_sparingly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        let store = DeviceStore::new(&path);
        let (token, device) = store.redeem(&store.issue_pairing_code(t0()), "Phone", t0()).unwrap();
        let file = std::fs::read_to_string(&path).unwrap();
        assert!(!file.contains(&token));
        assert!(file.contains(&device.id));
        assert!(file.contains("\"TokenHash\""));
        assert!(file.contains("\"LastSeenUtc\""));

        let reloaded = DeviceStore::new(&path);
        assert_eq!(reloaded.authenticate(Some(&token), t0() + Duration::seconds(30)).unwrap().id, device.id);
        assert_eq!(reloaded.devices()[0].last_seen_utc, t0());
        reloaded.authenticate(Some(&token), t0() + Duration::minutes(2));
        assert_eq!(reloaded.devices()[0].last_seen_utc, t0() + Duration::minutes(2));
        assert_eq!(DeviceStore::new(&path).devices()[0].last_seen_utc, t0() + Duration::minutes(2));
    }

    #[test]
    fn a_damaged_file_starts_the_store_empty_rather_than_failing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        std::fs::write(&path, "{ not json").unwrap();
        let store = DeviceStore::new(&path);
        assert!(store.devices().is_empty());
        assert!(store.redeem(&store.issue_pairing_code(t0()), "Phone", t0()).is_some());
        assert_eq!(DeviceStore::new(&path).devices().len(), 1);
    }

    #[test]
    fn a_file_the_csharp_gateway_wrote_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devices.json");
        std::fs::write(
            &path,
            r#"[{"Id":"0123456789ab","Name":"Phone","TokenHash":"ab","PairedAtUtc":"2026-10-29T12:00:00Z","LastSeenUtc":"2026-10-29T12:05:00.1234567Z"}]"#,
        )
        .unwrap();
        let devices = DeviceStore::new(&path).devices();
        assert_eq!(devices[0].id, "0123456789ab");
        assert_eq!(devices[0].paired_at_utc, t0());
    }

    #[test]
    fn the_qr_payload_names_the_lan_address_port_and_code() {
        assert_eq!(qr_payload::for_lan("192.168.1.20", 7420, "ABCD2345"), "sessiondeck://pair?host=192.168.1.20&port=7420&code=ABCD2345");
        let lan = qr_payload::lan_address();
        if !lan.is_empty() {
            let ip: std::net::Ipv4Addr = lan.parse().expect("an IPv4 address");
            assert!(!ip.is_loopback());
        }
    }

    #[test]
    fn five_failed_attempts_invalidate_the_pairing_code() {
        let dir = tempfile::tempdir().unwrap();
        let store = DeviceStore::new(dir.path().join("devices.json"));
        let code = store.issue_pairing_code(t0());
        for _ in 0..4 {
            assert!(store.redeem("WRONG000", "Attacker", t0() + Duration::seconds(1)).is_none());
        }
        assert!(store.redeem(&code, "Legit", t0() + Duration::seconds(2)).is_some());

        let second = store.issue_pairing_code(t0());
        for _ in 0..5 {
            assert!(store.redeem("WRONG000", "Attacker", t0() + Duration::seconds(1)).is_none());
        }
        assert_eq!(store.code_expires_utc(), None);
        assert!(store.redeem(&second, "TooLate", t0() + Duration::seconds(2)).is_none());
    }
}
