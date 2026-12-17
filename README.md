<div align="center">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/WideLogoLight.png">
  <source media="(prefers-color-scheme: light)" srcset="assets/WideLogoDark.png">
  <img alt="Unlink logo" src="assets/WideLogoDark.png" width="400">
</picture>
<hr>

### Your Quest. Your PC. An open source way to connect them.

An independent, open source reimplementation of the PC server of **Meta Quest Air Link**.

![Status: experimental](https://img.shields.io/badge/status-early%20prototype-f59e0b?style=flat-square)
![Quest 3: tested](https://img.shields.io/badge/Quest%203-tested-7c3aed?style=flat-square)
![Windows: prototype](https://img.shields.io/badge/Windows-prototype-0078d4?style=flat-square)
[![License: MIT](https://img.shields.io/badge/license-MIT-22c55e?style=flat-square)](LICENSE)

[The idea](#the-idea) · [Where things are](#where-things-are) · [Roadmap](#whats-next) · [Get involved](#get-involved)

</div>


## The idea

We want to make the Quest's native wireless PC VR connection something the community can understand, build on, and improve. Unlink is being built from the ground up to speak the Air Link protocol on the PC and connect the headset to SteamVR.

The long-term plan is a **Rust server** with an **OpenVR driver**. Right now, the working research prototype is mostly Python, with an experimental C++ SteamVR driver.

```mermaid
flowchart LR
    A[Quest Headset] <-->|Air Link Protocol| B[Unlink Server]
    B <-->|IPC| C[OpenVR Driver]
    C <--> D[SteamVR]
```


## Where things are

**This is real, but it is very early.** Unlink is not ready to replace your everyday VR setup, and there is no supported release or installation guide yet.

There are two code bases. The **Rust server** (`crates/`, a command-line program) is the production path. The Python prototype that proved the protocol is not in this repository.

On one Quest 3 and a Windows PC, the Rust server pairs with the headset, serves its streaming session, receives head and controller tracking, and streams a live SteamVR picture to it through the C++ driver; a real game (Beat Saber) has been played that way, with working controllers and the SteamVR menu. It is early: quality, latency and frame rate are still being tuned, and most things below are checked on one headset and one PC only.

| Area | Current state |
| --- | --- |
| **Pairing** | Works on one Quest 3 on Windows; stored in the Windows credential store. The headset does not present one stable certificate, so each launch asks you to confirm the on-screen code. **Linux (Arch-based):** the server starts, but pairing from the headset did not work in a first test; not investigated yet. |
| **Session and tracking** | Launch connection, capability exchange, head and controller poses, buttons, thumbsticks and triggers work from real traffic. The left menu button opens the SteamVR dashboard; the right Meta button shows a performance panel in VR. |
| **Video** | The driver copies SteamVR's picture on the GPU and encodes HEVC with the Windows hardware encoder (NVIDIA tried). Pictures are one frame each, as in the official client; the encoder raises its quality floor automatically if a picture would not fit. Frame rate, bit rate and latency are measured live in the panel, not yet benchmarked. 120 Hz, resolutions near the official 5408x2912, and AMD or Intel encoders are untested. |
| **SteamVR driver** | A C++ driver (headset, controllers, input, haptic forwarding, virtual display, performance panel) loads in SteamVR and runs; it builds and passes its tests in CI (the workflow itself has not run on GitHub). Floor and boundary are a fixed offset, not read from the headset. Head prediction and pose handling are tunable in the driver settings. |
| **Audio** | A test tone and a microphone level meter only. PC audio and the headset microphone are not connected. |
| **Haptics** | Forwarded from the driver to the server; not yet sent to the headset. |
| **Compatibility** | One Quest 3, Windows 11, one NVIDIA GPU. Everything else is unverified. |

## What's next

- **Quality and feel:** resolution toward the official client's, 90 and 120 Hz, lower latency, a render-pose match that removes the remaining wobble, adaptive bit rate.
- **Understand the official client:** what its picture metadata and size fields mean (needs more captures and study), and how it reaches its 200 Mb/s setting.
- **Make the controllers complete:** haptics to the headset, hand tracking, floor and boundary from the headset.
- **Make connections stick:** persistent pairing, reconnects and useful error messages; find out why Linux pairing fails.
- **Audio:** capture PC audio and carry the headset microphone to the PC.
- **Get ready for real use:** other GPUs and headsets, an installer or release build, a setup guide.
## Get involved

**Human and AI-assisted contributors are welcome.** Whether you enjoy reverse engineering, Rust, VR, testing, documentation, or finding the bug everyone else missed, we'd love your help. Contributions should be reviewed and tested on real hardware, however they were made.

Found something interesting? [Open an issue](https://github.com/unlink-org/Unlink/issues). Please keep private keys, certificates, packet captures, and personal device identifiers out of public reports.

### AI Use

To be upfront about it, Unlink is researched and built with heavy assistance from **AI coding agents** (such as Codex and Claude). Because AI generated C++ and Rust code can contain hallucinations:
- **Tested on hardware:** Everything is verified against real personal Quest hardware.
- **Extra scrutiny is welcome:** If you spot an unverified offset or memory safety issue, please flag it in an issue or PR.

## License & Disclaimer

Unlink is available under the [MIT License](LICENSE).

**Disclaimer:**
- **Independent project:** Unlink is an independent, community-driven clean-room reimplementation and is not affiliated with, authorized, maintained, or endorsed by Meta Platforms, Inc. or Valve Corporation. All product names, trademarks, and registered trademarks are property of their respective owners.
- **Use at your own risk:** This is experimental, early-stage software that interacts with VR drivers and network protocols. It is provided "as is" without warranty of any kind—use it at your own risk.

## Build Instructions

### Prerequisites

* [Git](https://git-scm.com/)

* [rustup](https://rustup.rs/)

* [Visual Studio Community 2026 + Desktop Development with C++ workload](https://visualstudio.microsoft.com/vs/community/)
  
### Building Unlink

Open PowerShell, and copy and paste the following lines:

```powershell
cd ~
```

```powershell
git clone https://github.com/unlink-org/Unlink.git
```


Afterward, paste the following line:

```powershell
cd ~/Unlink
```

Now that you are in the directory of Unlink's source code, you can build it.

```powershell
cargo build --release -p unlink-server
```

Once it is built, you need to allow local scripts for the PowerShell session. 

```powershell
Set-ExecutionPolicy -Scope Process -ExecutionPolicy Bypass
```

After, you need to build the driver.

```powershell
./scripts/build-driver.ps1
```

From here, restart your PC.

Once restarted, reopen PowerShell, and use cd to get back to the directory.

```powershell
cd ~/Unlink
```

Make sure OVRServer_x64.exe and any other Meta/Oculus services are fully closed in Task Manager. Also make sure SteamVR is closed.

When starting for the FIRST time, run this:

```powershell
.\target\release\unlink.exe pair --driver-link
```

Any time after that when starting, run this:

```powershell
.\target\release\unlink.exe run --driver-link
```
- If any bugs or issues are encountered, please report them in the [issues](https://github.com/unlink-org/Unlink/issues)

<div align="center">
  <img alt="Unlink logo" src="assets/Logo.png" width="100">
</div>
