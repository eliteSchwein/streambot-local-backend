//! Whether the stream OBS sends out is in trouble, from the numbers of `GetStreamStatus`.
use serde_json::Value;
use std::{collections::VecDeque, time::{Duration, Instant}};

/// How often OBS is asked.
pub const INTERVAL: Duration = Duration::from_secs(2);
/// The samples that are looked at together, and how many of them have to be bad: a single dip is normal.
const WINDOW: usize = 10;
const BAD_SAMPLES: usize = 3;
/// The bitrate of the first seconds is not the normal one yet.
const WARM_UP: usize = 5;
/// Without trouble for this long, the next one is told again.
const CALM: Duration = Duration::from_secs(60);
/// Share of frames OBS had to drop because the connection was too slow.
const DROPPED: f64 = 0.02;
/// A low bitrate alone can be a still picture. With congestion it is the connection.
const LOW: f64 = 0.6;
const CONGESTED: f64 = 0.1;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Counters { bytes: f64, dropped: f64, frames: f64, milliseconds: f64 }

#[derive(Debug, PartialEq)]
pub struct Trouble { pub kbps: u64, pub usual_kbps: u64, pub dropped_percent: f64, pub reconnecting: bool }

/// One running stream.
#[derive(Default)]
pub struct Monitor {
    last: Option<Counters>,
    /// The bitrate while the stream runs well, slowly following changes.
    usual: Option<f64>,
    good: usize,
    bad: VecDeque<bool>,
    /// The last bad sample since trouble was told.
    told: Option<Instant>,
}

impl Monitor {
    /// Takes over an answer of OBS. `Some` when the stream has just become unstable.
    pub fn sample(&mut self, now: Instant, status: &Value) -> Option<Trouble> {
        if status["outputActive"] != true { *self = Self::default(); return None; }
        let number = |key: &str| status[key].as_f64().filter(|number| number.is_finite()).unwrap_or(0.0);
        let current = Counters { bytes: number("outputBytes"), dropped: number("outputSkippedFrames"), frames: number("outputTotalFrames"), milliseconds: number("outputDuration") };
        let reconnecting = status["outputReconnecting"] == true;
        let last = self.last.replace(current)?;
        let (bytes, dropped, frames, milliseconds) = (current.bytes - last.bytes, current.dropped - last.dropped, current.frames - last.frames, current.milliseconds - last.milliseconds);
        // A new stream started in between.
        if bytes < 0.0 || dropped < 0.0 || frames < 0.0 || milliseconds < 0.0 { *self = Self { last: Some(current), ..Self::default() }; return None; }
        if milliseconds == 0.0 && !reconnecting { return None; }

        let kbps = if milliseconds > 0.0 { bytes * 8.0 / milliseconds } else { 0.0 };
        let dropped_share = if frames > 0.0 { dropped / frames } else { 0.0 };
        let is_low = self.good >= WARM_UP && self.usual.is_some_and(|usual| kbps < usual * LOW) && number("outputCongestion") >= CONGESTED;
        let is_bad = reconnecting || dropped_share >= DROPPED || is_low;
        if !is_bad {
            self.good += 1;
            self.usual = Some(self.usual.map_or(kbps, |usual| usual * 0.9 + kbps * 0.1));
        }
        self.bad.push_back(is_bad);
        if self.bad.len() > WINDOW { self.bad.pop_front(); }

        if let Some(at) = &mut self.told {
            if is_bad { *at = now; }
            if now.duration_since(*at) < CALM { return None; }
            self.told = None;
        }
        if self.bad.iter().filter(|bad| **bad).count() < BAD_SAMPLES { return None; }
        self.told = Some(now);
        Some(Trouble { kbps: kbps.round() as u64, usual_kbps: self.usual.unwrap_or(0.0).round() as u64, dropped_percent: (dropped_share * 1000.0).round() / 10.0, reconnecting })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A stream with 60 frames a second, sampled every two seconds.
    struct Stream { monitor: Monitor, start: Instant, samples: u32, bytes: f64, dropped: f64 }

    impl Stream {
        fn new() -> Self { Self { monitor: Monitor::default(), start: Instant::now(), samples: 0, bytes: 0.0, dropped: 0.0 } }
        fn status(&mut self, kbps: f64, dropped: f64, congestion: f64) -> Value {
            self.samples += 1;
            self.bytes += kbps * 250.0;
            self.dropped += dropped;
            json!({"outputActive": true, "outputReconnecting": false, "outputBytes": self.bytes, "outputSkippedFrames": self.dropped, "outputTotalFrames": self.samples * 120, "outputDuration": self.samples * 2000, "outputCongestion": congestion})
        }
        fn run(&mut self, count: usize, kbps: f64, dropped: f64, congestion: f64) -> Vec<Trouble> {
            (0..count).filter_map(|_| {
                let status = self.status(kbps, dropped, congestion);
                self.monitor.sample(self.start + INTERVAL * self.samples, &status)
            }).collect()
        }
    }

    #[test]
    fn trouble_is_told_once_until_the_stream_was_calm() {
        let mut stream = Stream::new();
        assert!(stream.run(30, 6000.0, 0.0, 0.0).is_empty());
        assert_eq!(stream.run(20, 2000.0, 0.0, 0.5), [Trouble { kbps: 2000, usual_kbps: 6000, dropped_percent: 0.0, reconnecting: false }]);
        assert!(stream.run(5, 6000.0, 0.0, 0.0).is_empty());
        assert!(stream.run(5, 6000.0, 12.0, 0.0).is_empty(), "still the same trouble");
        assert!(stream.run(35, 6000.0, 0.0, 0.0).is_empty());
        assert_eq!(stream.run(5, 6000.0, 12.0, 0.0), [Trouble { kbps: 6000, usual_kbps: 6000, dropped_percent: 10.0, reconnecting: false }]);
    }

    #[test]
    fn a_dip_or_a_still_picture_is_no_trouble() {
        let mut stream = Stream::new();
        assert!(stream.run(30, 6000.0, 0.0, 0.0).is_empty());
        assert!(stream.run(2, 500.0, 30.0, 0.9).is_empty(), "too short");
        assert!(stream.run(20, 6000.0, 0.0, 0.0).is_empty());
        assert!(stream.run(30, 800.0, 0.0, 0.0).is_empty(), "the connection is fine");
    }

    #[test]
    fn a_reconnecting_stream_is_trouble_and_a_stopped_one_is_not() {
        let mut stream = Stream::new();
        stream.run(10, 6000.0, 0.0, 0.0);
        let mut status = stream.status(0.0, 0.0, 0.0);
        status["outputReconnecting"] = json!(true);
        let told: Vec<Trouble> = (1..=5).filter_map(|step| stream.monitor.sample(stream.start + INTERVAL * (stream.samples + step), &status)).collect();
        assert_eq!(told.len(), 1);
        assert!(told[0].reconnecting && told[0].kbps == 0);
        assert_eq!(stream.monitor.sample(Instant::now(), &json!({"outputActive": false})), None);
        assert!(stream.monitor.last.is_none() && stream.monitor.told.is_none());
        // The counters start again with the next stream.
        let mut stream = Stream::new();
        stream.run(10, 6000.0, 0.0, 0.0);
        assert_eq!(stream.monitor.sample(Instant::now(), &json!({"outputActive": true, "outputBytes": 5, "outputTotalFrames": 1, "outputDuration": 10})), None);
        assert_eq!(stream.monitor.good, 0);
    }
}
