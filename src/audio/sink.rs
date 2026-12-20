//! The virtual sinks of the interfaces and their loopbacks (TS AudioHelper `setupPipewireAudioSink`
//! and friends). Stub until the lifecycle slice: nothing touches the sound server yet.
use std::collections::HashMap;

pub async fn setup(_interface: &str, _outputs: &[String], _stabilize: bool) {}
pub async fn set_output_volume(_interface: &str, _volume: f64) {}
pub async fn initialize(_interface: &str, _outputs: &[String], _volume: f64) {}
pub async fn active_links(_output_names_by_id: &HashMap<String, String>) -> HashMap<String, Vec<String>> { HashMap::new() }
pub async fn refresh_volumes() -> bool { false }
pub fn start_subscription() {}
pub fn apply_cable_routing(_interface: &str, linked: Vec<String>) -> Vec<String> { linked }
