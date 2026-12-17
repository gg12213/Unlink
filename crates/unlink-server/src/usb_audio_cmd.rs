//! `unlink usb-audio`: plugs the virtual USB headset into Windows without a Quest, to test it.
//! Prints what Windows plays and, with `--tone`, feeds a 440 Hz tone to the microphone.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::usb_audio::{Attached, Audio, DEFAULT_PORT, Layout, Server};

/// Peak and RMS of 16-bit samples since the last reading.
#[derive(Debug, Default)]
pub struct Meter {
    peak: u16,
    squares: f64,
    samples: u64,
}

impl Meter {
    pub fn add(&mut self, pcm: &[u8]) {
        for b in pcm.chunks_exact(2) {
            let v = i16::from_le_bytes([b[0], b[1]]);
            self.peak = self.peak.max(v.unsigned_abs());
            self.squares += f64::from(v) * f64::from(v);
            self.samples += 1;
        }
    }

    /// "peak  12.3% rms   4.5% (48000 samples)", and resets.
    pub fn take(&mut self) -> String {
        let m = std::mem::take(self);
        if m.samples == 0 {
            return "idle".into();
        }
        format!(
            "peak {:5.1}% rms {:5.1}% ({} samples)",
            f64::from(m.peak) / 327.68,
            (m.squares / m.samples as f64).sqrt() / 327.68,
            m.samples
        )
    }
}

struct Probe {
    tone: bool,
    sample: u64,
    speaker: Arc<Mutex<Meter>>,
    microphone: Arc<Mutex<Meter>>,
}

impl Audio for Probe {
    fn speaker(&mut self, pcm: &[u8]) {
        if let Ok(mut m) = self.speaker.lock() {
            m.add(pcm);
        }
    }

    fn microphone(&mut self, pcm: &mut [u8]) {
        for out in pcm.chunks_exact_mut(2) {
            let t = self.sample as f64 * 440.0 * std::f64::consts::TAU / 48_000.0;
            let v = if self.tone {
                (t.sin() * 8_000.0) as i16
            } else {
                0
            };
            out.copy_from_slice(&v.to_le_bytes());
            self.sample += 1;
        }
        if let Ok(mut m) = self.microphone.lock() {
            m.add(pcm);
        }
    }
}

pub fn run(
    microphone: bool,
    tone: bool,
    seconds: Option<u64>,
    out: &mut impl Write,
    err: &mut impl Write,
) -> u8 {
    let speaker = Arc::new(Mutex::new(Meter::default()));
    let mic = Arc::new(Mutex::new(Meter::default()));
    let probe = Probe {
        tone,
        sample: 0,
        speaker: Arc::clone(&speaker),
        microphone: Arc::clone(&mic),
    };
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    if let Err(e) = ctrlc::set_handler(move || flag.store(true, Ordering::Relaxed)) {
        let _ = writeln!(err, "error: cannot handle Ctrl-C: {e}");
        return crate::commands::EXIT_RUNTIME;
    }
    let server = match Server::start(Layout { microphone }, DEFAULT_PORT, probe) {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(err, "error: cannot listen on 127.0.0.1: {e}");
            return crate::commands::EXIT_RUNTIME;
        }
    };
    let _ = writeln!(out, "USB audio: serving on 127.0.0.1:{}", server.port());
    let attached = match Attached::new(server.port()) {
        Ok(a) => a,
        Err(e) => {
            let _ = writeln!(err, "error: {e}");
            return crate::commands::EXIT_RUNTIME;
        }
    };
    let _ = writeln!(
        out,
        "USB audio: attached on hub port {}. Ctrl-C to detach.",
        attached.hub_port()
    );
    let start = Instant::now();
    let mut next = start;
    while !stop.load(Ordering::Relaxed)
        && seconds.is_none_or(|s| start.elapsed() < Duration::from_secs(s))
    {
        std::thread::sleep(Duration::from_millis(100));
        if Instant::now() >= next + Duration::from_secs(1) {
            next = Instant::now();
            let take = |m: &Mutex<Meter>| m.lock().map(|mut m| m.take()).unwrap_or_default();
            let _ = writeln!(
                out,
                "{:4}s  from Windows: {}   to Windows: {}",
                start.elapsed().as_secs(),
                take(&speaker),
                take(&mic)
            );
            let _ = out.flush();
        }
    }
    drop(attached);
    drop(server);
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_meter_reports_and_resets() {
        let mut m = Meter::default();
        m.add(&16_384i16.to_le_bytes().repeat(100));
        assert_eq!(m.take(), "peak  50.0% rms  50.0% (100 samples)");
        assert_eq!(m.take(), "idle");
    }
}
