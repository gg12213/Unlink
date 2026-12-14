# Unlink — Protocol 12: how the official client sets up refresh rate, resolution and bit rate

Scope: what the plaintext startup of the raw streaming connection says about frame rate,
picture size and bit rate, and what it does not. Source: a comparison of three official Air
Link sessions (two at the default 72 Hz, one at 120 Hz with a 5408x2912 encode size and a
200 Mb/s bit-rate setting) and the strings of the official PC plugin. No captured bytes are
stored here, only field layouts and small constants. Everything is research from captures,
not a hardware test of Unlink.

Confidence: **[V]** the value changes with the setting between captures; **[I]** inferred
from values, strings or structure; **[?]** unknown.

## Summary

| Setting | Where it travels | Evidence | State |
| --- | --- | --- | --- |
| Refresh rate (Hz) | PC `OK` on the raw connection, `u64` at data byte 16 | 72 in both default captures, 120 in the 120 Hz capture, nothing else in `OK` differs | **[V]** |
| Supported refresh rates | headset `Invite`: pointer 4, `List(UInt32)` | `[72, 80, 90, 120]`; its display-mode list also has 60 | **[V]** list, **[I]** meaning |
| Refresh rate echoed back | headset `Ack` (type 3): `u32` at data byte 0 of pointer 0 | 72 and 120 follow the `OK` | **[V]** |
| Encode size | not a message: the second size pair of the mesh header (topic `0x04`) and the HEVC parameter sets (encrypted) | pair B is 4128x2272 by default, 5440x2976 with a 5408x2912 setting: encode size plus (32, 64) | **[I]** |
| Bit rate (target, maximum, dynamic) | nowhere on the wire in plaintext | no PC-to-headset message changes between captures; strings show it is PC encoder configuration | **[I]** |
| Number of slices | not visible | one `SLICE0` frame per picture at 5408x2912 | **[V]** for that size |
| Picture metadata fields (200 bytes) | encrypted | needs the media key | **[?]** |

## Method

The captures are the prototype's `official_airlink_launch_01`, `launch_rollback_01` and
`quality_01` (the 120 Hz one). TCP streams were reassembled by sequence number. Two details
cost time and are worth knowing:

- The captures were taken with segment offload, so many data packets have an IP total
  length of 0. The payload length must then come from the captured length, or a 3.9 KB
  packet is cut short and reassembly stops at the first one.
- Keep-alive probes (one byte at sequence minus one) have to be ignored when reassembling.

Frames use the transport header `class | channel | words` described in `transport.rs`.
Startup on each raw connection is the built-in handshake (channel 1) followed by topic
frames.

## The raw handshake, field by field

### Headset `Invite` (type 1, root data 7 words, 13 pointers)

| Field | Observed | Notes |
| --- | --- | --- |
| u16 @0 | 3 | session type, copied back by the PC |
| u16 @2 | 1 | |
| u16 @4 | 47 (`0x2f`) | bit mask? the PC's `OK` carries 15 (`0x0f`) at the same offset: **[I]** the PC answers with the subset it uses |
| u64 @8 | 31 (`0x1f`) | bit mask? the `OK` carries 1 |
| u64 @16, @24 | differ per session | random-looking: a nonce and a session identifier; never log them |
| ptr 0 | the headset's serial number | private: never store it |
| ptr 3 | device description | see below |
| ptr 4 | `List(UInt32)` `[72, 80, 90, 120]` | refresh rates the link supports |
| ptr 5 | build name string | differs by firmware |
| ptr 6 | `List(UInt16)` `[1, 5, 6, 7, 9, 13, 14, 15, 19, 20]` | feature ids; the `OK` selects a subset (see ptr 1 below) |
| ptr 7 | UUID string | differs per session |
| ptr 8, 9, 10 | `[0, 2]`, `[1, 2]`, `[0, 1]` | small id lists, meaning unknown |

The device description (pointer 3 holds a struct with seven pointers; its first element is a
struct with 7 data words and 7 pointers) carries, for a Quest 3: a device name and
manufacturer string, a display mode list with five entries (60, 72, 80, 90, 120 Hz), two
six-word structs that look like per-eye lens or field-of-view parameters (float data), two
11-entry float tables (a distortion or gamma ramp, monotone from 1.0), and three structs of
three words each that hold sizes such as 6416x3432 and 3616x2016/2880/3516 and the sizes
4128x2208 and 4096x2240. A float `72.0` sits next to 2208, so the device description
probably names a default refresh rate and panel size. **[I]**: the values are identical
across all three captures, so none of them is the user's setting.

### PC `OK` (type 2, root data 15 words, 4 pointers)

Identical in all three captures except one field:

| Field | Observed | Notes |
| --- | --- | --- |
| u16 @0, @2, @4, @6 | 3, 1, 15, 1 | session type, version, feature mask, flag |
| u64 @8 | 1 | |
| **u64 @16** | **72, 72, 120** | **refresh rate in Hz [V]** |
| u64 @24 | 1 | |
| u16 @32, @34 | 1, 2 | |
| u32 @92 | 1 | |
| ptr 1 | `[1, 3, 2, 19, 7, 14, 15]` | features chosen from the headset's ptr 6 list |
| ptr 2 | text `TCP` | transport |
| ptr 3 | `[0, 2]` | |

`unlink-proto` already sends exactly this message but with the constant 72
(`launch::build_stream_ok`). That is the whole reason the headset never leaves 72 Hz.

### Headset `Ack` (type 3), the reply to `OK`

Root data 2 words, 2 pointers. Pointer 0 is a struct with one data word (a `u32` refresh
rate: 72 or 120, equal to the `OK`), pointer 0 of it a struct with two `f64` (0.65 and 0.60
at 72 Hz; 0.75 and 0.70 at 120 Hz), and pointer 1 of it a struct with one `u64` (123,875,920
at 72 Hz; 188,753,520 at 120 Hz). The two default captures agree exactly, so these are a
deterministic function of the refresh rate and the headset, not measurements of the
network. Pointer 1 of the root is `[1, 2]`.

I could not establish what the doubles and the `u64` mean. Both grow with the refresh rate,
the `u64` looks like a bit-per-second figure but is not the user's 200 Mb/s setting, and the
actual bit rate in the 120 Hz capture never reached it (below). **[?]** Treat as read-only
diagnostics: log them (they are not secrets) when `Ack` is parsed, and do not copy them.

### Capability negotiation on RUNTIMEIPC (`0x1f`)

The first RUNTIMEIPC message in each direction lists capability ids. `ripc.rs` already
confirms the intersection. What the captures add:

