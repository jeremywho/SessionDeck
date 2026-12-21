//! Web pages a paired phone may read (`Gateway/PhonePage.cs`). A loopback dashboard on the deck's
//! machine is fetched through the gateway; a public HTTPS dashboard is opened by the phone itself
//! and never proxied. They are named in `phone-page.json` beside the settings:
//! `{ "name": "Usage", "url": "http://127.0.0.1:9000/", "paths": ["/api/usage"] }`, or an array of
//! such entries, or `{ "pages": [...] }`.
//!
//! It is a narrow way through, not a proxy. The phone never says where to go: it asks for the page
//! or for one of the listed paths, by GET, and the gateway fetches that from the configured place
//! and nothing else. Only loopback is fetched, redirects are not followed, and an answer over
//! `MOST_BYTES` is refused.

use std::collections::HashSet;
use std::net::IpAddr;
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use url::{Host, Url};

pub const FILE_NAME: &str = "phone-page.json";
pub const MOST_BYTES: usize = 2 * 1024 * 1024;

static SAFE_PATH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(/[A-Za-z0-9._~-]+)+/?$").expect("valid pattern"));
static SAFE_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9-]{0,31}$").expect("valid pattern"));
static SAFE_ICON: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9.]{1,40}$").expect("valid pattern"));
const SHOWN: [&str; 8] = [
    "text/html",
    "application/json",
    "text/css",
    "text/javascript",
    "application/javascript",
    "text/plain",
    "image/svg+xml",
    "image/png",
];

/// What the gateway answers a phone that asked for the page, or for something the page fetches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhonePageAnswer {
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
}

impl PhonePageAnswer {
    fn said(status: u16, message: String) -> Self {
        Self { status, content_type: "text/plain; charset=utf-8".into(), body: message.into_bytes() }
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhonePage {
    pub id: String,
    pub name: String,
    /// SF Symbol name shown on the phone toolbar.
    pub icon: String,
    /// The page itself.
    pub page: Url,
    /// What the page fetches from its own server, each an absolute path.
    pub paths: Vec<String>,
    /// Opt-in loopback paths that accept POST mutations from a paired phone.
    pub post_paths: Vec<String>,
    /// A public HTTPS dashboard opened directly by the phone (never proxied by the gateway).
    pub is_direct: bool,
    /// Same-origin path on a direct HTTPS dashboard where the phone POSTs `auth_token` as a Bearer
    /// token to obtain a session cookie.
    pub auth_path: Option<String>,
    pub auth_token: Option<String>,
}

/// .NET's `Uri.IsLoopback`: `localhost`, 127.0.0.0/8, or `::1`.
fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => IpAddr::V4(ip).is_loopback(),
        Some(Host::Ipv6(ip)) => IpAddr::V6(ip).is_loopback(),
        None => false,
    }
}

fn safe_path(path: &str) -> bool {
    SAFE_PATH.is_match(path) && !path.contains("..")
}

fn str_prop<'a>(root: &'a serde_json::Map<String, serde_json::Value>, key: &str) -> Option<&'a str> {
    root.get(key).and_then(serde_json::Value::as_str)
}

impl PhonePage {
    /// The first loopback page the file names; `None` when there is no file or no loopback page.
    pub fn load(file: &Path) -> Option<PhonePage> {
        std::fs::read_to_string(file).ok().and_then(|text| Self::parse(&text))
    }

    /// All pages named in the file (single object or JSON array, loopback and direct HTTPS).
    pub fn load_all(file: &Path) -> Vec<PhonePage> {
        std::fs::read_to_string(file).map(|text| Self::parse_all(&text)).unwrap_or_default()
    }

    pub fn parse(json: &str) -> Option<PhonePage> {
        let value: serde_json::Value = serde_json::from_str(json).ok()?;
        Self::parse_entry(value.as_object()?, false)
    }

