use crate::abstracts::api::{Api, ApiFuture};
use serde_json::Value;

pub struct StatusApi;
impl Api for StatusApi {
    fn rest_endpoint(&self) -> Option<&str> { Some("status") }
    fn websocket_method(&self) -> Option<&str> { Some("status") }
    fn handle(&self, _data: Value) -> ApiFuture<'_> { Box::pin(async { crate::status() }) }
}

pub fn register_all() -> Result<(), String> {
    super::apis::register(StatusApi)?;
    crate::variables::register_apis()?;
    crate::macros::register_apis()?;
    crate::interactions::register_apis()?;
    crate::twitch::register_apis()?;
    crate::system::power::register_apis()?;
    crate::overlay::register_apis()?;
    crate::category::register_apis()?;
    crate::events::register_apis()?;
    crate::sources::register_apis()?;
    crate::system::storage::register_apis()?;
    crate::database::register_apis()?;
    crate::obs::api::register_apis()?;
    crate::config::api::register_apis()?;
    crate::cloud::register_apis()?;
    crate::bot2bot::register_apis()?;
    crate::audio::register_apis()?;
    crate::system::backup::register_apis()?;
    crate::update::register_apis()?;
    crate::media::register_apis()?;
    crate::music::api::register_apis()?;
    crate::music::song_request::register_apis()?;
    crate::webcam::register_apis()?;
    crate::ollama::register_apis()?;
    crate::rotating_scene::register_apis()?;
    crate::dashboard_cards::register_apis()?;
    crate::led::register_apis()?;
    crate::yolobox::api::register_apis()?;
    crate::system::speedtest::register_apis()?;
    crate::overlay::style::register_apis()?;
    crate::overlay::fonts::register_apis()?;
    crate::giveaway::register_apis()?;
    crate::mcp::register_apis()?;
    Ok(())
}