| Capture | Headset offers | PC offers | PC confirms |
| --- | --- | --- | --- |
| default 72 Hz (firmware build 207) | `[2, 1]` | `[1, 2]` | `[1, 2]` |
| 120 Hz (firmware build 210) | `[2, 5, 4, 3, 6, 1]` | `[1, 3, 4, 5, 6, 2]` | `[1, 3, 4, 5, 6, 2]` |

So the set follows the firmware and plugin versions, not the refresh rate; ids 3 to 6 are
newer capabilities. Unlink offers `[1, 2]` and the headset accepted it; there is no
evidence that 120 Hz needs 3 to 6. If a hardware run at 120 Hz fails for no visible reason,
offer the longer list as an experiment, but do not claim capabilities nothing implements.

The RUNTIMEIPC header frame starts with a doubled length byte (`0x36` for 27 bytes in the
older plugin, `0x3e` for 31 bytes in the newer one), the same convention as the capability
block. The messages after the first exchange are runtime-service calls (service names
`com.oculus.systemdriver` and `com.oculus.vrruntimeservice.VrRuntimeService`, a per-session
object handle, a call counter, a method hash) and a state synchronisation from the headset:
a 13 KB message names about 50 runtime state objects (among them `EtrccState`, a name that
may relate to rate control; the strings give no more), and about 60 messages per second
carry zstandard-compressed records (frame magic `28 b5 2f fd`). I did not decompress them
(no zstd library at hand), so whether they are the headset's feedback to the PC's bit-rate
controller is **[?]**.

## Mesh header and the two size pairs

The mesh topic (`0x04`) head is a capnp struct with three data words: `mesh_id`, a size pair
A, a size pair B and a zero. Across the captures:

| Capture | mesh_id | A (w x h) | B (w x h) |
| --- | --- | --- | --- |
| default, session 1 | 1001 | 4096 x 2208 | 4128 x 2272 |
| default, session 2 | 1000 | 4096 x 2208 | 4128 x 2272 |
| 5408x2912 at 120 Hz | 1000 | 4096 x 2208 | 5440 x 2976 |

The vertex and index frames that follow are byte-identical in all three (checked by hash); only the head frame differs.

- **A never changes** across encode sizes, so it is not the encode size **[V]**. It is the
  size the first (default) session used as encode size, so it is a headset constant or the
  PC's starting default **[I]**.
