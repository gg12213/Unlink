//! The virtual USB headset as the session uses it: the server with its audio buffers, and a
//! worker that plugs the device in while a headset is connected and unplugs it afterwards.
//!
//! Default playback and recording devices are handled by a helper process (PowerShell and the
//! `IPolicyConfig` interface) that notes the defaults before the device appears. Windows makes a
//! newly attached headset the default by itself, so both choices need it: holding the device as
//! the default, and putting the previous default back.

use std::io::{BufRead as _, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use super::{Attached, Audio, DEFAULT_PORT, Layout, Meter, Server, lock};
use crate::audio_capture::BlockQueue;
use crate::audio_mic::JitterBuffer;

#[derive(Default)]
struct Meters {
    speaker: Meter,
    microphone: Meter,
}

struct Bridge {
    speaker: Arc<Mutex<BlockQueue>>,
    microphone: Arc<Mutex<JitterBuffer>>,
    meters: Arc<Mutex<Meters>>,
    samples: Vec<f32>,
}

impl Audio for Bridge {
    fn speaker(&mut self, pcm: &[u8]) {
        lock(&self.meters).speaker.add(pcm);
        self.samples.clear();
        self.samples.extend(
            pcm.chunks_exact(2)
                .map(|b| f32::from(i16::from_le_bytes([b[0], b[1]])) / 32768.0),
        );
        lock(&self.speaker).push(&self.samples);
    }

    fn microphone(&mut self, pcm: &mut [u8]) {
        self.samples.resize(pcm.len() / 2, 0.0);
        lock(&self.microphone).fill(&mut self.samples, 1);
        for (out, v) in pcm.chunks_exact_mut(2).zip(&self.samples) {
            let sample = (v.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            out.copy_from_slice(&sample.to_le_bytes());
        }
        lock(&self.meters).microphone.add(pcm);
    }
}

/// Which of the default devices the headset takes over while it is plugged in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Defaults {
    pub playback: bool,
    pub recording: bool,
}

struct Plugged {
    stop: mpsc::Sender<()>,
    thread: std::thread::JoinHandle<()>,
}

/// The device's server, kept for the whole run; [`Self::attach`] and [`Self::detach`] plug it in
/// and out.
impl std::fmt::Debug for Headset {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Headset")
    }
}

pub struct Headset {
    server: Server,
    defaults: Defaults,
    meters: Arc<Mutex<Meters>>,
    plugged: Option<Plugged>,
}

impl Headset {
    pub fn start(
        speaker: Arc<Mutex<BlockQueue>>,
        microphone: Arc<Mutex<JitterBuffer>>,
        defaults: Defaults,
    ) -> Result<Self, String> {
        if super::usbip_exe().is_none() {
            return Err("usbip-win2 is not installed; run `unlink setup`".into());
        }
        let meters = Arc::default();
        let bridge = Bridge {
            speaker,
            microphone,
            meters: Arc::clone(&meters),
            samples: Vec::new(),
        };
        let server = Server::start(Layout { microphone: true }, DEFAULT_PORT, bridge)
            .map_err(|e| format!("cannot listen on 127.0.0.1: {e}"))?;
        Ok(Self {
            server,
            defaults,
            meters,
            plugged: None,
        })
    }

    /// Plugs the device in. Returns at once; the work and its messages happen on a thread, so a
    /// headset session is never held up by it.
    pub fn attach(&mut self) {
        if self
            .plugged
            .as_ref()
            .is_some_and(|p| !p.thread.is_finished())
        {
            return;
        }
        self.detach();
        let (stop, stopped) = mpsc::channel();
        let (port, defaults, meters) =
            (self.server.port(), self.defaults, Arc::clone(&self.meters));
        let thread = std::thread::spawn(move || plugged_in(port, defaults, &meters, &stopped));
        self.plugged = Some(Plugged { stop, thread });
    }

    /// Unplugs the device and waits until the previous default devices are back.
    pub fn detach(&mut self) {
        if let Some(p) = self.plugged.take() {
            drop(p.stop);
            let _ = p.thread.join();
        }
    }
}

impl Drop for Headset {
    fn drop(&mut self) {
        self.detach();
    }
}

