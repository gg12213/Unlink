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

On one Quest 3 and a Windows PC, the Rust server has paired with the headset (the code is confirmed on both sides and the trust is stored), accepted its streaming session, shown a generated test picture, tracked head and controller movement, and kept the picture fixed in space as the head moved. The prototype has also streamed a SteamVR scene at roughly 72 frames per second; the Rust path has **not** yet done that.

| Area | Current state |
| --- | --- |
| **Pairing** | Works on one Quest 3 on Windows; stored in the Windows credential store. Re-pairing, `forget` after a real pair, and reconnect are untested. **Linux (Arch-based):** the server starts, but pairing from the headset did not work in a first test; not investigated yet. |
| **Session and tracking** | Launch connection, capability exchange, head and controller poses and button changes decode from real traffic. The Meta and menu buttons are not mapped yet. |
| **Video** | A test pattern encoded with ffmpeg reaches the headset. The SteamVR driver can encode on the GPU (Windows hardware HEVC encoder, checked with a standalone probe on one NVIDIA card); this has not yet run inside SteamVR or reached a headset. Frames over about 262 KB are not supported yet. No frame rate, bitrate or latency measured. |
| **SteamVR driver** | A C++ driver exists (headset, controllers, input, haptic forwarding, a virtual display) and builds and passes its tests in CI. It has **never been loaded by SteamVR**; display geometry and floor/boundary offsets are placeholders. |
| **Audio** | A test tone and a microphone level meter only. PC audio and the headset microphone are not connected. |
| **Haptics** | Forwarded from the driver to the server; not yet sent to the headset. |
| **Compatibility** | One Quest 3, Windows 11, one NVIDIA GPU. Everything else is unverified. |

## What's next

- **First end-to-end run:** load the driver in SteamVR, connect the headset through the Rust server, and measure frame rate, bitrate and latency.
- **Make the stream feel good:** large frames and multi-slice sending, frame pacing from the driver, accurate headset calibration, floor and boundary alignment.
- **Make the controllers useful:** buttons, thumbsticks and haptics to the headset.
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

<div align="center">
  <img alt="Unlink logo" src="assets/Logo.png" width="100">
</div>
