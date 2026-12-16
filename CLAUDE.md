# CLAUDE.md

Unlink is an open-source PC server for Meta Quest wireless PC VR, written in Rust,
with a SteamVR (OpenVR) driver to follow. **Everything in this repository is public.**

## Privacy rules (non-negotiable)

Never put any of these in files, commits, persistent logs, CI artifacts or releases:
personal names or fragments, hostnames, personal emails, account-specific paths,
private network details (addresses, SSIDs), credentials, pairing material, packet
captures, certificates or keys. Use environment variables for account-specific paths.

- A pairing code may be shown on screen for confirmation. It must never be written to a
  log or a file. Types holding secrets (`ConfirmationCode`, `SliceKey`) redact `Debug`.
- Pairing credentials belong in per-user OS secret storage (DPAPI on Windows, Secret
  Service on Linux, a documented access-controlled fallback for headless use), never in
  the repo. If secure storage is unavailable, fail clearly.
- Logs go to stderr only, at a user-controlled verbosity. Error values carry sizes and
  field names, never payload bytes.
- Before committing, scan the diff for the items above. Commit identity must be a
  GitHub noreply address.
- Do not bundle proprietary controller models or other assets with unclear rights.

## Reference prototype

The experimental prototype checkout (Python server + C++ driver; its location is given by the maintainer, not recorded here) is a **read-only** reference. Do not
modify it and do not assume anything is production-ready because it worked once. Port
behavior only after re-deriving it with tests. Its `docs/protocol/14-production-handoff.md`
holds the requirements and known gaps; read other protocol notes only when the current
milestone needs them. Docs in `docs/` here are the public sanitized subset.

## Layout

- `crates/unlink-proto`: pure, I/O-free wire codecs (transport frames, encrypted slice
  envelope, control-message prefix, confirmation-code math). No sockets, clocks or logging.
- `crates/unlink-tls`: sans-IO TLS 1.2 server for the pairing channel (no sockets or files; entropy injected).
- `crates/unlink-server`: the `unlink` CLI. Unimplemented commands exit 3 with an
  explicit error; they must never print success.
- `docs/roadmap.md`: engineering notes and what is next.
- `driver/`: the C++ SteamVR (OpenVR) driver; see `driver/README.md`. Built on Windows by `scripts/build-driver.ps1` and the `driver` CI job.

## Production requirements (from the handoff)

- CLI-only for the server. Finish the Rust server before the SteamVR driver.
- Explicit states for discovery, pairing, connecting, streaming, disconnect and reconnect,
  with timeouts, bounded backoff, cancellation, and exactly-once resource cleanup. Reject
  stale-session packets. Do not treat every stream timeout as a certificate fault.
- Pairing must persist across restarts; provide `forget`. Preserve the handshake ordering
  proven by tests, not assumed.
- Frame payloads are limited to 65535 four-byte words; 200 Mb/s video needs real
  multi-slice/fragmentation work validated on hardware. Do not claim FPS, bitrate or
  encoder support without measurement.
- Windows and Arch Linux are both targets. CI cannot claim Quest, GPU or SteamVR coverage.

## Working rules

- Verify before claiming: no Quest/GPU/SteamVR success without an actual test. State
  what was run, what passed, what remains, and what needs real hardware.
- Each protocol module documents its source note and verification status; keep that true.
- Tests are deterministic: fakes for network and clock; no live devices, no private captures.
- Gate: `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`,
  `cargo test --workspace`. `unsafe` is forbidden workspace-wide.
- Commit tested, reviewed work in focused milestones. Push only reviewed commits.

## Status

