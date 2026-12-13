# Unlink SteamVR driver (C++)

The OpenVR side of Unlink. It owns the SteamVR device model (headset, two controllers, input
components, haptics, a virtual display) and talks to the Rust server over the loopback driver
link described in [`docs/driver-link.md`](../docs/driver-link.md). It has no network protocol of
its own: pairing, the headset session, encryption and tracking decode all live in the server.

## Status

Builds, and its pure parts are tested. **It has not been loaded by SteamVR with this code and has
never run against a headset.**

| piece | state |
|---|---|
| `link/link_codec.h`: wire codec | tested against the golden vectors in `docs/driver-link.md` |
| `link/link_client.*`: socket client | tested against the real Rust listener (`tests/interop_client.cpp` with `crates/unlink-server/tests/cpp_interop.rs`) |
| `device/pose_math.h`: pose and button mapping | unit tested |
| `driver.cpp`: provider, HMD, controllers, display redirect | compiles; not run in SteamVR |
| `video/virtual_display.*`: capture ring, pacing, frame send | compiles; not run |
| `video/frame_encoder.*`, `video/mf_encoder.cpp`: GPU encoder (Media Foundation hardware HEVC; NVENC on NVIDIA) | `tests/encoder_probe.cpp` encoded 120 frames on one NVIDIA GPU, forced keyframes worked, output decodes with ffmpeg; not run inside SteamVR, other GPU vendors untested |

Known gaps:

- The encoder uses the Windows hardware HEVC encoder (NVIDIA, AMD and Intel expose one) and has no software fallback; only NVIDIA was tried. Frames are single-slice, so a frame over 262,140 bytes cannot be sent yet: the probe's largest 1080-line frame at 100 Mb/s was about 199 KB, but a larger keyframe could exceed the limit.
- SteamVR does not say which head pose a `Present()` used; the driver echoes the newest pose it
  published. Measure on hardware.
- Display geometry (resolution, field of view, no distortion) is a placeholder, not calibrated.
- Haptics are forwarded to the server, which does not yet send them to the headset.
- The Meta button is intentionally not exposed to SteamVR; the left menu button is a candidate
  bit that has not been confirmed on hardware.
- Windows only. A Linux driver (VA-API, Vulkan capture) is future work.

## Build

Needs Windows with Visual Studio (C++ workload). From the repository root:

```powershell
pwsh scripts/build-driver.ps1                       # build and run the unit tests
pwsh scripts/build-driver.ps1 -Install <dir>        # also lay out <dir>/unlink for SteamVR
```

Interop with the real server (opt-in, needs the built `interop_client.exe`):

```powershell
$env:UNLINK_CPP_INTEROP_EXE = "<build dir>\interop_client.exe"
cargo test -p unlink-server --test cpp_interop -- --ignored
```

## Use

Registering a driver changes your SteamVR configuration, so do it yourself:
`vrpathreg adddriver <dir>/unlink` (and `removedriver` to undo). The driver stays idle unless an
Unlink server is running, so it will not take over SteamVR when you use another headset. Start
the server with `unlink run --driver-link`, then SteamVR.

The OpenVR header is from Valve's OpenVR SDK (BSD 3-clause); see `LICENSE.openvr`.
