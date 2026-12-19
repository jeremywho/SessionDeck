use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::fmt::Debug;

/// Numbers become f64 so C#'s `1` and serde's `1.0` for the same double compare equal.
pub fn normalize(v: Value) -> Value {
    match v {
        Value::Number(n) => serde_json::json!(n.as_f64().unwrap()),
        Value::Array(a) => Value::Array(a.into_iter().map(normalize).collect()),
        Value::Object(o) => Value::Object(o.into_iter().map(|(k, v)| (k, normalize(v))).collect()),
        other => other,
    }
}

/// Parses `json` as `T`, checks that serializing it gives back the same document (key for key),
/// and that the serialized form parses to an equal value.
pub fn round_trip<T>(json: &str) -> T
where
    T: Serialize + DeserializeOwned + PartialEq + Debug,
{
    let parsed: T = serde_json::from_str(json).expect("sample should deserialize");
    let written = serde_json::to_value(&parsed).unwrap();
    let original: Value = serde_json::from_str(json).unwrap();
    assert_eq!(normalize(written.clone()), normalize(original), "serialized form differs from the C# sample");
    let again: T = serde_json::from_value(written).unwrap();
    assert_eq!(parsed, again);
    parsed
}

/// Parses `json` as `T` and checks only that serialize -> deserialize is lossless.
pub fn struct_round_trip<T>(json: &str) -> T
where
    T: Serialize + DeserializeOwned + PartialEq + Debug,
{
    let parsed: T = serde_json::from_str(json).expect("sample should deserialize");
    let again: T = serde_json::from_str(&serde_json::to_string(&parsed).unwrap()).unwrap();
    assert_eq!(parsed, again);
    parsed
}
