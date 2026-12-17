//! PC audio for the headset: 48 kHz stereo samples cut into the 10 ms `f32` blocks the audio
//! topic carries.
//!
//! The block queue, silence filler and monitor are plain code with unit tests. On Linux the
//! samples come from a `parec` child process (never run). Windows has no sample source yet (the
//! USB audio device is being built), so there the headset gets silence and the test beep.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use unlink_proto::audio::{BLOCK_BYTES, BLOCK_FRAMES, SAMPLE_RATE};

/// Most audio kept waiting before the oldest is dropped (about 100 ms), so latency stays bounded.
const MAX_BLOCKS: usize = 10;
/// What is kept after dropping (about 30 ms).
const KEEP_BLOCKS: usize = 3;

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
        })
    }

    /// A capture with nothing feeding it: its source yields silence and the test beep.
    pub fn silent() -> Self {
        Self {
            queue: Arc::default(),
            description: "silence".into(),
            child: None,
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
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
