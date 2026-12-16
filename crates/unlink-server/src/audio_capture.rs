//! PC audio for the headset: capture what the default output device is playing and cut it into
//! the 10 ms stereo `f32` blocks the audio topic carries.
//!
//! The conversion (channel mix, resampling to 48 kHz, block queue) is plain code with unit
//! tests. Capturing is WASAPI loopback through `cpal` on Windows and a `parec` child process on
//! Linux (never run). Status: an ignored test captured a tone from the default output on one
//! Windows PC (see `audio_system`); whether captured audio sounds right on a headset is unverified.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use unlink_proto::audio::{BLOCK_BYTES, BLOCK_FRAMES, SAMPLE_RATE};

/// Most audio kept waiting before the oldest is dropped (about 100 ms), so latency stays bounded.
const MAX_BLOCKS: usize = 10;
/// What is kept after dropping (about 30 ms).
const KEEP_BLOCKS: usize = 3;

/// Turns interleaved device samples into 48 kHz stereo, with linear interpolation between samples.
#[derive(Debug)]
pub struct StereoConverter {
    channels: usize,
    step: f64, // input frames consumed per output frame
    pos: f64,  // position of the next output frame, in input frames after `prev`
    prev: [f32; 2],
}

impl StereoConverter {
    pub fn new(channels: usize, rate: u32) -> Option<Self> {
        if channels == 0 || channels > 16 || !(8_000..=384_000).contains(&rate) {
            return None;
        }
        Some(Self {
            channels,
            step: f64::from(rate) / f64::from(SAMPLE_RATE),
            pos: 0.0,
            prev: [0.0; 2],
        })
    }

    /// Mixes one frame down to left and right. Channel order is the WASAPI one:
    /// front left, front right, centre, low frequency, back left, back right, side left, side right.
    fn mix(&self, frame: &[f32]) -> [f32; 2] {
        match frame.len() {
            1 => [frame[0], frame[0]],
            2 => [frame[0], frame[1]],
            _ => {
                let at = |i: usize| frame.get(i).copied().unwrap_or(0.0);
                let c = 0.707 * at(2);
                let l = at(0) + c + 0.707 * at(4) + 0.707 * at(6);
                let r = at(1) + c + 0.707 * at(5) + 0.707 * at(7);
                [l.clamp(-1.0, 1.0), r.clamp(-1.0, 1.0)]
            }
        }
    }

    /// Appends the converted frames for `input` (interleaved, `channels` per frame) to `out`.
    pub fn push(&mut self, input: &[f32], out: &mut Vec<f32>) {
        let frames: Vec<[f32; 2]> = input
            .chunks_exact(self.channels)
            .map(|f| self.mix(f))
            .collect();
        // Input frame k (0-based) sits at position k + 1 after `prev`.
        let mut last = self.prev;
        let at = |i: i64, prev: [f32; 2]| {
            if i <= 0 {
                prev
            } else {
                frames[(i - 1) as usize]
            }
        };
        while self.pos < frames.len() as f64 {
            let base = self.pos.floor() as i64;
            let t = (self.pos - base as f64) as f32;
            let a = at(base, last);
            let b = at(base + 1, last);
            out.push(a[0] + (b[0] - a[0]) * t);
            out.push(a[1] + (b[1] - a[1]) * t);
            self.pos += self.step;
        }
        if let Some(f) = frames.last() {
            last = *f;
        }
        self.prev = last;
        self.pos -= frames.len() as f64;
    }
}

/// Stereo samples waiting to be sent as 10 ms blocks.
#[derive(Debug, Default)]
pub struct BlockQueue {
    samples: VecDeque<f32>,
    dropped_blocks: u64,
}

impl BlockQueue {
    pub fn push(&mut self, stereo: &[f32]) {
        self.samples.extend(stereo.iter().copied());
        let block = BLOCK_FRAMES * 2;
        if self.samples.len() > MAX_BLOCKS * block {
            let keep = KEEP_BLOCKS * block;
            let drop = self.samples.len() - keep;
            self.samples.drain(..drop);
            self.dropped_blocks += (drop / block) as u64;
        }
    }

