//! Template context (TS `getTemplateVariables`).
//!
//! The TS version imported every helper to build one big object. Here each
//! domain registers a provider for its root key (`music`, `obs`, `twitch`, ...)
//! during its own init, so this module depends on nothing.
use serde_json::{json, Map, Value};
use std::sync::{Arc, OnceLock, RwLock};

/// Receives the data the template is rendered for (e.g. a song request URL).
pub type Provider = Arc<dyn Fn(&Value) -> Value + Send + Sync>;

static PROVIDERS: OnceLock<RwLock<Vec<(&'static str, Provider)>>> = OnceLock::new();

fn providers() -> &'static RwLock<Vec<(&'static str, Provider)>> {
    PROVIDERS.get_or_init(|| RwLock::new(Vec::new()))
}

/// Registers (or replaces) the provider of a root key. Providers must be cheap
/// and synchronous: they are called for every macro run.
pub fn register(root: &'static str, provider: impl Fn(&Value) -> Value + Send + Sync + 'static) {
    let mut list = providers().write().unwrap_or_else(|e| e.into_inner());
    list.retain(|(key, _)| *key != root);
    list.push((root, Arc::new(provider)));
}

fn is_root_key(key: &str) -> bool {
    key == "time" || key == "variables"
        || providers().read().unwrap_or_else(|e| e.into_inner()).iter().any(|(root, _)| *root == key)
}

fn time() -> Value {
    use chrono::{Datelike, Local, Timelike, Utc};
    let now = Local::now();
    let utc = Utc::now();
    json!({
        "iso": utc.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "unix": utc.timestamp(),
        "unix_ms": utc.timestamp_millis(),
        "year": now.year(), "month": now.month(), "day": now.day(),
        "hour": now.hour(), "minute": now.minute(), "second": now.second(),
        "weekday": now.weekday().num_days_from_sunday(),
    })
}

/// Build the full context for `data`. `variables` merges cached variables,
/// `data.data`, non-root keys of `data` and `data.variables` (same order as TS).
pub fn template_variables(data: &Value) -> Map<String, Value> {
    let mut variables = crate::variables::cached();
    if let Some(Value::Object(nested)) = data.get("data") {
        variables.extend(nested.clone());
    }
    if let Value::Object(direct) = data {
        for (key, value) in direct {
            if key != "data" && key != "variables" && !is_root_key(key) {
                variables.insert(key.clone(), value.clone());
            }
        }
    }
    if let Some(Value::Object(passed)) = data.get("variables") {
        variables.extend(passed.clone());
    }

    let mut context = Map::new();
    context.insert("variables".into(), Value::Object(variables));
    context.insert("time".into(), time());
    let list: Vec<(&'static str, Provider)> = providers().read().unwrap_or_else(|e| e.into_inner()).clone();
    for (root, provider) in list {
        context.insert(root.into(), provider(data));
    }
    context
}
