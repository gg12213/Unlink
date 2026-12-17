//! The headset microphone, played into a PC audio device that applications can record from.
//!
//! The headset sends 48 kHz mono signed 16-bit buffers on the audio topic. On Windows they go
//! through the jitter buffer (with gain) into the virtual USB headset's microphone endpoint; on
//! Linux they are piped to `pacat` (see `audio_system`; never run). The jitter buffer is plain
//! code with unit tests.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const RATE: u32 = 48_000;
/// Samples gathered before playback starts, and again after it ran dry (40 ms).
const PREBUFFER: usize = 1_920;
/// Most audio kept waiting (200 ms); past this the oldest is dropped down to `KEEP`.
const MAX: usize = 9_600;
const KEEP: usize = 2_880;
/// The fill level playback steers towards (60 ms), and the most it speeds up or slows down to
/// get there. The headset's clock and the sound card's never agree exactly.
const TARGET: usize = 2_880;
const MAX_DRIFT: f64 = 0.005;
/// Length of the fade in after silence and the fade out into it (2 ms): no clicks.
const FADE: f32 = 1.0 / 96.0;
/// The headset sends its microphone very quietly (speech often peaks below 5% of full scale), so
/// it is amplified on the way into a PC device (+18 dB).
pub const DEVICE_GAIN: f32 = 8.0;

/// Amplifies one sample, bending smoothly towards full scale instead of clipping.
fn amplify(sample: f32, gain: f32) -> f32 {
    const KNEE: f32 = 0.8;
    let v = sample * gain;
    if v.abs() <= KNEE {
        v
    } else {
        v.signum() * (KNEE + (1.0 - KNEE) * ((v.abs() - KNEE) / (1.0 - KNEE)).tanh())
    }
}

/// Mono samples between the network and the audio device, resampled on the way out.
#[derive(Debug)]
pub struct JitterBuffer {
    samples: VecDeque<f32>,
    playing: bool,
    step: f64,
    pos: f64,
    gain: f32,
    last: f32,
    boost: f32,
}

impl JitterBuffer {
    pub fn new(device_rate: u32) -> Self {
        Self {
            samples: VecDeque::new(),
            playing: false,
            step: f64::from(RATE) / f64::from(device_rate.max(1)),
            pos: 0.0,
            gain: 0.0,
            last: 0.0,
            boost: 1.0,
        }
    }

    /// A buffer that applies [`DEVICE_GAIN`], for samples going to a PC recording device.
    pub fn boosted(device_rate: u32) -> Self {
        Self {
            boost: DEVICE_GAIN,
            ..Self::new(device_rate)
        }
    }

    /// Adds little-endian signed 16-bit samples from the headset. A trailing odd byte is ignored.
    pub fn push_i16(&mut self, bytes: &[u8]) {
        let boost = self.boost;
        self.samples.extend(
            bytes
                .chunks_exact(2)
                .map(|b| amplify(f32::from(i16::from_le_bytes([b[0], b[1]])) / 32768.0, boost)),
        );
        if self.samples.len() > MAX {
            self.samples.drain(..self.samples.len() - KEEP);
            self.gain = 0.0; // fade in over the cut
        }
    }

    /// Fills an interleaved device buffer, the same sample on every channel; silence while
    /// waiting for enough audio.
    pub fn fill(&mut self, out: &mut [f32], channels: usize) {
        if !self.playing && self.samples.len() >= PREBUFFER {
            self.playing = true;
        }
        let error = (self.samples.len() as f64 - TARGET as f64) / TARGET as f64;
        let step = self.step * (1.0 + (error * MAX_DRIFT).clamp(-MAX_DRIFT, MAX_DRIFT));
        for frame in out.chunks_mut(channels.max(1)) {
            let value = if self.playing && self.samples.len() >= 2 {
                let (a, b) = (self.samples[0], self.samples[1]);
                let v = a + (b - a) * self.pos as f32;
                self.pos += step;
                let used = (self.pos.floor() as usize).min(self.samples.len());
                self.samples.drain(..used);
                self.pos -= used as f64;
                self.gain = (self.gain + FADE).min(1.0);
                self.last = v * self.gain;
                self.last
            } else {
                self.playing = false;
                self.gain = 0.0;
                self.last -= self.last.signum() * self.last.abs().min(FADE);
                self.last
            };
            frame.fill(value);
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Takes one buffer of microphone samples.
pub type BufferSink = Box<dyn FnMut(&[u8]) + Send>;

/// Where the session puts microphone buffers.
pub struct MicSink(pub BufferSink);

impl std::fmt::Debug for MicSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MicSink")
    }
}

/// A running route from the headset microphone to a PC device. Dropping it stops playback.
pub struct MicOutput {
    buffer: Arc<Mutex<JitterBuffer>>,
    pipe: Option<PipeChild>,
}

type PipeChild = (
    std::sync::mpsc::SyncSender<Vec<u8>>,
    Arc<Mutex<std::process::Child>>,
);

impl std::fmt::Debug for MicOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MicOutput")
    }
}

