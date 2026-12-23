//! The contributor's model pick (T-364, vault contract 3.14.0, cddl 1.4.0).
//!
//! The server is the truth: `DeviceView.models` says which models this hardware may serve (`available`), the stored pick
//! (`selected`, `null` = no pick), what is paid now (`serving`) and what is being benchmarked (`benchmarking`). The app only
//! sends a new pick (a device-key-signed `DeviceControl set_models`) and keeps the last known pick as a local allow list for
//! downloads and benchmarks. A pick can only narrow what the server allows.
//!
//! The server allows 4 changes per device and 12 per account in 24 h and does not say how many are left. The app counts the
//! changes it made itself (a lower bound: changes on the web count too) and shows 0 after the server refused one.

use serde_json::{json, Map, Value};

/// Changes per device in 24 h (vault `CHANGES_PER_DEVICE`).
pub const CHANGES_PER_DAY: usize = 4;
pub const DAY_MS: u64 = 24 * 3600 * 1000;

/// A pick as the server stores it: sorted, de-duplicated ids, 1-16 of them, each a valid model id. `None` clears the pick.
pub fn normalize(models: Option<Vec<String>>) -> Result<Option<Vec<String>>, &'static str> {
    let Some(mut ids) = models else { return Ok(None) };
    ids.sort();
    ids.dedup();
    if ids.is_empty() {
        return Err("Keep at least one model on.");
    }
    if ids.len() > pool_proto::objects::MAX_PICKED_MODELS {
        return Err("At most 16 models.");
    }
    if !ids.iter().all(|m| pool_proto::objects::is_model_id(m)) {
        return Err("Not a model id.");
    }
    Ok(Some(ids))
}

/// Changes left today as far as this app knows: [`CHANGES_PER_DAY`] minus the changes it made in the last 24 h, and 0
/// while a refusal (`limited_ms`) is younger than 24 h and no change succeeded after it.
pub fn changes_left(changes_ms: &[u64], limited_ms: Option<u64>, now: u64) -> usize {
    let since = now.saturating_sub(DAY_MS);
    let recent: Vec<u64> = changes_ms.iter().copied().filter(|t| *t > since && *t <= now).collect();
    if let Some(l) = limited_ms.filter(|l| *l > since) {
        if !recent.iter().any(|t| *t > l) {
            return 0;
        }
    }
    CHANGES_PER_DAY.saturating_sub(recent.len())
}

/// Drop change times older than 24 h (keeps `state.json` small).
pub fn prune(changes_ms: &mut Vec<u64>, now: u64) {
    let since = now.saturating_sub(DAY_MS);
    changes_ms.retain(|t| *t > since);
}

fn ids(v: Option<&Value>) -> Option<Vec<String>> {
    let a = v?.as_array()?;
    let out: Vec<String> = a.iter().filter_map(Value::as_str).filter(|m| pool_proto::objects::is_model_id(m)).map(str::to_string).collect();
    Some(out)
}

/// `DeviceView.models` restricted to `{available, selected, serving, benchmarking, managed}` with model ids only; `None`
/// when the server sent none (an older server, or a removed device) or something malformed.
pub fn view_for_app(v: &Value) -> Option<Value> {
    let o = v.as_object()?;
    let available = ids(o.get("available"))?;
    let selected = match o.get("selected") {
        Some(Value::Null) | None => Value::Null,
        s => json!(ids(s)?),
    };
    let mut out = Map::new();
    out.insert("available".into(), json!(available));
    out.insert("selected".into(), selected);
    out.insert("serving".into(), json!(ids(o.get("serving")).unwrap_or_default()));
    out.insert("benchmarking".into(), json!(ids(o.get("benchmarking")).unwrap_or_default()));
    out.insert("managed".into(), json!(o.get("managed").and_then(Value::as_bool).unwrap_or(false)));
    Some(Value::Object(out))
}

/// The pick in a filtered `DeviceView.models` (`Some(None)` = no pick; `None` = unknown).
pub fn selected(models: &Value) -> Option<Option<Vec<String>>> {
    match models.get("selected")? {
        Value::Null => Some(None),
        s => Some(Some(ids(Some(s))?)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_are_normalized_like_the_server() {
        assert_eq!(normalize(None), Ok(None));
        assert_eq!(normalize(Some(vec!["b".into(), "a".into(), "b".into()])), Ok(Some(vec!["a".into(), "b".into()])));
        assert!(normalize(Some(vec![])).is_err(), "at least one");
        assert!(normalize(Some((0..17).map(|i| format!("m{i}")).collect())).is_err(), "at most 16");
        assert!(normalize(Some(vec!["../etc".into()])).is_err());
    }

    #[test]
    fn changes_left_counts_this_apps_changes_and_refusals() {
        let now = 10 * DAY_MS;
        assert_eq!(changes_left(&[], None, now), 4);
        assert_eq!(changes_left(&[now - 1000, now - 2000], None, now), 2);
        assert_eq!(changes_left(&[now - DAY_MS - 1, now - 5], None, now), 3, "older than 24 h does not count");
        assert_eq!(changes_left(&[1, 2, 3, 4, 5].map(|x| now - x), None, now), 0);
        // refused by the server (web changes count too): 0 until a change succeeds or 24 h pass
        assert_eq!(changes_left(&[], Some(now - 60_000), now), 0);
        assert_eq!(changes_left(&[now - 1000], Some(now - 60_000), now), 3);
        assert_eq!(changes_left(&[], Some(now - DAY_MS - 1), now), 4);
        let mut v = vec![now - DAY_MS - 5, now - 3];
        prune(&mut v, now);
        assert_eq!(v, [now - 3]);
    }

    #[test]
    fn models_view_is_closed() {
        let v = json!({"available": ["bge-m3", "whisper-large-v3", 7, "<script>"], "selected": ["bge-m3"], "serving": [], "benchmarking": ["bge-m3"],
            "managed": false, "rate": 0.3, "caps": {"x": 1}});
        let a = view_for_app(&v).unwrap();
        assert_eq!(a, json!({"available": ["bge-m3", "whisper-large-v3"], "selected": ["bge-m3"], "serving": [], "benchmarking": ["bge-m3"], "managed": false}));
        assert_eq!(selected(&a), Some(Some(vec!["bge-m3".to_string()])));
        let none = view_for_app(&json!({"available": [], "selected": null})).unwrap();
        assert_eq!(selected(&none), Some(None));
        assert_eq!(none["managed"], false);
        assert!(view_for_app(&json!({"selected": null})).is_none(), "no list: nothing shown");
        assert!(view_for_app(&json!("x")).is_none());
    }
}
