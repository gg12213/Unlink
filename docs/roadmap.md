# Roadmap and engineering notes

Status as of the first hardware runs: pairing, the SteamVR video path, head and controller
tracking, and a real game (Beat Saber) work on one Quest 3 over Wi-Fi. Everything below is what
stands between that and something that feels like a native PC link.

## Findings that shape the next steps

- **The official stream sends one video frame per picture.** In the official Air Link capture
  (a SteamVR launch, 1,697 pictures) every picture is a table record, a metadata record and
  exactly one video frame on `SLICE0`: no picture is split across frames or topics. Video frames
  have a median of about 125 KB, a 95th percentile near 170 KB and a maximum of 237,652 bytes,
  about 65 Mb/s at 72 pictures per second, comfortably under the 262,140-byte frame limit. An
  earlier version of these notes guessed that a larger picture would be split over `SLICE0` to
  `SLICE3` (ids 10 to 13); the capture gives no evidence for that, so no splitting is built. The
  class byte (`0x10` or `0x18`) only marks whether the payload is padded. Whether the official
  stack ever exceeds one frame at its 200 Mb/s setting is unknown: the capture does not reach it.
- **Second capture, official client at 5408x2912, 120 fps, 200 Mb/s then dynamic bit rate**
  (3,143 pictures): still one video frame per picture on `SLICE0` (one picture in 3,143 had two
  frames, a 120-byte and a 2-KB one); the largest picture was 163,856 bytes and the median about
  99 KB (about 107 Mb/s at 120 pictures per second in the dynamic half). The mesh frames have the
  same layout and grid as ours; only the size words differ (the header names 4096x2208 and
  5440x2976 where we repeat one pair). The biggest visible gap is resolution: we render 1920x1088
  in total (960x1088 per eye) against about eight times as many pixels officially.
- **Why our pictures are poor.** We send all-intra pictures, and intra pictures at this size are far
  less efficient than the predicted pictures the official stream evidently uses (its sizes are
  uniform, which is what constant-bit-rate predicted coding looks like). One frame can carry about
  151 Mb/s at 72 pictures per second, so predicted pictures at 100 to 140 Mb/s fit without any
  splitting, while 200 Mb/s needs a way to send more than 262,140 bytes that nothing here has
  verified.
- **Predicted pictures are unverified.** Intra-only streams are what has been seen working. Each
  frame-type flag in the 200-byte metadata record, and what the headset does with P pictures, has
  to be checked on hardware. P pictures are several times more efficient than intra at the same
  quality. The driver setting `intra_only` and the in-order, never-repeat feed already exist.
- **The headset's floor and boundary are not known.** Poses arrive relative to an eye-level origin,
  so the driver adds `floor_offset_m`. Whether the headset sends its floor level or boundary at all
  is unknown (unidentified topic frames appear once at startup). Finding out means decoding that
  traffic or studying Meta's own SteamVR driver.
- **Left menu button bit** is unconfirmed. The driver logs button-bit changes to SteamVR's
  `vrserver` log for this.

## How a mature open-source streamer does it (ALVR, studied for ideas only)

Notes from reading the Windows driver source of ALVR; none of its code is used here.

- **Encoder:** NVENC directly (not through Media Foundation), a selectable quality preset (P1 to
  P7), CBR or VBR, a video buffer sized to about 1.1 frames so no frame is much bigger than the
  average, an infinite GOP with an IDR inserted only on request or loss, and optional intra refresh
  (spreads the keyframe cost across pictures). AMD and software paths exist too.
- **Recovery:** a scheduler inserts an IDR when the client reports loss, with a minimum interval so
  it cannot storm. Ours: the feed clears its queue and requests a keyframe.
- **Render pose:** the driver keeps a history of recent head poses and, for each submitted frame,
  finds the one that matches the pose the compositor rendered with, then sends that exact pose with
  the frame so the headset reprojects precisely. We echo the newest pose instead, which adds error
  proportional to latency.
- **Prediction:** poses carry a target time and velocities from the headset; the server predicts to
  that target so SteamVR extrapolates very little. We estimate velocities ourselves from samples,
  which is why prediction is noisy and exposed as settings.
- **Bitrate:** an adaptive bitrate controller steers the encoder from measured network and decode
  feedback instead of a fixed rate. We use a fixed rate.
- **Foveated encoding** (spending bits near the centre of each eye) reduces bandwidth with little
  visible loss. Not started here.

## Done and not done

