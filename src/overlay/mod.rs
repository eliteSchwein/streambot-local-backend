//! Overlay domain (TS AlertHelper, AssetHelper, overlay APIs ...).
//! Ported so far: the stateless macro channels that only push a notification to the overlay.
pub mod alerts;
pub mod assets;
pub mod control;
pub mod css;
pub mod dynamic_data;
pub mod files;
pub mod fonts;
pub mod html;
pub mod macro_tasks;
mod sound;
pub mod style;
pub mod theme;
pub mod timer;

pub fn init() {
    timer::init();
    dynamic_data::init();
    files::emit_update();
    alerts::init();
    control::init();
}

pub fn register_tasks() {
    macro_tasks::register();
    timer::register_task();
    alerts::register_task();
    theme::register_task();
    css::register_task();
}

pub fn register_apis() -> Result<(), String> {
    alerts::register_apis()?;
    assets::register_apis()?;
    control::register_apis()?;
    crate::website::register_apis()?;
    files::register_apis()?;
    theme::register_apis()?;
    sound::register_apis()?;
    timer::register_apis()
}
