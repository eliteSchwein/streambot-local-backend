//! Overlay domain (TS AlertHelper, AssetHelper, overlay APIs ...).
//! Ported so far: the stateless macro channels that only push a notification to the overlay.
pub mod files;
pub mod html;
pub mod macro_tasks;
pub mod timer;

pub fn init() {
    timer::init();
    files::emit_update();
}

pub fn register_tasks() {
    macro_tasks::register();
    timer::register_task();
}

pub fn register_apis() -> Result<(), String> {
    files::register_apis()?;
    timer::register_apis()
}
