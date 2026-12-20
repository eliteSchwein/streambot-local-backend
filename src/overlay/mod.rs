//! Overlay domain (TS AlertHelper, AssetHelper, overlay APIs ...).
//! Ported so far: the stateless macro channels that only push a notification to the overlay.
pub mod macro_tasks;

pub fn register_tasks() { macro_tasks::register(); }
