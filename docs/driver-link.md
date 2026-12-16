# Driver link: the local interface between the server and the SteamVR driver

Status: **design, a tested codec** (`unlink-proto::driver_link`), the server-side listener and bridge (`unlink pair|run --driver-link`, `driver_link_io.rs`, `driver_feed.rs`), tested against a fake driver on loopback.
The C++ client in `driver/` (`driver/src/link/`) speaks it and is tested against the real listener.
No driver has run in SteamVR yet and it has never run against a headset. It is a private loopback
protocol, unrelated to the headset's wire format.

## Division of work

- The **SteamVR driver** (C++, runs inside `vrserver`) owns everything that needs the GPU:
  capturing the compositor's frames, encoding them to HEVC (NVENC, AMF, QuickSync or VA-API),
  and the OpenVR device model (HMD, controllers, input components, haptics).
- The **server** (safe Rust, `unsafe` is forbidden there) owns everything on the network:
  discovery, pairing, trust storage, the headset session, encryption, clocks, tracking decode.

So finished HEVC access units travel driver → server, and tracking and state travel server →
driver. The server never touches a GPU surface.

## Connecting

The server listens on `127.0.0.1` only, on an OS-chosen port, and accepts **one** driver at a
time. On start it writes a small file in a per-user directory and removes it on exit:

```
port=<decimal>
token=<32 hex characters>
```

The directory is `UNLINK_LINK_DIR` if set, else `%LOCALAPPDATA%\Unlink` (Windows) or
`$XDG_RUNTIME_DIR/unlink` (Unix). On Unix the directory is created `0700` and the file `0600`;
on Windows the per-user directory's inherited ACL applies. The token is fresh per server run.
The driver reads the file, connects, and sends `Hello` with the token; a wrong token, a wrong
version or a second driver gets `Reject` and a closed connection. The token is a credential: it is
never logged.

If the connection drops the driver reconnects (re-reading the file, since a restarted server has
a new port and token).

## Framing

All integers and floats are little-endian. Every message is:

| bytes | field |
|---|---|
| 4 | `len`: bytes that follow, at least 4, at most 8 MiB + 4 |
| 2 | `type` |
| 2 | reserved, must be 0 |
| `len - 4` | body (exact; trailing or missing bytes are an error) |

Floats must be finite. Reserved fields and unknown flag bits must be zero. Any decoding error
closes the connection (the stream cannot be trusted afterwards).

A **pose** is 36 bytes: orientation `x y z w` (4 × f32, unit quaternion), position (3 × f32,
metres, headset tracking space), `time_ns` (i64, headset clock). A **head entry** is `flags u32`
(bit 0: pose valid) followed by a pose (40 bytes).

## Messages

### Driver → server

| type | name | body |
|---|---|---|
| `0x0001` | `Hello` | `"ULNK"`, version u16 (=1), reserved u16, token 16 bytes, driver pid u32 |
| `0x0010` | `StreamConfig` | width u32, height u32, fps×1000 u32, bitrate kb/s u32, codec u16 (=1 HEVC), reserved u16 |
| `0x0011` | `Frame` | frame id u64, flags u32 (bit 0: keyframe, bit 1: timing present), head entry (render pose), timing (only with bit 1: copy, wait, encode, age; four u32 microseconds), data length u32, data |
| `0x0012` | `Haptic` | device u8 (0 left, 1 right), 3 zero bytes, duration s f32, frequency Hz f32, amplitude f32 (0..1) |
| `0x0030` | `Bye` | empty |

Server to driver, in addition to `Welcome`, `Reject`, `Tracking`, `Status` and `KeyframeRequest`:

| type | name | body |
|---|---|---|
| `0x0023` | `Floor` | floor height in the headset's tracking space, metres, f32 (finite, at most 20 in magnitude). Sent when the headset reports its boundary; the driver lowers its origin by this much. Golden vector: `1.5` is `08000000230000000000c03f`. |

`Frame.data` is one HEVC access unit in Annex B form. Keyframes must carry VPS, SPS and PPS. The
render pose is the head pose the picture was rendered for: the driver should echo the `Tracking`
head pose it used, unchanged (including its `time_ns`), so the headset can reproject. Send
`StreamConfig` before the first frame and again if anything changes. A frame the server cannot
use yet (no headset, or startup not finished) is dropped silently; the driver learns the state
from `Status`.

