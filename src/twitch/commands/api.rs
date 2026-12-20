//! Panel APIs and the `command` macro channel for chat commands (TS api/Command/* and CommandMacroTask).
use super::{config, files};
use crate::{abstracts::{api::{api_error, Api, ApiFuture, FnApi, UploadedFile}, macro_task::{MacroTask, TaskFuture, Variables}},
    internal::log, macros::template::to_js_string, server::apis::register};
use serde_json::{json, Map, Value};

/// `data.path ?? data.file ?? data.name`.
fn path_of(data: &Value) -> String {
    ["path", "file", "name"].iter().find_map(|key| data.get(*key).filter(|value| !value.is_null())).map(to_js_string).unwrap_or_default()
}

/// `{status: "okay", ...result}` or `{error}`.
fn okay(result: anyhow::Result<Value>) -> Value {
    match result {
        Ok(Value::Object(mut fields)) => {
            let mut response = Map::new();
            response.insert("status".into(), json!("okay"));
            response.append(&mut fields);
            Value::Object(response)
        }
        Ok(other) => json!({"status": "okay", "result": other}),
        Err(error) => api_error(error),
    }
}

/// `commands/upload`: a multipart POST (no WebSocket method), so it needs `handle_upload`.
struct UploadApi;

impl Api for UploadApi {
    fn rest_endpoint(&self) -> Option<&str> { Some("commands/upload") }
    fn rest_post(&self) -> bool { true }
    fn handle(&self, _data: Value) -> ApiFuture<'_> { Box::pin(async { api_error("expected multipart/form-data") }) }
    fn handle_upload(&self, data: Value, files: Vec<UploadedFile>) -> ApiFuture<'_> {
        Box::pin(async move {
            let target = ["path", "targetPath"].iter().find_map(|key| data.get(*key).filter(|value| !value.is_null())).map(to_js_string).unwrap_or_default();
            let files = files.into_iter().map(|file| (file.file_name.unwrap_or_else(|| "command.yaml".into()), file.data)).collect();
            match files::upload(files, &target).await {
                Ok(added) => json!({"status": "okay", "added": added}),
                Err(error) => api_error(error),
            }
        })
    }
}

pub fn register_apis() -> Result<(), String> {
    register(FnApi::post("commands/list", "commands_list", |data| async move {
        let path = data.get("path").filter(|value| !value.is_null()).map(to_js_string).unwrap_or_default();
        match files::list(&path).await {
            Ok(files) => json!({"files": files, "commands": config::configured_commands()}),
            Err(error) => api_error(error),
        }
    }))?;
    register(FnApi::post("commands/read", "commands_read", |data| async move { okay(files::read(&path_of(&data)).await) }))?;
    register(FnApi::post("commands/edit", "commands_edit", |data| async move {
        let content = data.get("content").filter(|value| !value.is_null()).map(to_js_string).unwrap_or_default();
        okay(files::edit(&path_of(&data), &content).await)
    }))?;
    register(FnApi::post("commands/delete", "commands_delete", |data| async move { okay(files::delete(&path_of(&data)).await) }))?;
    register(FnApi::post("commands/move", "commands_move", |data| async move {
        let text = |key: &str| data.get(key).filter(|value| !value.is_null()).map(to_js_string).unwrap_or_default();
        okay(files::move_path(&text("source"), &text("target")).await)
    }))?;
    register(FnApi::post("commands/toggle", "commands_toggle", |data| async move {
        let name = data.get("name").filter(|value| !value.is_null()).map(to_js_string).unwrap_or_default().trim().to_owned();
        if name.is_empty() { return api_error("command name is required"); }
        let Some(enabled) = data.get("enabled").and_then(Value::as_bool) else { return api_error("enabled must be boolean") };
        match config::set_runtime_enabled(&name, enabled) {
            Ok(command) => json!({"command": command}),
            Err(error) => api_error(error),
        }
    }))?;
    register(FnApi::post("commands/exists", "commands_exists", |data| async move {
        let name = data.get("name").filter(|value| !value.is_null()).map(to_js_string).unwrap_or_default().trim().to_owned();
        if name.is_empty() { return api_error("command name is required"); }
        let resolved = config::resolve_command_name(&name);
        json!({"name": name, "command_name": resolved, "exists": resolved.is_some()})
    }))?;
    register(UploadApi)
}

/// TS `CommandMacroTask` (`channel: command`): enable, disable, toggle, set, reset and reset_all.
pub struct CommandMacroTask;

pub fn register_task() { crate::macros::register_task(CommandMacroTask); }

impl MacroTask for CommandMacroTask {
    fn channel(&self) -> &'static str { "command" }

    fn handle<'a>(&'a self, method: &'a str, data: Value, _variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move {
            let pick = |key: &str| data.get(key).filter(|value| !value.is_null());
            let name = pick("name").or_else(|| pick("command")).map(to_js_string).unwrap_or_default().trim().trim_start_matches('!').to_owned();
            if name.is_empty() { log::warn(&format!("command {method} requires command name")); return Ok(()); }
            if config::configured_commands().get(&name).is_none() { log::warn(&format!("unknown command: {name}")); return Ok(()); }
            let setting = pick("setting").map(to_js_string).unwrap_or_default();
            match method {
                "enable" => { config::set_runtime_enabled(&name, true)?; }
                "disable" => { config::set_runtime_enabled(&name, false)?; }
                "toggle" => { config::toggle_runtime_enabled(&name)?; }
                "set" => match pick("settings").and_then(Value::as_object) {
                    Some(settings) => { config::set_runtime_settings(&name, settings)?; }
                    // Old macros set one setting: `setting` + `value`.
                    None => { config::set_runtime_settings(&name, &Map::from_iter([(setting.trim().to_owned(), data.get("value").cloned().unwrap_or(Value::Null))]))?; }
                },
                "reset" => { config::reset_runtime_setting(&name, Some(&setting))?; }
                "reset_all" => { config::reset_runtime_setting(&name, None)?; }
                other => log::warn(&format!("invalid command macro method: {other}")),
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_comes_from_the_first_present_field() {
        assert_eq!(path_of(&json!({"file": "a", "name": "b"})), "a");
        assert_eq!(path_of(&json!({"path": null, "name": "b"})), "b");
        assert_eq!(path_of(&json!({})), "");
    }

    #[test]
    fn okay_keeps_status_first() {
        assert_eq!(okay(Ok(json!({"path": "x"}))).to_string(), r#"{"status":"okay","path":"x"}"#);
        assert_eq!(okay(Err(anyhow::anyhow!("nope"))), json!({"error": "nope"}));
    }
}