- **B tracks the encode size plus a fixed (32, 64) margin**: 4096+32, 2208+64 and 5408+32,
  2912+64 (the setting 5408x2912 is the user's, from the capture notes). **[I]**: this fits
  all three; I could not read the HEVC parameter sets (encrypted) to confirm that the coded
  size is B or the encode size.
- `mesh_id` is 1000 or 1001; it is the id the picture metadata (offset 16) refers to. Not a
  setting.

Unlink currently writes one pair twice with the actual picture size. That has worked at
1920x1088, which says nothing about 5408x2912.

## Pictures on `SLICE0` (channel 10)

For the 120 Hz capture (3,143 pictures in about 26 s, so 120 pictures per second):

- Each picture is three sealed frames: the 8-byte table record (36-byte payload), the
  200-byte metadata record (228-byte payload) and the picture data. The first picture also
  carries a parameter-set frame. Class `0x18` marks a payload padded to four bytes.
- The picture frame is the only large one: median about 99 KB, 99th percentile about 145 KB,
  maximum 163,856 bytes. In the two default captures the largest is 172,556 and 180,804.
  There is no common cap, so these are encoder peaks, not a protocol limit.
- Picture sizes alone do not tell intra from predicted pictures; the metadata would.

## Bit rate

- **Not negotiated in plaintext.** The only message that differs between the 72 Hz and
  120 Hz sessions in the startup is the refresh rate and the size words above. The PC sends
  only 13 RUNTIMEIPC messages, none carrying a rate.
- **PC-side configuration.** The official PC plugin has the settings `RemoteHeadset/RefreshRate`,
  `RemoteHeadset/EncodeWidth`, `RemoteHeadset/NumSlices`, `RemoteHeadset/BitrateMbps`,
  `RemoteHeadset/MaxBitrateMbps`, `useDynamicBitrate`, `min_dynamic_bitrate`,
  `max_dynamic_bitrate`, `static_bitrate`, and strings such as "Adding offset {}Mbps to
  dynamic bitrate", "Changing bitrate(%d->%d)" and "Failed to reconfigure encoder with
  bitrate {} mbps". The session start log line is "Starting streaming session using HEVC,
  numSlices=%u, refreshRate=%u". So encode size, bit rate and slice count are inputs to the
  PC's encoder and to the `OK` only through the refresh rate.
- **What the 120 Hz capture actually shows**, counting every `SLICE0` byte per second: video
  starts at about 12 Mb/s and climbs to 80-110 Mb/s within 10 s, with a mean near 100 Mb/s
  and a one-second peak near 130 Mb/s over the 26 s. It never approaches 200 Mb/s. The
  cap-then-dynamic change in the capture notes is not visible as a step in rate; a topic
  `0x1b` message appears about 15 s after the first picture (one four-word record whose
  value word is `0x00010002`) and `0x1c` at the first picture (value 1). `0x1c` is PC to headset; `0x1b` goes both ways. It occurs only in the 120 Hz capture. Their meaning is
  PC-to-headset direction; `0x1b` occurs only in the 120 Hz capture. Their meaning is
  **[?]** here; the second pass below shows `0x1b` is not a rate-mode marker.
- **Consequence for the frame limit.** At 120 pictures per second the 262,140-byte frame
  limit allows 251 Mb/s in total, but a 200 Mb/s average is 208 KB per picture, leaving less
  than 25 % headroom for peaks. The official stream stayed near half of that. A 200 Mb/s
  target therefore needs either strict constant-rate coding with a small buffer (about one
  frame) or a verified way to split a picture. Do not offer 200 Mb/s as supported until one
  of these is measured.

## The media key

What is known: the key is the first 16 base64 characters of `SHA-512(clientValue XOR
serverValue)` from the pairing, and the slice nonce is a sequence, the topic id and seven
constant bytes (`slice.rs`, `media.rs`). Both are checked on hardware with our own streams.

What I could not do: decrypt a slice of an official capture. Reasons, in order:

1. **No capture holds both a decryptable pairing and a video stream.** The launch captures
   start after the pairing TLS connection was established; their TLS stream holds only the
   last application-data record and an alert. The 120 Hz capture is the same.
2. **The pairing capture that shares a connection with a launch capture
   (`pairing_code_01` and `launch_rollback_01` use the same TCP port pair) cannot be
   decrypted.** The premaster secret it yields is garbage with both private keys that this
   PC stores for Air Link (the current key and the `_V55` one), so it was made with a
   key that has since been replaced. The other pairing capture (`pairing_02`) decrypts, but
   no video capture follows it.
3. **The official PC does not persist the secret.** The registry holds the plugin's own
   certificate key (DPAPI-protected) and a per-device value of 44 characters, the length of
   a base64 SHA-256 fingerprint, not of a 64-byte secret. So the secret exists only in the
   running official process, which I did not touch.

What would work, in increasing order of intrusion:

1. **A new official capture that includes the pairing.** Start the packet capture before the
   headset connects (put it to sleep and wake it, or turn Air Link off and on), so the TLS
   handshake on the pairing port is in the file; decrypt it with the PC's current key
   (RSA key exchange, no forward secrecy), derive the secret and key as `media.rs` does,
   and verify by authenticating the first sealed slice (a wrong key fails the tag, so this is
   a strong check). Then the 200-byte metadata and the HEVC parameter sets of an official
   session can be read. This needs no process access and is the recommended route. Do not
   store the key, the secret or the decrypted bytes in the repository.
2. **Reading the secret from the official process memory** (the plugin logs "Failed to set
   ee2ee secret!" when installing it). This means attaching to a running user process, which
   I did not do and which needs the owner's explicit say-so.

## Proposed changes

Everything below is a proposal; none is implemented or tested on a headset.

### `unlink-proto`

1. `launch::build_stream_ok(refresh_hz)`: write the refresh rate at `u64` @16, keep 72 as the
   named default. Add a golden test that the byte moves and everything else stays.
2. `launch::read_invite_refresh_rates(capnp)`: the `List(UInt32)` at pointer 4. The session
   picks the requested rate only if it is in the list and otherwise fails with an actionable
   message that names the supported rates (the handoff asks for honest unsupported-mode
   feedback). `read_ack_refresh(capnp)` reads the echo so a mismatch can be logged.
3. `media::rectify_mesh_frames` takes both size pairs. The default stays as it is; add an
   option for pair A fixed at 4096x2208 and pair B at the coded size plus (32, 64), to be
   compared on a headset at sizes well above 1920x1088. Keep the vertex data as is,
   since the official one does not change with size.
4. Log, never copy, the `Ack` doubles and the `u64`.
5. Leave the RUNTIMEIPC capability offer at `[1, 2]` unless a 120 Hz run fails.

### Driver and server

1. `driver.cpp` hard-codes `Prop_DisplayFrequency_Float` as 72.0 although `fps` accepts
   30 to 144. Set it from the validated rate, and restrict the setting to the rates the
   headset lists (72, 80, 90, 120; 60 is a display mode but not a link rate).
2. The refresh rate must be known when the server sends `OK`, which is before a driver
   usually connects. Make the server own the value (a flag, defaulting to 72) and tell the
   driver over the link what was accepted, instead of the server reading `fps` from the
   driver after the fact (`pair_cmd.rs`, `feed.fps()`).
3. Keep the bit-rate default at or below about 130 Mb/s and let 200 Mb/s be an explicit
   opt-in until a measured test shows no frame over 262,140 bytes at 120 Hz (the session
   already skips such a picture and asks for a keyframe).
4. For the picture size: test 4096x2208-class first, then 5408x2912, one change at a time,
   with the mesh variants above.

### Hardware experiments, in order

1. `OK` with 120 and the default 1920x1088 stream: does the headset switch to 120 Hz and
   does `Ack` echo 120?
2. Mesh variants at a larger size (current, A fixed with B padded) to see which one shows an
   undistorted picture.
3. A fresh official capture with the pairing included, then read the metadata and the SPS
   to settle the coded size, the picture type flags and the unknown metadata constants.
4. Decompress the headset's zstandard records offline once a library is available, to see
   whether they carry bit-rate or loss feedback.

## Not established

- The meaning of the `Ack` doubles and `u64`, the `OK` and `Invite` masks, `0x1b`/`0x1c`, the
  4096x2208 pair A, and any of the 200-byte metadata fields.
- Whether the headset needs anything besides the `OK` refresh rate to run at 120 Hz.
- Whether the encode size reaches the headset only through the mesh head and the encrypted
  parameter sets.

## Second pass: Ack values, topic 0x1b, the mid-capture change, and what can be built

Same method as above, plus two decodings that turned out to matter: the headset's plaintext
log topic (`0x21`) and the five-second statistics topic (`0x02`). Still capture analysis only,
no running process touched, nothing downloaded; no addresses, serials or ids are recorded.

### Topic 0x1b is a guardian-visibility request, not a bit-rate message

- Layout: two frames on the topic. The first is `[seq 0][0][2]`, the second is
  `[seq 1][0][1][value][extra]` (the same two-frame announce-and-offer shape as `0x1a`,
  `0x1c` and RUNTIMEIPC).
- Direction: both ways, four milliseconds apart. The PC sends it first (value
  `0x00010002`, extra 0); the headset answers on the same topic (value `0x00020002`,
  extra 1). It occurs once, 15 s after the first picture, only in the 120 Hz capture; the
  other four captures have no `0x1b` in either direction.
- Meaning: **[V]** from the headset's own log (topic `0x21`, plaintext): 10 ms after the PC's
  frame it logs "PC requests the guardian visibility setting on Quest". So a user action
  on the PC side (not a rate change) caused it. The headset's replies and the unknown bits
  of the value words are **[?]**; the roadmap question "does the headset send guardian
  data" is only answered for a visibility flag, not for a boundary or floor.

### Nothing in plaintext changes at the "200 Mb/s then dynamic" swap

Looked at, at and around 25.2 s (the only event) and over the whole capture:

- Every PC-to-headset non-video frame after the first picture: audio, the built-in Echo
  traffic (two per second, constant), one RUNTIMEIPC message (about 30 s) and the `0x1b`
  frames. No other topic appears, and the bit-rate settings are not among the RUNTIMEIPC
  calls (it is the same periodic message as at startup).
- The headset's state-sync stream (RUNTIMEIPC kind 19, about 100 per second) is zstandard
  delta-compressed: the first message (kind 20) is a 5,729-byte record, each later one is a
  patch against the previous record (decodes with the previous record as a raw
  dictionary). Only seven 8-byte words change, and always the same seven, from start to
  end, with no change in pattern at 25.2 s; they look like a per-frame pose or timing sample.
  The stream stops after 27.1 s without any visible cause. It carries no rate field.
- Picture sizes: mean total rate about 90 Mb/s over 15 to 25 s and about 109 Mb/s over 26 to
  35 s, a continuation of the slow ramp rather than a step (no sample changes by more than
  the normal one-second variation).
- Conclusion: if the official client changed its rate mode at that time, it did so inside
  the PC and its encoder (consistent with the settings found in the plugin strings). The only
  signal the wire could carry is in the encrypted slice metadata or parameter sets, which
  need the key. **[I]**

### Headset telemetry the PC could use (decoded)

1. **Topic `0x02`, headset to PC, every 5 s**, 36-byte frames `[seq u32][timestamp u64]
   [type u32][0][3 words]...`:
   - type `0x17`: three words `[a, b, rssi]` with a and b link rates in Mb/s (2401, 2161,
     1729: all are 802.11ax rates) and rssi as a signed dBm (-29 to -56 across captures). Which
     of a and b is transmit and which receive is not established. **[I]**
   - type `0x12` (once, near the first picture): two `f64` seconds. They equal, to the
     microsecond, the two numbers in the headset's log line "Startup time first displayed
     frame is X seconds, streaming loop to first ... Y" (3.57/2.82 s, 9.31/8.31 s and
     10.94/10.18 s in the three captures), so they are startup times. **[V]**
   - PC to headset on `0x02`: four 36-byte frames at startup, types 12, 15, 17, 19 with one
     value word each (2, 1, 0, 2), the same in every capture. Unlink does not send them; the
     headset ran fine without. Meaning unknown.
2. **Topic `0x21` (logging), headset to PC, plaintext**: the headset's log as binary records
   with embedded text. Lines that matter for tuning, every 5 s:
   `Glitches: N, Deadline: x ms, Transmission: x ms, Pipeline Prediction Delta MA: x ms`
   (in the 120 Hz capture: Transmission 1.6 to 3.6 ms, Deadline about 7.6 to 8.0 ms, Glitches
   0 to 3 per window) and `AudioPlayer: NetworkMetrics: [min,max]avg`. Startup lines state
   what the headset did with our setup: "vrapi_SetDisplayRefreshRate(120)" (**[V]** that the
   `OK` refresh rate is what switches the display), "Creating VideoReceiver: 1 temporal
   layers, 1 strips ...", "Recreating swapchain due to resolution mismatch: (2064, 2208) ->
   (2048, 2208)" and "mesh mismatch: 0 -> <mesh_id>".

### What the swapchain line says about the size pairs

The headset's swapchain goes to 2048x2208 per eye (4096x2208 for two eyes) in all three
captures, whatever the encode size. That is exactly size pair A of the mesh header, so
**pair A is the headset's swapchain size** (**[I]**, strong: equal in all three, and the log
names it) **and pair B, which follows the encode size, is the coded video size** the receiver
sets up its decoder for. This favours the "A fixed, B = coded size" mesh variant proposed
earlier over repeating one pair; the headset also resamples the picture into the swapchain,
so a coded size above the swapchain is plausible and sizes below it are too.

