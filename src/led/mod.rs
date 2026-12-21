//! LEDs: WLED lamps and native NeoPixel strip control.
pub mod neopixel;
pub mod wled;

pub fn register_apis() -> Result<(), String> {
    wled::register_apis()?;
    neopixel::register_apis()
}