fn plugged_in(port: u16, defaults: Defaults, meters: &Mutex<Meters>, stopped: &mpsc::Receiver<()>) {
    // Started first: it has to see the defaults as they are before the device appears.
    let helper = match Helper::start(defaults) {
        Ok(h) => Some(h),
        Err(e) => {
            eprintln!("USB audio: cannot manage the default audio devices ({e}).");
            None
        }
    };
    let attached = match Attached::new(port) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("USB audio: {e}");
            return;
        }
    };
    eprintln!(
        "USB audio: attached (hub port {}, 127.0.0.1:{port}). Windows now has \"Headphones ({name})\" and \"Microphone ({name})\".",
        attached.hub_port(),
        name = super::descriptors::PRODUCT
    );
    *lock(meters) = Meters::default();
    let start = Instant::now();
    let mut next = start + Duration::from_secs(1);
    // Runs until the sender is dropped, printing the levels once a second.
    while let Err(mpsc::RecvTimeoutError::Timeout) =
        stopped.recv_timeout(next.saturating_duration_since(Instant::now()))
    {
        next += Duration::from_secs(1);
        let (speaker, mic) = {
            let mut m = lock(meters);
            (m.speaker.take(), m.microphone.take())
        };
        if speaker.is_some() || mic.is_some() {
            let show = |v: Option<String>| v.unwrap_or_else(|| "idle".into());
            eprintln!(
                "USB audio {:4}s  speaker from Windows: {}   mic to Windows: {}",
                start.elapsed().as_secs(),
                show(speaker),
                show(mic)
            );
        }
    }
    drop(attached);
    drop(helper);
}

/// PowerShell that looks after the default devices until its input closes.
fn script(defaults: Defaults) -> String {
    let flag = |b: bool| if b { "$true" } else { "$false" };
    let head = format!(
        "$take = @({}, {})\n$name = '*({})'\n",
        flag(defaults.playback),
        flag(defaults.recording),
        super::descriptors::PRODUCT
    );
    head + include_str!("defaults.ps1")
}

struct Helper {
    child: Child,
}

impl Helper {
    fn start(defaults: Defaults) -> Result<Self, String> {
        let mut command = Command::new("powershell.exe");
        command
            .args(["-NoProfile", "-NonInteractive", "-EncodedCommand"])
            .arg(crate::setup::encode_command(&script(defaults)))
            // A PowerShell 7 parent leaves a module path that breaks Windows PowerShell's modules.
            .env_remove("PSModulePath")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            // Its own hidden console: closing ours must not kill it before it has restored.
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = command.spawn().map_err(|e| e.to_string())?;
        let stdout = child.stdout.take().ok_or("the helper has no output")?;
        let helper = Self { child };
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let ready = BufReader::new(stdout)
                .lines()
                .map_while(Result::ok)
                .any(|l| l.trim() == "ready");
            let _ = tx.send(ready);
        });
        match rx.recv_timeout(Duration::from_secs(20)) {
            Ok(true) => Ok(helper),
            Ok(false) => Err("the helper stopped before it was ready".into()),
            Err(_) => Err("the helper did not answer".into()),
        }
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let stopped = AtomicBool::new(false);
        for _ in 0..80 {
            if !matches!(self.child.try_wait(), Ok(None)) {
                stopped.store(true, Ordering::Relaxed);
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if !stopped.load(Ordering::Relaxed) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bridge() -> (Bridge, Arc<Mutex<BlockQueue>>, Arc<Mutex<JitterBuffer>>) {
        let speaker = Arc::new(Mutex::new(BlockQueue::default()));
        let microphone = Arc::new(Mutex::new(JitterBuffer::boosted(48_000)));
        let b = Bridge {
            speaker: Arc::clone(&speaker),
            microphone: Arc::clone(&microphone),
            meters: Arc::default(),
            samples: Vec::new(),
        };
        (b, speaker, microphone)
    }

    #[test]
    fn played_samples_become_float_blocks() {
        let (mut b, speaker, _) = bridge();
        for _ in 0..10 {
            b.speaker(&16_384i16.to_le_bytes().repeat(96)); // one 1 ms stereo packet
        }
        let block = lock(&speaker).pop_block().unwrap();
        assert!(block.chunks_exact(4).all(|s| s == 0.5f32.to_le_bytes()));
    }

    #[test]
    fn headset_samples_reach_windows_boosted() {
        let (mut b, _, microphone) = bridge();
        lock(&microphone).push_i16(&655i16.to_le_bytes().repeat(2_880)); // 2% of full scale
        let mut pcm = vec![0u8; 960];
        b.microphone(&mut pcm);
        let last = i16::from_le_bytes([pcm[958], pcm[959]]);
        assert!((5_200..5_280).contains(&last), "about 16%: {last}");
    }

    #[test]
    fn the_script_says_which_defaults_to_take() {
        let s = script(Defaults {
            playback: true,
            recording: false,
        });
        assert!(s.starts_with("$take = @($true, $false)\n"));
        assert!(s.contains("*(Unlink Virtual Audio Device)"));
    }
}
