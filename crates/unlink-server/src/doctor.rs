//! `unlink doctor`: what this PC needs before streaming, and what to do about what is missing.
//!
//! Source: the v1.0 release requirement in `CLAUDE.md` and the device names used by
//! `audio_system`. Verification: parsing and reporting are unit tested on fixtures; the Windows
//! probe (`setup_scripts/probe.ps1`) is read-only and is only exercised by running the command.

use std::io::Write;
use std::path::PathBuf;

/// What the Windows probe found.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Facts {
    /// Names of working playback endpoints.
    pub render: Vec<String>,
    /// Names of working recording endpoints.
    pub capture: Vec<String>,
    /// Present sound devices with their Plug and Play problem code.
    pub media: Vec<(String, String)>,
    pub steam: Option<PathBuf>,
    pub steam_audio_packages: bool,
    /// SteamVR runtime folders that contain `vrpathreg.exe`.
    pub steamvr: Vec<PathBuf>,
    /// Registered driver folders whose manifest is named `unlink`.
    pub unlink_drivers: Vec<PathBuf>,
}

pub const MTT: &str = "Virtual Audio Driver by MTT";
pub const STEAM_SPEAKERS: &str = "Steam Streaming Speakers";
pub const STEAM_MIC: &str = "Steam Streaming Microphone";

