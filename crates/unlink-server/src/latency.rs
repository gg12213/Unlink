//! Where the time goes between SteamVR handing a picture over and its last byte leaving for the
//! headset. Pure bookkeeping: durations in, percentiles out, so it is tested without a clock.
//!
//! Stages (the driver and the server do not share a clock, so only durations cross the link):
//! driver copy, wait for the encoder, encode, send; then in the server: wait in the queue, seal
//! and write to the headset's socket. The loopback hop between driver and server is not
//! measured; `total` is the sum of what is.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use unlink_proto::driver_link::Latency;

use crate::control_session::PictureTiming;

/// Pictures kept for the percentiles (about seven seconds at 72 Hz).
const WINDOW: usize = 512;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Sample {
    total_us: u32,
    copy_us: u32,
    wait_us: u32,
    encode_us: u32,
    /// Everything in the server: queue wait plus sealing and writing.
    server_us: u32,
    queue_us: u32,
}

/// Percentiles (50th and 95th) of every stage, in microseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Summary {
    pub samples: u32,
    pub total: (u32, u32),
    pub copy: (u32, u32),
    pub wait: (u32, u32),
    pub encode: (u32, u32),
    pub server: (u32, u32),
    pub queue: (u32, u32),
}

impl Summary {
    /// What the performance panel needs.
    pub fn to_wire(self) -> Latency {
        Latency {
            samples: self.samples,
            total_p50_us: self.total.0,
            total_p95_us: self.total.1,
            encode_p50_us: self.encode.0,
            encode_p95_us: self.encode.1,
            server_p50_us: self.server.0,
            server_p95_us: self.server.1,
        }
    }

    /// One line for the console, in milliseconds.
    pub fn describe(&self) -> String {
        let ms = |p: (u32, u32)| format!("{:.1}/{:.1}", f64::from(p.0) / 1e3, f64::from(p.1) / 1e3);
        format!(
            "latency p50/p95 ms over {} pictures: capture to wire {}; driver copy {}, encoder wait {}, encode {}; server queue {}, server total {}",
            self.samples,
            ms(self.total),
            ms(self.copy),
            ms(self.wait),
            ms(self.encode),
            ms(self.queue),
            ms(self.server),
        )
    }
}

#[derive(Debug, Default)]
pub struct Tracker {
    window: VecDeque<Sample>,
}

fn us(d: Duration) -> u32 {
    u32::try_from(d.as_micros()).unwrap_or(u32::MAX)
}

impl Tracker {
    /// Record a picture that was fully written at `now`. Pictures whose driver did not measure
    /// are skipped: a total without the driver's part would only look good.
    pub fn record(&mut self, t: &PictureTiming, now: Instant) {
        let Some(d) = t.driver else {
            return;
        };
        let server = now.saturating_duration_since(t.received_at);
        let queue = t.popped_at.map_or(Duration::ZERO, |p| {
            p.saturating_duration_since(t.received_at)
        });
        self.push(Sample {
            total_us: d.age_us.saturating_add(us(server)),
            copy_us: d.copy_us,
            wait_us: d.wait_us,
            encode_us: d.encode_us,
            server_us: us(server),
            queue_us: us(queue),
        });
    }

    fn push(&mut self, s: Sample) {
        if self.window.len() == WINDOW {
            self.window.pop_front();
        }
        self.window.push_back(s);
    }

    pub fn summary(&self) -> Option<Summary> {
        if self.window.is_empty() {
            return None;
        }
        let pick = |f: fn(&Sample) -> u32| {
            let mut v: Vec<u32> = self.window.iter().map(f).collect();
            v.sort_unstable();
            (percentile(&v, 50), percentile(&v, 95))
        };
        Some(Summary {
            samples: self.window.len() as u32,
            total: pick(|s| s.total_us),
            copy: pick(|s| s.copy_us),
            wait: pick(|s| s.wait_us),
            encode: pick(|s| s.encode_us),
            server: pick(|s| s.server_us),
            queue: pick(|s| s.queue_us),
        })
    }

    pub fn clear(&mut self) {
        self.window.clear();
    }
}

/// Nearest-rank percentile of a sorted, non-empty slice.
fn percentile(sorted: &[u32], p: usize) -> u32 {
    let rank = (p * sorted.len()).div_ceil(100).max(1);
    sorted[rank - 1]
}

#[cfg(test)]
mod tests {
    use super::*;
    use unlink_proto::driver_link::FrameTiming;

    fn timing(received_at: Instant, age_us: u32, encode_us: u32) -> PictureTiming {
        PictureTiming {
            driver: Some(FrameTiming {
                copy_us: 100,
                wait_us: 200,
                encode_us,
                age_us,
            }),
            received_at,
            popped_at: Some(received_at + Duration::from_micros(300)),
        }
    }

    #[test]
    fn percentiles_use_the_nearest_rank() {
        let v: Vec<u32> = (1..=100).collect();
        assert_eq!(percentile(&v, 50), 50);
        assert_eq!(percentile(&v, 95), 95);
        assert_eq!(percentile(&[7], 95), 7);
        assert_eq!(percentile(&[1, 2], 50), 1);
    }

    #[test]
    fn a_picture_adds_the_driver_and_the_server_parts() {
        let t0 = Instant::now();
        let mut tracker = Tracker::default();
        assert!(tracker.summary().is_none());
        tracker.record(&timing(t0, 5_000, 3_000), t0 + Duration::from_micros(1_500));
        let s = tracker.summary().unwrap();
        assert_eq!(s.samples, 1);
        assert_eq!(s.total, (6_500, 6_500));
        assert_eq!(s.server, (1_500, 1_500));
        assert_eq!(s.queue, (300, 300));
        assert_eq!(s.encode, (3_000, 3_000));
        assert_eq!(s.to_wire().total_p95_us, 6_500);
    }

    #[test]
    fn slow_pictures_show_in_the_p95_not_the_median() {
        let t0 = Instant::now();
        let mut tracker = Tracker::default();
        for i in 0..100u32 {
            let age = if i >= 94 { 40_000 } else { 5_000 };
            tracker.record(&timing(t0, age, 3_000), t0);
        }
        let s = tracker.summary().unwrap();
        assert_eq!(s.total.0, 5_000);
        assert_eq!(s.total.1, 40_000);
    }

    #[test]
    fn unmeasured_pictures_are_skipped_and_the_window_is_bounded() {
        let t0 = Instant::now();
        let mut tracker = Tracker::default();
        tracker.record(
            &PictureTiming {
                driver: None,
                received_at: t0,
                popped_at: None,
            },
            t0,
        );
        assert!(tracker.summary().is_none());
        for _ in 0..(WINDOW + 50) {
            tracker.record(&timing(t0, 1, 1), t0);
        }
        assert_eq!(tracker.summary().unwrap().samples as usize, WINDOW);
        tracker.clear();
        assert!(tracker.summary().is_none());
    }

    #[test]
    fn the_console_line_is_in_milliseconds() {
        let t0 = Instant::now();
        let mut tracker = Tracker::default();
        tracker.record(&timing(t0, 12_000, 4_000), t0);
        let line = tracker.summary().unwrap().describe();
        assert!(line.contains("capture to wire 12.0/12.0"), "{line}");
        assert!(line.contains("encode 4.0/4.0"), "{line}");
    }
}
