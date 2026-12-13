//! A live HEVC source for the video topic: a generated test pattern encoded by an external
//! `ffmpeg` process.
//!
//! `unsafe` is forbidden in this workspace, so GPU encoders are used through `ffmpeg`
//! (`hevc_nvenc`, `hevc_amf`, `hevc_qsv`, `hevc_vaapi`, or software `libx265`) rather than in
//! process. The command mirrors the prototype's low-latency settings (intra-only, no
//! B-frames, constant bit rate); packet sizes come from `framecrc` on stderr, so a picture is
//! available the moment the encoder emits it.
//!
//! Status: the pure parts (pattern, size parsing, command line) are unit-tested. The encoder
//! itself is exercised by an ignored test that needs `ffmpeg`; whether the headset accepts live
//! frames from it is unverified. No frame rate, bit rate or latency has been measured.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::control_session::Picture;
use unlink_proto::media::{self, Image};

/// Frames are 1920x1088, the size the rectification mesh and metadata assume.
pub const WIDTH: usize = media::STILL_WIDTH as usize;
pub const HEIGHT: usize = media::STILL_HEIGHT as usize;
const MAX_PACKET: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct EncoderConfig {
    pub ffmpeg: PathBuf,
    /// An ffmpeg HEVC encoder name, for example `hevc_nvenc`.
    pub codec: String,
    pub bitrate_mbps: u32,
    pub fps: u32,
}

impl EncoderConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !(1..=200).contains(&self.bitrate_mbps) {
            return Err("the bit rate must be between 1 and 200 Mb/s".into());
        }
        if !(1..=120).contains(&self.fps) {
            return Err("the frame rate must be between 1 and 120".into());
        }
        if self.codec.is_empty()
            || !self
                .codec
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Err("the encoder name must be letters, digits and underscores".into());
        }
        Ok(())
    }

    /// Arguments for ffmpeg: raw RGB on stdin; Annex B HEVC on stdout; `framecrc` on stderr.
    pub fn args(&self) -> Vec<String> {
        let rate = format!("{}M", self.bitrate_mbps);
        let mut a: Vec<String> = [
            "-v",
            "quiet",
            "-f",
            "rawvideo",
            "-pixel_format",
            "rgb24",
            "-video_size",
        ]
        .map(String::from)
        .into();
        a.push(format!("{WIDTH}x{HEIGHT}"));
        a.extend(["-framerate".into(), self.fps.to_string()]);
        a.extend(
            [
                "-probesize",
                "32",
                "-analyzeduration",
                "0",
                "-i",
                "pipe:0",
                "-vf",
                "setsar=1",
                "-colorspace",
                "bt470bg",
                "-pix_fmt",
                "yuv420p",
                "-c:v",
            ]
            .map(String::from),
        );
        a.push(self.codec.clone());
        a.extend(
            ["-g", "1", "-bf", "0"].map(String::from), // every picture decodable on its own
        );
        if self.codec.ends_with("nvenc") {
            a.extend(
                [
                    "-preset",
                    "p1",
                    "-tune",
                    "ull",
                    "-delay",
                    "0",
                    "-zerolatency",
                    "1",
                ]
                .map(String::from),
            );
        }
        a.extend(
            [
                "-rc",
                "cbr",
                "-b:v",
                &rate,
                "-maxrate",
                &rate,
                "-bufsize",
                "2M",
                "-map",
                "0:v",
                "-flush_packets",
                "1",
                "-f",
                "tee",
                "[f=framecrc:flush_packets=1]pipe:2|[f=hevc:flush_packets=1]pipe:1",
            ]
            .map(String::from),
        );
        a
    }
}

/// The packet size from one `framecrc` line (`stream, dts, pts, duration, size, crc`).
pub fn framecrc_size(line: &str) -> Option<usize> {
    if line.starts_with('#') {
        return None;
    }
    let parts: Vec<&str> = line.split(',').map(str::trim).collect();
    if parts.len() < 6 || parts[0] != "0" {
        return None;
    }
    parts[4]
        .parse()
        .ok()
        .filter(|n| (1..=MAX_PACKET).contains(n))
}