### The Ack values, three captures

| Capture | refresh | double 1 | double 2 | u64 | peak 1 s video rate | mean |
| --- | --- | --- | --- | --- | --- | --- |
| default 1 | 72 | 0.65 | 0.60 | 123,875,920 | 74.2 Mb/s | 53 |
| default 2 | 72 | 0.65 | 0.60 | 123,875,920 | 66.0 Mb/s | 47 |
| 120 Hz | 120 | 0.75 | 0.70 | 188,753,520 | 135.0 Mb/s | 87 |

Facts: identical in both default sessions (taken at different times, so not measured network
state), different at 120 Hz; the two doubles differ by exactly 0.05 in both; the u64 is not
`refresh x constant` (it is 1,572,946 per Hz at 120 and 1,720,498.9 at 72) and is not a
float or double bit pattern. Candidate readings:

- **A bit-rate budget in bit/s with high/low utilisation fractions.** 0.6 x 123.9 = 74.3 and
  0.7 x 188.8 = 132.1 Mb/s sit on the observed one-second peaks (74.2 and 135.0). But the
  other two 72 Hz captures that lack a handshake (SteamVR launch, idle moving) peak at 95.9
  and 94.3 Mb/s, above 0.65 x 123.9 = 80.5, and their Ack was not captured. So either their
  budget differs or this is a coincidence. **Weak, not established.**
- **A per-picture size budget** (u64 / 8 / refresh: 215,062 and 196,618 bytes): all observed
  picture maxima (164 to 181 KB) are below it. Same problem: it fits but cannot be told apart
  from the first.
- Not a latency, buffer length or measured display rate (none of them would be identical in two
  sessions, and no field matches the 5-second statistics).

Decision: treat the numbers as a headset-advertised bit-rate budget for logging and for a
*warning* when the user asks for more, not as a hard limit, until a second headset or a
setting change moves the u64.

### What could be built without hardware

1. **`unlink-proto`: read the Ack** (`launch::read_ack`: refresh, the two doubles, the u64) and
   log it once; compare the refresh with the one sent in `OK`. Pure parsing with a golden
   test built from a hand-assembled message (no captured bytes).
2. **`unlink-proto`: statistics and log decoders**: `linkstats` for topic `0x02` (type `0x17`
   and `0x12` as above, unknown types skipped) and a log extractor for topic `0x21` that pulls
   printable runs and parses the `Glitches / Deadline / Transmission / Prediction Delta`
   line and the `Startup time` line. Tests with synthetic frames. Output through the existing
   `--show-tracking` style flag and the driver-link state message, so the driver's
   performance panel can show headset-side transmission time and glitches (real numbers
   no hardware test of Unlink is needed to decode, only to confirm the format on our own
   stream).
3. **A bit-rate controller on those numbers** is the closest thing to the official
   "dynamic" mode: lower the target when Glitches rises or Transmission exceeds about half
   a frame period, raise it slowly otherwise, within the user's limit and below the
   single-frame ceiling. It needs the driver to reconfigure its encoder at run time (the
   Media Foundation encoder wrapper would have to support it) and is not testable without a
   headset, so it should come after 1 and 2.
4. **No bit-rate hint message exists to implement**: nothing is sent from the PC to the
   headset when the rate changes (the headset is not told). `0x1b` is a guardian-visibility
   request; implementing it would only matter for the guardian state.

## Not established (second pass)

- Which of the two Wi-Fi rates is transmit and which receive; the meaning of the Ack doubles
  and u64 beyond the two readings above; what the headset answers on `0x1b` beyond one value
  and one extra word; why the state-sync stream stops at 27.1 s; the PC-to-headset `0x02`
  frames.

## Third pass: where the floor comes from

Question: how does the headset tell the PC where the floor is? Same captures (five official
sessions, 72 and 120 Hz), analysis only. Numbers are metres.

### The head pose (topic 0x22) is not floor-relative

Head position range over each capture (x, y, z), from the pose root's head struct (the
layout `tracking.rs` already decodes):

