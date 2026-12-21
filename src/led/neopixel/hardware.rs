use super::Rgb;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) enum Target {
    Pio(u16),
    Spi(Box<str>),
}

impl Target {
    pub(super) fn spi(path: &str) -> Result<Self, String> {
        let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
        let valid = path.strip_prefix("/dev/spidev").and_then(|name| name.split_once('.'))
            .is_some_and(|(bus, chip_select)| digits(bus) && digits(chip_select));
        if !valid { return Err("spi_device must be a /dev/spidevN.M device".to_owned()); }
        Ok(Self::Spi(path.into()))
    }
}

// The previous daemon used brightness=0.3 and GRB wire order.
pub(super) fn wire_color((red, green, blue): Rgb) -> [u8; 3] {
    [green, red, blue].map(|value| (u16::from(value) * 3 / 10) as u8)
}

fn spi_frame(pixels: &[Rgb]) -> Vec<u8> {
    // At 3.2 MHz the 1000/1110 pulses make each WS2812 bit 1.25 µs.
    const SYMBOLS: [u8; 4] = [0x88, 0x8e, 0xe8, 0xee];
    const RESET_BYTES: usize = 140; // 350 µs at 3.2 MHz
    let mut frame = vec![0; RESET_BYTES];
    frame.reserve(pixels.len() * 12 + RESET_BYTES);
    for &pixel in pixels {
        for channel in wire_color(pixel) {
            for shift in [6, 4, 2, 0] {
                frame.push(SYMBOLS[usize::from((channel >> shift) & 3)]);
            }
        }
    }
    frame.resize(frame.len() + RESET_BYTES, 0);
    frame
}

fn spi_options() -> spidev::SpidevOptions {
    spidev::SpidevOptions::new()
        .bits_per_word(8)
        .max_speed_hz(3_200_000)
        .mode(spidev::SpiModeFlags::SPI_MODE_0)
        .build()
}

#[cfg(not(test))]
pub(super) enum Device {
    Pio(super::rp1::Pio),
    Spi(spidev::Spidev),
}

#[cfg(not(test))]
impl Device {
    pub(super) fn open(target: &Target) -> anyhow::Result<Self> {
        use anyhow::Context;
        match target {
            Target::Pio(gpio) => Ok(Self::Pio(super::rp1::Pio::open(*gpio)?)),
            Target::Spi(path) => {
                let mut spi = spidev::Spidev::open(path.as_ref()).with_context(|| format!("open {path}"))?;
                spi.configure(&spi_options()).with_context(|| format!("configure {path}"))?;
                Ok(Self::Spi(spi))
            }
        }
    }

    pub(super) fn write(&mut self, pixels: &[Rgb]) -> anyhow::Result<()> {
        match self {
            Self::Pio(pio) => pio.write(pixels),
            Self::Spi(spi) => {
                let frame = spi_frame(pixels);
                // One transfer keeps the waveform continuous between pixels.
                spi.transfer(&mut spidev::SpidevTransfer::write(&frame))?;
                Ok(())
            }
        }
    }
}

#[cfg(test)]
pub(super) struct Device(Target);

#[cfg(test)]
pub(super) static FRAMES: std::sync::Mutex<Vec<(Target, Vec<Rgb>)>> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
impl Device {
    pub(super) fn open(target: &Target) -> anyhow::Result<Self> {
        Ok(Self(target.clone()))
    }

    pub(super) fn write(&mut self, pixels: &[Rgb]) -> anyhow::Result<()> {
        FRAMES.lock().unwrap().push((self.0.clone(), pixels.to_vec()));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spi_sends_grb_symbols_with_a_reset_on_each_side() {
        let options = spi_options();
        assert_eq!(options.bits_per_word, Some(8));
        assert_eq!(options.max_speed_hz, Some(3_200_000));
        assert_eq!(options.spi_mode, Some(spidev::SpiModeFlags::SPI_MODE_0));
        let frame = spi_frame(&[(255, 0, 0)]);
        assert_eq!(frame.len(), 292);
        assert!(frame[..140].iter().chain(&frame[152..]).all(|&byte| byte == 0));
        assert_eq!(&frame[140..152], &[0x88, 0x88, 0x88, 0x88, 0x8e, 0x88, 0xee, 0x88, 0x88, 0x88, 0x88, 0x88]);
    }

    #[test]
    fn spi_targets_are_device_nodes_only() {
        assert_eq!(Target::spi("/dev/spidev3.0"), Ok(Target::Spi("/dev/spidev3.0".into())));
        for path in ["", "/tmp/spidev3.0", "/dev/spidev3", "/dev/spidev3.0/../null", "/dev/spidev.0"] {
            assert!(Target::spi(path).is_err(), "{path}");
        }
    }
}