/// A moving test pattern: a dark gradient with a bright vertical bar sweeping right and a
/// block counting frames in binary in the corner, as packed RGB24.
pub fn pattern_frame(index: u64) -> Vec<u8> {
    let mut f = vec![0u8; WIDTH * HEIGHT * 3];
    let bar = (index as usize * 24) % WIDTH;
    for y in 0..HEIGHT {
        let shade = (16 + y * 40 / HEIGHT) as u8;
        let row = &mut f[y * WIDTH * 3..(y + 1) * WIDTH * 3];
        for x in 0..WIDTH {
            let px = &mut row[x * 3..x * 3 + 3];
            let in_bar = x >= bar && x < bar + 48;
            px.copy_from_slice(&if in_bar {
                [240, 220, 60]
            } else {
                [shade, shade + 10, shade + 30]
            });
        }
    }
    for bit in 0..16 {
        let on = index >> bit & 1 == 1;
        for y in 8..40 {
            for x in 8 + bit * 40..8 + bit * 40 + 32 {
                let at = (y * WIDTH + x) * 3;
                f[at..at + 3].copy_from_slice(&if on { [255, 255, 255] } else { [0, 0, 0] });
            }
        }
    }
    f
}

/// Marks a helper thread as finished, whichever way it returns.
struct EndGuard(Arc<AtomicBool>);

impl Drop for EndGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// A running encoder. Dropping it stops ffmpeg and joins the helper threads.
#[derive(Debug)]
pub struct LiveVideo {
    child: Child,
    stop: Arc<AtomicBool>,
    latest: Arc<Mutex<Option<Image>>>,
    ended: Arc<AtomicBool>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl LiveVideo {
    pub fn start(config: &EncoderConfig) -> Result<Self, String> {
        config.validate()?;
        let mut child = Command::new(&config.ffmpeg)
            .args(config.args())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                format!(
                    "cannot start ffmpeg ({}): {e}. Install ffmpeg or pass --ffmpeg <path>.",
                    config.ffmpeg.display()
                )
            })?;
        let mut stdin = child.stdin.take().ok_or("ffmpeg has no stdin")?;
        let stdout = child.stdout.take().ok_or("ffmpeg has no stdout")?;
        let stderr = child.stderr.take().ok_or("ffmpeg has no stderr")?;
        let stop = Arc::new(AtomicBool::new(false));
        let latest = Arc::new(Mutex::new(None));
        let ended = Arc::new(AtomicBool::new(false));

        let feeder = {
            let stop = Arc::clone(&stop);
            let ended = EndGuard(Arc::clone(&ended));
            let period = Duration::from_secs(1) / config.fps;
            std::thread::spawn(move || {
                let _ended = ended;
                let start = Instant::now();
                let mut index = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    if stdin.write_all(&pattern_frame(index)).is_err() {
                        return;
                    }
                    index += 1;
                    let due = start + period * index as u32;
                    if let Some(wait) = due.checked_duration_since(Instant::now()) {
                        std::thread::sleep(wait);
                    }
                }
            })
        };
        let reader = {
            let stop = Arc::clone(&stop);
            let latest = Arc::clone(&latest);
            let ended = EndGuard(Arc::clone(&ended));
            std::thread::spawn(move || {
                let _ended = ended;
                let mut sizes = BufReader::new(stderr);
                let mut out = stdout;
                let mut line = String::new();
                while !stop.load(Ordering::Relaxed) {
                    line.clear();
                    if sizes.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let Some(size) = framecrc_size(&line) else {
                        continue;
                    };
                    let mut packet = vec![0u8; size];
                    if out.read_exact(&mut packet).is_err() {
                        return;
                    }
                    if let Ok(image) = media::split_annex_b(&packet) {
                        *latest.lock().unwrap_or_else(|p| p.into_inner()) = Some(image);
                    }
                }
            })
        };
        Ok(Self {
            child,
            stop,
            latest,
            ended,
            threads: vec![feeder, reader],
        })
    }

    /// A frame source for the session: a new picture when the encoder has produced one since the
    /// last call, otherwise `None` (the session repeats the previous picture).
    pub fn source(&self) -> Box<dyn FnMut() -> Option<Picture> + Send> {
        let latest = Arc::clone(&self.latest);
        Box::new(move || {
            latest
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take()
                .map(Picture::new)
        })
    }

    /// The encoder stopped on its own (ffmpeg exited or a pipe closed).
    pub fn has_failed(&self) -> bool {
        self.ended.load(Ordering::Relaxed) && !self.stop.load(Ordering::Relaxed)
    }
}