    pub fn parse_all(json: &str) -> Vec<PhonePage> {
        let Ok(root) = serde_json::from_str::<serde_json::Value>(json) else {
            return Vec::new();
        };
        match &root {
            serde_json::Value::Object(map) => {
                if let Some(nested) = map.get("pages") {
                    return nested.as_array().map(|a| Self::parse_array(a)).unwrap_or_default();
                }
                Self::parse_entry(map, true).into_iter().collect()
            }
            serde_json::Value::Array(items) => Self::parse_array(items),
            _ => Vec::new(),
        }
    }

    fn parse_array(items: &[serde_json::Value]) -> Vec<PhonePage> {
        let mut list = Vec::new();
        let mut used = HashSet::new();
        for item in items {
            let Some(obj) = item.as_object() else {
                return Vec::new();
            };
            let Some(mut parsed) = Self::parse_entry(obj, true) else {
                return Vec::new();
            };
            let base = parsed.id.clone();
            let mut id = base.clone();
            let mut suffix = 2;
            while !used.insert(id.clone()) {
                id = format!("{base}-{suffix}");
                suffix += 1;
            }
            parsed.id = id;
            list.push(parsed);
        }
        list
    }

    fn parse_entry(root: &serde_json::Map<String, serde_json::Value>, allow_direct: bool) -> Option<PhonePage> {
        let name = str_prop(root, "name").map(str::trim).unwrap_or("").to_string();
        let url = str_prop(root, "url").unwrap_or("");
        let units = name.encode_utf16().count();
        if units == 0 || units > 40 || name.chars().any(char::is_control) {
            return None;
        }
        let page = Url::parse(url).ok()?;
        if !page.username().is_empty() || page.password().is_some() {
            return None;
        }

        let loopback = page.scheme() == "http" && is_loopback(&page) && page.query().is_none() && page.fragment().is_none();
        let direct = allow_direct && page.scheme() == "https" && !is_loopback(&page);
        if !loopback && !direct {
            return None;
        }

        let mut id = slugify(&name);
        if let Some(raw) = root.get("id") {
            let raw = raw.as_str().filter(|r| SAFE_ID.is_match(r))?;
            id = raw.to_string();
        }

        let mut icon = if direct { "server.rack" } else { "chart.bar" }.to_string();
        if let Some(raw) = root.get("icon") {
            let raw = raw.as_str().filter(|r| SAFE_ICON.is_match(r))?;
            icon = raw.to_string();
        }

        let mut paths = Vec::new();
        if let Some(listed) = root.get("paths") {
            for entry in listed.as_array()? {
                let path = entry.as_str().filter(|p| safe_path(p))?;
                paths.push(path.to_string());
            }
            if direct && !paths.is_empty() {
                return None;
            }
        }

        let mut post_paths = Vec::new();
        if let Some(listed) = root.get("postPaths") {
            for entry in listed.as_array()? {
                let path = entry.as_str().filter(|p| safe_path(p))?;
                post_paths.push(path.to_string());
            }
            if direct && !post_paths.is_empty() {
                return None;
            }
        }

        let mut auth_path = None;
        let mut auth_token = None;
        if let Some(raw) = root.get("authPath").filter(|v| !v.is_null()) {
            if !direct {
                return None;
            }
            let raw = raw.as_str().filter(|p| safe_path(p))?;
            auth_path = Some(raw.to_string());
        }
        if let Some(raw) = root.get("token").filter(|v| !v.is_null()) {
            if !direct {
                return None;
            }
            let raw = raw.as_str()?;
            let units = raw.encode_utf16().count();
            if units == 0 || units > 256 || raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
                return None;
            }
            auth_token = Some(raw.to_string());
        }
        if auth_path.is_none() != auth_token.is_none() {
            return None;
        }

