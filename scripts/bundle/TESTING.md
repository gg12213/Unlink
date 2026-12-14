# Testing Unlink

Unlink is an open-source reimplementation of the Quest Air Link PC server plus a SteamVR driver.
This is an early build: it has been run on one Quest 3 with an NVIDIA GPU, nothing else.

## You need

- Windows 10/11, SteamVR, a Quest on the same Wi-Fi/LAN as the PC (wired PC, 5 GHz Wi-Fi 6 for the headset).
- An NVIDIA GPU is the tested one (hardware HEVC through Windows Media Foundation). AMD and Intel are untested.
- The official Meta Quest Link / Air Link PC app must NOT be running (it uses the same ports).

## Install

1. Close SteamVR.
2. In PowerShell, in this folder: `.\install-driver.ps1` (registers the driver; `.\uninstall-driver.ps1` removes it).

## First pairing

1. On the headset: Settings, System, Quest Link, Air Link: turn it on (the PC will appear after the next step).
2. On the PC: `.\unlink.exe pair --driver-link`
3. On the headset choose this PC and compare the code on screen; confirm on both sides.

## Every time

1. `.\unlink.exe run --driver-link --show-tracking`
2. On the headset open Air Link and choose the PC. The first attempt often drops; attempt 2 or 3 works.
   If asked, compare the code and type `y` and Enter on the PC.
3. Start SteamVR (or it starts by itself). The SteamVR scene appears on the headset.

Add `--floor` (with `--driver-link`) to ask the headset for its floor height; the console prints a `Floor:` line with the result or says it is not available (untested). Add `--audio` to also play the PC's sound on the headset (untested; tell us if it crackles, lags or is silent).

Right Meta button: performance panel. Left three-lines button: SteamVR menu.

## Settings

`driver\unlink\resources\settings\default.vrsettings` (copy of values; edit, then restart SteamVR).
See the table in the project's `driver/README.md`: picture size, `fps`, `bitrate_mbps`, `min_qp`, prediction.
`unlink.exe run --refresh-hz 120` with `fps` 120 asks for 120 Hz (untested).

## What to report

- Does it connect, does head and controller tracking work, how does the picture look (blur, wobble when you move your head)?
- The numbers on the performance panel (frames per second, Mb/s, encode time).
- Errors printed by `unlink.exe`. The log lines starting with "Unlink" in SteamVR's `vrserver.txt`.
  Do not post pairing codes, addresses or your account names publicly.