/// Parses the probe's `key=value` lines. Output without the final `done` is incomplete and
/// rejected, so a probe that died halfway is never reported as "everything is missing".
pub fn parse(output: &str) -> Result<Facts, String> {
    let mut facts = Facts::default();
    let mut done = false;
    for line in output.lines().map(str::trim) {
        if line == "done" {
            done = true;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key {
            "render" => facts.render.push(value.into()),
            "capture" => facts.capture.push(value.into()),
            "media" => {
                let (name, problem) = value.rsplit_once('|').unwrap_or((value, ""));
                facts.media.push((name.into(), problem.into()));
            }
            "steam" => facts.steam = Some(value.into()),
            "steam_audio_packages" => facts.steam_audio_packages = value == "1",
            "steamvr" => facts.steamvr.push(value.into()),
            "unlink_driver" => facts.unlink_drivers.push(value.into()),
            _ => {}
        }
    }
    if done {
        Ok(facts)
    } else {
        Err("the system check did not finish".into())
    }
}

impl Facts {
    pub fn speaker(&self) -> Option<&'static str> {
        [MTT, STEAM_SPEAKERS]
            .into_iter()
            .find(|name| self.render.iter().any(|e| e.contains(name)))
    }

    /// A microphone cable needs both a playback end and a recording end.
    pub fn microphone(&self) -> Option<&'static str> {
        let has = |list: &[String], name: &str| list.iter().any(|e| e.contains(name));
        if has(&self.render, STEAM_MIC) && has(&self.capture, STEAM_MIC) {
            Some(STEAM_MIC)
        } else if has(&self.render, "CABLE Input") && has(&self.capture, "CABLE Output") {
            Some("VB-Cable")
        } else {
            None
        }
    }

    /// The problem code of a present device with this name, if it has one.
    pub fn problem(&self, name: &str) -> Option<&str> {
        self.media
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, p)| p.as_str())
            .filter(|p| !p.is_empty() && *p != "CM_PROB_NONE" && *p != "0")
    }

    pub fn device_present(&self, name: &str) -> bool {
        self.media.iter().any(|(n, _)| n == name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub ok: bool,
    pub text: String,
    /// One line telling the user what to do; empty when `ok`.
    pub fix: String,
}

fn pass(text: impl Into<String>) -> Check {
    Check {
        ok: true,
        text: text.into(),
        fix: String::new(),
    }
}

fn fail(text: impl Into<String>, fix: impl Into<String>) -> Check {
    Check {
        ok: false,
        text: text.into(),
        fix: fix.into(),
    }
}

fn audio_fix(facts: &Facts, device: &str) -> String {
    if let Some(problem) = facts.problem(device) {
        format!("Windows reports {problem} for \"{device}\"; check it in Device Manager.")
    } else if facts.device_present(device) {
        format!("\"{device}\" is installed; enable it in Windows sound settings.")
    } else if facts.steam_audio_packages {
        "run `unlink setup` to install it from your Steam folder.".into()
    } else if facts.steam.is_some() {
        "let Steam finish updating (its audio driver package is missing), then run `unlink setup`."
            .into()
    } else {
        "install Steam (store.steampowered.com), then run `unlink setup`.".into()
    }
}

/// The Windows checks, in the order they are printed.
pub fn checks(facts: &Facts) -> Vec<Check> {
    let mut speaker = match facts.speaker() {
        Some(name) => pass(format!("Headset speaker: {name}")),
        None => fail(
            "Headset speaker: no working virtual speaker",
            audio_fix(facts, STEAM_SPEAKERS),
        ),
    };
    if facts.speaker() != Some(MTT)
        && let Some(problem) = facts.problem(MTT)
    {
        speaker.text.push_str(&format!(
            "\n     (\"{MTT}\" is installed, but Windows will not start it: {problem})"
        ));
    }
    let microphone = match facts.microphone() {
        Some(name) => pass(format!("Headset microphone: {name}")),
        None => fail(
            "Headset microphone: no working virtual microphone",
            audio_fix(facts, STEAM_MIC),
        ),
    };
    let steamvr = if facts.steamvr.is_empty() {
        fail(
            "SteamVR: not found",
            "install SteamVR from Steam and start it once.",
        )
    } else {
        pass("SteamVR: installed")
    };
    let driver = match facts.unlink_drivers.len() {
        0 => fail(
            "SteamVR driver: Unlink is not registered",
            "run `unlink setup --driver-dir <folder containing driver.vrdrivermanifest>`.",
        ),
        1 => pass("SteamVR driver: Unlink is registered"),
        n => fail(
            format!("SteamVR driver: {n} copies of Unlink are registered"),
            "keep one; remove the others with `vrpathreg removedriver <folder>`.",
        ),
    };
    vec![speaker, microphone, steamvr, driver]
}

pub fn pairing_check(stored: Result<bool, String>) -> Check {
    match stored {
        Ok(true) => pass("Headset pairing: stored"),
        Ok(false) => fail(
            "Headset pairing: none",
            "run `unlink pair` and pick this PC on the headset.",
        ),
        Err(e) => fail(
            "Headset pairing: could not be read",
            format!("{e} (`unlink forget` clears a damaged pairing)."),
        ),
    }
}

/// Prints the checks and returns the exit code: 0 if all passed, 1 otherwise.
pub fn report(checks: &[Check], out: &mut impl Write) -> u8 {
    for check in checks {
        let mark = if check.ok { "ok" } else { "!!" };
        let _ = writeln!(out, "[{mark}] {}", check.text);
        if !check.ok {
            let _ = writeln!(out, "     fix: {}", check.fix);
        }
    }
    let failed = checks.iter().filter(|c| !c.ok).count();
    if failed == 0 {
        let _ = writeln!(out, "Everything checked is ready.");
        0
    } else {
        let _ = writeln!(out, "{failed} thing(s) need attention.");
        1
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const READY: &str = "render=Speakers (Steam Streaming Speakers)\n\
        render=Speakers (Steam Streaming Microphone)\n\
        capture=Microphone (Steam Streaming Microphone)\n\
        media=Steam Streaming Speakers|CM_PROB_NONE\n\
        steam=S\nsteam_audio_packages=1\nsteamvr=V\nunlink_driver=D\ndone\n";

    fn facts(text: &str) -> Facts {
        parse(text).unwrap()
    }

    #[test]
    fn an_incomplete_probe_is_an_error() {
        assert!(parse("render=Speakers\n").is_err());
        assert!(parse("").is_err());
    }

    #[test]
    fn a_ready_pc_passes_every_check() {
        assert!(checks(&facts(READY)).iter().all(|c| c.ok));
    }

    #[test]
    fn a_blocked_mtt_driver_is_not_a_speaker_and_is_named() {
        let f = facts(
            "media=Virtual Audio Driver by MTT|CM_PROB_UNSIGNED_DRIVER\nsteam=S\nsteam_audio_packages=1\ndone",
        );
        assert_eq!(f.speaker(), None);
        let c = checks(&f);
        assert!(!c[0].ok && c[0].text.contains("CM_PROB_UNSIGNED_DRIVER"));
        assert!(c[0].fix.contains("unlink setup"));
    }

    #[test]
    fn mtt_is_preferred_when_it_works() {
        let f = facts(
            "render=Speakers (Steam Streaming Speakers)\nrender=Speakers (Virtual Audio Driver by MTT)\ndone",
        );
        assert_eq!(f.speaker(), Some(MTT));
    }

    #[test]
    fn a_microphone_needs_both_ends() {
        assert_eq!(
            facts("render=Speakers (Steam Streaming Microphone)\ndone").microphone(),
            None
        );
        assert_eq!(
            facts("render=CABLE Input (x)\ncapture=CABLE Output (x)\ndone").microphone(),
            Some("VB-Cable")
        );
    }

    #[test]
    fn fixes_depend_on_why_the_device_is_missing() {
        let fix = |text: &str| checks(&facts(text))[0].fix.clone();
        assert!(fix("done").contains("install Steam"));
        assert!(fix("steam=S\ndone").contains("finish updating"));
        assert!(fix("media=Steam Streaming Speakers|CM_PROB_NONE\ndone").contains("enable it"));
        assert!(
            fix("media=Steam Streaming Speakers|CM_PROB_DISABLED\ndone")
                .contains("CM_PROB_DISABLED")
        );
    }

    #[test]
    fn duplicate_driver_registrations_fail() {
        let c = checks(&facts("unlink_driver=A\nunlink_driver=B\ndone"));
        assert!(!c[3].ok && c[3].text.contains("2 copies"));
    }

    #[test]
    fn the_report_prints_one_fix_per_failure_and_sets_the_exit_code() {
        let mut out = Vec::new();
        let code = report(
            &[pass("a"), fail("b", "do c"), pairing_check(Ok(false))],
            &mut out,
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1);
        assert_eq!(text.matches("fix:").count(), 2);
        assert_eq!(report(&[pairing_check(Ok(true))], &mut Vec::new()), 0);
    }
}