        Some(PhonePage { id, name, icon, page, paths, post_paths, is_direct: direct, auth_path, auth_token })
    }

    pub fn is_interactive(&self) -> bool {
        !self.is_direct && !self.post_paths.is_empty()
    }

    /// Where a request path under `/page` or `/pages/<id>` leads: the page for the root, a listed
    /// path for a sub-path, and `None` for anything else (or for any direct HTTPS page).
    pub fn target(&self, request_path: &str) -> Option<Url> {
        if self.is_direct {
            return None;
        }
        if request_path == "/page" || request_path == "/page/" {
            return Some(self.page.clone());
        }
        if let Some(path) = request_path.strip_prefix("/page").filter(|_| request_path.starts_with("/page/")) {
            return self.listed(&self.paths, path);
        }
        let prefix = format!("/pages/{}", self.id);
        if request_path == prefix || request_path == format!("{prefix}/") {
            return Some(self.page.clone());
        }
        if let Some(path) = request_path.strip_prefix(&prefix).filter(|p| p.starts_with('/')) {
            return self.listed(&self.paths, path);
        }
        None
    }

    pub fn post_target(&self, request_path: &str) -> Option<Url> {
        if self.is_direct || self.post_paths.is_empty() {
            return None;
        }
        if let Some(path) = request_path.strip_prefix("/page").filter(|_| request_path.starts_with("/page/")) {
            return self.listed(&self.post_paths, path);
        }
        let prefix = format!("/pages/{}", self.id);
        if let Some(path) = request_path.strip_prefix(&prefix).filter(|p| p.starts_with('/')) {
            return self.listed(&self.post_paths, path);
        }
        None
    }

    fn listed(&self, allowed: &[String], path: &str) -> Option<Url> {
        if allowed.iter().any(|p| p == path) { self.page.join(path).ok() } else { None }
    }

    pub async fn read(&self, request_path: &str, http: &reqwest::Client) -> PhonePageAnswer {
        let Some(target) = self.target(request_path) else {
            return PhonePageAnswer::said(404, "Not part of the page.".into());
        };
        let name = &self.name;
        let not_answering = || PhonePageAnswer::said(502, format!("{name} is not answering on the deck's computer."));
        let too_big = || PhonePageAnswer::said(502, format!("{name} sent more than can be shown."));
        let Ok(mut response) = http.get(target).send().await else {
            return not_answering();
        };
        if response.status() != reqwest::StatusCode::OK {
            return PhonePageAnswer::said(502, format!("{name} answered {}.", response.status().as_u16()));
        }
        if response.content_length().is_some_and(|n| n > MOST_BYTES as u64) {
            return too_big();
        }
        let media = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.split(';').next().unwrap_or("").trim().to_ascii_lowercase())
            .unwrap_or_default();
        let mut kept: Vec<u8> = Vec::new();
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    if kept.len() + chunk.len() > MOST_BYTES {
                        return too_big();
                    }
                    kept.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(_) => return not_answering(),
            }
        }
        if !SHOWN.contains(&media.as_str()) {
            return PhonePageAnswer::said(502, format!("{name} sent something that is not a page."));
        }
        let text = media.starts_with("text/") || media.ends_with("json") || media.ends_with("javascript");
        PhonePageAnswer { status: 200, content_type: if text { format!("{media}; charset=utf-8") } else { media }, body: kept }
    }

    pub async fn post(&self, request_path: &str, headers: &[(String, String)], body: &[u8], http: &reqwest::Client) -> PhonePageAnswer {
        if !self.is_interactive() {
            return PhonePageAnswer::said(405, "This page is read-only.".into());
        }
        let Some(target) = self.post_target(request_path) else {
            return PhonePageAnswer::said(404, "Not part of the page.".into());
        };
        if body.len() > MOST_BYTES {
            return PhonePageAnswer::said(413, format!("{} request was too large.", self.name));
        }
        let name = &self.name;
        let not_answering = || PhonePageAnswer::said(502, format!("{name} is not answering on the deck's computer."));
        let too_big = || PhonePageAnswer::said(502, format!("{name} sent more than can be shown."));
        let mut req = http.post(target).body(body.to_vec());
        for (k, v) in safe_forwarded_headers(headers) {
            req = req.header(k, v);
        }
        let Ok(mut response) = req.send().await else {
            return not_answering();
        };
        let status = response.status();
        if status == reqwest::StatusCode::NO_CONTENT {
            return PhonePageAnswer { status: 204, content_type: "text/plain; charset=utf-8".into(), body: Vec::new() };
        }
        if !status.is_success() && !status.is_client_error() {
            return PhonePageAnswer::said(502, format!("{name} answered {}.", status.as_u16()));
        }
        if response.content_length().is_some_and(|n| n > MOST_BYTES as u64) {
            return too_big();
        }
        let media = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.split(';').next().unwrap_or("").trim().to_ascii_lowercase())
            .unwrap_or_default();
        let mut kept: Vec<u8> = Vec::new();
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    if kept.len() + chunk.len() > MOST_BYTES {
                        return too_big();
                    }
                    kept.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(_) => return not_answering(),
            }
        }
        if kept.is_empty() && media.is_empty() {
            return PhonePageAnswer { status: status.as_u16(), content_type: "text/plain; charset=utf-8".into(), body: kept };
        }
        if !SHOWN.contains(&media.as_str()) {
            return PhonePageAnswer::said(502, format!("{name} sent something that is not a page."));
        }
        let text = media.starts_with("text/") || media.ends_with("json") || media.ends_with("javascript");
        PhonePageAnswer { status: status.as_u16(), content_type: if text { format!("{media}; charset=utf-8") } else { media }, body: kept }
    }

    /// How the page is fetched: straight from this machine, no proxy, no redirect followed, no
    /// cookies, and not for long.
    pub fn fetcher() -> reqwest::Client {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(12))
            .build()
            .unwrap_or_default()
    }
}