Milestone 1 (done): CLI skeleton and the transport/slice/control/pairing-code codecs.
Milestone 2 (done): single-segment Cap'n Proto reader/builder and typed pairing messages (no `InviteOk`: it needs a captured template; see `pairing.rs`).
Milestone 3 (done): mDNS codec (`unlink-proto::mdns`), the PC-side Air Link advertisement responder, and `unlink advertise` (diagnostic; the PC advertises, headsets do not, so `devices` stays unimplemented).
Milestone 4 (done): pure pairing state machine (`pairing_machine.rs`): injected clock, per-stage timeouts, terminal-state idempotence, certificate-mismatch vs timeout distinction. Gating (Pairing withheld until the PC user confirms) matches the user-reported official behaviour: sending it early made the headset show its confirm button without PC confirmation. A live run with the corrected Pairing bytes is still needed.
Milestone 5 (done): trust record + credential store (`trust.rs`): OS storage via `keyring` (Windows Credential Manager verified by an ignored real-store test; Linux Secret Service untested), opt-in unencrypted 0600 file fallback (`UNLINK_STORE=file`, Unix, untested here), `unlink status` / `unlink forget`.
Milestone 6 (done): `unlink-tls`, a sans-IO TLS 1.2 server for the one suite the headset uses (RSA-AES256-GCM-SHA384, EMS mandatory, client cert verified, TOFU fingerprint). Verified against `openssl s_client` (skipped if OpenSSL is absent), not a headset. Split-socket routing and the exact official ServerHello/CertificateRequest bytes (sigalgs, ticket) are unverified.
Milestone 7 (done): hand-assembled v1 `CN=localhost` certificate (OpenSSL confirms Version 1, no extensions; handshake works with it) and `identity.rs` (server key in its own protected-storage slot, cert regenerated from it, corrupt key never silently replaced).
Milestone 8 (done): `ControlStream`, sans-IO `pairing_driver` (TLS + framing + state machine), pure `correlator`, `listener` (threads, one pairing at a time), and `unlink pair`. Verified end to end with a real OpenSSL client behind a split-socket relay (`tests/split_relay.rs`). `InviteOk` was not yet encodable then (see Milestone 10). Windows quirk found: sockets accepted from a non-blocking listener inherit non-blocking mode.
Milestone 9 (done): CI in `.github/workflows` (pinned by SHA, read-only token): privacy scan (`scripts/privacy-scan.sh`), fmt/clippy/test on Ubuntu and Windows, tests in a digest-pinned Arch container, `cargo deny` (`deny.toml`: licenses, advisories, sources). Manual `package.yml` builds with path remapping and rescans output. `cargo deny` was run locally and passes; the workflows themselves have NOT yet run on GitHub (YAML unvalidated by a runner).
Milestone 10 (done): template-free `InviteOk` (`pairing::build_invite_ok`, data15/ptr4: sessionType, sessionId, SHA-256 commitment, a 5-element u16 list and one u32 flag word whose meanings are unknown and sent as observed). Output was checked byte-identical against the prototype's reference message locally; no captured bytes are in the repo. `unlink pair` can now complete against the simulated headset; whether a real headset accepts it is unverified.
Hardware (one headset, Windows, Credential Manager): `unlink pair` completed end to end with the code confirmed on both sides and the trust record stored. Fixes found only on hardware: wrapper length low-2-bit flags, ignoring wrapper flag bits, the Pairing marker field. Untested: Linux, other headsets, re-pairing, `forget` after a real pair, reconnect. After pairing the headset opens a streaming control connection to the launch port and ends the session if nothing serves it (expected for now).
Milestone 11 (in progress): raw launch connection (`unlink-proto::{builtin,launch}`, `control_session`, `launch_io`): after pairing, `unlink pair` keeps a launch listener (`--launch-port`, default 52161) and runs the built-in handshake (OK, CodeGeneration, Pairing, Echo), then counts topic frames. Verified with a simulated headset over loopback only; first hardware run pending. Correction: the control header's second u16 is the frame length in words, not a per-type channel id. No topic replies (RUNTIMEIPC, pose, audio), so a headset will still not start streaming.
After a hardware run showed the headset closing its pairing session 24 ms after ProcessRecovered and then not offering Launch, `unlink pair` now keeps the pairing sockets open while the launch listener runs Hardware: with that change Launch became available, and the headset opened both launch sockets and completed the raw handshake to `established` (Echo exchanged repeatedly). Topic frames then arrive with no replies yet.
Milestone 12 (in progress): `unlink-proto::ripc` and the control session now send the AUDIOCONTROL startup frames and the RUNTIMEIPC offer after the handshake, and confirm once the headset's offer arrives (capability ids intersected). Unit and loopback tests only; hardware: the headset accepted it (both offers exchanged, confirmation sent, session stayed up with tracking traffic flowing; the session's eventual end and the on-headset display were not observed). The meanings of the observed constants are unknown. No video yet.
Milestone 13 (in progress): still-image video. `unlink-proto::media` derives the media key (first 16 base64 characters of the streaming secret), splits an Annex B HEVC file, builds the 200-byte slice metadata record and seals the chunks as SLICE0 frames; output was checked byte-identical to the prototype locally (nothing committed). The control session now measures the headset clock offset from Echo replies and, with `unlink pair --test-image <file.hevc>`, sends one still image 2 s after the RUNTIMEIPC confirmation. Unit tests only; whether the headset shows it is unverified. The key depends on the pairing in the same run, so streaming after a reconnect still needs the secret persisted or re-derived. No encoder, no continuous frames.
Hardware: a single still image was sent and the session stayed up, but the headset showed nothing (it stayed on its loading screen); the prototype's visible probes also send a rectification mesh on topic 0x04 and then keep repeating frames, so the session now does the same (mesh checked byte-identical to the prototype locally; repeated video-only frames at 15/s, naming the mesh from the 16th). Hardware: the test image (a still HEVC picture from a file) is now visible on the headset. This verifies the media key, slice envelope, metadata record, mesh and clock offset for one headset; it is not live video: no encoder, no head tracking, no measured frame rate, bitrate or latency.
Next: hardware run of the repeating image, then an encoder, reconnect/backoff, `unlink run`.
Milestone 14 (in progress): `unlink run` and the supervisor (`supervisor.rs`, pure bounded backoff 1 s doubling to 30 s, reset by a served session, give-up after 10 consecutive failures, Ctrl-C at any point). `run` needs a stored pairing, requires the headset certificate to match it (a mismatch is fatal, not retried, and says to `forget` and re-pair), confirms the code on the PC automatically because the certificate is already trusted, then serves the launch connection. Each attempt performs a fresh pairing handshake with a fresh streaming secret and media key, so the key no longer has to be persisted; whether a paired headset can skip that handshake is not established. Socket ids are now unique per process so late events from an earlier attempt cannot match a newer socket. Unit tests (supervisor policy) only; `run` has not been tried on hardware, and re-pairing over an existing pairing is untested.
Milestone 15 (in progress): tracking decode (`unlink-proto::tracking`): two-frame topic message reassembly, head and controller poses (topic 0x22) and controller input (topic 0x23), ported from the prototype notes and covered by unit tests built from hand-assembled Cap'n Proto segments. The session keeps the latest poses and reports button changes as raw press/touch bits; `--show-tracking` on `pair`/`run` prints them (head once a second, buttons on change). Trigger/grip are inverted on the wire (1.0 = released), per the prototype. Not yet checked against a headset by this code. The menu and Meta/system buttons are unmapped: run with `--show-tracking`, press them and read the bits to find out.
Milestone 16 (in progress): a live video source. `control_session::{Media, Video}` let the session poll a frame source (new picture when available, else repeat) at a configurable frame rate; `encoder.rs` runs a generated moving test pattern through an external `ffmpeg` (`unlink pair|run --test-pattern [--codec hevc_nvenc|libx265|...] [--bitrate-mbps N] [--fps N] [--ffmpeg PATH]`), intra-only, with packet sizes from `framecrc` on stderr. `unsafe` is forbidden, so GPU encoders are used through ffmpeg, not in process. Tests: pure pieces, a session test with a fake source, and an ignored test that ran both `libx265` and `hevc_nvenc` locally and got decodable-looking pictures with parameter sets. Not yet shown on the headset; no frame rate, bit rate or latency measured; frames are one slice, so large frames are not split.
Hardware (Milestones 15 and 16): the live ffmpeg `hevc_nvenc` test pattern is visible on the headset; head pose and controller touch/press changes decode from real traffic (head position and orientation changed as the headset moved; touch bits appeared on both hands; no press bits seen yet). The picture was head-locked, as expected without a pose in the frame metadata. Frames now carry the latest head pose in the metadata (orientation, position and pose time at bytes 20 to 56, as in the prototype); on hardware the picture then stayed fixed in space as the head moved (one headset).
Milestone 17 (in progress): audio topic (`unlink-proto::audio`): playback blocks (48 kHz stereo f32, 10 ms, the two-frame envelope with a one-data-word/byte-list segment), a 440 Hz test tone, and microphone decoding (mono signed 16-bit). `--test-tone` plays the quiet tone after startup (works with or without video); `--show-tracking` also prints the microphone peak once a second. Layout checked against the prototype's notes and unit tests; the prototype's tone was heard once on a Quest 3, but this implementation has not been heard or measured, and application audio capture, the microphone path to the PC, and audio control messages are not built.
PC audio (after Milestone 17): `unlink run --audio` captures the default output device (`audio_capture.rs`, `cpal` WASAPI loopback, Windows only) and the session sends it as the same 10 ms blocks; channel mix, resampling and the block queue are unit tested and capture starts on one PC, but it has never been heard on a headset.
Floor (after Milestone 17): `unlink-proto::{boundary,ripc_call}` and `--floor` (with `--driver-link`): about a second after RUNTIMEIPC is confirmed the server sends the official client's start burst (bind, two lookups, a stamp) and a call for the play-area boundary, reads the boundary polygon in the answer and gives the driver its constant height as the floor (`Floor` link message, `floor_from_headset` driver setting). Built from the byte layouts in `docs/protocol/12-stream-settings.md` (fourth and fifth pass) and unit tested, including a session test with a simulated headset; it has never been tried on a headset, so whether the headset answers an unsolicited call is unknown. If it does not answer within 10 s the fixed `floor_offset_m` stays.
Milestone 18 (in progress): the driver link, `docs/driver-link.md` (decision: the SteamVR driver captures and encodes on the GPU and sends finished HEVC access units; the server stays safe Rust). `unlink-proto::driver_link` is the length-prefixed codec with golden vectors; `driver_link_io` is the loopback listener (per-run token in a per-user file, one driver at a time, bounded queues); `driver_feed` turns driver frames into the session's live source (latest wins, render pose and picture size carried through) and sends throttled tracking snapshots (at most every 4 ms, with sample age) and state back; `--driver-link` on `pair`/`run` enables it. Tested with fake drivers over loopback only: no real driver exists yet. Haptics: the pump queues them and the session sends them on topic 0x07 (`unlink-proto::haptics`; unit tested, the prototype's event vibrated both controllers on one Quest 3, this code not yet tried on a headset). Not done: `KeyframeRequest` is never sent, frames are still polled at a fixed rate instead of sent on arrival, the mesh/size path is verified only at 1920x1088.
Milestone 19 (in progress): the C++ SteamVR driver skeleton in `driver/` (`driver/README.md`). The link codec and socket client (`driver/src/link/`) are checked against the golden vectors and against the real Rust listener (`tests/cpp_interop.rs`, opt-in); the pose and button mapping is unit tested; the OpenVR provider, HMD, controllers, input components, haptic forwarding and the virtual display (GPU copy ring, frame pacing) compile. The driver registers only when a server's token file exists. Encoding uses the Windows hardware HEVC encoder (Media Foundation; NVENC on NVIDIA), checked only by `driver/tests/encoder_probe.cpp` on one NVIDIA GPU (120 frames, forced keyframes, output decodes with ffmpeg; largest frame 199 KB against the 262,140-byte single-slice limit). Not done: no software or other-vendor encoder test, never loaded by SteamVR, never run on a headset; display geometry is a placeholder; the head pose echoed per frame is the newest published one, not a measured render pose. `scripts/build-driver.ps1` builds and tests it (Windows with Visual Studio); CI builds it and runs its unit tests and the interop test (`driver` job; the workflow has not yet run on GitHub). Hardware (second run): pictures reached the headset as a stuck grey frame because the feed dropped every non-keyframe and the session repeated the one it had; the feed now queues pictures in order (the session sends each once, never repeats) and the driver encodes every picture as a keyframe (`intra_only`), since the metadata flags for predicted pictures are unverified. Hardware (first run): the headset session and tracking worked, but the first picture over 262,140 bytes ended the session; the session now skips such a picture (and the driver feed asks for a new keyframe) instead of failing. Pictures that large are still not sent: splitting one picture across slice frames is unverified.

## Release requirements (before v1.0)

- **Steam audio drivers pre-flight.** `--audio` on Windows uses "Steam Streaming Speakers" and
  "Steam Streaming Microphone", which Windows only has after the user has run Steam Link, Remote
  Play or SteamVR. Before v1.0 add a setup step that (1) checks both devices are registered and
  (2) if either is missing, finds Valve's signed driver packages in the user's Steam installation
  (zipped inside `Steam\bin\drivers.exe` on the one PC checked) and installs them with `pnputil /add-driver ...
  /install` under UAC elevation, or tells the user what to do if Steam is not installed. Do not
  ship v1.0 without it.
