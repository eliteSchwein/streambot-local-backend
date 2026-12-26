//! Macro channel `currency` (TS CurrencyMacroTask).
//!
//! methods: get, add, remove, set, spend, transfer, top
//! data: `currency` (money system key, required), `user` (id, login or @login; defaults to the
//! triggering user), `to` (transfer target), `amount`, `reason`, `limit` (top, default 10),
//! `result_variable` (default `currency_result`).
//! The result is `{success, reason?, balance, amount, currency, currency_name, user, user_name}`.
//! `spend` only removes the amount when the user can afford it, so it combines with a condition
//! task: `${currency_result.success} == true`.
use super::{currencies::{self, Balance}, events, interaction_log, users::{self, UserIdentity}};
use crate::{abstracts::macro_task::{MacroTask, TaskFuture, Variables}, internal::log, macros::{self, js}};
use serde_json::{json, Map, Value};

struct CurrencyTask;

impl MacroTask for CurrencyTask {
    fn channel(&self) -> &'static str { "currency" }

    fn handle<'a>(&'a self, method: &'a str, data: Value, variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move {
            // A macro started by a currency event must not start currency events again,
            // otherwise "on change -> add currency" would loop forever.
            let from_currency_event = variables.get("currencyEvent") == Some(json!(true)) || variables.get("event").is_some_and(|event| event["currencyEvent"] == json!(true));
            let interaction = ["interactionUuid", "eventUuid"].iter().find_map(|key| text(variables.get(key).as_ref())).filter(|uuid| !uuid.is_empty());
            interaction_log::caused_by(interaction, async {
                if from_currency_event { events::without_currency_events(execute(method, &data, variables)).await } else { execute(method, &data, variables).await };
            }).await;
            Ok(())
        })
    }
}

pub fn register_task() { macros::register_task(CurrencyTask); }

fn text(value: Option<&Value>) -> Option<String> { value.filter(|v| !v.is_null()).map(js::to_string) }

/// `{...base, ...result}`: the result's keys follow the base ones.
fn merged(base: &Map<String, Value>, result: Value) -> Value {
    let mut merged = base.clone();
    if let Value::Object(result) = result { merged.extend(result); }
    Value::Object(merged)
}

