//! Disk persistence and `PATCH /desktop/settings` logic over `sd_protocol::Settings`.
//!
//! `settings.json` on disk uses PascalCase keys (for seamless coexistence with older C# tools),
//! while `/desktop/*` HTTP/WS frames use `sd_protocol::Settings`'s camelCase JSON.

use std::path::Path;

use serde_json::{Map, Value};

use sd_protocol::{DEFAULT_CLAUDE_FLAGS, DEFAULT_CODEX_FLAGS, Settings};

use crate::atomic_file;

const SUPPORTED_PATCH_KEYS: &[&str] = &[
    "theme",
    "alwaysOnTop",
    "windowWidth",
    "windowHeight",
    "windowLeft",
    "windowTop",
    "windowMaximized",
    "zoom",
    "showInTaskbar",
    "terminalFont",
    "terminalFontSize",
    "terminalScheme",
    "autoRestartOnUpdate",
    "hibernateIdleHours",
    "rowOrder",
    "resumeFlags",
    "codexFlags",
    "runOnLogin",
    "columnVisible",
    "columnOrder",
    "columnWidth",
    "prRepoRoots",
    "recentFolders",
    "prPaneIntroduced",
    "prExpandedSeries",
    "prCollapsedSections",
    "gateway",
    "sidebarWidth",
    "chatZoom",
    "chatColumnWidth",
];

const NULLABLE_PATCH_KEYS: &[&str] = &["windowLeft", "windowTop", "chatColumnWidth"];

const MERGED_PATCH_KEYS: &[&str] = &["gateway"];

pub fn load(path: &Path) -> Settings {
    let mut s = atomic_file::read(path, |text| serde_json::from_str::<Settings>(text).ok()).unwrap_or_default();
    if apply_new_defaults(&mut s) {
        save(path, &s);
    }
    s
}

/// Read-only settings snapshot (checks `path` then `path.bak`, never writes or moves corrupt files).
pub fn peek(path: &Path) -> Settings {
    let mut bak = path.as_os_str().to_os_string();
    bak.push(".bak");
    for candidate in [path.to_path_buf(), std::path::PathBuf::from(bak)] {
        if !candidate.exists() {
            continue;
        }
        if let Ok(text) = atomic_file::read_shared_string(&candidate)
            && let Ok(s) = serde_json::from_str::<Settings>(&text)
        {
            return s;
        }
    }
    Settings::default()
}

pub fn save(path: &Path, settings: &Settings) -> bool {
    let json = to_disk_json(settings);
    atomic_file::write(path, &json)
}

pub fn apply_new_defaults(s: &mut Settings) -> bool {
    if s.flags_version >= 2 {
        return false;
    }
    if s.flags_version < 1 && s.codex_flags.trim().is_empty() {
        s.codex_flags = DEFAULT_CODEX_FLAGS.to_string();
    }
    if s.flags_version < 2 && s.resume_flags.trim().is_empty() {
        s.resume_flags = DEFAULT_CLAUDE_FLAGS.to_string();
    }
    s.flags_version = 2;
    true
}

pub fn remember_folder(s: &mut Settings, cwd: &str) {
    s.recent_folders.retain(|f| !f.eq_ignore_ascii_case(cwd));
    s.recent_folders.insert(0, cwd.to_string());
    if s.recent_folders.len() > 12 {
        s.recent_folders.truncate(12);
    }
}

/// Serializes `Settings` in pretty-printed PascalCase matching C#'s `settings.json` on disk,
/// preserving any unknown extension keys verbatim.
pub fn to_disk_json(settings: &Settings) -> String {
    let Ok(Value::Object(map)) = serde_json::to_value(settings) else {
        return "{}".to_string();
    };
    let mut out = Map::new();
    for (k, v) in map {
        if settings.unknown.contains_key(&k) {
            out.insert(k, v);
            continue;
        }
        let pascal = to_pascal_key(&k);
        let converted = match k.as_str() {
            "gateway" => convert_gateway_disk(v, &settings.gateway.unknown),
            "sessionGroups" => convert_groups_disk(v),
            "deck" => convert_deck_disk(v),
            _ => v,
        };
        out.insert(pascal, converted);
    }
    serde_json::to_string_pretty(&Value::Object(out)).unwrap_or_else(|_| "{}".to_string())
}

fn to_pascal_key(k: &str) -> String {
    let mut chars = k.chars();
    match chars.next() {
        Some(c) => c.to_ascii_uppercase().to_string() + chars.as_str(),
        None => String::new(),
    }
}