### Server → driver

| type | name | body |
|---|---|---|
| `0x0024` | `Latency` | picture latency over the server's recent pictures, seven u32 (microseconds): samples, total p50, total p95, encode p50, encode p95, server p50, server p95 |
| `0x0002` | `Welcome` | version u16, reserved u16, session id u64 (random per server run) |
| `0x0003` | `Reject` | reason u16 (1 bad token, 2 bad version, 3 busy), reserved u16 |
| `0x0020` | `Tracking` | see below |
| `0x0021` | `Status` | state u16 (0 idle, 1 starting, 2 streaming, 3 disconnected), reserved u16 |
| `0x0022` | `KeyframeRequest` | empty |
| `0x0030` | `Bye` | empty |

`Tracking` body: sequence u32, reserved u32 (0), `age_ns` i64 (how old the head sample is by the
server's clock estimate; the driver needs no clock of its own), head entry (40 bytes), left
controller entry (64 bytes), right controller entry (64 bytes); 184 bytes in all. A controller
entry is `flags u32` (bit 0: pose valid, bit 1: input valid), pose (36), pressed u32, touched
u32, trigger f32, grip f32, stick x f32, stick y f32. Trigger and grip are 0 released to 1 fully
pressed (the server undoes the headset's inverted encoding). `pressed` and `touched` are the
headset's raw bits; the driver maps the known ones to OpenVR components and ignores the rest:

| hand | bit | control |
|---|---|---|
| left | `0x100` / `0x200` / `0x400` | X / Y / stick click |
| right | `0x1` / `0x2` / `0x4` | A / B / stick click |
| left | `0x0010_0000` | menu: a candidate, not established |

The Meta (system) button is not mapped and is deliberately not exposed to SteamVR; it stays
available as a raw bit for a future debug menu.

`Tracking` may end with a 56-byte tail: for each hand (left, right) a flags u32 (bit 0 = present) and
six f32, the velocity the headset reports for that controller (angular x y z in rad/s, then linear
x y z in m/s, tracking space). The tail is omitted when neither hand has one.

The server sends `Tracking` at most every 4 ms and only the latest state (never a backlog), and
sends `Status` on every change. `KeyframeRequest` asks the driver to emit a keyframe next.

## Rules

- The server never trusts the driver: sizes, flags and floats are validated; a frame larger than
  the limit or a malformed message ends the connection.
- Stale state is never replayed: after a reconnect `Tracking.sequence` restarts and the driver
  discards anything older than the latest sequence it has seen on this connection.
- Resources (the listener, the token file, the connection) are released exactly once on exit.

## Golden vectors

These are produced by the Rust codec and checked by its tests; a C++ implementation should decode
and re-encode them byte for byte.

```
Hello      token "0123456789abcdef", pid 0x0A0B0C0D
2000000001000000554c4e4b01000000303132333435363738396162636465660d0c0b0a

Welcome    session 0x0102030405060708
1000000002000000010000000807060504030201

Status     streaming
080000002100000002000000

KeyframeRequest
0400000022000000

Frame      id 1, keyframe, no render pose, data aa bb
3e000000110000000100000000000000010000000000000000000000000000000000000000000000000000000000000000000000000000000000000002000000aabb
```

## Latency measurement

The driver and the server do not share a clock, so only durations cross the link. Each `Frame` may carry four: `copy` (Present() entered to the copy into the driver's texture finished), `wait` (until the encoder started), `encode`, and `age` (Present() entered to just before the send). The server adds its own part (time in the queue, then sealing and writing to the headset socket, read when the write returns) and keeps the last 512 pictures. Percentiles go to the console every ten seconds (`info` level) and, once a second, to the driver as `Latency` for the performance panel. `total` is `age` plus the server part; the loopback hop between the two processes is not measured. It ends when the bytes are handed to the operating system, not when the headset shows the picture: headset decode and display time need the headset's own timestamps and are not measured.

The head pose echoed with a picture is looked up as of the moment Present() was entered (minus the `render_pose_age_ms` setting), so time spent copying does not move it. SteamVR's virtual display does not say which pose a frame was rendered with; exact matching needs direct mode, where each submitted layer carries its pose. That is not built.