    /// One block as little-endian `f32` bytes, if a whole one is waiting.
    pub fn pop_block(&mut self) -> Option<Vec<u8>> {
        let n = BLOCK_FRAMES * 2;
        if self.samples.len() < n {
            return None;
        }
        let mut out = Vec::with_capacity(BLOCK_BYTES);
        for s in self.samples.drain(..n) {
            out.extend(s.clamp(-1.0, 1.0).to_le_bytes());
        }
        Some(out)
    }

    pub fn dropped_blocks(&self) -> u64 {
        self.dropped_blocks
    }
}

/// Keeps the stream to the headset continuous: the official client sends silent blocks while
/// nothing plays, and Windows delivers no samples at all then.
#[derive(Default)]
struct Silence {
    due: Option<std::time::Instant>,
}

impl Silence {
    fn fill(&mut self, block: Option<Vec<u8>>, now: std::time::Instant) -> Option<Vec<u8>> {
        const BLOCK: std::time::Duration = std::time::Duration::from_millis(10);
        if block.is_some() {
            // Real audio arrives in bursts; only a longer gap is silence.
            self.due = Some(now + 3 * BLOCK);
            return block;
        }
        let due = *self.due.get_or_insert(now);
        if now < due {
            return None;
        }
        self.due = Some(if now - due > 5 * BLOCK {
            now + BLOCK
        } else {
            due + BLOCK
        });
        Some(vec![0; BLOCK_BYTES])
    }
}

/// Watches the blocks on their way to the headset: reports how loud the captured PC sound is,
/// and mixes one short beep in after the headset's player has unmuted itself (it stays muted
/// for its first 5 s), so "no sound" can be told apart from "nothing was playing".
#[derive(Default)]
struct Monitor {
    blocks: u64,
    peak: f32,
}

impl Monitor {
    const BEEP: std::ops::Range<u64> = 800..900;
    const REPORT_EVERY: u64 = 1_000;

    fn process(&mut self, block: &mut [u8]) -> Option<String> {
        for s in block.chunks_exact(4) {
            self.peak = self
                .peak
                .max(f32::from_le_bytes([s[0], s[1], s[2], s[3]]).abs());
        }
        let n = self.blocks;
        self.blocks += 1;
        if Self::BEEP.contains(&n) {
            let first = (n - Self::BEEP.start) * BLOCK_FRAMES as u64;
            for (i, frame) in block.chunks_exact_mut(8).enumerate() {
                let t = (first + i as u64) as f32 / SAMPLE_RATE as f32;
                let tone = 0.2 * (std::f32::consts::TAU * 660.0 * t).sin();
                for s in frame.chunks_exact_mut(4) {
                    let v = f32::from_le_bytes([s[0], s[1], s[2], s[3]]) + tone;
                    s.copy_from_slice(&v.clamp(-1.0, 1.0).to_le_bytes());
                }
            }
        }
        if n == Self::BEEP.start {
            return Some("Audio: playing a 1 second test beep in the headset now.".to_owned());
        }
        if self.blocks % Self::REPORT_EVERY == 0 {
            let peak = std::mem::take(&mut self.peak);
            return Some(if peak > 0.001 {
                format!(
                    "Audio: sending PC sound (loudest {:.0}% in the last 10 s).",
                    peak * 100.0
                )
            } else {
                "Audio: nothing has played on the PC's output device in the last 10 s.".to_owned()
            });
        }
        None
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// The running capture. Dropping it stops the stream.
pub struct Capture {
    queue: Arc<Mutex<BlockQueue>>,
    description: String,
    child: Option<std::process::Child>,
    #[cfg(windows)]
    stop: Option<std::sync::mpsc::Sender<()>>,
    #[cfg(windows)]
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Capture {
    /// What is being captured, for the start-up message (no private names beyond the device's).
    pub fn description(&self) -> &str {
        &self.description
    }

    /// A source of 10 ms blocks for the session.
    pub fn source(&self) -> Box<dyn FnMut() -> Option<Vec<u8>> + Send> {
        let queue = Arc::clone(&self.queue);
        let mut silence = Silence::default();
        let mut monitor = Monitor::default();
        Box::new(move || {
            let block = lock(&queue).pop_block();
            let mut out = silence.fill(block, std::time::Instant::now())?;
            if let Some(line) = monitor.process(&mut out) {
                eprintln!("{line}");
            }
            Some(out)
        })
    }

    pub fn dropped_blocks(&self) -> u64 {
        lock(&self.queue).dropped_blocks()
    }

    /// Captures from a command that writes 48 kHz stereo little-endian `f32` to its standard
    /// output (`parec` on Linux).
    pub fn from_command(mut command: std::process::Command) -> Result<Self, String> {
        use std::io::Read as _;
        let mut child = command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot start the audio recorder: {e}"))?;
        let mut stdout = child.stdout.take().ok_or("audio recorder has no output")?;
        let queue = Arc::new(Mutex::new(BlockQueue::default()));
        let shared = Arc::clone(&queue);
        std::thread::spawn(move || {
            let mut bytes = [0u8; BLOCK_BYTES];
            let mut samples = Vec::with_capacity(BLOCK_FRAMES * 2);
            while stdout.read_exact(&mut bytes).is_ok() {
                samples.clear();
                samples.extend(
                    bytes
                        .chunks_exact(4)
                        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])),
                );
                lock(&shared).push(&samples);
            }
        });
        Ok(Self {
            queue,
            description: "48000 Hz stereo".into(),
            child: Some(child),
            #[cfg(windows)]
            stop: None,
            #[cfg(windows)]
            thread: None,
        })
    }