impl Drop for LiveVideo {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.child.kill();
        let _ = self.child.wait();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

/// Where to look for ffmpeg when `--ffmpeg` is not given.
pub fn default_ffmpeg() -> PathBuf {
    std::env::var_os("UNLINK_FFMPEG").map_or_else(|| Path::new("ffmpeg").into(), PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> EncoderConfig {
        EncoderConfig {
            ffmpeg: "ffmpeg".into(),
            codec: "hevc_nvenc".into(),
            bitrate_mbps: 20,
            fps: 30,
        }
    }

    #[test]
    fn framecrc_lines_give_packet_sizes_and_junk_gives_none() {
        assert_eq!(
            framecrc_size("0,          0,          0,        1,    12345, 0xdeadbeef"),
            Some(12345)
        );
        assert_eq!(framecrc_size("#tb 0: 1/30"), None);
        assert_eq!(framecrc_size("1, 0, 0, 1, 10, 0x0"), None, "other stream");
        assert_eq!(framecrc_size("0, 0, 0, 1, 0, 0x0"), None, "empty packet");
        assert_eq!(framecrc_size("0, 0, 0, 1, 99999999999, 0x0"), None);
        assert_eq!(framecrc_size(""), None);
    }

    #[test]
    fn settings_are_validated_before_anything_is_spawned() {
        assert!(cfg().validate().is_ok());
        assert!(
            EncoderConfig {
                bitrate_mbps: 0,
                ..cfg()
            }
            .validate()
            .is_err()
        );
        assert!(EncoderConfig { fps: 500, ..cfg() }.validate().is_err());
        assert!(
            EncoderConfig {
                codec: "x; rm".into(),
                ..cfg()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn the_command_is_intra_only_and_low_latency_with_the_chosen_codec() {
        let a = cfg().args();
        let at = |flag: &str| a.iter().position(|x| x == flag).map(|i| a[i + 1].as_str());
        assert_eq!(at("-c:v"), Some("hevc_nvenc"));
        assert_eq!(at("-g"), Some("1"));
        assert_eq!(at("-bf"), Some("0"));
        assert_eq!(at("-b:v"), Some("20M"));
        assert_eq!(at("-framerate"), Some("30"));
        assert_eq!(at("-video_size"), Some("1920x1088"));
        assert!(a.contains(&"-zerolatency".to_string()));
        let sw = EncoderConfig {
            codec: "libx265".into(),
            ..cfg()
        }
        .args();
        assert!(
            !sw.contains(&"-zerolatency".to_string()),
            "nvenc-only options"
        );
    }

    #[test]
    fn the_pattern_moves_and_counts_frames() {
        let (a, b) = (pattern_frame(0), pattern_frame(1));
        assert_eq!(a.len(), WIDTH * HEIGHT * 3);
        assert_ne!(a, b);
        let px = |f: &[u8], x: usize, y: usize| f[(y * WIDTH + x) * 3];
        assert_eq!(
            (px(&a, 8, 8), px(&b, 8, 8)),
            (0, 255),
            "bit 0 of the counter"
        );
        assert_eq!(pattern_frame(0), a, "deterministic");
    }

    /// Needs ffmpeg with an HEVC encoder: `UNLINK_FFMPEG=<path> UNLINK_CODEC=<name> cargo test
    /// -- --ignored live_encoder`.
    #[test]
    #[ignore = "needs ffmpeg"]
    fn live_encoder_produces_pictures_with_parameter_sets() {
        let config = EncoderConfig {
            ffmpeg: default_ffmpeg(),
            codec: std::env::var("UNLINK_CODEC").unwrap_or_else(|_| "libx265".into()),
            bitrate_mbps: 20,
            fps: 15,
        };
        let live = LiveVideo::start(&config).unwrap();
        let mut source = live.source();
        let end = Instant::now() + Duration::from_secs(20);
        let mut got = 0;
        while got < 3 && Instant::now() < end {
            if let Some(p) = source() {
                assert!(!p.image.config.is_empty() && !p.image.video.is_empty());
                got += 1;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(got, 3);
    }
}
