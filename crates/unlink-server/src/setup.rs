//! `unlink doctor` and `unlink setup`: the machine-facing side.
//!
//! Valve's WHQL-signed streaming audio packages ship inside `bin\drivers.exe` in the Steam
//! folder (a self-extracting zip that Windows' `tar.exe` reads; SteamService also knows an
//! unpacked `drivers\Windows10\x64` layout). That was checked read-only on one Windows 11 PC.
//! The elevated script (`setup_scripts/install_audio.ps1`) extracts them into an
//! administrator-only folder, verifies their signatures, stages them with `pnputil` and creates
//! the root-enumerated device if it does not exist (pnputil alone does not).
//!
//! Verification: planning, confirmation and result handling are unit tested against a fake
//! system. The elevated install and the `vrpathreg` registration have never been run.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::doctor::{self, Facts, STEAM_MIC, STEAM_SPEAKERS};

/// Everything `doctor` and `setup` do to the machine, so tests can fake it.
pub trait System {
    /// Raw output of the read-only probe.
    fn probe(&self) -> Result<String, String>;
    /// Runs the audio package installer elevated and returns its exit code.
    fn install_audio(&self, packages: &[&str]) -> Result<i32, String>;
    /// Runs `vrpathreg adddriver <dir>` and returns its exit code.
    fn register_driver(&self, vrpathreg: &Path, dir: &Path) -> Result<i32, String>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    InstallAudio(Vec<&'static str>),
    RegisterDriver { vrpathreg: PathBuf, dir: PathBuf },
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Plan {
    pub actions: Vec<Action>,
    /// Problems setup cannot fix by itself.
    pub notes: Vec<String>,
}

pub fn plan(facts: &Facts, driver_dir: Option<&Path>) -> Plan {
    let mut plan = Plan::default();
    let mut packages = Vec::new();
    let wanted = [
        (
            facts.speaker().is_none(),
            STEAM_SPEAKERS,
            "SteamStreamingSpeakers",
        ),
        (
            facts.microphone().is_none(),
            STEAM_MIC,
            "SteamStreamingMicrophone",
        ),
    ];
    for (missing, device, package) in wanted {
        if !missing {
            continue;
        }
        if facts.device_present(device) {
            plan.notes.push(format!(
                "\"{device}\" is already installed but not working; enable or repair it in Windows (setup will not touch it)."
            ));
        } else if facts.steam_audio_packages {
            packages.push(package);
        } else if facts.steam.is_some() {
            plan.notes.push(format!(
                "\"{device}\" is missing and Steam's driver package was not found; let Steam finish updating, then run setup again."
            ));
        } else {
            plan.notes.push(format!(
                "\"{device}\" is missing and Steam is not installed; install Steam from store.steampowered.com, then run setup again."
            ));
        }
    }
    if !packages.is_empty() {
        plan.actions.push(Action::InstallAudio(packages));
    }
    if facts.unlink_drivers.is_empty() {
        match (facts.steamvr.first(), driver_dir) {
            (None, _) => plan.notes.push(
                "SteamVR was not found; install it from Steam, start it once, then run setup again."
                    .into(),
            ),
            (Some(_), None) => plan.notes.push(
                "The Unlink driver folder was not found; run `unlink setup --driver-dir <folder containing driver.vrdrivermanifest>`."
                    .into(),
            ),
            (Some(runtime), Some(dir)) => plan.actions.push(Action::RegisterDriver {
                vrpathreg: runtime.join("bin").join("win64").join("vrpathreg.exe"),
                dir: dir.to_path_buf(),
            }),
        }
    }
    plan
}

fn describe(action: &Action, out: &mut impl Write) {
    let text = match action {
        Action::InstallAudio(packages) => {
            let mut text = String::from(
                "  - Ask Windows for administrator permission (UAC), then install from your Steam folder:\n",
            );
            for p in packages {
                text.push_str(&format!(
                    "      {p} (Valve's signed driver: added with pnputil, plus its virtual device)\n"
                ));
            }
            text
        }
        Action::RegisterDriver { vrpathreg, dir } => format!(
            "  - Register the Unlink driver with SteamVR:\n      \"{}\" adddriver \"{}\"\n      (undo later with: vrpathreg removedriver \"{}\")\n",
            vrpathreg.display(),
            dir.display(),
            dir.display()
        ),
    };
    let _ = out.write_all(text.as_bytes());
}

fn confirmed(input: &mut impl BufRead) -> bool {
    let mut line = String::new();
    input.read_line(&mut line).is_ok()
        && matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

fn explain_install(code: i32) -> &'static str {
    match code {
        10 => "Steam or its driver package was not found",
        11 => "a driver file failed its signature check",
        12 => "pnputil refused the driver package",
        13 => "Windows could not create the audio device",
        14 => "administrator permission was not granted",
        15 => "this Windows architecture is not supported",
        16 => "the temporary folder could not be secured",
        17 => "the driver package could not be extracted",
        _ => "the installer failed",
    }
}

/// Plans, asks, and carries out setup. Returns the process exit code.
pub fn run_setup(
    system: &dyn System,
    driver_dir: Option<&Path>,
    input: &mut impl BufRead,
    out: &mut impl Write,
    err: &mut impl Write,
) -> u8 {
    let facts = match system.probe().and_then(|o| doctor::parse(&o)) {
        Ok(f) => f,
        Err(e) => {
            let _ = writeln!(err, "error: could not check this PC: {e}");
            return crate::commands::EXIT_RUNTIME;
        }
    };
    let plan = plan(&facts, driver_dir);
    for note in &plan.notes {
        let _ = writeln!(out, "Note: {note}");
    }
    if plan.actions.is_empty() {
        let _ = writeln!(out, "Nothing for setup to do.");
        return u8::from(!plan.notes.is_empty());
    }
    let _ = writeln!(out, "Setup will:");
    for action in &plan.actions {
        describe(action, out);
    }
    let _ = write!(out, "Continue? [y/N] ");
    let _ = out.flush();
    if !confirmed(input) {
        let _ = writeln!(out, "Cancelled; nothing was changed.");
        return 1;
    }
    let mut failed = !plan.notes.is_empty();
    for action in &plan.actions {
        let outcome = match action {
            Action::InstallAudio(packages) => match system.install_audio(packages) {
                Ok(0) => Ok("Audio drivers installed."),
                Ok(3010) => Ok("Audio drivers installed. Restart Windows to finish."),
                Ok(code) => Err(format!(
                    "audio drivers not installed: {} (code {code}).",
                    explain_install(code)
                )),
                Err(e) => Err(format!("could not start the audio installer: {e}")),
            },
            Action::RegisterDriver { vrpathreg, dir } => {
                match system.register_driver(vrpathreg, dir) {
                    Ok(0) => Ok("Unlink driver registered. Restart SteamVR if it is open."),
                    Ok(code) => Err(format!(
                        "vrpathreg failed (code {code}); the driver is not registered."
                    )),
                    Err(e) => Err(format!("could not run vrpathreg: {e}")),
                }
            }
        };
        match outcome {
            Ok(message) => {
                let _ = writeln!(out, "{message}");
            }
            Err(message) => {
                failed = true;
                let _ = writeln!(err, "error: {message}");
            }
        }
    }
    let _ = writeln!(out, "Run `unlink doctor` to check the result.");
    u8::from(failed)
}

fn is_unlink_driver_dir(dir: &Path) -> bool {
    dir.join("driver.vrdrivermanifest").is_file()
        && dir
            .join("bin")
            .join("win64")
            .join("driver_unlink.dll")
            .is_file()
}

/// The driver folder to register: the one given, else one shipped next to the executable.
pub fn find_driver_dir(
    given: Option<&Path>,
    exe: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    if let Some(dir) = given {
        if !is_unlink_driver_dir(dir) {
            return Err(
                "--driver-dir must contain driver.vrdrivermanifest and bin\\win64\\driver_unlink.dll"
                    .into(),
            );
        }
        // vrpathreg needs an absolute path; `absolute` avoids the `\\?\` form of `canonicalize`.
        return std::path::absolute(dir)
            .map(Some)
            .map_err(|e| e.to_string());
    }
    let Some(base) = exe.and_then(Path::parent) else {
        return Ok(None);
    };
    Ok([base.join("unlink"), base.join("driver").join("unlink")]
        .into_iter()
        .find(|d| is_unlink_driver_dir(d)))
}

/// The real machine. Only Windows is supported.
#[derive(Debug)]
pub struct Windows;

const PROBE: &str = include_str!("setup_scripts/probe.ps1");
const INSTALL: &str = include_str!("setup_scripts/install_audio.ps1");
const ROOT_DEVICE: &str = include_str!("setup_scripts/root_device.cs");
const ELEVATE: &str = include_str!("setup_scripts/elevate.ps1");

fn powershell(script: &str) -> Command {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let mut command =
        Command::new(Path::new(&root).join("System32\\WindowsPowerShell\\v1.0\\powershell.exe"));
    command
        .args(["-NoProfile", "-NonInteractive", "-EncodedCommand"])
        .arg(encode_command(script))
        // A PowerShell 7 parent leaves a module path that breaks Windows PowerShell's modules.
        .env_remove("PSModulePath");
    command
}

/// PowerShell's `-EncodedCommand` form: base64 of the UTF-16LE script.
pub fn encode_command(script: &str) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut text = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..4 {
            text.push(if i <= chunk.len() {
                char::from(TABLE[(n >> (18 - 6 * i) & 63) as usize])
            } else {
                '='
            });
        }
    }
    text
}

