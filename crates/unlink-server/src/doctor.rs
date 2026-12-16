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
    /// SteamVR runtime folders that contain `vrpathreg.exe`.
    pub steamvr: Vec<PathBuf>,
    /// Registered driver folders whose manifest is named `unlink`.
    pub unlink_drivers: Vec<PathBuf>,
}

pub const VB_CABLE_URL: &str = "https://vb-audio.com/Cable/";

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
    /// VB-CABLE needs both its playback end and its recording end.
    pub fn microphone(&self) -> bool {
        let has = |list: &[String], name: &str| list.iter().any(|e| e.contains(name));
        has(&self.render, "CABLE Input") && has(&self.capture, "CABLE Output")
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

/// The Windows checks, in the order they are printed.
pub fn checks(facts: &Facts) -> Vec<Check> {
    let speaker = if facts.render.is_empty() {
        fail(
            "Headset sound: Windows has no working output device",
            "plug in or enable any speakers, headphones or monitor audio.",
        )
    } else {
        pass("Headset sound: captured from your default output device")
    };
    let microphone = if facts.microphone() {
        pass("Headset microphone: VB-CABLE")
    } else {
        fail(
            "Headset microphone: VB-CABLE is not installed",
            format!("install it from {VB_CABLE_URL} (free), then restart Windows."),
        )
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

    pub(crate) const READY: &str = "render=Speakers (Some Card)\n\
        render=CABLE Input (VB-Audio Virtual Cable)\n\
        capture=CABLE Output (VB-Audio Virtual Cable)\n\
        steamvr=V\nunlink_driver=D\ndone\n";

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
    fn a_microphone_needs_both_ends_of_vb_cable() {
        assert!(!facts("render=CABLE Input (x)\ndone").microphone());
        assert!(facts("render=CABLE Input (x)\ncapture=CABLE Output (x)\ndone").microphone());
        let c = checks(&facts("render=Speakers\ndone"));
        assert!(c[0].ok && !c[1].ok && c[1].fix.contains(VB_CABLE_URL));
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