pub fn safe_forwarded_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (k, v) in headers {
        if k.is_empty() || k.len() > 64 || v.len() > 1024 {
            continue;
        }
        if !k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            continue;
        }
        if v.chars().any(char::is_control) {
            continue;
        }
        let lower = k.to_ascii_lowercase();
        let allowed = lower == "content-type"
            || (lower.starts_with("x-")
                && !lower.starts_with("x-forwarded-")
                && !lower.starts_with("x-admin-")
                && !lower.starts_with("x-relay-")
                && lower != "x-real-ip");
        if allowed {
            out.push((k.clone(), v.clone()));
        }
    }
    out
}

fn slugify(name: &str) -> String {
    let mut slug = String::new();
    let mut dash = false;
    for c in name.to_lowercase().chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            slug.push(c);
            dash = false;
        } else if !dash && !slug.is_empty() {
            slug.push('-');
            dash = true;
        }
        if slug.len() >= 32 {
            break;
        }
    }
    let slug = slug.trim_end_matches('-');
    if !slug.is_empty() && SAFE_ID.is_match(slug) { slug.to_string() } else { "page".into() }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn a_page_is_a_name_a_loopback_address_and_the_paths_it_fetches() {
        let page = PhonePage::parse(r#"{ "name": " Usage ", "url": "http://127.0.0.1:9000/dash/", "paths": ["/api/usage", "/static/app.js"] }"#).unwrap();
        assert_eq!((page.name.as_str(), page.page.as_str()), ("Usage", "http://127.0.0.1:9000/dash/"));
        assert_eq!(page.paths, vec!["/api/usage", "/static/app.js"]);
        assert_eq!(page.target("/page").unwrap().as_str(), "http://127.0.0.1:9000/dash/");
        assert_eq!(page.target("/page/").unwrap().as_str(), "http://127.0.0.1:9000/dash/");
        assert_eq!(page.target("/page/api/usage").unwrap().as_str(), "http://127.0.0.1:9000/api/usage");
        for other in [
            "/page/api/login",
            "/page/api/usage/",
            "/page/api",
            "/page//api/usage",
            "/pages",
            "/page/API/usage",
            "/page/api/usage/../login",
            "/sessions",
            "/pageapi/usage",
        ] {
            assert!(page.target(other).is_none(), "{other}");
        }
        assert!(PhonePage::parse(r#"{ "name": "Usage", "url": "http://localhost:9000" }"#).unwrap().paths.is_empty());
        assert!(PhonePage::parse(r#"{ "name": "Usage", "url": "http://[::1]:9000/" }"#).is_some());
        assert_eq!(PhonePage::parse(r#"{ "name": "LLM Usage!", "url": "http://localhost:9000" }"#).unwrap().id, "llm-usage");
        assert_eq!(page.id, "usage");
        assert_eq!(page.icon, "chart.bar");
    }

    #[test]
    fn what_does_not_name_a_page_on_this_machine_names_none() {
        for json in [
            r#"{ "name": "Usage", "url": "http://192.168.1.20:9000/" }"#,
            r#"{ "name": "Usage", "url": "http://example.com/" }"#,
            r#"{ "name": "Usage", "url": "https://127.0.0.1:9000/" }"#,
            r#"{ "name": "Usage", "url": "file:///C:/secrets.txt" }"#,
            r#"{ "name": "Usage", "url": "http://user:pw@127.0.0.1:9000/" }"#,
            r#"{ "name": "Usage", "url": "http://127.0.0.1:9000/?next=http://example.com" }"#,
            r#"{ "name": "Usage", "url": "127.0.0.1:9000" }"#,
            r#"{ "name": "", "url": "http://127.0.0.1:9000/" }"#,
            r#"{ "url": "http://127.0.0.1:9000/" }"#,
            r#"{ "name": "Usage" }"#,
            r#"{ "name": "Usage", "url": "http://127.0.0.1:9000/", "paths": ["api/usage"] }"#,
            r#"{ "name": "Usage", "url": "http://127.0.0.1:9000/", "paths": ["/api/../admin"] }"#,
            r#"{ "name": "Usage", "url": "http://127.0.0.1:9000/", "paths": ["/api/usage?all=1"] }"#,
            r#"{ "name": "Usage", "url": "http://127.0.0.1:9000/", "paths": ["//example.com/x"] }"#,
            r#"{ "name": "Usage", "url": "http://127.0.0.1:9000/", "paths": "/api/usage" }"#,
            r#"{ "name": "Usage", "url": "http://127.0.0.1:9000/", "paths": [7] }"#,
            r#"["http://127.0.0.1:9000/"]"#,
            "not json",
        ] {
            assert!(PhonePage::parse(json).is_none(), "{json}");
        }
    }

    #[test]
    fn the_file_is_read_when_asked_and_no_file_is_no_page() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(FILE_NAME);
        assert!(PhonePage::load(&file).is_none());
        assert!(PhonePage::load_all(&file).is_empty());
        std::fs::write(&file, r#"{ "name": "Usage", "url": "http://127.0.0.1:9000/" }"#).unwrap();
        assert_eq!(PhonePage::load(&file).unwrap().name, "Usage");
        assert_eq!(PhonePage::load_all(&file).len(), 1);
        std::fs::write(&file, "{ half").unwrap();
        assert!(PhonePage::load(&file).is_none());
    }

    #[test]
    fn multiple_pages_mix_loopback_and_direct_https_and_never_proxy_the_remote_one() {
        let json = r#"[
            { "id": "usage", "name": "LLM usage", "icon": "chart.bar", "url": "http://127.0.0.1:9000/", "paths": ["/api/usage"] },
            { "id": "fleet", "name": "Fleet", "icon": "server.rack", "url": "https://fleet.0a.gg/" }
        ]"#;
        let parsed = PhonePage::parse_all(json);
        assert_eq!(parsed.len(), 2);
        assert!(!parsed[0].is_direct);
        assert_eq!((parsed[0].id.as_str(), parsed[0].name.as_str(), parsed[0].icon.as_str()), ("usage", "LLM usage", "chart.bar"));
        assert!(parsed[1].is_direct);
        assert_eq!(
            (parsed[1].id.as_str(), parsed[1].name.as_str(), parsed[1].icon.as_str(), parsed[1].page.as_str()),
            ("fleet", "Fleet", "server.rack", "https://fleet.0a.gg/")
        );
        assert!(parsed[1].target("/page").is_none());
        assert!(parsed[1].target("/pages/fleet").is_none());
        assert_eq!(parsed[0].target("/pages/usage/").unwrap().as_str(), "http://127.0.0.1:9000/");
        assert_eq!(parsed[0].target("/pages/usage").unwrap().as_str(), "http://127.0.0.1:9000/");
        assert_eq!(parsed[0].target("/pages/usage/api/usage").unwrap().as_str(), "http://127.0.0.1:9000/api/usage");
        assert!(parsed[0].target("/pages/usage/api/reset").is_none());
        assert!(parsed[0].target("/pages/usagex/api/usage").is_none());

        for bad in [
            r#"[{ "name": "Bad", "url": "http://fleet.0a.gg/" }]"#,
            r#"[{ "name": "Bad", "url": "https://127.0.0.1:5095/" }]"#,
            r#"[{ "name": "Bad", "url": "https://fleet.0a.gg/", "paths": ["/api/fleet"] }]"#,
            r#"[{ "id": "BAD_ID", "name": "Bad", "url": "https://fleet.0a.gg/" }]"#,
            r#"[{ "icon": "bad icon!", "name": "Bad", "url": "https://fleet.0a.gg/" }]"#,
            r#"[{ "name": "Bad", "url": "https://fleet.0a.gg/", "authPath": "/login/token" }]"#,
            r#"[{ "name": "Bad", "url": "https://fleet.0a.gg/", "token": "tok" }]"#,
            r#"[{ "name": "Bad", "url": "https://fleet.0a.gg/", "authPath": "/../evil", "token": "tok" }]"#,
            r#"[{ "name": "Bad", "url": "https://fleet.0a.gg/", "authPath": "/login/token", "token": "bad token" }]"#,
            r#"[{ "name": "Bad", "url": "http://127.0.0.1:8318/", "authPath": "/login/token", "token": "tok" }]"#,
            r#"[{ "name": "Good", "url": "https://fleet.0a.gg/" }, 7]"#,
        ] {
            assert!(PhonePage::parse_all(bad).is_empty(), "{bad}");
        }

        let wrapped = r#"{
            "name": "LLM usage", "url": "http://127.0.0.1:9000/", "paths": ["/api/usage"],
            "pages": [
                { "id": "usage", "name": "LLM usage", "icon": "chart.bar", "url": "http://127.0.0.1:9000/", "paths": ["/api/usage"] },
                { "id": "fleet", "name": "Fleet", "icon": "server.rack", "url": "https://fleet.0a.gg/", "authPath": "/login/token", "token": "secret-app-token" }
            ]
        }"#;
        assert_eq!(PhonePage::parse(wrapped).unwrap().name, "LLM usage");
        let pages = PhonePage::parse_all(wrapped);
        assert_eq!(pages.len(), 2);
        assert_eq!((pages[1].auth_path.as_deref(), pages[1].auth_token.as_deref()), (Some("/login/token"), Some("secret-app-token")));
    }

    #[test]
    fn two_pages_with_one_name_get_ids_of_their_own() {
        let pages = PhonePage::parse_all(r#"[{ "name": "Usage", "url": "http://127.0.0.1:1/" }, { "name": "Usage", "url": "http://127.0.0.1:2/" }, { "name": "Usage", "url": "http://127.0.0.1:3/" }]"#);
        assert_eq!(pages.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), vec!["usage", "usage-2", "usage-3"]);
        assert_eq!(PhonePage::parse_all(r#"{ "name": "Fleet", "url": "https://fleet.0a.gg/" }"#).len(), 1);
        assert_eq!(PhonePage::parse_all(r#"{ "pages": 3 }"#).len(), 0);
    }

    type Answers = Arc<Mutex<HashMap<String, (u16, String, Vec<u8>, String)>>>;

    /// A page server on loopback that answers what it is told to and remembers what it was asked.
    struct FakePage {
        port: u16,
        asked: Arc<Mutex<Vec<String>>>,
        answers: Answers,
        task: tokio::task::JoinHandle<()>,
    }

    impl FakePage {
        async fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let asked = Arc::new(Mutex::new(Vec::new()));
            let answers: Answers = Arc::new(Mutex::new(HashMap::new()));
            let (a, s) = (asked.clone(), answers.clone());
            let task = tokio::spawn(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    let (a, s) = (a.clone(), s.clone());
                    tokio::spawn(async move {
                        let mut head = Vec::new();
                        let mut one = [0u8; 1];
                        while !head.ends_with(b"\r\n\r\n") && stream.read(&mut one).await.unwrap_or(0) == 1 {
                            head.push(one[0]);
                        }
                        let head = String::from_utf8_lossy(&head).into_owned();
                        let first: Vec<&str> = head.split("\r\n").next().unwrap_or("").split(' ').collect();
                        if first.len() < 2 {
                            return;
                        }
                        a.lock().unwrap().push(format!("{} {}", first[0], first[1]));
                        let (status, ty, body, extra) =
                            s.lock().unwrap().get(first[1]).cloned().unwrap_or((404, "text/plain".into(), b"no".to_vec(), String::new()));
                        let length = if extra == "unsized" { String::new() } else { format!("Content-Length: {}\r\n{extra}", body.len()) };
                        let _ = stream
                            .write_all(format!("HTTP/1.1 {status} X\r\nContent-Type: {ty}\r\n{length}Connection: close\r\n\r\n").as_bytes())
                            .await;
                        let _ = stream.write_all(&body).await;
                        let _ = stream.shutdown().await;
                    });
                }
            });
            Self { port, asked, answers, task }
        }

        fn say(&self, path: &str, ty: &str, body: &str, status: u16, extra: &str) {
            self.answers.lock().unwrap().insert(path.into(), (status, ty.into(), body.as_bytes().to_vec(), extra.into()));
        }

        fn named(&self, paths: &[&str]) -> PhonePage {
            let json = serde_json::json!({ "name": "Usage", "url": format!("http://127.0.0.1:{}/", self.port), "paths": paths });
            PhonePage::parse(&json.to_string()).unwrap()
        }
    }

    #[tokio::test]
    async fn the_page_and_what_it_fetches_are_read_and_nothing_else() {
        let fake = FakePage::start().await;
        fake.say("/", "text/html; charset=utf-8", "<h1>Usage</h1>", 200, "");
        fake.say("/api/usage", "application/json", r#"{"rows":[{"name":"someone@example.com","pct":42}]}"#, 200, "");
        fake.say("/api/reset", "application/json", r#"{"spent":true}"#, 200, "");
        let page = fake.named(&["/api/usage"]);
        let http = PhonePage::fetcher();

        let html = page.read("/page/", &http).await;
        assert_eq!((html.status, html.content_type.as_str(), html.text().as_str()), (200, "text/html; charset=utf-8", "<h1>Usage</h1>"));
        let data = page.read("/page/api/usage", &http).await;
        assert_eq!((data.status, data.content_type.as_str()), (200, "application/json; charset=utf-8"));
        assert!(data.text().contains("someone@example.com"));
        let reset = page.read("/page/api/reset", &http).await;
        assert_eq!((reset.status, reset.text().as_str()), (404, "Not part of the page."));
        assert_eq!(*fake.asked.lock().unwrap(), vec!["GET /", "GET /api/usage"]);
        fake.task.abort();
    }

    #[tokio::test]
    async fn what_the_page_does_wrong_is_said_and_never_passed_on() {
        let fake = FakePage::start().await;
        let page = fake.named(&["/gone", "/moved", "/big", "/zip", "/api/usage"]);
        let http = PhonePage::fetcher();
        let ask = |path: &'static str| {
            let (page, http) = (page.clone(), http.clone());
            async move {
                let a = page.read(path, &http).await;
                (a.status, a.text())
            }
        };

        fake.say("/gone", "text/plain", "boom", 500, "");
        assert_eq!(ask("/page/gone").await, (502, "Usage answered 500.".to_string()));
        fake.say("/moved", "text/plain", "", 302, &format!("Location: http://127.0.0.1:{}/api/reset\r\n", fake.port));
        assert_eq!(ask("/page/moved").await, (502, "Usage answered 302.".to_string()));
        assert!(!fake.asked.lock().unwrap().contains(&"GET /api/reset".to_string()));
        let big = "x".repeat(MOST_BYTES + 1);
        fake.say("/big", "text/html", &big, 200, "");
        assert_eq!(ask("/page/big").await, (502, "Usage sent more than can be shown.".to_string()));
        fake.say("/big", "text/html", &big, 200, "unsized");
        assert_eq!(ask("/page/big").await, (502, "Usage sent more than can be shown.".to_string()));
        fake.say("/big", "text/html", "small enough", 200, "unsized");
        assert_eq!(ask("/page/big").await, (200, "small enough".to_string()));
        fake.say("/zip", "application/zip", "PK", 200, "");
        assert_eq!(ask("/page/zip").await, (502, "Usage sent something that is not a page.".to_string()));

        fake.task.abort();
        let dead = PhonePage::parse(&serde_json::json!({ "name": "Usage", "url": "http://127.0.0.1:9/", "paths": ["/api/usage"] }).to_string()).unwrap();
        let answer = dead.read("/page/api/usage", &http).await;
        assert_eq!((answer.status, answer.text()), (502, "Usage is not answering on the deck's computer.".to_string()));
    }

    #[tokio::test]
    async fn interactive_loopback_pages_relay_whitelisted_posts_and_strip_sensitive_headers() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_bg = seen.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else { break };
                let mut buf = vec![0u8; 8192];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let raw = String::from_utf8_lossy(&buf[..n]).into_owned();
                seen_bg.lock().unwrap().push(raw.clone());
                let (status, reason, body) = if raw.starts_with("POST /api/control ") {
                    (200, "OK", r#"{"ok":true}"#)
                } else {
                    (400, "Bad Request", r#"{"error":"bad"}"#)
                };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let json = serde_json::json!({
            "id": "orchestrator",
            "name": "Orchestrator",
            "url": format!("http://127.0.0.1:{port}/"),
            "paths": ["/api/state"],
            "postPaths": ["/api/control", "/api/profile"]
        });
        let page = PhonePage::parse(&json.to_string()).unwrap();
        assert!(page.is_interactive());
        assert_eq!(page.post_target("/pages/orchestrator/api/control").unwrap().path(), "/api/control");
        assert!(page.post_target("/pages/orchestrator/api/state").is_none());
        assert!(page.post_target("/pages/orchestrator").is_none());

        let http = PhonePage::fetcher();
        let headers = vec![
            ("Content-Type".into(), "application/json".into()),
            ("X-TRFleet-CSRF".into(), "csrf123".into()),
            ("Authorization".into(), "Bearer secret".into()),
            ("X-Forwarded-For".into(), "1.2.3.4".into()),
            ("X-Admin-Token".into(), "adm".into()),
        ];
        let ok = page.post("/pages/orchestrator/api/control", &headers, br#"{"scope":"global"}"#, &http).await;
        assert_eq!((ok.status, ok.text().as_str()), (200, r#"{"ok":true}"#));
        let bad = page.post("/pages/orchestrator/api/profile", &headers, br#"{"name":"x"}"#, &http).await;
        assert_eq!((bad.status, bad.text().as_str()), (400, r#"{"error":"bad"}"#));
        let denied = page.post("/pages/orchestrator/api/state", &headers, b"{}", &http).await;
        assert_eq!(denied.status, 404);

        let captured = seen.lock().unwrap()[0].to_ascii_lowercase();
        assert!(captured.contains("x-trfleet-csrf: csrf123"));
        assert!(captured.contains("content-type: application/json"));
        assert!(!captured.contains("authorization"));
        assert!(!captured.contains("x-forwarded-for"));
        assert!(!captured.contains("x-admin-token"));

        let direct_with_post = r#"{"name":"Fleet","url":"https://fleet.0a.gg/","postPaths":["/api/control"]}"#;
        assert!(PhonePage::parse_all(direct_with_post).is_empty());

        task.abort();
    }
}
