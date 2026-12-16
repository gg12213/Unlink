//! Which PC audio devices the headset uses.
//!
//! The routing follows ALVR's. Windows: the headset plays a WASAPI loopback capture of the default
//! output device (nothing is switched or installed for it), and the headset microphone is played
//! into VB-CABLE, whose recording end is made the default microphone while a headset is
//! connected. Linux: a virtual sink and a virtual source are created through `pactl` (PulseAudio
//! or pipewire-pulse) and made the defaults while a headset is connected.
//!
//! Everything that changes system state is done by a helper process that undoes it when its
//! standard input closes, so the defaults come back even if this process is killed.
//!
//! Verification status: device choice and script text are unit tested, and capture from the
//! default output has an ignored test. VB-CABLE and the Linux path have not been run.

use std::io::{BufRead as _, BufReader};
use std::process::{Child, Command, Stdio};

/// VB-CABLE's two ends: the device we play into, and the device applications record from.
const CABLE: (&str, &str) = ("CABLE Input", "CABLE Output");

/// One audio endpoint: its display name and the system's identifier for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub name: String,
    pub id: String,
}

/// VB-CABLE, if both of its ends exist: (playback end, recording end).
pub fn pick_mic<'a>(
    outputs: &'a [Endpoint],
    inputs: &'a [Endpoint],
) -> Option<(&'a Endpoint, &'a Endpoint)> {
    Some((
        outputs.iter().find(|e| e.name.contains(CABLE.0))?,
        inputs.iter().find(|e| e.name.contains(CABLE.1))?,
    ))
}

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

/// Endpoint identifiers go into a script, so only the characters Windows uses in them may pass.
fn safe_id(id: &str) -> Result<&str, String> {
    let id = id.strip_prefix("wasapi:").unwrap_or(id);
    if !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_hexdigit() || "{}.-".contains(c))
    {
        Ok(id)
    } else {
        Err("unexpected audio device identifier".into())
    }
}