impl MicOutput {
    pub fn sink(&self) -> MicSink {
        if let Some((tx, _)) = &self.pipe {
            let tx = tx.clone();
            // Never blocks the session: a full pipe loses a buffer instead.
            return MicSink(Box::new(move |bytes| {
                let _ = tx.try_send(bytes.to_vec());
            }));
        }
        let buffer = Arc::clone(&self.buffer);
        MicSink(Box::new(move |bytes| lock(&buffer).push_i16(bytes)))
    }

    /// Puts the samples into a buffer that somebody else plays from.
    pub fn to_buffer(buffer: Arc<Mutex<JitterBuffer>>) -> Self {
        Self { buffer, pipe: None }
    }

    /// Pipes the raw samples into a command's standard input (`pacat` on Linux).
    pub fn to_command(mut command: std::process::Command) -> Result<Self, String> {
        use std::io::Write as _;
        let mut child = command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot start the microphone player: {e}"))?;
        let mut stdin = child.stdin.take().ok_or("microphone player has no input")?;
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(32);
        std::thread::spawn(move || {
            for bytes in rx {
                if stdin.write_all(&bytes).is_err() {
                    return;
                }
            }
        });
        Ok(Self {
            buffer: Arc::new(Mutex::new(JitterBuffer::new(RATE))),
            pipe: Some((tx, Arc::new(Mutex::new(child)))),
        })
    }
}

impl Drop for MicOutput {
    fn drop(&mut self) {
        if let Some((_, child)) = self.pipe.take() {
            let mut child = lock(&child);
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(n: usize, value: i16) -> Vec<u8> {
        std::iter::repeat_n(value.to_le_bytes(), n)
            .flatten()
            .collect()
    }

    #[test]
    fn silence_until_the_prebuffer_is_full_then_the_samples() {
        let mut j = JitterBuffer::new(48_000);
        j.push_i16(&pcm(PREBUFFER - 1, 16_384));
        let mut out = [1.0f32; 8];
        j.fill(&mut out, 2);
        assert_eq!(out, [0.0; 8]);
        j.push_i16(&pcm(1, 16_384));
        let mut out = [1.0f32; 400];
        j.fill(&mut out, 2);
        assert!(out[0] > 0.0 && out[0] < 0.02, "starts with a fade in");
        assert!((out[399] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn a_boosted_buffer_applies_the_device_gain() {
        let mut j = JitterBuffer::boosted(48_000);
        j.push_i16(&pcm(1, 655));
        assert!((j.samples[0] - 0.16).abs() < 0.001);
    }

    #[test]
    fn quiet_speech_is_amplified_and_loud_speech_never_clips() {
        assert!((amplify(0.02, 8.0) - 0.16).abs() < 1e-6);
        for v in [0.11f32, 0.5, 1.0, -1.0] {
            assert!(amplify(v, 8.0).abs() <= 1.0);
        }
        assert!(amplify(0.12, 8.0) > amplify(0.11, 8.0));
    }

    #[test]
    fn running_dry_fades_out_instead_of_clicking() {
        let mut j = JitterBuffer::new(48_000);
        j.push_i16(&pcm(PREBUFFER, 16_384));
        let mut out = vec![0.0f32; PREBUFFER + 200];
        j.fill(&mut out, 1);
        assert!(out.windows(2).all(|w| (w[1] - w[0]).abs() <= FADE + 1e-6));
        assert_eq!(out.last(), Some(&0.0));
    }

    #[test]
    fn playback_speeds_up_when_full_and_slows_down_when_low() {
        let used = |start: usize| {
            let mut j = JitterBuffer::new(48_000);
            j.playing = true;
            j.push_i16(&pcm(start, 100));
            j.fill(&mut vec![0.0f32; 1_000], 1);
            start - j.samples.len()
        };
        assert!(used(TARGET * 2) > 1_000);
        assert!(used(TARGET / 2) < 1_000);
    }

    #[test]
    fn running_dry_waits_for_the_prebuffer_again() {
        let mut j = JitterBuffer::new(48_000);
        j.push_i16(&pcm(PREBUFFER, 16_384));
        let mut out = vec![0.0f32; PREBUFFER + 200];
        j.fill(&mut out, 1);
        assert_eq!(out.last(), Some(&0.0));
        j.push_i16(&pcm(100, 16_384));
        let mut short = [1.0f32; 4];
        j.fill(&mut short, 1);
        assert_eq!(short, [0.0; 4]);
    }

    #[test]
    fn a_backlog_is_cut_so_the_delay_stays_bounded() {
        let mut j = JitterBuffer::new(48_000);
        j.push_i16(&pcm(MAX + 1, 1));
        assert_eq!(j.samples.len(), KEEP);
    }

    #[test]
    fn the_device_rate_sets_how_fast_samples_are_used() {
        let mut j = JitterBuffer::new(24_000);
        j.push_i16(&pcm(4_000, 8_192));
        let mut out = vec![0.0f32; 1_000];
        j.fill(&mut out, 1);
        assert!(j.samples.len().abs_diff(2_000) <= 15);
        assert!(out[200..].iter().all(|v| (*v - 0.25).abs() < 1e-6));
    }
}
