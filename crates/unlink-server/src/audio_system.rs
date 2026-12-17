//! Which PC audio devices the headset uses.
//!
//! Linux: a virtual sink and a virtual source are created through `pactl` (PulseAudio or
//! pipewire-pulse) and made the defaults while a headset is connected. Everything that changes
//! system state is done by a helper process that undoes it when its standard input closes, so
//! the defaults come back even if this process is killed.
//!
//! Windows: no PC audio devices yet. A virtual USB headset served over USB/IP is being built;
//! until then `--audio` sends silence and the test beep so the headset side can be checked.
//!
//! Verification status: script text is unit tested. The Linux path has not been run.

use std::io::{BufRead as _, BufReader};
use std::process::{Child, Command, Stdio};

/// A helper process holding some system state. Dropping it closes its input, which makes it
/// undo that state, and waits for it to finish.
#[derive(Debug)]
pub struct Held {
    child: Child,
}

impl Held {
    /// Starts `command` and waits until it prints `ready`.
    fn start(mut command: Command) -> Result<Self, String> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot start the audio helper: {e}"))?;
        let stdout = child.stdout.take().ok_or("audio helper has no output")?;
        let mut held = Self { child };
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let ready = BufReader::new(stdout)
                .lines()
                .map_while(Result::ok)
                .any(|l| l.trim() == "ready");
            let _ = tx.send(ready);
        });
        match rx.recv_timeout(std::time::Duration::from_secs(20)) {
            Ok(true) => Ok(held),
            Ok(false) => Err("the audio helper could not change the audio devices".into()),
            Err(_) => {
                let _ = held.child.kill();
                Err("the audio helper did not answer".into())
            }
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        for _ in 0..50 {
            if !matches!(self.child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
}

/// Names of the devices created on Linux.
pub const LINUX_SPEAKER: &str = "unlink_headset";
pub const LINUX_MIC: &str = "unlink_microphone";
const LINUX_MIC_FEED: &str = "unlink_microphone_feed";

/// Shell that creates the Linux devices, prints `ready`, waits, and removes them.
pub fn linux_devices_script() -> String {
    format!(
        r#"set -e
mods=""
cleanup() {{ for m in $mods; do pactl unload-module "$m" || true; done; }}
trap cleanup EXIT
trap 'exit 0' INT TERM HUP
m=$(pactl load-module module-null-sink sink_name={LINUX_SPEAKER} sink_properties=device.description=Unlink_Headset)
mods="$m"
m=$(pactl load-module module-null-sink sink_name={LINUX_MIC_FEED} sink_properties=device.description=Unlink_Microphone_Feed)
mods="$m $mods"
m=$(pactl load-module module-remap-source master={LINUX_MIC_FEED}.monitor source_name={LINUX_MIC} source_properties=device.description=Unlink_Microphone)
mods="$m $mods"
echo ready
cat >/dev/null
"#
    )
}

/// Shell that makes the Linux devices the defaults until its input closes.
pub fn linux_defaults_script(microphone: bool) -> String {
    let (set_source, unset_source) = if microphone {
        (
            format!("source=$(pactl get-default-source)\npactl set-default-source {LINUX_MIC}\n"),
            "[ -n \"$source\" ] && pactl set-default-source \"$source\" || true; ",
        )
    } else {
        (String::new(), "")
    };
    format!(
        r#"set -e
sink=""; source=""
cleanup() {{ {unset_source}[ -n "$sink" ] && pactl set-default-sink "$sink" || true; }}
trap cleanup EXIT
trap 'exit 0' INT TERM HUP
sink=$(pactl get-default-sink)
pactl set-default-sink {LINUX_SPEAKER}
{set_source}echo ready
cat >/dev/null
"#
    )
}

fn sh(script: String) -> Command {
    let mut c = Command::new("sh");
    c.arg("-c").arg(script);
    c
}

/// PC audio and microphone routing for one run of the server.
pub struct AudioSetup {
    pub capture: crate::audio_capture::Capture,
    pub mic: Option<crate::audio_mic::MicOutput>,
    /// Lines to show the user.
    pub messages: Vec<String>,
    /// `Some(microphone)` when there are Linux devices to make the defaults.
    switch: Option<bool>,
    held: Option<Held>,
    // Dropped last: the devices must outlive the capture, the player and the switch.
    _devices: Option<Held>,
}

impl AudioSetup {
    /// Opens the devices. Nothing is made the default yet; see [`Self::connected`].
    pub fn start(microphone: bool) -> Result<Self, String> {
        if cfg!(target_os = "linux") {
            Self::start_linux(microphone)
        } else {
            Self::start_windows()
        }
    }

    fn start_linux(microphone: bool) -> Result<Self, String> {
        let devices = Held::start(sh(linux_devices_script()))
            .map_err(|e| format!("{e} (is pactl installed and PulseAudio or PipeWire running?)"))?;
        let mut parec = Command::new("parec");
        parec.args([
            "-d",
            &format!("{LINUX_SPEAKER}.monitor"),
            "--format=float32le",
            "--rate=48000",
            "--channels=2",
            "--latency-msec=10",
        ]);
        let capture = crate::audio_capture::Capture::from_command(parec)?;
        let mut messages = vec![
            "Audio: PC sound goes to the headset (device \"Unlink_Headset\") while it is connected."
                .to_owned(),
        ];
        let mic = if microphone {
            let mut pacat = Command::new("pacat");
            pacat.args([
                "-d",
                LINUX_MIC_FEED,
                "--format=s16le",
                "--rate=48000",
                "--channels=1",
                "--latency-msec=30",
            ]);
            messages.push(
                "Microphone: the headset microphone is the device \"Unlink_Microphone\"."
                    .to_owned(),
            );
            Some(crate::audio_mic::MicOutput::to_command(pacat)?)
        } else {
            None
        };
        Ok(Self {
            capture,
            mic,
            messages,
            switch: Some(microphone),
            held: None,
            _devices: Some(devices),
        })
    }

    fn start_windows() -> Result<Self, String> {
        if !cfg!(windows) {
            return Err("PC audio is supported on Windows and Linux".into());
        }
        Ok(Self {
            capture: crate::audio_capture::Capture::silent(),
            mic: None,
            messages: vec![
                "Audio: PC sound and the microphone are not available on Windows in this build. The headset gets silence and a test beep."
                    .to_owned(),
            ],
            switch: None,
            held: None,
            _devices: None,
        })
    }

    /// Call when a headset session starts: makes the headset devices the system defaults.
    pub fn connected(&mut self) -> Result<(), String> {
        if self.held.is_some() {
            return Ok(());
        }
        if let Some(microphone) = self.switch {
            self.held = Some(Held::start(sh(linux_defaults_script(microphone)))?);
        }
        Ok(())
    }

    /// Call when the session is over: puts the previous default devices back.
    pub fn disconnected(&mut self) {
        self.held = None;
    }
}

impl std::fmt::Debug for AudioSetup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AudioSetup")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_scripts_undo_what_they_do() {
        let d = linux_devices_script();
        assert!(d.contains("unload-module") && d.contains("trap cleanup EXIT"));
        let s = linux_defaults_script(true);
        assert!(
            s.contains("set-default-sink \"$sink\"")
                && s.contains("set-default-source \"$source\"")
        );
        assert!(!linux_defaults_script(false).contains("set-default-source"));
    }
}
