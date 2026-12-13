# Roadmap and engineering notes

Status as of the first hardware runs: pairing, the SteamVR video path, head and controller
tracking, and a real game (Beat Saber) work on one Quest 3 over Wi-Fi. Everything below is what
stands between that and something that feels like a native PC link.

## Findings that shape the next steps

- **Official streams are multi-slice.** The headset's video topics are `SLICE0` to `SLICE3`
  (ids 10 to 13). In an official Air Link capture the PC sent about 5,000 slice frames with about
  193 MB of payload (an average near 38 KB). A frame on one topic is limited to 262,140 bytes
  (65,535 words), so a large picture is most likely split into up to four HEVC slices, one per
  topic. We only use `SLICE0`, which is why every picture has to fit in 262 KB and why quality is
  poor: all-intra pictures at that size cap the useful bitrate far below the encoder's setting.
  This is the single biggest quality lever. It needs the per-slice metadata worked out and a
  hardware test.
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
| Multi-slice (four topics) | researched only |
| Predicted pictures | plumbing done, headset behaviour unverified |
| Pose history for the render pose | not started |
| Adaptive bitrate | not started |
| Real floor and boundary | unknown whether the headset sends it |
| Haptics to the headset | server receives them; headset wire format not built |
| PC audio (WASAPI loopback) and microphone (virtual cable) | idea only; see below |
| USB cable link | not started; Air Link is the target for now |
| Linux and Arch | server builds and runs; pairing from the headset failed in one test; no driver |
| Release packaging and installer | not started |

## Audio idea (not started)

Safe Rust through `cpal`: WASAPI loopback for PC output on Windows, a `pactl` virtual sink on
Linux; the headset microphone to an existing signed virtual cable on Windows or a `pactl` virtual
source on Linux. No driver signing needed.

## Motion smoothing

SteamVR's own motion smoothing is a SteamVR setting that works with any headset, and SteamVR
already initialises it with our driver. The headset also reprojects each picture to the newest head
pose using the render pose we send. Neither is something the driver adds.
