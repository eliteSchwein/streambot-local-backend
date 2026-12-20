//! CSS overrides of the overlays (TS CssOverrideHelper, CssMacroTask): `css` tasks `set`, `append` and
//! `reset` rules per selector. The overrides are kept in the order they were applied, so overlays
//! that (re)connect get them replayed.
use crate::{abstracts::macro_task::{MacroTask, TaskFuture, Variables}, internal::log, macros::{self, js}, server::registry};
use serde_json::{json, Value};
use std::sync::{Mutex, MutexGuard};

static OVERRIDES: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

fn overrides() -> MutexGuard<'static, Vec<(String, String)>> { OVERRIDES.lock().unwrap_or_else(|e| e.into_inner()) }

/// TS `applyCssOverride`.
fn apply(action: &str, selector: Option<&str>, css: &str) {
    let mut overrides = overrides();
    if action == "reset" {
        match selector { Some(selector) => overrides.retain(|(known, _)| known != selector), None => overrides.clear() }
        return;
    }
    let Some(selector) = selector else { return };
    let previous = overrides.iter().position(|(known, _)| known == selector).map(|index| overrides.remove(index).1);
    // Re-inserted at the end, so the replay keeps the order of application.
    let css = match (action, previous) { ("append", Some(previous)) => format!("{previous};{css}"), _ => css.to_owned() };
    overrides.push((selector.to_owned(), css));
}

/// What a fresh overlay gets: every override as a `set`.
fn replay() -> Vec<Value> { overrides().iter().map(|(selector, css)| json!({"action": "set", "selector": selector, "css": css})).collect() }

struct CssMacroTask;

impl MacroTask for CssMacroTask {
    fn channel(&self) -> &'static str { "css" }
    fn handle<'a>(&'a self, method: &'a str, data: Value, _variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move {
            if !["set", "append", "reset"].contains(&method) { log::warn(&format!("invalid css method: {method}")); return Ok(()); }
            let text = |key: &str| data.get(key).filter(|value| !value.is_null()).map(js::to_string).unwrap_or_default().trim().to_owned();
            let (selector, css) = (Some(text("selector")).filter(|selector| !selector.is_empty()), text("css"));
            if method != "reset" && selector.is_none() { log::warn(&format!("css {method} requires selector")); return Ok(()); }
            apply(method, selector.as_deref(), &css);
            log::regular(&format!("css {method}: {} {css}", selector.as_deref().unwrap_or("*")));
            registry::notify("notify_css_update", json!({"action": method, "selector": selector, "css": css}));
            Ok(())
        })
    }
}

pub fn register_task() {
    macros::register_task(CssMacroTask);
    registry::register_replay("notify_css_update", replay);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn overrides_are_set_appended_and_reset_in_order() {
        overrides().clear();
        let run = |method: &'static str, data: Value| async move { CssMacroTask.handle(method, data, &Variables::default()).await.unwrap() };
        run("set", json!({"selector": " .a ", "css": " color: red "})).await;
        run("set", json!({"selector": ".b", "css": "top: 1px"})).await;
        run("append", json!({"selector": ".a", "css": "left: 2px"})).await;
        run("append", json!({"selector": ".c", "css": "x: 1"})).await;
        run("set", json!({"css": "ignored"})).await;
        run("nonsense", json!({"selector": ".z"})).await;
        assert_eq!(replay(), [json!({"action": "set", "selector": ".b", "css": "top: 1px"}), json!({"action": "set", "selector": ".a", "css": "color: red;left: 2px"}), json!({"action": "set", "selector": ".c", "css": "x: 1"})]);
        run("reset", json!({"selector": ".b"})).await;
        assert_eq!(replay().len(), 2);
        run("reset", json!({})).await;
        assert!(replay().is_empty());
    }
}