| Capture | x | y | z | head y at first pose |
| --- | --- | --- | --- | --- |
| default 1 | -0.31 to -0.07 | -0.07 to 0.03 | -0.06 to 0.60 | -0.04 |
| default 2 | -0.01 to 0.11 | -0.18 to -0.05 | -0.09 to 0.20 | -0.09 |
| 120 Hz | 0.55 to 0.75 | 0.30 to 0.45 | -1.53 to -1.31 | 0.40 |
| SteamVR launch | -0.15 to 0.05 | -0.17 to 0.06 | -0.04 to 0.35 | -0.03 |
| idle, moving | -0.02 to 0.13 | -0.20 to -0.07 | 0.25 to 0.61 | -0.13 |

So the pose is in a headset tracking space whose origin is **not the floor** (nothing near
1.6) and **not always eye level at the start**: four sessions begin within about 0.15 m of
y = 0, but the 120 Hz one begins at y = 0.40 and at x/z far from zero. The origin differs per
session. The height of that origin above the floor is exactly what the next section carries.

### The floor is in a RUNTIMEIPC reply: a boundary polygon at constant height

About 5 s into every official session (right after the RUNTIMEIPC bind, before video), the
headset sends one large RUNTIMEIPC message:

- **Topic and direction**: `0x1f` RUNTIMEIPC, headset to PC, message kind 2 (a call
  response), sent on the same service object the PC binds to a few milliseconds earlier. It
  is the reply to a call the PC makes on method hash `be3bd83e` (an 8-byte body: `05 00`,
  the hash, `60 01`). The PC makes that call twice and the headset answers twice with the
  same polygon; in the same burst the PC also calls `0ac30c68` and `3c15a462` (same shape).
  **Correction (fourth pass): those two calls do get kind-2 replies**; they were hidden by
  my first grouping because small replies end in a class 0x10 frame. See the call layout
  below.
- **Layout of the reply body** (4308 bytes in the 120 Hz capture, 4668 in the others):
  an 11-byte header `05 00 01`, a 4-byte type hash that is constant across captures and
  devices (`b1e632de`), a `u16` (742 or 900; meaning unknown) and `19 00`; then **N points of
  three little-endian `f32` (x, y, z)**, N = (length - 12) / 12 = 358 or 388; then one pad
  byte. The points are not 4-byte aligned in the message.
- **The field**: **y is identical in all N points of a message** (to the float): **-0.621**
  (default 1), **-0.882** (default 2 and the SteamVR launch, same room, same session
  family) and **-1.204** (120 Hz). That is the **floor height in the pose space of topic
  0x22**: a closed outline (about 8 m2, 11 m perimeter, the same shape and area in three
  sessions, translated differently because the origin moved) lying in one horizontal plane.
  It reads as the play-area (guardian) boundary at floor level. **[V]** that it is a planar
  closed outline and its y is constant; **[I]** that this is the guardian boundary and that
  its y is the floor.
- **Consistency check with the head**: head height above that plane is 1.51 to 1.65 m in
  the 120 Hz capture (first pose 1.61 m: a standing eye height) and 0.56 to 0.94 m in the
  other four (low: seated or lowered, which I cannot tell from the capture). In the three
  72 Hz sessions every head position is inside the polygon in x/z; in the 120 Hz one it is
  0.3 to 0.5 m outside the polygon in z (the user could have stood on or past the edge, or
  the outline's x/z axes may differ from the pose axes; not resolved).
- **Where else the floor might travel**: the headset's runtime state table (the 13 KB kind-1
  message at start) names `GuardianUpdateCountState`, `VrSpacesState`, `SpaceState`,
  `PrivilegedVirtualReferenceSpaceStates` and `PrivilegedApertureStates`, and the
  zstd-delta state-sync stream (second pass) carries one 5,729-byte state record. I looked
  for a floor value in it and found none that I could attribute; its changing words are
  counters. A state named `GuardianUpdateCountState` suggests the PC learns *that* the
  boundary changed from the state stream and then asks for the geometry by call, as it did
  here. **[I]**
- **Not the floor**: topic `0x1b` (second pass) is the PC asking for the guardian
  *visibility* setting, a flag; it carries no geometry.

### What the official PC most likely does

It calls the boundary method once at session start, reads the polygon, and uses the plane
height as the floor (and, if it wants a standing-universe room, the polygon as the play
area). Because the 0x22 poses are origin-relative and the origin moves between sessions,
a fixed constant cannot work: the floor offset has to come from this reply every session.
"Only the floor position and nothing else from the play area" in SteamVR fits using just
the constant y and ignoring x/z.

### Minimal implementation (needs a headset to confirm)