/// PowerShell that makes the given recording endpoint the default microphone (every role),
/// prints `ready`, keeps it the default until its input closes (SteamVR has been seen moving the
/// default microphone mid-session) and then puts the previous defaults back.
pub fn windows_script(input: &str) -> Result<String, String> {
    let sets = format!("$sets += , @(1, '{}')", safe_id(input)?);
    Ok(format!(
        r#"$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
[Guid("D666063F-1587-4E43-81F1-B948E807363F"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IMMDevice {{
    int Activate();
    int OpenPropertyStore();
    int GetId([MarshalAs(UnmanagedType.LPWStr)] out string id);
}}
[Guid("A95664D2-9614-4F35-A746-DE8DB63617E6"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IMMDeviceEnumerator {{
    int EnumAudioEndpoints();
    [PreserveSig] int GetDefaultAudioEndpoint(int flow, int role, out IMMDevice device);
}}
[ComImport, Guid("BCDE0395-E52F-467C-8E3D-C4579291692E")] class Enumerator {{ }}
[Guid("F8679F50-850A-41CF-9C72-430F290290C8"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IPolicyConfig {{
    int a(); int b(); int c(); int d(); int e(); int f(); int g(); int h(); int i(); int j();
    int SetDefaultEndpoint([MarshalAs(UnmanagedType.LPWStr)] string id, int role);
}}
[ComImport, Guid("870AF99C-171D-4F9E-AF0D-E63DF40C2BC9")] class PolicyConfig {{ }}
public static class UnlinkAudio {{
    public static string Get(int flow, int role) {{
        IMMDevice d; string id;
        if (((IMMDeviceEnumerator)new Enumerator()).GetDefaultAudioEndpoint(flow, role, out d) != 0) return null;
        d.GetId(out id);
        return id;
    }}
    public static void Set(string id, int role) {{ ((IPolicyConfig)new PolicyConfig()).SetDefaultEndpoint(id, role); }}
}}
'@
$sets = @()
{}
$undo = @()
try {{
    foreach ($s in $sets) {{
        foreach ($role in 0, 1, 2) {{
            $before = [UnlinkAudio]::Get($s[0], $role)
            if ($before) {{ $undo += , @($s[0], $role, $before, $s[1]) }}
            [UnlinkAudio]::Set($s[1], $role)
        }}
    }}
    [Console]::Out.WriteLine('ready')
    [Console]::Out.Flush()
    # Console.In reads synchronously even when asked not to; the raw stream does not.
    $stdin = [Console]::OpenStandardInput()
    $buffer = New-Object byte[] 16
    $read = $stdin.ReadAsync($buffer, 0, 16)
    while ($true) {{
        if ($read.Wait(500)) {{
            if ($read.Result -eq 0) {{ break }}
            $read = $stdin.ReadAsync($buffer, 0, 16)
        }} else {{
            foreach ($s in $sets) {{
                foreach ($role in 0, 1, 2) {{
                    try {{ if ([UnlinkAudio]::Get($s[0], $role) -ne $s[1]) {{ [UnlinkAudio]::Set($s[1], $role) }} }} catch {{ }}
                }}
            }}
        }}
    }}
}} finally {{
    foreach ($u in $undo) {{
        # Leave it alone if the user picked another device in the meantime.
        if ([UnlinkAudio]::Get($u[0], $u[1]) -eq $u[3]) {{ try {{ [UnlinkAudio]::Set($u[2], $u[1]) }} catch {{ }} }}
    }}
}}
"#,
        sets
    ))
}

#[cfg(windows)]
fn hold_windows_microphone(input: &str) -> Result<Held, String> {
    use std::os::windows::process::CommandExt as _;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut command = Command::new("powershell.exe");
    command
        .args(["-NoProfile", "-NonInteractive", "-Command"])
        .arg(windows_script(input)?)
        // Its own hidden console: closing ours must not kill it before it has restored.
        .creation_flags(CREATE_NO_WINDOW);
    Held::start(command)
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
    switch: Switch,
    held: Option<Held>,
    // Dropped last: the devices must outlive the capture, the player and the switch.
    _devices: Option<Held>,
}

enum Switch {
    #[cfg_attr(not(windows), allow(dead_code))]
    Windows {
        input: Option<String>,
    },
    Linux {
        microphone: bool,
    },
}

impl AudioSetup {
    /// Opens the devices. Nothing is made the default yet; see [`Self::connected`].
    pub fn start(microphone: bool) -> Result<Self, String> {
        if cfg!(target_os = "linux") {
            Self::start_linux(microphone)
        } else {
            Self::start_windows(microphone)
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
            switch: Switch::Linux { microphone },
            held: None,
            _devices: Some(devices),
        })
    }

    #[cfg(not(windows))]
    fn start_windows(_microphone: bool) -> Result<Self, String> {
        Err("PC audio is supported on Windows and Linux".into())
    }

    #[cfg(windows)]
    fn start_windows(microphone: bool) -> Result<Self, String> {
        use cpal::traits::{DeviceTrait, HostTrait};
        let host = cpal::default_host();
        let list = |devices: Result<Vec<cpal::Device>, String>| -> Result<Vec<Endpoint>, String> {
            Ok(devices?
                .iter()
                .filter_map(|d| {
                    Some(Endpoint {
                        name: d.description().ok()?.name().to_owned(),
                        id: d.id().ok()?.to_string(),
                    })
                })
                .collect())
        };
        let err = |e: cpal::Error| format!("cannot list audio devices: {e}");
        let outputs = list(host.output_devices().map(|d| d.collect()).map_err(err))?;
        let inputs = list(host.input_devices().map(|d| d.collect()).map_err(err))?;
        let capture = crate::audio_capture::Capture::start_on(None)?;
        let playing = host
            .default_output_device()
            .and_then(|d| Some(d.description().ok()?.name().to_owned()));
        let mut messages = vec![match playing {
            Some(name) => format!("Audio: the headset plays what \"{name}\" plays."),
            None => "Audio: the headset plays what your default output device plays.".to_owned(),
        }];
        let mut mic = None;
        let mut input = None;
        if microphone {
            match pick_mic(&outputs, &inputs) {
                Some((play, record)) => match crate::audio_mic::MicOutput::to_device(&play.name) {
                    Ok(m) => {
                        messages.push(format!(
                            "Microphone: the headset microphone is \"{}\" while it is connected.",
                            record.name
                        ));
                        mic = Some(m);
                        input = Some(record.id.clone());
                    }
                    Err(e) => messages.push(format!("Microphone: off ({e}).")),
                },
                None => messages.push(
                    "Microphone: off. It needs VB-CABLE (free, from https://vb-audio.com/Cable/); install it and start Unlink again."
                        .to_owned(),
                ),
            }
        }
        Ok(Self {
            capture,
            mic,
            messages,
            switch: Switch::Windows { input },
            held: None,
            _devices: None,
        })
    }

    /// Call when a headset session starts: makes the headset devices the system defaults.
    pub fn connected(&mut self) -> Result<(), String> {
        if self.held.is_some() {
            return Ok(());
        }
        self.held = match &self.switch {
            #[cfg(windows)]
            Switch::Windows { input: Some(input) } => Some(hold_windows_microphone(input)?),
            Switch::Linux { microphone } => {
                Some(Held::start(sh(linux_defaults_script(*microphone)))?)
            }
            _ => None,
        };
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

    fn ends(names: &[&str]) -> Vec<Endpoint> {
        names
            .iter()
            .map(|n| Endpoint {
                name: (*n).to_owned(),
                id: String::new(),
            })
            .collect()
    }

    #[test]
    fn a_microphone_needs_both_ends_of_vb_cable() {
        let out = ends(&["CABLE Input (VB-Audio Virtual Cable)"]);
        let input = ends(&["CABLE Output (VB-Audio Virtual Cable)"]);
        assert!(pick_mic(&out, &input).is_some());
        assert!(pick_mic(&out, &[]).is_none());
        assert!(pick_mic(&ends(&["Speakers (Some Card)"]), &input).is_none());
    }

    #[test]
    fn only_endpoint_identifiers_reach_the_script() {
        assert!(windows_script("wasapi:{0.0.1.00000000}.{8c58af61-7761}").is_ok());
        assert!(windows_script("x'; Remove-Item y; '").is_err());
        assert!(windows_script("").is_err());
    }

    /// Runs the real helper: it must make VB-CABLE the default microphone, take it back after
    /// something else moves it, and restore the original at the end.
    #[cfg(windows)]
    #[test]
    #[ignore = "changes the default microphone for a few seconds; needs VB-CABLE"]
    fn the_windows_helper_holds_the_microphone_and_restores_it() {
        use cpal::traits::{DeviceTrait, HostTrait};
        let host = cpal::default_host();
        let name = || {
            let d = host.default_input_device().unwrap();
            d.description().unwrap().name().to_owned()
        };
        let before = name();
        let id_of = |want: &str| {
            let mut all = host.input_devices().unwrap();
            let d = all.find(|d| d.description().unwrap().name() == want);
            d.unwrap().id().unwrap().to_string()
        };
        let cable = "CABLE Output (VB-Audio Virtual Cable)";
        let held = hold_windows_microphone(&id_of(cable)).unwrap();
        let during = name();
        let thief = windows_script(&id_of(&before)).unwrap().replace(
            "[Console]::Out.WriteLine('ready')",
            "[Environment]::Exit(0)",
        );
        let mut command = Command::new("powershell.exe");
        command.args(["-NoProfile", "-NonInteractive", "-Command", &thief]);
        assert!(command.output().unwrap().status.success());
        std::thread::sleep(std::time::Duration::from_secs(3));
        let after_theft = name();
        drop(held);
        assert_eq!(during, cable);
        assert_eq!(after_theft, cable);
        assert_eq!(name(), before);
    }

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

    /// The whole playback path up to the network on this PC: play a tone like an ordinary app (to whatever the default output is) and check that
    /// the session's audio source yields it.
    #[cfg(windows)]
    #[test]
    #[ignore = "plays a quiet tone on the default output device"]
    fn sound_played_by_an_ordinary_app_reaches_the_session_source() {
        let setup = AudioSetup::start(false).unwrap();
        println!("{}", setup.messages.join("\n"));
        let path = std::env::temp_dir().join("unlink-test-tone.wav");
        let frames = 48_000u32 * 4;
        let mut wav = Vec::new();
        wav.extend(b"RIFF");
        wav.extend((36 + frames * 2).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        for v in [16u32, 0x0001_0001, 48_000, 96_000, 0x0010_0002] {
            wav.extend(v.to_le_bytes());
        }
        wav.extend(b"data");
        wav.extend((frames * 2).to_le_bytes());
        for i in 0..frames {
            let t = i as f32 / 48_000.0;
            let v = 0.03 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
            wav.extend(((v * 32767.0) as i16).to_le_bytes());
        }
        std::fs::write(&path, wav).unwrap();
        let mut player = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command"])
            .arg(format!(
                "(New-Object System.Media.SoundPlayer '{}').PlaySync()",
                path.display()
            ))
            .spawn()
            .unwrap();
        let mut source = setup.capture.source();
        let start = std::time::Instant::now();
        let (mut blocks, mut loud, mut peak) = (0, 0, 0f32);
        while start.elapsed() < std::time::Duration::from_secs(7) {
            while let Some(b) = source() {
                blocks += 1;
                let p = b
                    .chunks_exact(4)
                    .map(|s| f32::from_le_bytes([s[0], s[1], s[2], s[3]]).abs())
                    .fold(0f32, f32::max);
                loud += usize::from(p > 0.001);
                peak = peak.max(p);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let _ = player.wait();
        let _ = std::fs::remove_file(&path);
        println!("{blocks} blocks in 7 s, {loud} with sound, peak {peak:.3}");
        assert!(
            loud > 200,
            "a 4 s tone should give about 400 blocks with sound"
        );
    }
}