| area | state |
| --- | --- |
| Reduce latency: TCP no-delay on headset sockets, picture sent within about a millisecond of arrival | done, not measured |
| Start without `--address` (picked from the default route) | done |
| Splitting a picture over several frames or topics | not built: the official capture never does it |
| Predicted pictures (the real route to better quality) | plumbing and driver settings done; needs a hardware test |
| Pose history for the render pose | not started |
| Adaptive bitrate | not started |
| Real floor and boundary | unknown whether the headset sends it |
| Haptics to the headset | built (topic 0x07, `unlink-proto::haptics`): the server forwards the newest request per hand, then a stop after its duration. Unit tested; the prototype's 0.6 s, 120 Hz event made both controllers vibrate on one Quest 3, this code is not yet tried on a headset |
| PC audio to the headset | built behind `--audio` (Windows): a virtual USB headset, see Audio below. Verified against Windows without a headset; the headset side played a test beep on a Quest; the two have not been heard together yet |
| Headset microphone to the PC | built behind `--audio` (Windows): the microphone endpoint of the same USB device. Verified against Windows with a test tone, not yet with a Quest |
| USB cable link | not started; Air Link is the target for now |
| Linux and Arch | server builds and runs; pairing from the headset failed in one test; no driver |
| Release packaging and installer | not started |

## Audio

Windows: a user-mode USB/IP server on 127.0.0.1 exposes one USB Audio Class 1.0 device (48 kHz
16-bit, stereo out and mono in), attached with [usbip-win2](https://github.com/vadimgrn/usbip-win2)
while a headset is connected, so Windows loads its built-in `usbaudio.sys`. Use usbip-win2 0.9.8.0
or newer: older releases can bluescreen with audio devices (upstream issue 181). Test it without a
headset with `unlink usb-audio --tone`.

Verified on one Windows 11 PC with usbip-win2 0.9.8.1 (Secure Boot off): both endpoints appear,
tones pass both ways, default devices are taken and restored, and killing the server removes the
device and restores the defaults. Not verified: Secure Boot on, long sessions, other PCs.

Before a release: register a USB product id (the current one is a pid.codes test id).

Linux: a `pactl` virtual sink and source are written but have never been run.

## Motion smoothing

SteamVR's own motion smoothing is a SteamVR setting that works with any headset, and SteamVR
already initialises it with our driver. The headset also reprojects each picture to the newest head
pose using the render pose we send. Neither is something the driver adds.

## Refresh rate (120 Hz)

The raw `OK` message carries the display refresh rate (see `docs/protocol/12-stream-settings.md`).
`unlink run --refresh-hz 72|80|90|120` now sends it (default 72), and the driver's `fps` setting
sets `Prop_DisplayFrequency_Float`. Set both to the same value, for example `--refresh-hz 120`
with `fps` 120. Unverified on a headset: whether the headset switches to the rate, and whether
the encoder keeps up (the performance panel's "Encode time" must stay under the frame time).

## Latency and codec notes

- **Timing:** every picture from the driver is timed (driver copy, encoder wait, encode, send; server queue and write). The console prints p50/p95 every ten seconds and the performance panel shows them (see `docs/driver-link.md`). Read these before changing anything to fix lag. Verified with unit and loopback tests only; no headset run yet.
- **Events, not polling:** the driver feed wakes the session loop when a picture is queued, so a picture waits for no timer (an idle stream keeps a 20 ms watchdog only).
- **AV1:** not available on this project's current hardware path. Hardware AV1 encode needs an NVIDIA RTX 40 series (Ada) or AMD RX 7000 series GPU; an RTX 3060 (Ampere) has none, and a software AV1 encoder cannot hold low latency at VR sizes. Nothing in the captures shows Air Link negotiating AV1 (the official plugin logs \"HEVC\"), so the headset side is unknown too. Keep HEVC; revisit if the codec field in the session setup is decoded.
- **Size and bit rate:** the driver defaults to predicted pictures (`intra_only` 0) at 1920x2080 per eye. The one verified hard limit is a single slice frame of 262,140 bytes per picture, so the average is capped at 0.6 of that (88 Mb/s at 72 pictures per second) and `driver/src/video/rate_control.h` steers the bit rate between pictures. Measured with `encoder_probe` on one NVIDIA GPU at 3840x2080: on 240 pictures with hard scene cuts, 3 were over the limit instead of 30 (largest 361 KB instead of 1.43 MB); on steady detail none were, at a 153 KB median. Two causes of the old overshoots: the rate-control buffer was given in bits where Media Foundation takes bytes (8x too large), and the transform ignores a `MinQP` changed mid-stream. Not yet judged on a headset.
- **What the official 120 Hz capture shows about slicing** (`official_airlink_quality_01`, the PC-to-headset direction, reassembled and walked frame by frame): 3,143 pictures, every one a table record, a metadata record and exactly one video frame on `SLICE0` (the first also has a parameter-set frame). No frame ever appears on `SLICE1` to `SLICE3`. Picture sizes ramp from 2 KB (a dark first frame) to a mean near 115 KB (about 110 Mb/s) over 26 s, with a maximum of 163,856 bytes and no periodic spikes, so the official stream stays inside one frame at its 200 Mb/s setting by rate control, not by splitting. Whether the headset accepts `numSlices` above 1 cannot be learned from any capture here; every capture uses one slice. Splitting is therefore not built; it would be a blind experiment.