1. After the existing RUNTIMEIPC startup, parse the headset's bind reply (the 164-byte kind-1
   message that lists the service's method hashes and carries the per-session object handle),
   then send a kind-2 call on that handle for method `be3bd83e` with the 8-byte body above
   (counter field as the PC's calls use it). The reply body is the polygon.
2. `unlink-proto::ripc`: add `parse_boundary(body) -> Boundary { floor_y, points }` that
   checks the 11-byte header and type hash, reads N from the length, and rejects the message
   unless every y equals the first (so a layout surprise gives an error, not a wrong floor).
   Golden test from a hand-assembled body.
3. Server to driver over the link: send `floor_y` as soon as it is known; the driver uses
   `floor_offset_m = -floor_y` (the driver already has that setting) instead of a fixed
   value. Until a reply arrives keep the setting.
4. Unverified: whether the headset answers an unsolicited call from us as it does the
   official one (the bind step is the risk), and the other two methods the PC calls beside
   it. A first run should log the reply's N, y and the head height above it.

### Not established

- The meaning of the `u16` in the reply header, the answers to the other two calls, and the
  axes of the polygon's x/z relative to the pose axes (the 120 Hz outlier).
- That the 72 Hz sessions' low head heights (0.56 to 0.94 m) are a seated user rather than
  a different floor definition.

## Fourth pass: the exact RUNTIMEIPC call and reply layout

Source: the 120 Hz capture, cross-checked against two older-plugin captures (same order, 28-byte
raw header, other counters). All offsets are measured; values below are **invented**. Status
**[V]** = seen identically in every capture that has the exchange; **[I]** = inferred.

### One message = four transport frames on topic 0x1f

Every frame is `class | 0x1f | words u16 | payload`, and every payload starts with the topic's
per-direction frame sequence `seq u32le` (+1 per frame, so a message uses four consecutive
values; the PC's and the headset's counters are independent). After `seq`:

| frame | payload after `seq` | fields that vary |
|---|---|---|
| A announce | `00000000 02000000` | none |
| B offer | `00000000 01000000 H B` (each u32) | `H` = raw-header size = **0x20 (32)** for this plugin (0x1c, i.e. a 0x36 first byte, in the older one); `B` = unpadded body size |
| C raw header | `H` bytes, see below | kind, body size, handle, counter, method |
| D body | `B` bytes, then pad `01` up to a multiple of 4 | method hash, flag byte, arguments |

Frames A to C are class 0x10. D is class 0x18 (padded) when `B` is not a multiple of 4, and
class 0x10 when it is (replies of 8, 12 or 16 bytes did so); do not key on the class, key on
"the frame after C". A body larger than one frame is simply a larger D (4,312 bytes for the
polygon reply fits one frame).

### Raw header (frame C), 32 bytes after `seq`

| offset | size | field | PC call | headset reply |
|---|---|---|---|---|
| 0 | 1 | length byte | `3e` (2 x 31) | `3e` |
| 1 | 4 | kind u32 | **2** (call) | **2** (response) |
| 5 | 4 | body size u32 (= `B`) | 7 | size of the reply body (0x18, 0x10, 0x09, 0x10d3 ...) |
| 9 | 8 | object handle u64 | the session handle | **the same handle** |
| 17 | 1 | zero | `00` | `00` |
| 18 | 4 | call counter u32 | N | **the same N** |
| 22 | 4 | method hash u32 | `be3bd83e` etc. | **the same hash** |
| 26 | 6 | flags | `00 00 00 00 00 00` | `00 01 00 00 00 00` (byte 27 = 1) |

So a reply is matched to its call by (handle, counter); the method hash repeats it. The reply is
the PC call with the body replaced and byte 27 set. **[V]**

### Call body (frame D), PC to headset

`B` = 7: `05 00 | method u32 | 60`, then pad `01`. Constant bytes `05 00` and `60`. The three
methods in the start burst take no arguments; a later method (`c7966cec`, 3rd cycle of the
burst) has `B` = 12: the same 7 bytes with an extra u32 argument (value changes per capture).
**[V]**

### Reply body, headset to PC

`05 00 01 | type u32 | data...` (constant `05 00 01`). The type hash identifies the reply
object, not the method:

| call | reply `B` | reply body after `05 00 01` |
|---|---|---|
| `0ac30c68` | 0x18 (24) | type `4b9dd9b1`, then 8 bytes `20 08 22 09 00..`, 8 bytes again (two small values, constant across calls) |
| `be3bd83e` | 0x10d3 (4307) in the capture, `B` varies with N | type `b1e632de`, `u16`, `19 00`, N x (f32 x, y, z), pad `01` (see the previous section) |
| `3c15a462` | 0x10 (16) | type `f0134527`, then 5 bytes (a small struct) |

### Where the handle comes from

- It first appears in the **PC's second kind-1 lookup** (raw header kind **1**, body size 244,
  counter 2), in header bytes 9 to 16, and the headset's 164-byte kind-1 reply echoes it
  (same position, counter 2). It is not in the PC's kind-4 bind (that header has another
  value and counter 0), nor in any headset message that precedes the lookup (I searched the
  headset's first messages, including the 13 KB state table and the kind-5 message, for it).
  So it is **chosen by the PC**: low u32 differs per session, high u32 is small (7 or 8 in
  the captures). **[V]** that it is first seen from the PC; **[I]** that it is PC-generated
  (random). I cannot show the generator.
- The **first** kind-1 lookup (counter 1) uses a different, constant-looking handle
  (`080000f0 08000000`, same in all three captures; the headset's 13 KB table echoes it). Its
  body is byte-identical to the second lookup's (244 bytes: service names `...systemdriver`,
  `...VrRuntimeService` with their method-hash lists). It looks like a root/registry handle;
  the second lookup, with the PC's own handle, creates the session object. **[I]**
- Nothing in the headset's 164-byte reply provides a handle to the PC: its body is a table of
  4-byte-length-prefixed method hashes (starting `01000000 eaaa7bf4 01 04000000 1ee66ecb
  00000000 04000000 bfdb5b57 ...`), a trailer `de02`, and its raw header repeats the PC's handle
  with flags `00 01 00 00 00 00`. **To make calls, the PC must reuse the handle it put in its
  own second lookup.** Earlier text above that called the handle "the per-session object handle
  from the bind reply" should be read that way.

### The start burst, in order (120 Hz capture; seconds from capture start, P = PC, Q = headset)

| t (s) | dir | what | counter |
|---|---|---|---|
| 4.974 | P | kind 4 bind, body 96 B (the two service names), handle = a different value | 0 |
| 4.975 | P | kind 1 lookup #1, body 244 B, root handle `080000f0..` | 1 |
| 4.985 | Q | kind 1 reply (13,436 B state-type table), same root handle | 1 |
| 4.987 | Q | kind 5, 24 B body | - |
| 4.989 | P | kind 1 lookup #2, body 244 B, **the PC's handle** | 2 |
| 4.990 | Q | kind 20 (916 B full state record), then kinds 7 and 19 periodically | - |
| 4.995 | Q | kind 1 reply, 164 B, echoes handle and counter 2 | 2 |
| 4.995 | P | kind 17, body 16 B (`24 00 <i64 timestamp> 01`), handle, counter 0 | 0 |
| 4.999 | P | kind 2 call `0ac30c68` | 3 |
| 5.002 | Q | reply (24 B) | 3 |
| 5.002 | P | call `be3bd83e` | 4 |
| 5.005 | Q | reply, polygon | 4 |
| 5.006 | P | call `3c15a462` | 5 |
| 5.009 | Q | reply (16 B) | 5 |
| 5.010 - 5.019 | P/Q | the same three calls again | 6, 7, 8 |
| later | P | `c7966cec` with a u32 argument | 9 |

- **Counter**: starts at 3 after the lookup (lookups use 1 and 2); +1 per call, shared across
  methods, no gaps for calls. In the older-plugin captures the first call had counter 0x0d
  (launch capture) or 3 (rollback capture): do not hard-code 3, start from the lookup's counter
  plus 1.
- **Serial**: each call is sent only after the previous reply started to arrive (1 to 4 ms
  after the reply); the headset never had two calls outstanding. A client can do the same: send
  the call, wait for the matching reply by (handle, counter), then the next. Whether the headset
  tolerates pipelining is untested.
- **Two `be3bd83e` calls**: identical except for the counter and the frame sequence numbers;
  the two polygon replies are byte-identical in the body. One call is enough for the floor
  (the official one repeats the cycle, reason unknown; it could be a refresh).
- The kind-17 "periodic stamp" before the calls and the state-sync stream are not needed by
  the calls as far as the captures show, but I cannot say the headset would answer without
  the lookups: the minimal faithful sequence is **kind-4 bind, lookup #1, lookup #2, wait for
  the 164-byte reply, calls**. **[I]**

### Hand-built example (invented values)

Handle `d4c3b2a1 08000000`, counter 3, frame sequence starting at `0x40`, call to `be3bd83e`:

```
A  frame: 10 1f 03 00 | 40000000 | 00000000 02000000
B  frame: 10 1f 05 00 | 41000000 | 00000000 01000000 20000000 07000000
C  frame: 10 1f 09 00 | 42000000 |
          3e | 02000000 | 07000000 | d4c3b2a108000000 | 00 | 03000000 | be3bd83e | 000000000000
D  frame: 18 1f 03 00 | 43000000 | 0500 be3bd83e 60 01
```

(`words` is the payload length in 4-byte words including `seq`: A 3, B 5, C 9, D 3; class 0x18
means the last byte is padding.) The reply, with the headset's own sequence numbers (here
starting `0x90`) and an invented 28-point polygon (unpadded body = 11 header bytes + 28 x 12 = 347 = `0x15b`, plus one pad byte):

