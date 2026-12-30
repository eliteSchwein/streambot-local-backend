//! The buffer between the network and the sound server. It evens out how irregularly sound arrives, and the clocks of the
//! two computers: they never run at exactly the same speed, so now and then a block gets one sample more or less.
use super::wire::SAMPLE_RATE;
use std::collections::VecDeque;

/// Samples per channel of a block: 10 ms.
pub const BLOCK: usize = SAMPLE_RATE as usize / 100;
/// How much sound waits here, in blocks. It grows when that was not enough.
const TARGET: usize = 3;
const MAX_TARGET: usize = 12;
/// This much more is dropped: after a hiccup of the network the sound must not stay late.
const MAX_SURPLUS: usize = 10;
/// Blocks between two corrections: at most 0.05 % faster or slower, which nobody hears.
const CORRECT_EVERY: usize = 4;

pub struct Playout {
    channels: usize,
    samples: VecDeque<i16>,
    target: usize,
    /// Waits until `target` is there.
    filling: bool,
    /// The sender has announced a pause: running empty is no sign of a bad network.
    paused: bool,
    /// The average amount of waiting sound, in samples per channel.
    level: f64,
    since_correction: usize,
}

impl Playout {
    pub fn new(channels: usize) -> Self { Self { channels, samples: VecDeque::new(), target: TARGET, filling: true, paused: true, level: 0.0, since_correction: 0 } }

    fn waiting(&self) -> usize { self.samples.len() / self.channels }

    pub fn push(&mut self, bytes: &[u8]) {
        self.paused = bytes.is_empty();
        let whole = bytes.len() / (2 * self.channels) * self.channels;
        self.samples.extend(bytes.as_chunks::<2>().0.iter().take(whole).map(|sample| i16::from_le_bytes(*sample)));
        if self.waiting() > (self.target + MAX_SURPLUS) * BLOCK {
            let late = self.waiting() - self.target * BLOCK;
            self.samples.drain(..late * self.channels);
            self.level = (self.target * BLOCK) as f64;
        }
    }

    /// The next 10 ms, silence when there is no sound.
    pub fn block(&mut self) -> Vec<u8> {
        let waiting = self.waiting();
        if self.filling {
            if waiting == 0 || (waiting < self.target * BLOCK && !self.paused) { return vec![0; BLOCK * self.channels * 2]; }
            self.filling = false;
            self.level = waiting as f64;
        }
        if waiting <= BLOCK {
            self.filling = true;
            if !self.paused { self.target = (self.target + 1).min(MAX_TARGET); }
            let mut rest: Vec<i16> = self.samples.drain(..).collect();
            rest.resize(BLOCK * self.channels, 0);
            return rest.iter().flat_map(|sample| sample.to_le_bytes()).collect();
        }

        self.level += (waiting as f64 - self.level) * 0.02;
        self.since_correction += 1;
        let deviation = self.level - (self.target * BLOCK) as f64;
        let mut taken = BLOCK;
        if deviation.abs() > BLOCK as f64 / 2.0 && self.since_correction >= CORRECT_EVERY && !self.paused {
            taken = if deviation > 0.0 { BLOCK + 1 } else { BLOCK - 1 };
            self.since_correction = 0;
        }
        let block = if taken == BLOCK { self.samples.iter().take(BLOCK * self.channels).copied().collect() } else { self.stretched(taken) };
        self.samples.drain(..taken * self.channels);
        block.iter().flat_map(|sample| sample.to_le_bytes()).collect()
    }

    /// `taken` samples as one block, interpolated (Catmull-Rom).
    fn stretched(&self, taken: usize) -> Vec<i16> {
        let last = self.waiting() - 1;
        let mut block = Vec::with_capacity(BLOCK * self.channels);
        for index in 0..BLOCK {
            let position = index as f64 * taken as f64 / BLOCK as f64;
            let (start, t) = (position as usize, position.fract());
            for channel in 0..self.channels {
                let at = |index: usize| f64::from(self.samples[index.min(last) * self.channels + channel]);
                let (a, b, c, d) = (at(start.saturating_sub(1)), at(start), at(start + 1), at(start + 2));
                let value = b + 0.5 * t * (c - a + t * (2.0 * a - 5.0 * b + 4.0 * c - d + t * (3.0 * (b - c) + d - a)));
                block.push(value.round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16);
            }
        }
        block
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tone, `count` samples from `start` on.
    fn tone(start: usize, count: usize, channels: usize) -> Vec<u8> {
        (start..start + count).flat_map(|index| { let sample = (10_000.0 * (index as f64 * 0.06).sin()) as i16; std::iter::repeat_n(sample, channels) }).flat_map(i16::to_le_bytes).collect()
    }
    fn samples(bytes: &[u8]) -> Vec<i16> { bytes.as_chunks::<2>().0.iter().map(|sample| i16::from_le_bytes(*sample)).collect() }
    fn is_silent(bytes: &[u8]) -> bool { bytes.iter().all(|byte| *byte == 0) }

    #[test]
    fn sound_starts_when_enough_waits_and_is_not_changed() {
        let mut playout = Playout::new(2);
        assert!(is_silent(&playout.block()));
        playout.push(&tone(0, BLOCK * (TARGET - 1), 2));
        assert!(is_silent(&playout.block()));
        playout.push(&tone(BLOCK * (TARGET - 1), BLOCK, 2));
        for block in 0..TARGET - 1 { assert_eq!(playout.block(), tone(block * BLOCK, BLOCK, 2)); }
    }

    #[test]
    fn a_short_sound_is_played_to_its_end_and_a_pause_keeps_the_delay() {
        let mut playout = Playout::new(1);
        playout.push(&tone(1, BLOCK + 100, 1));
        assert!(is_silent(&playout.block()));
        playout.push(&[]);
        assert_eq!(playout.block(), tone(1, BLOCK, 1));
        assert_eq!(playout.block()[..200], tone(1 + BLOCK, 100, 1));
        assert!(is_silent(&playout.block()));
        assert_eq!(playout.target, TARGET);
    }

    #[test]
    fn a_bad_network_gets_a_longer_buffer_and_late_sound_is_dropped() {
        let mut playout = Playout::new(1);
        playout.push(&tone(0, BLOCK * TARGET, 1));
        for _ in 0..TARGET { playout.block(); }
        assert_eq!((playout.target, playout.filling), (TARGET + 1, true));
        playout.push(&tone(0, BLOCK * 60, 1));
        assert_eq!(playout.waiting(), playout.target * BLOCK);
    }

    #[test]
    fn different_clocks_are_evened_out_without_clicks() {
        // 200 ppm, more than any two sound cards differ, for ten minutes.
        for speed in [1.0002, 0.9998] {
            let (mut playout, mut sent, mut last) = (Playout::new(1), 0, 0_i16);
            let mut largest = 0;
            for step in 1..60_000_usize {
                let due = (step as f64 * BLOCK as f64 * speed) as usize;
                playout.push(&tone(sent, due - sent, 1));
                sent = due;
                for sample in samples(&playout.block()) { largest = largest.max((i32::from(sample) - i32::from(last)).abs()); last = sample; }
            }
            assert_eq!((playout.target, playout.filling), (TARGET, false), "never ran empty at {speed}");
            assert!(playout.waiting() < (TARGET + 2) * BLOCK, "{} at {speed}", playout.waiting());
            assert!(largest <= 620, "a step of {largest} at {speed}, the tone itself has 600");
        }
    }
}
