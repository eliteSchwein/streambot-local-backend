//! Raspberry Pi 5 RP1 PIO userspace ABI, matching Raspberry Pi's piolib
//! include/rp1_pio_if.h. The kernel releases this client's state machine,
//! instructions and DMA channel when its file descriptor closes.

use super::{Rgb, hardware::wire_color};
use anyhow::{Context, Result, ensure};
use std::{fs::File, io, mem::size_of, os::fd::AsRawFd, thread, time::Duration};

const DEVICE: &str = "/dev/pio0";
const TX: u16 = 0;
const PIO_FUNCTION: u16 = 7;

const CONFIGURE_DMA: u8 = 0;
const TRANSFER: u8 = 1;
const ADD_PROGRAM: u8 = 11;
const CLAIM_MACHINE: u8 = 20;
const INIT_MACHINE: u8 = 30;
const CLEAR_FIFOS: u8 = 33;
const SET_PIN_DIRECTIONS: u8 = 36;
const ENABLE_MACHINE: u8 = 37;
const SET_GPIO_FUNCTION: u8 = 51;

#[repr(C)]
struct Transfer {
    machine: u16,
    direction: u16,
    bytes: u16,
    reserved: u16,
    data: *const u32,
}

#[repr(C)]
struct MachineConfig {
    machine: u16,
    initial_pc: u16,
    clock_divider: u32,
    execution: u32,
    shift: u32,
    pins: u32,
}

#[repr(C)]
struct PinDirections {
    machine: u16,
    reserved: u16,
    directions: u32,
    mask: u32,
}

pub(super) struct Pio {
    device: File,
    machine: u16,
    pin_mask: u32,
    transfer_bytes: u16,
}

impl Pio {
    pub(super) fn open(gpio: u16) -> Result<Self> {
        ensure!(gpio < 28, "invalid RP1 GPIO {gpio}");
        let device = File::options().read(true).write(true).open(DEVICE)
            .with_context(|| format!("open {DEVICE} for GPIO {gpio}"))?;
        let machine = request(&device, CLAIM_MACHINE, [0u16]).context("claim RP1 state machine")?;
        ensure!(machine < 4, "invalid RP1 state machine {machine}");
        let machine = machine as u16;
        // WS2812 PIO instructions with 3, 3 and 4 cycles for a 1.25 µs bit.
        let mut program = [0u16; 34];
        program[..6].copy_from_slice(&[
            4, u16::MAX, // four instructions, any origin
            0x6321, // out x, 1   side 0 [3]
            0x1223, // jmp !x, 3  side 1 [2]
            0x1200, // jmp 0      side 1 [2]
            0xa242, // nop        side 0 [2]
        ]);
        let origin = request(&device, ADD_PROGRAM, program).context("load WS2812 PIO program")?;
        ensure!(origin <= 28, "invalid RP1 instruction offset {origin}");
        let origin = origin as u32;

        request(&device, CLEAR_FIFOS, [machine]).context("clear RP1 FIFOs")?;
        request(&device, INIT_MACHINE, MachineConfig {
            machine,
            initial_pc: origin as u16,
            clock_divider: 25 << 16, // 200 MHz RP1 clock divided down to 8 MHz
            execution: ((origin + 3) << 12) | (origin << 7), // wrap top and bottom
            shift: (1 << 30) | (24 << 25) | (1 << 18) | (1 << 17), // TX FIFO join, 24-bit autopull, MSB first
            pins: (1 << 29) | (u32::from(gpio) << 10), // one side-set pin
        }).context("initialize WS2812 PIO state machine")?;

        let pio = Self { device, machine, pin_mask: 1 << gpio, transfer_bytes: 0 };
        pio.set_output(true).context("set RP1 pin direction")?;
        request(&pio.device, SET_GPIO_FUNCTION, [gpio, PIO_FUNCTION]).context("select the GPIO PIO function")?;
        request(&pio.device, ENABLE_MACHINE, [1u16 << machine, 1]).context("enable WS2812 PIO state machine")?;
        Ok(pio)
    }

    fn set_output(&self, enabled: bool) -> io::Result<i32> {
        request(&self.device, SET_PIN_DIRECTIONS, PinDirections {
            machine: self.machine,
            reserved: 0,
            directions: if enabled { self.pin_mask } else { 0 },
            mask: self.pin_mask,
        })
    }

    pub(super) fn write(&mut self, pixels: &[Rgb]) -> Result<()> {
        let frame: Vec<u32> = pixels.iter().copied().map(pixel_word).collect();
        let size = u16::try_from(size_of::<u32>() * frame.len()).context("RP1 frame is too large")?;
        if size == 0 { return Ok(()); }
        if size != self.transfer_bytes {
            // An error may have released the previous DMA setup.
            self.transfer_bytes = 0;
            request(&self.device, CONFIGURE_DMA, [self.machine, TX, size, 1]).context("configure RP1 DMA")?;
            self.transfer_bytes = size;
        }
        let result = request(&self.device, TRANSFER, Transfer {
            machine: self.machine,
            direction: TX,
            bytes: size,
            reserved: 0,
            data: frame.as_ptr(),
        });
        if result.is_err() { self.transfer_bytes = 0; }
        result.context("write WS2812 frame via RP1 DMA")?;
        // DMA completion precedes the FIFO draining and the strip's reset interval.
        thread::sleep(Duration::from_millis(1));
        Ok(())
    }
}

impl Drop for Pio {
    fn drop(&mut self) {
        let _ = self.set_output(false);
    }
}

fn pixel_word(pixel: Rgb) -> u32 {
    let [green, red, blue] = wire_color(pixel);
    u32::from_be_bytes([green, red, blue, 0])
}

fn request<T>(device: &File, number: u8, mut args: T) -> io::Result<i32> {
    // Linux _IOW on ARM, AArch64 and x86. Each call above passes the matching
    // repr(C) struct or an array of consecutive u16 fields from rp1_pio_if.h.
    let ioctl = (1 << 30) | (size_of::<T>() << 16) | (102 << 8) | usize::from(number);
    // SAFETY: args is writable for the duration of ioctl. TRANSFER references
    // frame memory that is alive until the driver has copied it.
    let result = unsafe { libc::ioctl(device.as_raw_fd(), ioctl as _, &mut args as *mut T) };
    if result < 0 { Err(io::Error::last_os_error()) } else { Ok(result) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts_match_rp1_pio_if_and_the_fifo_uses_most_significant_bits_first() {
        assert_eq!(size_of::<Transfer>(), 8 + size_of::<*const u32>());
        assert_eq!(size_of::<MachineConfig>(), 20);
        assert_eq!(size_of::<PinDirections>(), 12);
        assert_eq!(pixel_word((255, 128, 64)), 0x264c1300);
    }
}