```
A: 10 1f 03 00 | 90000000 | 00000000 02000000
B: 10 1f 05 00 | 91000000 | 00000000 01000000 20000000 5b010000
C: 10 1f 09 00 | 92000000 |
   3e | 02000000 | 5b010000 | d4c3b2a108000000 | 00 | 03000000 | be3bd83e | 000100000000
D: 18 1f .. .. | 93000000 | 0500 01 b1e632de <u16> 1900 <28 x 3 f32 LE> 01(pad)
```

Match by handle `d4c3b2a108000000` and counter 3. The floor is the (identical) `y` of every
point. **[V]** layout from the captures; the example itself is hand-built, not captured, and no
unsolicited call by this implementation has been tried on a headset.

### Not established (fourth pass)

- How the PC picks its handle (random, hash, counter) and whether any value is accepted.
- Whether lookups #1 and #2, or only #2, are required before calls; whether the kind-4 bind
  can be skipped.
- Meanings of the reply bodies of `0ac30c68` and `3c15a462`, and of kind 17.

## Fifth pass: the start burst, byte for byte

Everything the PC sends on topic 0x1f between the two startup messages (already in
`unlink-proto::ripc`) and the first call: the **bind**, **lookup #1**, **lookup #2** and the
**kind-17 stamp**. Frame and header layout is as in the fourth pass. **How checked**: a small
builder written from the fields below reproduces these four messages **byte for byte** in all
three captures that have them (one 0x3e/32-byte-header plugin, two 0x36/28-byte-header
plugins), with each capture's own handle, counter and timestamp. **[V]**. Nothing here has been
tried against a headset by us. All hash-looking values are written **in wire byte order**.

### Common shape of the three request bodies: tagged records

A kind-4 or kind-1 body is a list of records, then a terminator:

```
record     = value_len u32le | tag [4 bytes, wire order] | value [value_len bytes]
terminator = 00 00 00 00                       (four zero bytes, inside the body size)
string     = len u32le | ASCII bytes           (no NUL)
```

Body size field (header bytes 5 to 8, and offer `B`) is the sum of the records plus the
terminator; a `01` pad byte follows only when that is not a multiple of 4. The tags look like
hashes of field names; they are **not** the call method hashes (none of `0ac30c68`, `be3bd83e`, `3c15a462`
appears in the 164-byte reply either). All tag values below were identical in every capture. **[V]**

### Message 1: bind (kind 4)

Header (after `seq`, 32 bytes): `3e` | kind `04000000` | body size `5f000000` (95) | handle (8) |
`00` | counter `00000000` | method `00000000` | flags `00 00 00 00 00 00`.
(28-byte plugin: length byte `36`, last field 2 flag bytes.) Offer: `H` = 0x20 (0x1c), `B` = 95.

- **Handle**: a value of its own, **not** reused later: low u32 random per session, high u32
  a small number (7, 7 and 5 in the three captures). Counter 0 and method 0 always.
- **Body (95 + 1 pad = 96)**, constant in every capture:

| bytes | record |
|---|---|
| `1b000000` `289f04c1` | value_len 27, tag `289f04c1`; value = string `com.oculus.systemdriver` (`17000000` + 23 ASCII) |
| `30000000` `00defe74` | value_len 48, tag `00defe74`; value = string `com.oculus.vrruntimeservice.VrRuntimeService` (`2c000000` + 44 ASCII) |
| `00000000` | terminator |
| `01` | pad |

No hashes, flags or per-session values inside the body. **[V]**

### Messages 2 and 3: lookup #1 and #2 (kind 1)

Header: `3e` | kind `01000000` | body size | handle | `00` | counter | method `00000000` | six
zero flag bytes. Body size is **244** for the 32-byte-header plugin and **183** (+1 pad) for the
28-byte one: the older plugin lacks the last two records.

Body records, in order (value bytes in wire order):

| # | value_len | tag | value |
|---|---|---|---|
| 1 | 27 | `289f04c1` | string `com.oculus.systemdriver` |
| 2 | 31 | `fb18636a` | string `com.oculus.vrruntimeservice` (`1b000000` + 27) |
| 3 | 24 | `f3447798` | string `RuntimeServiceServer` (`14000000` + 20) |
| 4 | 8 | `e9fecb69` | string `link` |
| 5 | 4 | `ed62717f` | u32 `0f000000` (15) |
| 6 | 4 | `db636931` | u32 0 |
| 7 | 1 | `1b124072` | u8 `00` |
| 8 | 4 | `02bc41e7` | u32 5 |
| 9 | 4 | `ac0f0a47` | u32 0 |
| 10 | 20 | `d0fdb0e5` | five u32: `10000000 05000000 00000000 01000000 01000000` (32-byte-header plugin only) |
| 11 | 25 | `20f4678a` | `15000000 01 03d7ad93 ec19adb5 02 00 01 08000000 00000000 00` (opaque; 32-byte-header plugin only) |
| - | - | - | terminator `00000000` |

Records 5 to 11 are opaque constants (meaning unknown); send them as written. **#1 and #2 have
byte-identical bodies** (and the same body size). They differ only in the header:

| | lookup #1 | lookup #2 |
|---|---|---|
| handle | **root handle** (below) | **the PC's session handle** (below) |
| counter | the first counter (see rule below) | previous + 1 |

### Handle layout rule

Observed handles (u64 little-endian, so the "low u32" is the first four wire bytes):

