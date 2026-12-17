//! `unlink doctor`: what this PC needs before streaming, and what to do about what is missing.
//!
//! Source: the v1.0 release requirements in `CLAUDE.md`. Verification: parsing and reporting are unit tested on fixtures; the Windows
//! probe (`setup_scripts/probe.ps1`) is read-only and is only exercised by running the command.

use std::io::Write;
use std::path::PathBuf;

/// What the Windows probe found.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Facts {
    /// SteamVR runtime folders that contain `vrpathreg.exe`.
    pub steamvr: Vec<PathBuf>,
    /// Registered driver folders whose manifest is named `unlink`.
    pub unlink_drivers: Vec<PathBuf>,
    /// The installed usbip-win2 version, as its uninstall entry gives it.
    pub usbip_version: Option<String>,
    /// `usbip.exe` is in its install folder.
    pub usbip_exe: bool,
    /// The `usbip2_ude` driver service is registered.
    pub usbip_driver: bool,
}

/// usbip-win2's signed releases are published here (the upstream project).
pub const USBIP_URL: &str = "https://github.com/vadimgrn/usbip-win2/releases/tag/v.0.9.8.1";
/// Releases before this one can bluescreen with audio devices (upstream issue 181).
const USBIP_MIN: [u32; 4] = [0, 9, 8, 0];

/// Parses `0.9.8.1` (or a shorter form) into comparable parts.
fn version(text: &str) -> Option<[u32; 4]> {
    let mut parts = [0; 4];
    let mut fields = text.trim().split('.');
    for part in &mut parts {
        match fields.next() {
            Some(f) => *part = f.parse().ok()?,
            None => break,
        }
    }
    fields.next().is_none().then_some(parts)
}

fn usbip_check(facts: &Facts) -> Check {
    let get = format!("run `unlink setup` for how to install it ({USBIP_URL}).");
    if !facts.usbip_exe && !facts.usbip_driver {
        return fail("Headset audio: usbip-win2 is not installed", get);
    }
    if !facts.usbip_exe || !facts.usbip_driver {
        let missing = if facts.usbip_exe {
            "its driver"
        } else {
            "usbip.exe"
        };
        return fail(
            format!("Headset audio: usbip-win2 is only partly installed ({missing} is missing)"),
            format!("reinstall it: {USBIP_URL}"),
        );
    }
    let found = facts.usbip_version.as_deref();
    match found.and_then(version) {
        Some(v) if v >= USBIP_MIN => pass(format!(
            "Headset audio: usbip-win2 {}",
            found.unwrap_or_default()
        )),
        Some(_) => fail(
            format!(
                "Headset audio: usbip-win2 {} can bluescreen with audio devices",
                found.unwrap_or_default()
            ),
            format!("update it to 0.9.8.1: {USBIP_URL}"),
        ),
        None => fail(
            "Headset audio: usbip-win2 is installed but its version could not be read",
            format!("make sure it is 0.9.8.0 or newer: {USBIP_URL}"),
        ),
    }
}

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
            "steamvr" => facts.steamvr.push(value.into()),
            "unlink_driver" => facts.unlink_drivers.push(value.into()),
            "usbip_version" => facts.usbip_version = Some(value.into()),
            "usbip_exe" => facts.usbip_exe = value == "yes",
            "usbip_driver" => facts.usbip_driver = value == "yes",
            _ => {}
        }
    }
    if done {
        Ok(facts)
    } else {
        Err("the system check did not finish".into())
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
    vec![usbip_check(facts), steamvr, driver]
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

    pub(crate) const READY: &str = "\
        usbip_version=0.9.8.1\nusbip_exe=yes\nusbip_driver=yes\n\
        steamvr=V\nunlink_driver=D\ndone\n";

    fn facts(text: &str) -> Facts {
        parse(text).unwrap()
    }

    #[test]
    fn an_incomplete_probe_is_an_error() {
        assert!(parse("steamvr=V\n").is_err());
        assert!(parse("").is_err());
    }

    #[test]
    fn a_ready_pc_passes_every_check() {
        assert!(checks(&facts(READY)).iter().all(|c| c.ok));
    }

    #[test]
    fn usbip_must_be_whole_and_new_enough() {
        let check = |text: &str| usbip_check(&facts(&format!("{text}\ndone")));
        let whole = "usbip_exe=yes\nusbip_driver=yes\nusbip_version=";
        assert!(check("").text.contains("not installed"));
        assert!(
            check("usbip_exe=yes")
                .text
                .contains("its driver is missing")
        );
        assert!(
            check("usbip_driver=yes")
                .text
                .contains("usbip.exe is missing")
        );
        assert!(
            check(&format!("{whole}0.9.7.8"))
                .text
                .contains("bluescreen")
        );
        assert!(
            check(&format!("{whole}garbage"))
                .text
                .contains("could not be read")
        );
        for ok in ["0.9.8.0", "0.9.8.1", "0.10", "1.0.0"] {
            assert!(check(&format!("{whole}{ok}")).ok, "{ok}");
        }
    }

    #[test]
    fn duplicate_driver_registrations_fail() {
        let c = checks(&facts("unlink_driver=A\nunlink_driver=B\ndone"));
        assert!(!c[2].ok && c[2].text.contains("2 copies"));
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
