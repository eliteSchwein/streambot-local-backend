//! The `bot2bot` macro channel: `alert`, `macro` and `event` send to the bots in `to`.
use super::{build, next_hops, send, target, ORIGIN};
use crate::{abstracts::macro_task::{MacroTask, TaskFuture, Variables}, internal::log};
use serde_json::Value;

pub struct Bot2BotMacroTask;

pub fn register_task() { crate::macros::register_task(Bot2BotMacroTask); }

impl MacroTask for Bot2BotMacroTask {
    fn channel(&self) -> &'static str { "bot2bot" }
    fn handle<'a>(&'a self, method: &'a str, data: Value, variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move {
            let sent = build(method, &data).and_then(|(name, payload)| send(method, &name, payload, target(&data["to"])?, next_hops(variables.get(ORIGIN).as_ref())));
            match sent {
                Ok(_) => log::regular(&format!("bot2bot {method} sent")),
                Err(error) => log::warn(&format!("bot2bot {method} not sent: {error}")),
            }
            Ok(())
        })
    }
}
