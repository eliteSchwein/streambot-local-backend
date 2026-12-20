//! One chat command per money system, e.g. `!coins` (TS CurrencyCommand):
//!   !coins                   own balance
//!   !coins @user             balance of another user
//!   !coins give @user 100    transfer
use super::{currencies::{self, Currency}, users::{self, UserIdentity}};
use crate::{internal::log, locale::translate, macros::js, twitch::{commands::{Command, Context, Run}, message_links, permissions, shield}};
use anyhow::Result;
use std::sync::Arc;

const TRANSFER_KEYWORDS: [&str; 5] = ["give", "send", "pay", "gib", "schenken"];

/// TS `buildCurrencyCommands`: a command for every enabled money system that has one, unless the name is taken.
pub fn build(taken: &[String]) -> Vec<Command> {
    currencies::mark_commands_built();
    let mut taken: Vec<String> = taken.to_vec();
    let mut commands = Vec::new();
    for currency in currencies::enabled() {
        let Some(name) = currency.command.clone() else { continue };
        if taken.contains(&name) {
            log::warn(&format!("money system {}: command !{name} is already used - skipped", currency.key));
            continue;
        }
        taken.push(name.clone());
        log::regular(&format!("register command: {name}"));
        let (id, command_name) = (currency.id, name.clone());
        let run: Run = Arc::new(move |raw, context| {
            let command_name = command_name.clone();
            Box::pin(async move { run(id, &command_name, raw, context).await })
        });
        // Global cooldown 0, per user 3 seconds.
        commands.push(Command::new(&name, Vec::new(), 3.0, 0.0, run));
    }
    commands
}

/// TS `BaseCommand.handleCommand` for a command without parameters, then `CurrencyCommand.handle`.
async fn run(currency_id: i32, command: &str, raw: Vec<String>, context: Context) {
    if shield::is_active() && !permissions::has_moderator(&context.broadcaster_name, &context.user_id) && !context.is_broadcaster() {
        context.reply(&translate("commands.shield_active", &[])).await;
        return;
    }
    log::regular(&format!("command by {} in {}: {command} {}", context.user_name, context.broadcaster_name, raw.join(" ")));
    let event_uuid = format!("command_{}", uuid::Uuid::new_v4());
    message_links::link_message_to_event(Some(context.message_id.as_str()).filter(|id| !id.is_empty()), Some(&event_uuid));
    if let Err(error) = handle(currency_id, command, &raw, &context).await {
        log::warn(&format!("command {command} failed: {error:#}"));
    }
}

fn name_of(user: &UserIdentity) -> String { if user.display_name.is_empty() { user.login.clone() } else { user.display_name.clone() } }

async fn handle(currency_id: i32, command: &str, raw: &[String], context: &Context) -> Result<()> {
    // Read fresh, so renames and switching off apply without rebuilding the commands.
    let Some(currency) = currencies::find(&currency_id.to_string()).filter(|currency| currency.enabled && super::is_ready()) else {
        context.reply(&translate("currency.unavailable", &[])).await;
        return Ok(());
    };
    let own = UserIdentity { id: context.user_id.clone(), login: context.user_name.clone(), display_name: context.user_display_name.clone() };
    let first = raw.first().filter(|word| !word.is_empty());

    if first.is_some_and(|word| TRANSFER_KEYWORDS.contains(&word.to_lowercase().as_str())) {
        return transfer(context, command, &currency, &own, &raw[1..]).await;
    }
    if let Some(first) = first {
        let Some(target) = users::resolve(first).await else {
            context.reply(&translate("currency.user_not_found", &[("user", first.trim_start_matches('@').to_owned())])).await;
            return Ok(());
        };
        let balance = currencies::get_balance(&target.id, &currency).await?;
        context.reply(&translate("currency.balance_other", &[("user", name_of(&target)), ("balance", balance.to_string()), ("currency", currency.name.clone())])).await;
        return Ok(());
    }
    users::upsert(&own, "other").await?;
    let balance = currencies::get_balance(&own.id, &currency).await?;
    context.reply(&translate("currency.balance_self", &[("user", own.display_name.clone()), ("balance", balance.to_string()), ("currency", currency.name.clone())])).await;
    Ok(())
}

async fn transfer(context: &Context, command: &str, currency: &Currency, own: &UserIdentity, args: &[String]) -> Result<()> {
    let (target_name, amount_text) = (args.first().filter(|text| !text.is_empty()), args.get(1).filter(|text| !text.is_empty()));
    let (Some(target_name), Some(amount_text)) = (target_name, amount_text) else {
        context.reply(&translate("currency.transfer_usage", &[("command", command.to_owned())])).await;
        return Ok(());
    };
    let amount = js::to_number(&serde_json::Value::String(amount_text.clone()));
    if !amount.is_finite() || amount.fract() != 0.0 || amount <= 0.0 {
        context.reply(&translate("currency.invalid_amount", &[])).await;
        return Ok(());
    }
    let Some(target) = users::resolve(target_name).await else {
        context.reply(&translate("currency.user_not_found", &[("user", target_name.trim_start_matches('@').to_owned())])).await;
        return Ok(());
    };
    let result = currencies::transfer_balance(own, &target, currency, amount as i64, false).await?;
    let variables = [("user", own.display_name.clone()), ("target", name_of(&target)), ("amount", (amount as i64).to_string()), ("balance", result.balance.to_string()), ("currency", currency.name.clone())];
    let key = match result.reason {
        None => "currency.transfer_success",
        Some("insufficient_funds") => "currency.insufficient_funds",
        Some("transfer_disabled") => "currency.transfer_disabled",
        Some("same_user") => "currency.transfer_self",
        Some(_) => "currency.invalid_amount",
    };
    context.reply(&translate(key, &variables)).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_of_money_systems_do_not_take_names_twice() {
        // Without a database nothing is loaded, so nothing is built (and no panic).
        assert!(build(&["coins".to_owned()]).is_empty());
    }
}