fn convert_gateway_disk(v: Value, unknown: &Map<String, Value>) -> Value {
    let Value::Object(map) = v else {
        return v;
    };
    let mut out = Map::new();
    for (k, val) in map {
        if unknown.contains_key(&k) {
            out.insert(k, val);
            continue;
        }
        let val = if k == "relay" {
            convert_flat_object_pascal(val)
        } else {
            val
        };
        out.insert(to_pascal_key(&k), val);
    }
    Value::Object(out)
}

fn convert_groups_disk(v: Value) -> Value {
    let Value::Array(items) = v else {
        return v;
    };
    Value::Array(items.into_iter().map(convert_flat_object_pascal).collect())
}

fn convert_deck_disk(v: Value) -> Value {
    let Value::Object(map) = v else {
        return v;
    };
    let mut out = Map::new();
    for (k, val) in map {
        let val = if k == "columns" {
            if let Value::Array(cols) = val {
                Value::Array(
                    cols.into_iter()
                        .map(|col| {
                            let Value::Object(cmap) = col else { return col };
                            let mut cout = Map::new();
                            for (ck, cv) in cmap {
                                let cv = if ck == "tabs" {
                                    if let Value::Array(tabs) = cv {
                                        Value::Array(tabs.into_iter().map(convert_flat_object_pascal).collect())
                                    } else {
                                        cv
                                    }
                                } else {
                                    cv
                                };
                                cout.insert(to_pascal_key(&ck), cv);
                            }
                            Value::Object(cout)
                        })
                        .collect(),
                )
            } else {
                val
            }
        } else {
            val
        };
        out.insert(to_pascal_key(&k), val);
    }
    Value::Object(out)
}

fn convert_flat_object_pascal(v: Value) -> Value {
    let Value::Object(map) = v else {
        return v;
    };
    let mut out = Map::new();
    for (k, val) in map {
        out.insert(to_pascal_key(&k), val);
    }
    Value::Object(out)
}

/// Applies `PATCH /desktop/settings` (mirrors `DesktopSettingsPatch.Apply`).
pub fn apply_patch(current: &Settings, patch: &Value) -> Result<(Settings, bool), String> {
    let Some(patch_obj) = patch.as_object() else {
        return Err("A settings patch must be a JSON object.".to_string());
    };
    let mut root = serde_json::to_value(current).map_err(|e| e.to_string())?;
    let Some(root_obj) = root.as_object_mut() else {
        return Err("Current settings did not serialize to an object.".to_string());
    };
    for (prop_name, prop_val) in patch_obj {
        let Some(&canon) = SUPPORTED_PATCH_KEYS.iter().find(|k| k.eq_ignore_ascii_case(prop_name)) else {
            continue;
        };
        if prop_val.is_null() {
            if !NULLABLE_PATCH_KEYS.contains(&canon) {
                return Err(format!("{prop_name} cannot be null."));
            }
            root_obj.insert(canon.to_string(), Value::Null);
            continue;
        }
        if MERGED_PATCH_KEYS.contains(&canon)
            && let Some(incoming) = prop_val.as_object()
            && let Some(existing) = root_obj.get_mut(canon).and_then(Value::as_object_mut)
        {
            merge_into(existing, incoming, prop_name)?;
        } else {
            root_obj.insert(canon.to_string(), prop_val.clone());
        }
    }
    let updated: Settings = serde_json::from_value(root)
        .map_err(|e| format!("The settings patch has a value of the wrong type: {e}"))?;
    if !(0..=720).contains(&updated.hibernate_idle_hours) {
        return Err("hibernateIdleHours must be between 0 and 720.".to_string());
    }
    let gateway_changed =
        serde_json::to_string(&current.gateway).ok() != serde_json::to_string(&updated.gateway).ok();
    Ok((updated, gateway_changed))
}

fn merge_into(target: &mut Map<String, Value>, patch: &Map<String, Value>, path: &str) -> Result<(), String> {
    for (key, value) in patch {
        if value.is_null() {
            return Err(format!("{path}.{key} cannot be null."));
        }
        let existing_key = target.keys().find(|k| k.eq_ignore_ascii_case(key)).cloned();
        let name = existing_key.unwrap_or_else(|| key.clone());
        if let Some(inner) = value.as_object()
            && let Some(there) = target.get_mut(&name).and_then(Value::as_object_mut)
        {
            merge_into(there, inner, &format!("{path}.{key}"))?;
        } else {
            target.insert(name, value.clone());
        }
    }
    Ok(())
}