    pub fn start() -> Result<Self, String> {
        Self::start_on(None)
    }

    #[cfg(not(windows))]
    pub fn start_on(_device: Option<&str>) -> Result<Self, String> {
        Err("capturing an audio device directly is only available on Windows".into())
    }

    /// Records what the named output device plays, or the default output device.
    #[cfg(windows)]
    pub fn start_on(device: Option<&str>) -> Result<Self, String> {
        let wanted = device.map(str::to_owned);
        use cpal::SampleFormat;
        use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

        let queue = Arc::new(Mutex::new(BlockQueue::default()));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<String, String>>();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let thread_queue = Arc::clone(&queue);
        // The stream is created, kept and dropped on this one thread.
        let thread = std::thread::spawn(move || {
            let built = (|| -> Result<(cpal::Stream, String), String> {
                let host = cpal::default_host();
                let device = match &wanted {
                    Some(name) => host
                        .output_devices()
                        .map_err(|e| format!("cannot list audio devices: {e}"))?
                        .find(|d| d.description().is_ok_and(|i| i.name() == name))
                        .ok_or_else(|| format!("audio device \"{name}\" was not found"))?,
                    None => host
                        .default_output_device()
                        .ok_or("no default audio output device to capture")?,
                };
                let supported = device
                    .default_output_config()
                    .map_err(|e| format!("cannot read the output device format: {e}"))?;
                let format = supported.sample_format();
                let config: cpal::StreamConfig = supported.into();
                let channels = usize::from(config.channels);
                let rate = config.sample_rate;
                let mut converter = StereoConverter::new(channels, rate).ok_or_else(|| {
                    format!("unsupported audio format: {channels} channels at {rate} Hz")
                })?;
                let q = thread_queue;
                let mut scratch: Vec<f32> = Vec::new();
                let mut stereo: Vec<f32> = Vec::new();
                let mut handle = move |samples: &mut dyn Iterator<Item = f32>| {
                    scratch.clear();
                    scratch.extend(samples);
                    stereo.clear();
                    converter.push(&scratch, &mut stereo);
                    lock(&q).push(&stereo);
                };
                let on_error = |e: cpal::Error| {
                    static WARNED: std::sync::Once = std::sync::Once::new();
                    WARNED
                        .call_once(|| eprintln!("warning: audio capture error: {e} (shown once)"));
                };
                // Building an input stream on an output device records what it plays (loopback).
                let stream = match format {
                    SampleFormat::F32 => device.build_input_stream(
                        config,
                        move |data: &[f32], _: &_| handle(&mut data.iter().copied()),
                        on_error,
                        None,
                    ),
                    SampleFormat::I16 => device.build_input_stream(
                        config,
                        move |data: &[i16], _: &_| {
                            handle(&mut data.iter().map(|s| f32::from(*s) / 32768.0))
                        },
                        on_error,
                        None,
                    ),
                    SampleFormat::I32 => device.build_input_stream(
                        config,
                        move |data: &[i32], _: &_| {
                            handle(&mut data.iter().map(|s| *s as f32 / 2_147_483_648.0))
                        },
                        on_error,
                        None,
                    ),
                    other => return Err(format!("unsupported audio sample format: {other}")),
                }
                .map_err(|e| format!("cannot capture the output device: {e}"))?;
                stream
                    .play()
                    .map_err(|e| format!("cannot start audio capture: {e}"))?;
                Ok((stream, format!("{channels} channels, {rate} Hz, {format}")))
            })();
            match built {
                Ok((stream, description)) => {
                    let _ = ready_tx.send(Ok(description));
                    let _ = stop_rx.recv(); // until stopped or dropped
                    drop(stream);
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                }
            }
        });
        match ready_rx.recv() {
            Ok(Ok(description)) => Ok(Self {
                queue,
                description,
                child: None,
                stop: Some(stop_tx),
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => Err("audio capture thread ended unexpectedly".into()),
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        #[cfg(windows)]
        {
            if let Some(s) = self.stop.take() {
                let _ = s.send(());
            }
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }
}

impl std::fmt::Debug for Capture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Capture")
            .field("description", &self.description)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn convert(channels: usize, rate: u32, input: &[f32]) -> Vec<f32> {
        let mut c = StereoConverter::new(channels, rate).unwrap();
        let mut out = Vec::new();
        c.push(input, &mut out);
        out
    }

    #[test]
    fn stereo_at_48k_passes_through() {
        let input: Vec<f32> = (0..20).map(|i| i as f32 / 20.0).collect();
        // The first frame interpolates from silence at position 0, so it is the previous (zero) one.
        let out = convert(2, 48_000, &input);
        assert_eq!(out.len(), input.len());
        assert_eq!(&out[2..], &input[..input.len() - 2], "delayed by one frame");
    }

    #[test]
    fn mono_is_duplicated_and_surround_is_mixed_down() {
        let out = convert(1, 48_000, &[0.5, 0.25]);
        assert_eq!(out, [0.0, 0.0, 0.5, 0.5]);
        // 5.1: front left only, then centre only.
        let mut f = [0.0f32; 12];
        f[0] = 1.0;
        f[8] = 1.0; // second frame, channel 2 (centre)
        let out = convert(6, 48_000, &f);
        assert_eq!(out.len(), 4);
        assert!(
            (out[2] - 1.0).abs() < 1e-6 && out[3].abs() < 1e-6,
            "front left stays left"
        );
        // Second output frame is not emitted until the next push: check mix directly.
        let c = StereoConverter::new(6, 48_000).unwrap();
        let m = c.mix(&[0.0, 0.0, 1.0, 0.0, 0.0, 0.0]);
        assert!(
            (m[0] - 0.707).abs() < 1e-3 && (m[1] - 0.707).abs() < 1e-3,
            "centre in both"
        );
    }

    #[test]
    fn resampling_keeps_the_rate_ratio_across_pushes() {
        let mut c = StereoConverter::new(2, 44_100).unwrap();
        let mut out = Vec::new();
        for _ in 0..100 {
            c.push(&[0.1; 441 * 2], &mut out); // 10 ms of input per push
        }
        let frames = out.len() / 2;
        assert!(
            (frames as i64 - 48_000).abs() <= 2,
            "one second in, one second out: {frames}"
        );
        let mut up = StereoConverter::new(2, 24_000).unwrap();
        let mut out = Vec::new();
        for _ in 0..50 {
            up.push(&[0.1; 480 * 2], &mut out);
        }
        assert!((out.len() as i64 / 2 - 48_000).abs() <= 2);
    }

    #[test]
    fn a_ramp_stays_a_ramp_when_resampled() {
        let input: Vec<f32> = (0..441).flat_map(|i| [i as f32 / 441.0; 2]).collect();
        let mut c = StereoConverter::new(2, 44_100).unwrap();
        let mut out = Vec::new();
        c.push(&input, &mut out);
        let left: Vec<f32> = out.iter().step_by(2).copied().collect();
        assert!(
            left.windows(2).all(|w| w[1] >= w[0] - 1e-6),
            "monotonic, no jumps"
        );
        assert!(left.windows(2).all(|w| w[1] - w[0] < 0.01));
    }

    /// Needs an audio output device (run with `--ignored` on a Windows PC).
    #[cfg(windows)]
    #[test]
    #[ignore = "needs an audio output device"]
    fn capture_starts_and_stops_on_this_machine() {
        let c = Capture::start().expect("loopback capture starts");
        assert!(!c.description().is_empty());
        std::thread::sleep(std::time::Duration::from_millis(300));
        drop(c);
    }

    #[test]
    fn silence_fills_gaps_at_one_block_per_10_ms_and_not_between_bursts() {
        use std::time::{Duration, Instant};
        let t = Instant::now();
        let at = |ms: u64| t + Duration::from_millis(ms);
        let mut s = Silence::default();
        assert_eq!(s.fill(Some(vec![1]), at(0)), Some(vec![1]));
        assert!(s.fill(None, at(20)).is_none(), "a short gap is left alone");
        assert_eq!(s.fill(None, at(30)), Some(vec![0; BLOCK_BYTES]));
        assert!(s.fill(None, at(35)).is_none());
        assert!(s.fill(None, at(40)).is_some());
        // After a long stall it does not owe a pile of silence.
        assert!(s.fill(None, at(5_000)).is_some());
        assert!(s.fill(None, at(5_001)).is_none());
    }

    #[test]
    fn the_monitor_beeps_once_and_reports_what_was_captured() {
        let mut m = Monitor::default();
        let mut lines = Vec::new();
        let mut beeped = 0;
        for _ in 0..2_000 {
            let mut block = vec![0u8; BLOCK_BYTES];
            lines.extend(m.process(&mut block));
            beeped += u32::from(block.iter().any(|b| *b != 0));
        }
        assert_eq!(beeped, 100);
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("beep") && lines[1].contains("nothing has played"));
        let mut lines = Vec::new();
        for _ in 0..1_000 {
            let mut block = 0.5f32.to_le_bytes().repeat(BLOCK_FRAMES * 2);
            lines.extend(m.process(&mut block));
        }
        assert_eq!(
            lines,
            ["Audio: sending PC sound (loudest 50% in the last 10 s)."]
        );
    }

    #[test]
    fn bad_formats_are_refused() {
        assert!(StereoConverter::new(0, 48_000).is_none());
        assert!(StereoConverter::new(2, 100).is_none());
        assert!(StereoConverter::new(64, 48_000).is_none());
    }

    #[test]
    fn blocks_are_whole_and_latency_is_bounded() {
        let mut q = BlockQueue::default();
        q.push(&vec![0.5; BLOCK_FRAMES * 2 - 2]);
        assert!(q.pop_block().is_none(), "not yet a whole block");
        q.push(&[0.5, 0.5]);
        let b = q.pop_block().unwrap();
        assert_eq!(b.len(), BLOCK_BYTES);
        assert_eq!(&b[..4], &0.5f32.to_le_bytes());
        assert!(q.pop_block().is_none());
        // A long stall is cut down to a few blocks, oldest first.
        q.push(&vec![0.1; BLOCK_FRAMES * 2 * 25]);
        let mut n = 0;
        while q.pop_block().is_some() {
            n += 1;
        }
        assert_eq!(n, KEEP_BLOCKS);
        assert_eq!(q.dropped_blocks(), 22);
        // Out-of-range samples are clamped, never sent as is.
        q.push(&vec![3.0; BLOCK_FRAMES * 2]);
        assert_eq!(&q.pop_block().unwrap()[..4], &1.0f32.to_le_bytes());
    }
}
