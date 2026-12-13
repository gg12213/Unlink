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
  value word is `0x00010002`) and `0x1c` at the first picture (value 1). Both are in the
  PC-to-headset direction; `0x1b` occurs only in the 120 Hz capture. Their meaning is
  **[?]** and the `0x1b` timing is the only candidate marker for a rate-mode change.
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