| handle | low u32 | high u32 |
|---|---|---|
| bind | random per session | N-1 |
| root (lookup #1) | `0xf0000000` OR N (wire `NN 00 00 f0`) | N |
| session (lookup #2, all later calls and stamps) | random per session | N |

with N = 8, 8, 6 in the three captures (so bind high = 7, 7, 5). The high u32 is therefore
**not constant**: it is the same small number in the root and session handles and one less in
the bind handle, and it differs by session/plugin build (the two 28-byte-header captures have
N = 8 and 6, the 32-byte one 8). Whether the headset checks it, or whether it is a counter the
PC keeps (e.g. objects it created in this process), is **not established**; the safe choice is
to follow the pattern with a fixed N (say 8, the value seen in the newest plugin) and a random
low u32. The low u32 of the session handle looks random (no relation to anything earlier);
the headset only echoed it. **[V]** pattern, **[I]** that it is not verified by the headset.

### Counter rule

Bind and stamps carry counter 0. Lookups and calls share one counter that goes up by 1 per
message: 1, 2, then calls 3 to 8 and `c7966cec` at 9 (the 32-byte-header capture; the rollback capture also starts 1, 2, 3); but
the other 28-byte capture started at 12, 13, then calls 14 and on. Start value is therefore
**not constant**; the reply echoes whatever you send, so any start is expected to work, but
only 1 and 12 have been seen.

### Message 4: kind-17 stamp

Header: `3e` | kind `11000000` | body size `0f000000` (15) | session handle | `00` | counter
`00000000` | **field at 22: `a8030500`** (`c8030500` in the two older captures; constant within a
session, meaning unknown, 4 bytes) | six zero bytes. Body (15 + 1 pad = 16):

```
24 00 | 4e c1 3f bd | 10 | i64 timestamp, little-endian | 01 (pad)
```

`24 00 4ec13fbd 10` is constant. The i64 is a **nanosecond clock**: negative in all captures
(about -2.3e13, -1.8e11 and -3.0e11), rising in step with real time (successive stamps in
one session differ by 0.2, 0.5 and 1.8 ms, matching the gaps between sends). Its zero point is
not known (it could be the PC's steady clock minus the headset clock, or a monotonic clock minus an
offset). The PC sent four stamps in the first burst: one right after the 164-byte reply
and before the first call, two after the second cycle of calls and one after `c7966cec`. **[V]** structure, **[I]** that it is
a clock; **not established** what the headset does with it, or whether zero or no stamp is
accepted.

### What the PC waits for, and the minimum sequence

Observed PC order (counters in brackets):

1. bind (0), then **immediately** lookup #1 (c), 1 ms later, without waiting for the headset;
2. headset: kind-1 reply to #1 (13 KB table, echoing root handle and c) arrives about 10 ms later;
3. PC sends lookup #2 (c+1) about 4 ms **after** that reply started arriving, not before;
4. headset kind-20 state record starts, then the **164-byte kind-1 reply** (echoing the session
   handle and c+1, flags `00 01 00 00 00 00`);
5. PC sends a kind-17 stamp right after that reply (same millisecond), then call `0ac30c68`
   (c+2) about 4 ms later, and so on (fourth pass).

Minimum I would send (this exact order was seen, nothing else is proven needed): **bind,
lookup #1, wait for the kind-1 reply with the root handle, lookup #2, wait for the kind-1 reply
with the session handle and counter c+1, send one stamp, then the call.** Whether lookup #1
may be skipped, or the waits shortened, is untested. Do not start the calls before the
164-byte reply. The headset's replies start with its own frame sequence numbers; the PC must
not reuse its sequence numbers from the startup messages: in the capture the bind starts at
seq 8 because the two startup messages took seq 0 to 7.

### Worked example (invented values, byte exact)

Invented: bind handle low `44332211` high 8; root `090000f0` / 9; session low `8d7c6b5a` / 9;
lookup counters 1 and 2; stamp field `a8030500`, timestamp -1,000,000,000 ns; frame seq starting
at 8. Each line is one transport frame (`class 1f words16` first, then payload); the **spaces
inside a line are only line breaks for reading**.

```
## 1 bind (seq 8..11)
101f0300 080000000000000002000000
101f0500 09000000 0000000001000000 20000000 5f000000
101f0900 0a000000 3e 04000000 5f000000 4433221108000000 00 00000000 00000000 000000000000
181f1900 0b000000 1b000000289f04c117000000636f6d2e6f63756c75732e73797374656d647269766572
          3000000000defe742c000000636f6d2e6f63756c75732e767272756e74696d65736572766963652e
          567252756e74696d6553657276696365 00000000 01

## 2 lookup #1 (seq 12..15), handle 090000f009000000, counter 1
101f0300 0c0000000000000002000000
101f0500 0d000000 0000000001000000 20000000 f4000000
101f0900 0e000000 3e 01000000 f4000000 090000f009000000 00 01000000 00000000 000000000000
101f3e00 0f000000 <body 244 bytes, below, no pad>

## 3 lookup #2 (seq 16..19), handle 8d7c6b5a09000000, counter 2
101f0300 100000000000000002000000
101f0500 11000000 0000000001000000 20000000 f4000000
101f0900 12000000 3e 01000000 f4000000 8d7c6b5a09000000 00 02000000 00000000 000000000000
101f3e00 13000000 <the same 244-byte body>

## 4 stamp (seq 20..23), handle 8d7c6b5a09000000, counter 0
101f0300 140000000000000002000000
101f0500 15000000 0000000001000000 20000000 0f000000
101f0900 16000000 3e 11000000 0f000000 8d7c6b5a09000000 00 00000000 a8030500 000000000000
181f0500 17000000 24004ec13fbd10 003665c4ffffffff 01
```

The 244-byte lookup body (spaces mark records):

```
1b000000 289f04c1 17000000636f6d2e6f63756c75732e73797374656d647269766572
1f000000 fb18636a 1b000000636f6d2e6f63756c75732e767272756e74696d6573657276696365
18000000 f3447798 1400000052756e74696d6553657276696365536572766572
08000000 e9fecb69 040000006c696e6b
04000000 ed62717f 0f000000
04000000 db636931 00000000
01000000 1b124072 00
04000000 02bc41e7 05000000
04000000 ac0f0a47 00000000
14000000 d0fdb0e5 1000000005000000000000000100000001000000
19000000 20f4678a 150000000103d7ad93ec19adb5020001080000000000000000
00000000
```

(The 28-byte-header plugin: header length byte `36`, `H` = 0x1c, flags 2 bytes, body without
records 10 and 11 plus a `01` pad, body size 183; the bind body is the same.) The `words`
field is the payload length in 4-byte words including `seq`: 3, 5, 9, then 25 for the bind body
(4 + 95 + 1 pad), 62 (0x3e) for the lookups (4 + 244), 5 for the stamp (4 + 15 + 1).

### Not established (fifth pass)

- Whether the headset validates the high u32 of the handles, the random low u32, or the stamp
  value; whether lookup #1, the bind or the stamps can be dropped.
- The meaning of records 5 to 11, the `a8030500` / `c8030500` header field and the clock origin.
- Behaviour of the older plugin's reply sizes (the 164-byte reply is 152 bytes there).
