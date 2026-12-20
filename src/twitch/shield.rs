//! Shield Mode (TS helper/ShieldHelper.ts): while active, commands and events are muted for
//! everybody but moderators and the broadcaster.
use super::TwitchClient;
use crate::{internal::log, macros};
use anyhow::Result;
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};

static ACTIVE: AtomicBool = AtomicBool::new(false);

/// Panels that connect later still learn the state: Shield Mode starts out inactive.
pub fn init() { crate::server::registry::notify("notify_shield_mode", json!({"action": "disable"})); }

/// TS `isShieldActive`.
pub fn is_active() -> bool { ACTIVE.load(Ordering::SeqCst) }

/// TS `enableShield`. Starting it (the `shield_on` macro) is skipped if it is already on.
pub async fn enable(client: Option<&TwitchClient>) -> Result<()> { switch(&ACTIVE, client, true).await }

/// TS `disableShield`.
pub async fn disable(client: Option<&TwitchClient>) -> Result<()> { switch(&ACTIVE, client, false).await }

async fn switch(state: &AtomicBool, client: Option<&TwitchClient>, on: bool) -> Result<()> {
    // `swap` makes "already in that state" and "claim the switch" one step.
    if state.swap(on, Ordering::SeqCst) == on { return Ok(()); }
    log::notice(if on { "Shield Mode is active!" } else { "Shield Mode is inactive!" });
    if let Some(client) = client { client.update_shield_mode(on).await?; }
    // PORT-LINK(overlay): setManualColor('FF1744') / setManualColor() and pushGameInfo() (GameHelper).
    crate::server::registry::notify("notify_shield_mode", json!({"action": if on { "enable" } else { "disable" }}));
    let macro_name = if on { "shield_on" } else { "shield_off" };
    if macros::store::is_present(macro_name) { macros::trigger(macro_name, Default::default()).await; }
    Ok(())
}

/// TS api/Security/ShieldApi.
pub fn register_apis() -> Result<(), String> {
    use crate::{abstracts::api::{api_error, FnApi}, server::apis::register};
    register(FnApi::post("shield", "shield", |data| async move {
        let Some(state) = data.get("state").filter(|state| !state.is_null()).map(crate::macros::template::to_js_string).filter(|state| !state.is_empty()) else { return api_error("missing state") };
        let turn_on = match state.as_str() {
            "activate" | "true" => true,
            "deactivate" | "false" => false,
            "toggle" => !is_active(),
            _ => return api_error("invalid state"),
        };
        // TS `void enableShield()`: answers at once, the switch (and its Twitch call) finishes on its own.
        crate::internal::runtime::spawn(async move {
            let client = super::client();
            let result = if turn_on { enable(client.as_deref()).await } else { disable(client.as_deref()).await };
            if let Err(error) = result { log::warn(&format!("could not switch Shield Mode: {error:#}")); }
        });
        json!({})
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn switching_is_idempotent_and_tracked() {
        // A local flag: the global one is read by other tests.
        let state = AtomicBool::new(false);
        switch(&state, None, true).await.unwrap();
        assert!(state.load(Ordering::SeqCst));
        switch(&state, None, true).await.unwrap();
        switch(&state, None, false).await.unwrap();
        assert!(!state.load(Ordering::SeqCst));
        assert!(!is_active());
    }
}
