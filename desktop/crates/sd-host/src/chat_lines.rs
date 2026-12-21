//! Message timestamp stamping matching `Host/ChatAgent.cs` (`ChatLines`).

use chrono::{DateTime, Utc};
use serde_json::Value;

pub fn stamped(line: &[u8], at: DateTime<Utc>) -> Vec<u8> {
    stamp(line, at, true)
}

pub fn stamped_now(line: &[u8], now: DateTime<Utc>) -> Vec<u8> {
    stamp(line, now, false)
}

fn stamp(line: &[u8], at: DateTime<Utc>, even_history: bool) -> Vec<u8> {
    let Ok(mut val) = serde_json::from_slice::<Value>(line) else {
        return line.to_vec();
    };
    let Some(obj) = val.as_object_mut() else {
        return line.to_vec();
    };
    let Some(kind) = obj.get("type").and_then(Value::as_str) else {
        return line.to_vec();
    };
    if kind != "user" && kind != "assistant" {
        return line.to_vec();
    }
    if obj.contains_key("timestamp") {
        return line.to_vec();
    }
    if !even_history && obj.get("history").and_then(Value::as_bool) == Some(true) {
        return line.to_vec();
    }
    let ts = at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
    obj.insert("timestamp".to_string(), Value::String(ts));
    serde_json::to_vec(&val).unwrap_or_else(|_| line.to_vec())
}