/// The elevated script. Only the fixed package names are interpolated.
pub fn install_script(packages: &[&str]) -> Result<String, String> {
    let mut names = Vec::new();
    for p in packages {
        if !["SteamStreamingSpeakers", "SteamStreamingMicrophone"].contains(p) {
            return Err("unknown audio package".into());
        }
        names.push(format!("'{p}'"));
    }
    Ok(format!(
        "$wanted = @({})\n$rootDeviceSource = @'\n{}\n'@\n{}",
        names.join(", "),
        ROOT_DEVICE.replace("\r\n", "\n").trim_end(),
        INSTALL.replace("\r\n", "\n")
    ))
}

impl System for Windows {
    fn probe(&self) -> Result<String, String> {
        let output = powershell(PROBE).output().map_err(|e| e.to_string())?;
        if !output.status.success() {
            return Err("PowerShell could not list devices".into());
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    fn install_audio(&self, packages: &[&str]) -> Result<i32, String> {
        let script = install_script(packages)?;
        let status = powershell(ELEVATE)
            .env("UNLINK_SETUP_SCRIPT", encode_command(&script))
            .status()
            .map_err(|e| e.to_string())?;
        status
            .code()
            .ok_or_else(|| "the installer was interrupted".into())
    }

    fn register_driver(&self, vrpathreg: &Path, dir: &Path) -> Result<i32, String> {
        let status = Command::new(vrpathreg)
            .arg("adddriver")
            .arg(dir)
            .status()
            .map_err(|e| e.to_string())?;
        status
            .code()
            .ok_or_else(|| "vrpathreg was interrupted".into())
    }
}

/// `unlink doctor`.
pub fn doctor_command(
    pairing: Result<bool, String>,
    out: &mut impl Write,
    err: &mut impl Write,
) -> u8 {
    let mut checks = Vec::new();
    if cfg!(windows) {
        match Windows.probe().and_then(|o| doctor::parse(&o)) {
            Ok(facts) => checks = doctor::checks(&facts),
            Err(e) => {
                let _ = writeln!(err, "error: could not check this PC: {e}");
                return crate::commands::EXIT_RUNTIME;
            }
        }
    } else {
        let _ = writeln!(
            out,
            "Audio and SteamVR checks are Windows-only for now; checking the pairing only."
        );
    }
    checks.push(doctor::pairing_check(pairing));
    doctor::report(&checks, out)
}

/// `unlink setup`.
pub fn setup_command(driver_dir: Option<&Path>, out: &mut impl Write, err: &mut impl Write) -> u8 {
    if !cfg!(windows) {
        let _ = writeln!(
            err,
            "error: `unlink setup` is not implemented on this system; it is for Windows."
        );
        return crate::commands::EXIT_NOT_IMPLEMENTED;
    }
    let exe = std::env::current_exe().ok();
    let dir = match find_driver_dir(driver_dir, exe.as_deref()) {
        Ok(d) => d,
        Err(e) => {
            let _ = writeln!(err, "error: {e}");
            return crate::commands::EXIT_INVALID_INPUT;
        }
    };
    let stdin = std::io::stdin();
    run_setup(&Windows, dir.as_deref(), &mut stdin.lock(), out, err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doctor::tests::READY;
    use std::cell::RefCell;
    use std::io::Cursor;

    struct Fake {
        probe: Result<String, String>,
        install: i32,
        register: i32,
        calls: RefCell<Vec<String>>,
    }

    impl Fake {
        fn new(probe: &str) -> Self {
            Self {
                probe: Ok(probe.into()),
                install: 0,
                register: 0,
                calls: RefCell::default(),
            }
        }
    }

    impl System for Fake {
        fn probe(&self) -> Result<String, String> {
            self.probe.clone()
        }
        fn install_audio(&self, packages: &[&str]) -> Result<i32, String> {
            self.calls
                .borrow_mut()
                .push(format!("install {}", packages.join("+")));
            Ok(self.install)
        }
        fn register_driver(&self, _: &Path, dir: &Path) -> Result<i32, String> {
            self.calls
                .borrow_mut()
                .push(format!("register {}", dir.display()));
            Ok(self.register)
        }
    }

    fn go(fake: &Fake, dir: Option<&str>, answer: &str) -> (u8, String, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_setup(
            fake,
            dir.map(Path::new),
            &mut Cursor::new(answer),
            &mut out,
            &mut err,
        );
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    const BARE: &str = "steam=S\nsteam_audio_packages=1\nsteamvr=V\ndone";

    #[test]
    fn nothing_runs_without_a_yes() {
        for answer in ["", "\n", "n\n", "nah\n", "yess\n"] {
            let fake = Fake::new(BARE);
            let (code, out, _) = go(&fake, Some("D"), answer);
            assert_eq!(code, 1, "{answer:?}");
            assert!(out.contains("Setup will:") && out.contains("nothing was changed"));
            assert!(fake.calls.borrow().is_empty(), "{answer:?}");
        }
    }

    #[test]
    fn a_yes_installs_both_packages_and_registers() {
        let fake = Fake::new(BARE);
        let (code, out, err) = go(&fake, Some("D"), "y\n");
        assert_eq!((code, err.as_str()), (0, ""), "{out}");
        assert_eq!(
            *fake.calls.borrow(),
            [
                "install SteamStreamingSpeakers+SteamStreamingMicrophone",
                "register D"
            ]
        );
    }

    #[test]
    fn a_ready_pc_is_left_alone_and_not_asked() {
        let fake = Fake::new(READY);
        let (code, out, _) = go(&fake, Some("D"), "");
        assert_eq!(code, 0);
        assert!(out.contains("Nothing for setup to do") && !out.contains("Continue"));
    }

    #[test]
    fn only_the_missing_package_is_planned() {
        let facts = doctor::parse(
            "render=Speakers (Virtual Audio Driver by MTT)\nsteam=S\nsteam_audio_packages=1\nunlink_driver=D\ndone",
        )
        .unwrap();
        assert_eq!(
            plan(&facts, None).actions,
            [Action::InstallAudio(vec!["SteamStreamingMicrophone"])]
        );
    }

    #[test]
    fn an_installed_but_broken_device_is_not_reinstalled() {
        let facts = doctor::parse(
            "media=Steam Streaming Speakers|CM_PROB_DISABLED\nmedia=Steam Streaming Microphone|CM_PROB_NONE\nsteam=S\nsteam_audio_packages=1\nunlink_driver=D\ndone",
        )
        .unwrap();
        let p = plan(&facts, None);
        assert!(p.actions.is_empty());
        assert_eq!(p.notes.len(), 2);
    }

    #[test]
    fn without_steam_the_user_is_told_to_install_it() {
        let fake = Fake::new("done");
        let (code, out, _) = go(&fake, None, "y\n");
        assert_eq!(code, 1);
        assert!(out.contains("Steam is not installed") && out.contains("SteamVR was not found"));
        assert!(fake.calls.borrow().is_empty());
    }

    #[test]
    fn failures_are_reported_as_failures() {
        let mut fake = Fake::new(BARE);
        fake.install = 14;
        fake.register = 2;
        let (code, out, err) = go(&fake, Some("D"), "yes\n");
        assert_eq!(code, 1);
        assert!(err.contains("permission was not granted") && err.contains("vrpathreg failed"));
        assert!(!out.contains("installed.") && !out.contains("registered."));
    }

    #[test]
    fn a_reboot_request_is_passed_on() {
        let mut fake = Fake::new(BARE);
        fake.install = 3010;
        assert!(go(&fake, Some("D"), "y\n").1.contains("Restart Windows"));
    }

    #[test]
    fn a_failed_probe_changes_nothing() {
        let mut fake = Fake::new(BARE);
        fake.probe = Err("boom".into());
        let (code, _, err) = go(&fake, Some("D"), "y\n");
        assert_eq!(code, crate::commands::EXIT_RUNTIME);
        assert!(err.contains("boom") && fake.calls.borrow().is_empty());
    }

    #[test]
    fn encoded_commands_are_utf16_base64() {
        assert_eq!(encode_command(""), "");
        assert_eq!(encode_command("a"), "YQA=");
        assert_eq!(encode_command("ab"), "YQBiAA==");
        assert_eq!(encode_command("abc"), "YQBiAGMA");
    }

    #[test]
    fn the_elevated_script_takes_only_known_packages_and_fits_a_command_line() {
        assert!(install_script(&["x'; calc; '"]).is_err());
        let script =
            install_script(&["SteamStreamingSpeakers", "SteamStreamingMicrophone"]).unwrap();
        let length = encode_command(&script).len();
        assert!(length < 31_000, "{length}");
    }

    #[test]
    fn a_driver_folder_must_look_like_the_driver() {
        let missing = std::env::temp_dir().join("unlink-test-no-such-driver-folder");
        assert!(find_driver_dir(Some(&missing), None).is_err());
        assert_eq!(find_driver_dir(None, None), Ok(None));
    }
}
