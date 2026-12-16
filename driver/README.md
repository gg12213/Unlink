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

- The encoder uses the Windows hardware HEVC encoder (NVIDIA, AMD and Intel expose one) and has no software fallback; only NVIDIA was tried. Frames are single-slice, so a frame over 262,140 bytes cannot be sent yet: the probe's largest 1080-line frame at 100 Mb/s was about 199 KB, but a larger keyframe could exceed the limit. The first SteamVR run produced keyframes of 514 to 524 KB, all skipped by the server. Codec properties only take effect when set before the media types, and a quantiser floor (`min_qp`, 36) now keeps even a worst-case noise picture at 238 KB in the probe (`PROBE_NOISE=1`); the cost is sharpness until a picture can span several frames.
- SteamVR does not say which head pose a `Present()` used; the driver echoes the newest pose it
  published. Measure on hardware.
- Display geometry (resolution, field of view, no distortion) is a placeholder, not calibrated.
- Haptics are forwarded to the server, which sends them to the headset (topic 0x07, newest request per hand, then a stop after the duration). Not yet tried on a headset with this code; legacy SteamVR pulses (zero amplitude in the prototype) may not vibrate.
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

## Settings

Edit `resources/settings/default.vrsettings` in the installed driver folder (restart SteamVR after).

| key | default | meaning |
|---|---|---|
| `floor_offset_m` | 1.6 | Height added to every pose until the headset reports where its floor is (or always, when `floor_from_headset` is 0). Set it to your eye height. |
| `floor_from_headset` | 1 | Use the floor height the headset reports at the start of a session instead of `floor_offset_m`. Needs the server's boundary request (`--floor`), which is not verified on a headset. |
| `controller_prediction_gain`, `head_prediction_gain` | 0.8, 0 | Scale on the velocities SteamVR extrapolates with. 0 turns prediction off. The head is 0 on purpose: SteamVR then renders with exactly a pose the driver published, which can be echoed back to the headset precisely (this is how ALVR keeps head tracking steady). A head gain above 0 makes the echoed pose approximate and the picture swim. |
| `velocity_smoothing` | 0.4 | 0.05 to 1: how fast the velocity estimate follows new samples (lower is smoother). |
| `pose_age_compensation` | 1.0 | 0 to 1: how much of a sample's age SteamVR is told to extrapolate over. |
| `intra_only` | 0 | 1: every picture a keyframe (the safe, low-quality mode that was verified first). 0: predicted pictures, far more efficient; this ran on the headset at 3840x2080 without being reported broken. |
| `min_qp` | 14 | Starting quality floor (lower is sharper, 0 to 51). A picture over the 255,000-byte limit raises it by 2 to 4 and rebuilds the encoder, so each scene settles at the lowest floor that fits; with `intra_only` 1 it is fixed (use 36). |
| `render_lead_ms` | 0 | Only used with a head gain above 0: moves the echoed pose ahead along the motion, like SteamVR's extrapolation. |
| `photon_latency_ms` | 25 | How long from SteamVR's display moment until light reaches your eyes (encode, network, headset decode). SteamVR moves the controllers forward by this much using their velocity. Controllers trailing behind your real hands: raise it (30, 35). Controllers overshooting or shaking when you stop: lower it (15, 10) or lower `controller_prediction_gain`. |
| `exact_pose` | 1 | Echo the head pose SteamVR reports the picture was rendered with (compositor frame timing), which is what keeps the world still when you move your head. 0 falls back to the estimate below. |
| `render_pose_age_ms` | -1 (automatic: one frame plus 4 ms) | How long before a picture reaches the driver SteamVR picked the head pose it rendered with (the app's render time plus the compositor). The echoed pose is the one published this long ago. If the world swims when you move your head, try 6, 8, 12, 14; the right value makes it hold still. |
| `fps`, `bitrate_mbps` | 72, 100 | Frame rate (also announced as the display refresh rate; match the server's `--refresh-hz`) and encoder bitrate. |
| `eye_width`, `eye_height` | 1920, 2080 | Picture size per eye (the stream is both eyes side by side). Rounded to 16. The headset's panel is 2064x2208 per eye; the official client at its highest setting sends about 2700x2900 per eye. Larger costs GPU time. |

The defaults are the quality settings. For the old safe low-resolution mode use `eye_width` 960, `eye_height` 1088, `intra_only` 1, `min_qp` 36.

The driver logs `Unlink input <hand> pressed=0x...` to SteamVR's `vrserver` log whenever a hand's
pressed bits change; use it to find a button's bit.

## First SteamVR load test

This is the first time the driver meets SteamVR, so expect problems. Registering a driver changes
your SteamVR configuration, so do it yourself and undo it afterwards.

1. Build the package: `pwsh scripts/build-driver.ps1 -Install target/driver-package`.
2. Pair once with `unlink pair` if you have not (a stored pairing is needed for `run`).
3. Start the server: `unlink run --driver-link --show-tracking`. It writes a small token file
   (per user, in `%LOCALAPPDATA%\Unlink`) that tells the driver a server exists.
4. Register: `vrpathreg adddriver <full path>\target\driver-package\unlink`
   (`vrpathreg` is in SteamVR's `bin\win64` folder). Undo with `vrpathreg removedriver <same path>`.
5. Start SteamVR and put the headset on. Look at SteamVR's `vrserver` log for lines from the
   driver, and at the server's stderr for the driver connecting and frames arriving.

What would count as success, in order: the driver loads (SteamVR lists a headset and two
controllers); the server reports a driver connected; frames arrive at the server; the headset
shows the SteamVR scene. Report which step stopped, and the first error line from each log.
Do not paste pairing codes or addresses from the logs into public issues.
Floor height and play-area offsets are expected to need manual adjustment.

The OpenVR header is from Valve's OpenVR SDK (BSD 3-clause); see `LICENSE.openvr`.

