//! LEDs: WLED lamps (`wled.rs`) and NeoPixel strips behind a root daemon (`neopixel.rs`).
pub mod neopixel;
pub mod wled;

pub fn register_apis() -> Result<(), String> {
    wled::register_apis()?;
    neopixel::register_apis()
}
