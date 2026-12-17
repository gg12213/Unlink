//! `unlink usb-audio`: plugs the virtual USB headset into Windows without a Quest, to test it.
//! It runs the same code as `--audio` in a session, so it also switches and restores the default
//! devices and prints the levels. `--tone` feeds a 440 Hz tone in place of the Quest microphone.

use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::audio_system::{AudioSetup, Options};

pub fn run(
    options: Options,
    tone: bool,
    seconds: Option<u64>,
    out: &mut impl Write,
    err: &mut impl Write,
) -> u8 {
    if !cfg!(windows) {
        let _ = writeln!(err, "error: `unlink usb-audio` is for Windows.");
        return crate::commands::EXIT_NOT_IMPLEMENTED;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    if let Err(e) = ctrlc::set_handler(move || flag.store(true, Ordering::Relaxed)) {
        let _ = writeln!(err, "error: cannot handle Ctrl-C: {e}");
        return crate::commands::EXIT_RUNTIME;
    }
    let mut audio = match AudioSetup::start(options) {
        Ok(a) => a,
        Err(e) => {
            let _ = writeln!(err, "error: {e}");
            return crate::commands::EXIT_RUNTIME;
        }
    };
    for line in &audio.messages {
        let _ = writeln!(out, "{line}");
    }
    if let Err(e) = audio.connected() {
        let _ = writeln!(err, "error: {e}");
        return crate::commands::EXIT_RUNTIME;
    }
    let _ = writeln!(out, "Ctrl-C to detach.");
    let _ = out.flush();
    let mut sink = audio.mic.as_ref().map(|m| m.sink());
    let start = Instant::now();
    let mut sent = 0u64;
    while !stop.load(Ordering::Relaxed)
        && seconds.is_none_or(|s| start.elapsed() < Duration::from_secs(s))
    {
        if let (true, Some(sink)) = (tone, sink.as_mut()) {
            // Real time plus 60 ms, like a headset whose packets are arriving.
            let due = start.elapsed().as_millis() as u64 * 48 + 2_880;
            while sent < due {
                let block: Vec<u8> = (sent..sent + 480)
                    .flat_map(|i| {
                        let t = i as f64 * 440.0 * std::f64::consts::TAU / 48_000.0;
                        ((t.sin() * 1_000.0) as i16).to_le_bytes()
                    })
                    .collect();
                (sink.0)(&block);
                sent += 480;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    audio.disconnected();
    0
}