async fn execute(method: &str, data: &Value, variables: &Variables) {
    let result_key = text(data.get("result_variable")).or_else(|| text(data.get("resultVariable"))).map(|key| key.trim().to_owned()).filter(|key| !key.is_empty()).unwrap_or_else(|| "currency_result".to_owned());
    let set_result = |result: Value| variables.set(result_key.clone(), result);

    if !super::is_ready() {
        log::warn(&format!("currency {method} skipped: postgres is not connected"));
        return set_result(json!({"success": false, "reason": "database_unavailable", "balance": 0}));
    }
    let Some(currency) = currencies::find(&text(data.get("currency")).unwrap_or_default()) else {
        log::warn(&format!("currency {method}: unknown money system \"{}\"", text(data.get("currency")).unwrap_or_default()));
        return set_result(json!({"success": false, "reason": "unknown_currency", "balance": 0}));
    };

    if method == "top" {
        let limit = Some(data.get("limit").map_or(0.0, js::to_number)).filter(|limit| *limit != 0.0 && !limit.is_nan()).unwrap_or(10.0) as i64;
        match currencies::top_balances(&currency, limit).await {
            Ok(top) => set_result(json!({"success": true, "currency": currency.key, "currency_name": currency.name, "top": top})),
            Err(error) => log::warn(&format!("currency top failed: {error:#}")),
        }
        return;
    }

    let identifier = text(data.get("user")).or_else(|| text(variables.get("userId").as_ref())).or_else(|| text(variables.get("chatterId").as_ref()))
        .or_else(|| variables.get("event").and_then(|event| text(event.get("userId"))));
    let Some(user) = users::resolve(identifier.as_deref().unwrap_or_default()).await else {
        log::warn(&format!("currency {method}: user \"{}\" not found", identifier.unwrap_or_default()));
        return set_result(json!({"success": false, "reason": "user_not_found", "balance": 0}));
    };

    let amount = data.get("amount").filter(|v| !v.is_null()).map_or(0.0, js::to_number).trunc();
    let reason = text(data.get("reason")).unwrap_or_else(|| format!("macro {method}"));
    let mut base = Map::new();
    base.insert("amount".into(), if amount.is_finite() { js::number(amount) } else { Value::Null });
    base.insert("currency".into(), json!(currency.key));
    base.insert("currency_name".into(), json!(currency.name));
    base.insert("user".into(), json!(user.id));
    base.insert("user_name".into(), json!(if user.display_name.is_empty() { &user.login } else { &user.display_name }));

    // Not a whole number: the amount of the call is invalid.
    let invalid = || Balance { balance: 0, reason: Some("invalid_amount"), ..Default::default() }.to_json();
    let outcome: anyhow::Result<Option<Value>> = async {
        Ok(Some(match method {
            "get" => merged(&base, json!({"success": true, "balance": currencies::get_balance(&user.id, &currency).await?})),
            "add" | "remove" => {
                if !amount.is_finite() || amount < 0.0 { merged(&base, json!({"success": false, "reason": "invalid_amount", "balance": 0})) }
                else { merged(&base, currencies::adjust_balance(&user, &currency, if method == "add" { amount as i64 } else { -(amount as i64) }, &reason).await?.to_json()) }
            }
            "set" => merged(&base, if amount.is_finite() { currencies::set_balance(&user, &currency, amount as i64, &reason).await?.to_json() } else { invalid() }),
            "spend" => merged(&base, if amount.is_finite() { currencies::spend_balance(&user, &currency, amount as i64, &reason).await?.to_json() } else { invalid() }),
            "transfer" => {
                let Some(target) = users::resolve(&text(data.get("to")).unwrap_or_default()).await else {
                    set_result(merged(&base, json!({"success": false, "reason": "user_not_found", "balance": 0})));
                    return Ok(None);
                };
                // Macros are set up by the streamer, so they may move even currencies viewers cannot transfer themselves.
                let result = if amount.is_finite() { currencies::transfer_balance(&user, &target, &currency, amount as i64, true).await?.to_json() } else { invalid() };
                let mut result = merged(&base, result);
                result["to"] = json!(target.id);
                result["to_name"] = json!(target_name(&target));
                result
            }
            _ => { log::warn(&format!("invalid currency method: {method}")); return Ok(None); }
        }))
    }.await;
    match outcome {
        Ok(Some(result)) => {
            log::regular(&format!("currency {method} {} {}: {result}", currency.key, if user.login.is_empty() { &user.id } else { &user.login }));
            set_result(result);
        }
        Ok(None) => {}
        Err(error) => {
            log::warn(&format!("currency {method} failed: {}", super::error_message(&error)));
            set_result(merged(&base, json!({"success": false, "reason": "error", "balance": 0})));
        }
    }
}

fn target_name(user: &UserIdentity) -> &str { if user.display_name.is_empty() { &user.login } else { &user.display_name } }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn results_follow_the_base_keys() {
        let mut base = Map::new();
        base.insert("amount".into(), json!(5));
        base.insert("user".into(), json!("1"));
        let result = merged(&base, Balance { success: true, balance: 7, previous_balance: Some(2), ..Default::default() }.to_json());
        assert_eq!(result.as_object().unwrap().keys().collect::<Vec<_>>(), ["amount", "user", "success", "balance", "previous_balance"]);
    }

    #[tokio::test]
    async fn without_a_database_the_result_says_so() {
        let variables = Variables::default();
        execute("get", &json!({"currency": "coins", "result_variable": "r"}), &variables).await;
        assert_eq!(variables.get("r"), Some(json!({"success": false, "reason": "database_unavailable", "balance": 0})));
    }
}
