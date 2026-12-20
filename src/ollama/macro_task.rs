//! The `ollama` macro channel (TS OllamaMacroTask): `chat` asks the configured AI provider.
use super::{chat::ai_chat, config};
use crate::{abstracts::macro_task::{MacroTask, TaskFuture, Variables}, internal::log, macros::js, text};
use serde_json::{json, Value};

pub struct OllamaMacroTask;

/// Messages with a known role and some text; the role is lowercased.
fn normalize_messages(value: &Value) -> Vec<Value> {
    value.as_array().into_iter().flatten().filter_map(|entry| {
        let role = entry.get("role").filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default().trim().to_lowercase();
        let content = entry.get("content").filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default();
        (["system", "user", "assistant", "tool"].contains(&role.as_str()) && !content.trim().is_empty()).then(|| json!({"role": role, "content": content}))
    }).collect()
}

fn first<'a>(data: &'a Value, keys: &[&str]) -> Option<&'a Value> { keys.iter().find_map(|key| data.get(*key).filter(|v| !v.is_null())) }

impl MacroTask for OllamaMacroTask {
    fn channel(&self) -> &'static str { "ollama" }

    fn handle<'a>(&'a self, method: &'a str, data: Value, variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move {
            if method != "chat" { log::warn(&format!("invalid ollama method: {method}")); return Ok(()); }
            if config::text(&config::get().await, "model").is_empty() { anyhow::bail!("AI integration has no model configured"); }
            let messages = normalize_messages(data.get("messages").unwrap_or(&Value::Null));
            if messages.is_empty() { anyhow::bail!("AI chat requires at least one message"); }
            let result_key = first(&data, &["result_variable", "resultVariable"]).map(|v| js::to_string(v).trim().to_owned()).unwrap_or_else(|| "ollama_response".into());
            let timeout = first(&data, &["timeout"]).map_or(0.0, js::to_number);
            let context_size = first(&data, &["context_size", "contextSize"]).map_or(0.0, js::to_number);
            log::regular(&format!("AI macro chat with {} message(s)", messages.len()));
            let response = ai_chat(&messages, if timeout.is_finite() && timeout > 0.0 { timeout } else { 0.0 }, if context_size.is_finite() && context_size > 0.0 { context_size.floor() as u64 } else { 0 }).await.map_err(anyhow::Error::msg)?;
            let mut content = response["content"].as_str().unwrap_or_default().to_owned();
            if data.get("strip_emojis") == Some(&json!(true)) || data.get("stripEmojis") == Some(&json!(true)) { content = text::strip_emojis_and_normalize_whitespace(&content); }
            if !result_key.is_empty() { variables.set(result_key, json!(content)); }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_roles_with_text_are_kept() {
        let messages = normalize_messages(&json!([{"role": " User ", "content": "hi"}, {"role": "bot", "content": "x"}, {"role": "system", "content": "  "}, {"role": "assistant"}, {"role": "tool", "content": 5}]));
        assert_eq!(messages, [json!({"role": "user", "content": "hi"}), json!({"role": "tool", "content": "5"})]);
        assert!(normalize_messages(&json!("no")).is_empty());
    }
}
