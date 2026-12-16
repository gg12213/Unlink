//! The local link between the Unlink server and the SteamVR driver (`docs/driver-link.md`).
//!
//! This is a private loopback protocol, not a headset wire format. The driver captures and
//! encodes frames on the GPU and sends finished HEVC access units; the server sends tracking
//! and connection state back. Messages are length-prefixed and little-endian; the decoder is
//! incremental and bounded, and any error is fatal for the connection.
//!
//! Verification: round trips, fixed golden vectors (also listed in the document so a C++
//! implementation can test against the same bytes) and hostile-input tests. No driver exists
//! yet, so nothing here has been exercised by a second implementation.

use crate::error::ProtoError;

pub const VERSION: u16 = 1;
pub const MAGIC: [u8; 4] = *b"ULNK";
/// Largest message body accepted (an HEVC access unit plus its header).
pub const MAX_BODY: usize = 8 * 1024 * 1024;
pub const TOKEN_LEN: usize = 16;

const T_HELLO: u16 = 0x0001;
const T_WELCOME: u16 = 0x0002;
const T_REJECT: u16 = 0x0003;
const T_STREAM_CONFIG: u16 = 0x0010;
const T_FRAME: u16 = 0x0011;
const T_HAPTIC: u16 = 0x0012;
const T_TRACKING: u16 = 0x0020;
const T_STATUS: u16 = 0x0021;
const T_KEYFRAME_REQUEST: u16 = 0x0022;
const T_FLOOR: u16 = 0x0023;
const T_LATENCY: u16 = 0x0024;
const T_BYE: u16 = 0x0030;

/// Why the server refused a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectReason {
    BadToken = 1,
    BadVersion = 2,
    Busy = 3,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkState {
    /// No headset is connected.
    Idle = 0,
    /// A headset is connecting or starting up; frames are not wanted yet.
    Starting = 1,
    /// The headset is ready for frames.
    Streaming = 2,
    /// The headset went away.
    Disconnected = 3,
}

/// A pose in the headset's tracking space. `time_ns` is the headset clock.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pose {
    /// Unit quaternion `x y z w`.
    pub orientation: [f32; 4],
    /// Metres.
    pub position: [f32; 3],
    pub time_ns: i64,
}

/// One controller's state. Press and touch bits are raw headset bits (most are unmapped).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Controller {
    pub pose: Option<Pose>,
    pub input: Option<ControllerInput>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ControllerInput {
    pub pressed: u32,
    pub touched: u32,
    /// 0 released to 1 fully pressed.
    pub trigger: f32,
    pub grip: f32,
    pub stick: [f32; 2],
}

#[derive(Debug, Clone, PartialEq)]
pub struct Tracking {
    pub sequence: u32,
    /// How old the head sample is, per the server's clock estimate (ns; may be negative).
    pub age_ns: i64,
    pub head: Option<Pose>,
    pub left: Controller,
    pub right: Controller,
    /// Controller velocities as the headset reports them (left, right): angular x y z, then
    /// linear x y z. Appended to the message only when at least one is present.
    pub velocities: [Option<[f32; 6]>; 2],
}

#[derive(Debug, Clone, PartialEq)]
pub struct StreamConfig {
    pub width: u32,
    pub height: u32,
    /// Frames per second times 1000.
    pub fps_milli: u32,
    pub bitrate_kbps: u32,
}

/// Where the time went in the driver for one picture, in microseconds (saturating).
/// The driver and the server do not share a clock, so only durations travel.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameTiming {
    /// Copying the compositor's picture into the driver's own texture.
    pub copy_us: u32,
    /// Waiting for the encoder: from the copy finishing to the encode starting.
    pub wait_us: u32,
    /// The encoder.
    pub encode_us: u32,
    /// From the compositor handing the picture over to the driver sending it.
    pub age_us: u32,
}

impl FrameTiming {
    const WIRE_LEN: usize = 16;
}

/// A summary of recent picture latency, server to driver, for the performance panel. All values
/// are microseconds over the most recent pictures; `total` runs from the compositor handing a
/// picture over to its last byte being written to the headset's socket (the loopback hop between
/// driver and server is not measured and is assumed to be negligible).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Latency {
    pub samples: u32,
    pub total_p50_us: u32,
    pub total_p95_us: u32,
    pub encode_p50_us: u32,
    pub encode_p95_us: u32,
    pub server_p50_us: u32,
    pub server_p95_us: u32,
}

#[derive(Clone, PartialEq)]
pub struct Frame {
    pub frame_id: u64,
    pub keyframe: bool,
    /// The head pose this frame was rendered for (one the server sent in `Tracking`).
    pub render_pose: Option<Pose>,
    /// Where the driver spent its time on this picture, when it measured it.
    pub timing: Option<FrameTiming>,
    /// One HEVC access unit in Annex B form; keyframes include VPS, SPS and PPS.
    pub data: Vec<u8>,
}

// Picture data never appears in logs.
impl std::fmt::Debug for Frame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Frame")
            .field("frame_id", &self.frame_id)
            .field("keyframe", &self.keyframe)
            .field("data_len", &self.data.len())
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Haptic {
    /// 0 = left, 1 = right.
    pub device: u8,
    pub duration_s: f32,
    pub frequency_hz: f32,
    /// 0 to 1.
    pub amplitude: f32,
}

#[derive(Clone, PartialEq)]
pub enum Message {
    Hello {
        token: [u8; TOKEN_LEN],
        pid: u32,
    },
    Welcome {
        session: u64,
    },
    Reject(RejectReason),
    StreamConfig(StreamConfig),
    Frame(Frame),
    Haptic(Haptic),
    Tracking(Tracking),
    Status(LinkState),
    KeyframeRequest,
    /// Server to driver: the height of the floor in the headset's tracking space (metres), as
    /// the headset reported it. The driver lowers its origin by this much.
    Floor {
        y_m: f32,
    },
    /// Server to driver: recent picture latency, for the performance panel.
    Latency(Latency),
    Bye,
}

// The token is a credential.
impl std::fmt::Debug for Message {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Message::Hello { pid, .. } => write!(f, "Hello {{ pid: {pid}, token: <redacted> }}"),
            Message::Welcome { session } => write!(f, "Welcome {{ session: {session} }}"),
            Message::Reject(r) => write!(f, "Reject({r:?})"),
            Message::StreamConfig(c) => write!(f, "{c:?}"),
            Message::Frame(x) => write!(f, "{x:?}"),
            Message::Haptic(h) => write!(f, "{h:?}"),
            Message::Tracking(t) => write!(f, "Tracking {{ sequence: {} }}", t.sequence),
            Message::Status(s) => write!(f, "Status({s:?})"),
            Message::KeyframeRequest => f.write_str("KeyframeRequest"),
            Message::Floor { y_m } => write!(f, "Floor {{ y_m: {y_m} }}"),
            Message::Latency(l) => write!(f, "{l:?}"),
            Message::Bye => f.write_str("Bye"),
        }
    }
}

fn invalid(detail: impl Into<String>) -> ProtoError {
    ProtoError::Invalid {
        what: "driver link message",
        detail: detail.into(),
    }
}

// ----- encoding -----

struct W(Vec<u8>);

impl W {
    fn u16(&mut self, v: u16) {
        self.0.extend(v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.0.extend(v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend(v.to_le_bytes());
    }
    fn i64(&mut self, v: i64) {
        self.0.extend(v.to_le_bytes());
    }
    fn f32(&mut self, v: f32) {
        self.0.extend(v.to_le_bytes());
    }
    fn pose(&mut self, p: &Pose) {
        for v in p.orientation.iter().chain(&p.position) {
            self.f32(*v);
        }
        self.i64(p.time_ns);
    }
    fn zero_pose(&mut self) {
        self.0.extend([0u8; POSE_LEN]);
    }
}

const POSE_LEN: usize = 36;

fn put_head(w: &mut W, pose: &Option<Pose>) {
    w.u32(u32::from(pose.is_some()));
    match pose {
        Some(p) => w.pose(p),
        None => w.zero_pose(),
    }
}

fn put_controller(w: &mut W, c: &Controller) {
    w.u32(u32::from(c.pose.is_some()) | u32::from(c.input.is_some()) << 1);
    match &c.pose {
        Some(p) => w.pose(p),
        None => w.zero_pose(),
    }
    let i = c.input.unwrap_or(ControllerInput {
        pressed: 0,
        touched: 0,
        trigger: 0.0,
        grip: 0.0,
        stick: [0.0; 2],
    });
    w.u32(i.pressed);
    w.u32(i.touched);
    for v in [i.trigger, i.grip, i.stick[0], i.stick[1]] {
        w.f32(v);
    }
}

impl Message {
    /// The full wire form: `len u32` (of what follows), `type u16`, `0 u16`, then the body.
    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        let mut w = W(Vec::new());
        let ty = match self {
            Message::Hello { token, pid } => {
                w.0.extend(MAGIC);
                w.u16(VERSION);
                w.u16(0);
                w.0.extend(token);
                w.u32(*pid);
                T_HELLO
            }
            Message::Welcome { session } => {
                w.u16(VERSION);
                w.u16(0);
                w.u64(*session);
                T_WELCOME
            }
            Message::Reject(r) => {
                w.u16(*r as u16);
                w.u16(0);
                T_REJECT
            }
            Message::StreamConfig(c) => {
                w.u32(c.width);
                w.u32(c.height);
                w.u32(c.fps_milli);
                w.u32(c.bitrate_kbps);
                w.u16(1); // codec: HEVC
                w.u16(0);
                T_STREAM_CONFIG
            }
            Message::Frame(f) => {
                w.u64(f.frame_id);
                w.u32(u32::from(f.keyframe) | u32::from(f.timing.is_some()) << 1);
                put_head(&mut w, &f.render_pose);
                if let Some(t) = &f.timing {
                    for v in [t.copy_us, t.wait_us, t.encode_us, t.age_us] {
                        w.u32(v);
                    }
                }
                let len = u32::try_from(f.data.len())
                    .ok()
                    .filter(|n| *n as usize <= MAX_BODY - FRAME_FIXED - FrameTiming::WIRE_LEN)
                    .ok_or_else(|| invalid("frame data too large"))?;
                w.u32(len);
                w.0.extend(&f.data);
                T_FRAME
            }
            Message::Haptic(h) => {
                w.0.extend([h.device, 0, 0, 0]);
                for v in [h.duration_s, h.frequency_hz, h.amplitude] {
                    w.f32(v);
                }
                T_HAPTIC
            }
            Message::Tracking(t) => {
                w.u32(t.sequence);
                w.u32(0);
                w.i64(t.age_ns);
                put_head(&mut w, &t.head);
                put_controller(&mut w, &t.left);
                put_controller(&mut w, &t.right);
                if t.velocities.iter().any(Option::is_some) {
                    for v in &t.velocities {
                        w.u32(u32::from(v.is_some()));
                        for x in v.unwrap_or_default() {
                            w.f32(x);
                        }
                    }
                }
                T_TRACKING
            }
            Message::Status(s) => {
                w.u16(*s as u16);
                w.u16(0);
                T_STATUS
            }
            Message::KeyframeRequest => T_KEYFRAME_REQUEST,
            Message::Floor { y_m } => {
                if !y_m.is_finite() || y_m.abs() > 20.0 {
                    return Err(invalid("floor height out of range"));
                }
                w.f32(*y_m);
                T_FLOOR
            }
            Message::Latency(l) => {
                for v in [
                    l.samples,
                    l.total_p50_us,
                    l.total_p95_us,
                    l.encode_p50_us,
                    l.encode_p95_us,
                    l.server_p50_us,
                    l.server_p95_us,
                ] {
                    w.u32(v);
                }
                T_LATENCY
            }
            Message::Bye => T_BYE,
        };
        let body = w.0;
        if body.len() > MAX_BODY {
            return Err(invalid("message too large"));
        }
        let mut out = Vec::with_capacity(8 + body.len());
        out.extend(((body.len() + 4) as u32).to_le_bytes());
        out.extend(ty.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend(body);
        Ok(out)
    }
}

/// Bytes of a frame message before its data: id, flags, head entry, data length.
const FRAME_FIXED: usize = 8 + 4 + 4 + POSE_LEN + 4;

// ----- decoding -----

struct R<'a>(&'a [u8]);

impl R<'_> {
    fn remaining(&self) -> usize {
        self.0.len()
    }
    fn take<const N: usize>(&mut self) -> Result<[u8; N], ProtoError> {
        if self.0.len() < N {
            return Err(invalid("message shorter than its type requires"));
        }
        let (a, b) = self.0.split_at(N);
        self.0 = b;
        Ok(a.try_into().expect("N bytes"))
    }
    fn u16(&mut self) -> Result<u16, ProtoError> {
        self.take().map(u16::from_le_bytes)
    }
    fn u32(&mut self) -> Result<u32, ProtoError> {
        self.take().map(u32::from_le_bytes)
    }
    fn u64(&mut self) -> Result<u64, ProtoError> {
        self.take().map(u64::from_le_bytes)
    }
    fn i64(&mut self) -> Result<i64, ProtoError> {
        self.take().map(i64::from_le_bytes)
    }
    fn f32(&mut self) -> Result<f32, ProtoError> {
        let v = f32::from_le_bytes(self.take()?);
        if v.is_finite() {
            Ok(v)
        } else {
            Err(invalid("non-finite number"))
        }
    }
    fn reserved16(&mut self) -> Result<(), ProtoError> {
        if self.u16()? == 0 {
            Ok(())
        } else {
            Err(invalid("reserved field is not zero"))
        }
    }
    fn pose(&mut self) -> Result<Pose, ProtoError> {
        let mut o = [0f32; 4];
        let mut p = [0f32; 3];
        for v in o.iter_mut().chain(p.iter_mut()) {
            *v = self.f32()?;
        }
        Ok(Pose {
            orientation: o,
            position: p,
            time_ns: self.i64()?,
        })
    }
    fn head(&mut self) -> Result<Option<Pose>, ProtoError> {
        let flags = self.u32()?;
        let pose = self.pose()?;
        match flags {
            0 => Ok(None),
            1 => Ok(Some(pose)),
            _ => Err(invalid("unknown pose flags")),
        }
    }
    fn velocity(&mut self) -> Result<Option<[f32; 6]>, ProtoError> {
        let flags = self.u32()?;
        if flags & !1 != 0 {
            return Err(invalid("unknown velocity flags"));
        }
        let mut v = [0f32; 6];
        for x in &mut v {
            *x = self.f32()?;
        }
        Ok((flags & 1 != 0).then_some(v))
    }

    fn controller(&mut self) -> Result<Controller, ProtoError> {
        let flags = self.u32()?;
        if flags & !3 != 0 {
            return Err(invalid("unknown controller flags"));
        }
        let pose = self.pose()?;
        let pressed = self.u32()?;
        let touched = self.u32()?;
        let (trigger, grip, x, y) = (self.f32()?, self.f32()?, self.f32()?, self.f32()?);
        Ok(Controller {
            pose: (flags & 1 != 0).then_some(pose),
            input: (flags & 2 != 0).then_some(ControllerInput {
                pressed,
                touched,
                trigger,
                grip,
                stick: [x, y],
            }),
        })
    }
    fn done(&self) -> Result<(), ProtoError> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(invalid("trailing bytes"))
        }
    }
}

/// Decode one message of known type from its body.
pub fn decode_body(ty: u16, body: &[u8]) -> Result<Message, ProtoError> {
    let mut r = R(body);
    let m = match ty {
        T_HELLO => {
            if r.take::<4>()? != MAGIC {
                return Err(invalid("bad magic"));
            }
            let version = r.u16()?;
            r.reserved16()?;
            if version != VERSION {
                return Err(ProtoError::Unsupported {
                    what: "driver link version",
                    detail: version.to_string(),
                });
            }
            Message::Hello {
                token: r.take()?,
                pid: r.u32()?,
            }
        }
        T_WELCOME => {
            let version = r.u16()?;
            r.reserved16()?;
            if version != VERSION {
                return Err(ProtoError::Unsupported {
                    what: "driver link version",
                    detail: version.to_string(),
                });
            }
            Message::Welcome { session: r.u64()? }
        }
        T_REJECT => {
            let reason = match r.u16()? {
                1 => RejectReason::BadToken,
                2 => RejectReason::BadVersion,
                3 => RejectReason::Busy,
                _ => return Err(invalid("unknown reject reason")),
            };
            r.reserved16()?;
            Message::Reject(reason)
        }
        T_STREAM_CONFIG => {
            let c = StreamConfig {
                width: r.u32()?,
                height: r.u32()?,
                fps_milli: r.u32()?,
                bitrate_kbps: r.u32()?,
            };
            if r.u16()? != 1 {
                return Err(invalid("unsupported codec"));
            }
            r.reserved16()?;
            if c.width == 0 || c.height == 0 || c.fps_milli == 0 {
                return Err(invalid("zero stream dimension"));
            }
            Message::StreamConfig(c)
        }
        T_FRAME => {
            let frame_id = r.u64()?;
            let flags = r.u32()?;
            if flags & !3 != 0 {
                return Err(invalid("unknown frame flags"));
            }
            let render_pose = r.head()?;
            let timing = if flags & 2 != 0 {
                Some(FrameTiming {
                    copy_us: r.u32()?,
                    wait_us: r.u32()?,
                    encode_us: r.u32()?,
                    age_us: r.u32()?,
                })
            } else {
                None
            };
            let len = r.u32()? as usize;
            if r.0.len() != len || len == 0 {
                return Err(invalid("frame data length mismatch"));
            }
            Message::Frame(Frame {
                frame_id,
                keyframe: flags & 1 != 0,
                render_pose,
                timing,
                data: std::mem::take(&mut r.0).to_vec(),
            })
        }
        T_HAPTIC => {
            let [device, a, b, c] = r.take::<4>()?;
            if device > 1 || (a | b | c) != 0 {
                return Err(invalid("bad haptic device"));
            }
            let h = Haptic {
                device,
                duration_s: r.f32()?,
                frequency_hz: r.f32()?,
                amplitude: r.f32()?,
            };
            if h.duration_s < 0.0 || h.frequency_hz < 0.0 || !(0.0..=1.0).contains(&h.amplitude) {
                return Err(invalid("haptic value out of range"));
            }
            Message::Haptic(h)
        }
        T_TRACKING => {
            let sequence = r.u32()?;
            if r.u32()? != 0 {
                return Err(invalid("reserved field is not zero"));
            }
            Message::Tracking(Tracking {
                sequence,
                age_ns: r.i64()?,
                head: r.head()?,
                left: r.controller()?,
                right: r.controller()?,
                velocities: if r.remaining() == 0 {
                    [None; 2]
                } else {
                    [r.velocity()?, r.velocity()?]
                },
            })
        }
        T_STATUS => {
            let s = match r.u16()? {
                0 => LinkState::Idle,
                1 => LinkState::Starting,
                2 => LinkState::Streaming,
                3 => LinkState::Disconnected,
                _ => return Err(invalid("unknown link state")),
            };
            r.reserved16()?;
            Message::Status(s)
        }
        T_KEYFRAME_REQUEST => Message::KeyframeRequest,
        T_FLOOR => {
            let y_m = r.f32()?;
            if !y_m.is_finite() || y_m.abs() > 20.0 {
                return Err(invalid("floor height out of range"));
            }
            Message::Floor { y_m }
        }
        T_LATENCY => Message::Latency(Latency {
            samples: r.u32()?,
            total_p50_us: r.u32()?,
            total_p95_us: r.u32()?,
            encode_p50_us: r.u32()?,
            encode_p95_us: r.u32()?,
            server_p50_us: r.u32()?,
            server_p95_us: r.u32()?,
        }),
        T_BYE => Message::Bye,
        other => {
            return Err(ProtoError::Unsupported {
                what: "driver link message type",
                detail: format!("{other:#06x}"),
            });
        }
    };
    r.done()?;
    Ok(m)
}

/// Incremental decoder. After an `Err` the stream cannot be trusted: close the connection.
#[derive(Debug, Default)]
pub struct Decoder {
    buf: Vec<u8>,
}

impl Decoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    pub fn next_message(&mut self) -> Result<Option<Message>, ProtoError> {
        if self.buf.len() < 4 {
            return Ok(None);
        }
        let len = u32::from_le_bytes(self.buf[0..4].try_into().expect("4 bytes")) as usize;
        if !(4..=MAX_BODY + 4).contains(&len) {
            return Err(invalid(format!("message length {len}")));
        }
        if self.buf.len() < 4 + len {
            return Ok(None);
        }
        let ty = u16::from_le_bytes(self.buf[4..6].try_into().expect("2 bytes"));
        let reserved = u16::from_le_bytes(self.buf[6..8].try_into().expect("2 bytes"));
        if reserved != 0 {
            return Err(invalid("reserved field is not zero"));
        }
        let msg = decode_body(ty, &self.buf[8..4 + len]);
        self.buf.drain(..4 + len);
        msg.map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pose(n: f32) -> Pose {
        Pose {
            orientation: [0.0, 0.0, 0.0, 1.0],
            position: [n, n + 1.0, n + 2.0],
            time_ns: 1_000 + n as i64,
        }
    }

    #[test]
    fn controller_velocities_are_an_optional_tail() {
        let plain = Message::Tracking(tracking()).encode().unwrap();
        let mut t = tracking();
        t.velocities = [Some([1.0, 2.0, 3.0, 4.0, 5.0, 6.0]), None];
        let with = Message::Tracking(t.clone()).encode().unwrap();
        assert_eq!(plain.len(), 8 + 184);
        assert_eq!(with.len(), plain.len() + 56);
        for (bytes, want) in [(plain, tracking()), (with, t)] {
            let mut d = Decoder::new();
            d.push(&bytes);
            assert_eq!(d.next_message().unwrap(), Some(Message::Tracking(want)));
        }
    }

    fn tracking() -> Tracking {
        Tracking {
            velocities: [None; 2],
            sequence: 9,
            age_ns: -5,
            head: Some(pose(1.0)),
            left: Controller {
                pose: Some(pose(2.0)),
                input: Some(ControllerInput {
                    pressed: 0x100,
                    touched: 0x18,
                    trigger: 0.5,
                    grip: 0.25,
                    stick: [-1.0, 0.75],
                }),
            },
            right: Controller {
                pose: None,
                input: None,
            },
        }
    }

    fn all() -> Vec<Message> {
        vec![
            Message::Hello {
                token: [7; TOKEN_LEN],
                pid: 4242,
            },
            Message::Welcome {
                session: 0x0102_0304_0506_0708,
            },
            Message::Reject(RejectReason::Busy),
            Message::StreamConfig(StreamConfig {
                width: 3664,
                height: 1920,
                fps_milli: 90_000,
                bitrate_kbps: 150_000,
            }),
            Message::Frame(Frame {
                frame_id: 77,
                keyframe: true,
                render_pose: Some(pose(3.0)),
                timing: None,
                data: vec![0, 0, 0, 1, 0x40, 1, 2, 3],
            }),
            Message::Frame(Frame {
                frame_id: 78,
                keyframe: false,
                render_pose: None,
                timing: None,
                data: vec![9; 100],
            }),
            Message::Haptic(Haptic {
                device: 1,
                duration_s: 0.6,
                frequency_hz: 120.0,
                amplitude: 0.8,
            }),
            Message::Tracking(tracking()),
            Message::Status(LinkState::Streaming),
            Message::KeyframeRequest,
            Message::Floor { y_m: -0.621 },
            Message::Frame(Frame {
                frame_id: 79,
                keyframe: false,
                render_pose: Some(pose(4.0)),
                timing: Some(FrameTiming {
                    copy_us: 300,
                    wait_us: 1_200,
                    encode_us: 4_100,
                    age_us: 6_000,
                }),
                data: vec![0, 0, 1, 2],
            }),
            Message::Latency(Latency {
                samples: 512,
                total_p50_us: 14_000,
                total_p95_us: 22_000,
                encode_p50_us: 4_000,
                encode_p95_us: 6_000,
                server_p50_us: 900,
                server_p95_us: 2_500,
            }),
            Message::Bye,
        ]
    }

    #[test]
    fn every_message_round_trips_in_any_chunking() {
        let msgs = all();
        let wire: Vec<u8> = msgs.iter().flat_map(|m| m.encode().unwrap()).collect();
        for chunk in [1, 3, 7, 4096, wire.len()] {
            let mut d = Decoder::new();
            let mut out = Vec::new();
            for c in wire.chunks(chunk) {
                d.push(c);
                while let Some(m) = d.next_message().unwrap() {
                    out.push(m);
                }
            }
            assert_eq!(out, msgs, "chunk size {chunk}");
        }
    }

    /// Fixed vectors, repeated in `docs/driver-link.md` for the C++ side.
    #[test]
    fn golden_vectors_are_stable() {
        let hello = Message::Hello {
            token: *b"0123456789abcdef",
            pid: 0x0A0B_0C0D,
        };
        assert_eq!(
            hex(&hello.encode().unwrap()),
            "2000000001000000554c4e4b01000000303132333435363738396162636465660d0c0b0a"
        );
        assert_eq!(
            hex(&Message::Welcome {
                session: 0x0102_0304_0506_0708
            }
            .encode()
            .unwrap()),
            "1000000002000000010000000807060504030201"
        );
        assert_eq!(
            hex(&Message::Status(LinkState::Streaming).encode().unwrap()),
            "080000002100000002000000"
        );
        assert_eq!(
            hex(&Message::KeyframeRequest.encode().unwrap()),
            "0400000022000000"
        );
        assert_eq!(
            hex(&Message::Floor { y_m: 1.5 }.encode().unwrap()),
            "08000000230000000000c03f"
        );
        assert!(Message::Floor { y_m: f32::NAN }.encode().is_err());
        assert!(Message::Floor { y_m: 99.0 }.encode().is_err());
        let frame = Message::Frame(Frame {
            frame_id: 1,
            keyframe: true,
            render_pose: None,
            timing: None,
            data: vec![0xAA, 0xBB],
        });
        let enc = frame.encode().unwrap();
        assert_eq!(enc.len(), 8 + FRAME_FIXED + 2);
        assert_eq!(
            hex(&enc),
            "3e000000110000000100000000000000010000000000000000000000000000000000000000000000000000000000000000000000000000000000000002000000aabb"
        );
        assert_eq!(hex(&enc[enc.len() - 6..]), "02000000aabb");
    }

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    #[test]
    fn tracking_has_its_documented_size() {
        let enc = Message::Tracking(tracking()).encode().unwrap();
        assert_eq!(enc.len(), 8 + 8 + 8 + 40 + 64 + 64);
    }

    #[test]
    fn hostile_input_is_rejected_without_panicking() {
        let mut bad: Vec<Vec<u8>> = Vec::new();
        for m in all() {
            let enc = m.encode().unwrap();
            // Every truncated body (with a consistent length prefix) must fail or decode cleanly.
            for cut in 0..enc.len() - 8 {
                let mut e = enc[..8 + cut].to_vec();
                e[0..4].copy_from_slice(&((4 + cut) as u32).to_le_bytes());
                bad.push(e);
            }
            // Trailing byte.
            let mut e = enc.clone();
            e.push(0);
            let n = (e.len() - 4) as u32;
            e[0..4].copy_from_slice(&n.to_le_bytes());
            bad.push(e);
        }
        for e in bad {
            let mut d = Decoder::new();
            d.push(&e);
            let _ = d.next_message();
        }
        for e in [
            vec![0, 0, 0, 0],                   // length below the type field
            u32::MAX.to_le_bytes().to_vec(),    // absurd length
            vec![4, 0, 0, 0, 0xff, 0xff, 0, 0], // unknown type
            vec![4, 0, 0, 0, 0x30, 0, 1, 0],    // nonzero reserved
        ] {
            let mut d = Decoder::new();
            d.push(&e);
            assert!(d.next_message().is_err(), "{e:?}");
        }
    }

    #[test]
    fn values_that_would_poison_the_driver_are_rejected() {
        let mut t = tracking();
        t.head = Some(Pose {
            orientation: [f32::NAN, 0.0, 0.0, 1.0],
            ..pose(0.0)
        });
        let mut d = Decoder::new();
        d.push(&Message::Tracking(t).encode().unwrap());
        assert!(d.next_message().is_err(), "NaN pose");
        for h in [
            Haptic {
                device: 2,
                duration_s: 1.0,
                frequency_hz: 1.0,
                amplitude: 0.5,
            },
            Haptic {
                device: 0,
                duration_s: -1.0,
                frequency_hz: 1.0,
                amplitude: 0.5,
            },
            Haptic {
                device: 0,
                duration_s: 1.0,
                frequency_hz: 1.0,
                amplitude: 1.5,
            },
        ] {
            let mut d = Decoder::new();
            d.push(&Message::Haptic(h).encode().unwrap());
            assert!(d.next_message().is_err());
        }
        let empty = Message::Frame(Frame {
            frame_id: 1,
            keyframe: false,
            render_pose: None,
            timing: None,
            data: Vec::new(),
        });
        let mut d = Decoder::new();
        d.push(&empty.encode().unwrap());
        assert!(d.next_message().is_err(), "a frame needs data");
    }

    #[test]
    fn debug_never_shows_tokens_or_picture_bytes() {
        let s = format!(
            "{:?} {:?}",
            Message::Hello {
                token: [0xAB; 16],
                pid: 1
            },
            Frame {
                frame_id: 1,
                keyframe: true,
                render_pose: None,
                timing: None,
                data: vec![0xCD; 4]
            }
        );
        assert!(!s.contains("171") && !s.to_lowercase().contains("ab") && !s.contains("205"));
        assert!(s.contains("redacted") && s.contains("data_len"));
    }

    #[test]
    fn a_wrong_version_or_magic_hello_is_refused() {
        let mut good = Message::Hello {
            token: [1; 16],
            pid: 1,
        }
        .encode()
        .unwrap();
        good[12] = 2; // version low byte
        let mut d = Decoder::new();
        d.push(&good);
        assert!(matches!(
            d.next_message(),
            Err(ProtoError::Unsupported { .. })
        ));
        let mut bad = Message::Hello {
            token: [1; 16],
            pid: 1,
        }
        .encode()
        .unwrap();
        bad[8] = b'X';
        let mut d = Decoder::new();
        d.push(&bad);
        assert!(d.next_message().is_err());
    }

    #[test]
    fn frame_timing_and_latency_have_fixed_encodings() {
        let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        let m = Message::Latency(Latency {
            samples: 1,
            total_p50_us: 2,
            total_p95_us: 3,
            encode_p50_us: 4,
            encode_p95_us: 5,
            server_p50_us: 6,
            server_p95_us: 7,
        });
        assert_eq!(
            hex(&m.encode().unwrap()),
            "200000002400000001000000020000000300000004000000050000000600000007000000"
        );
        // Flag bit 1 announces the four timing words after the head entry; without it the
        // frame is exactly the older layout.
        let with = Message::Frame(Frame {
            frame_id: 1,
            keyframe: false,
            render_pose: None,
            timing: Some(FrameTiming {
                copy_us: 1,
                wait_us: 2,
                encode_us: 3,
                age_us: 4,
            }),
            data: vec![0, 0, 1],
        })
        .encode()
        .unwrap();
        let without = Message::Frame(Frame {
            frame_id: 1,
            keyframe: false,
            render_pose: None,
            timing: None,
            data: vec![0, 0, 1],
        })
        .encode()
        .unwrap();
        assert_eq!(with.len(), without.len() + 16);
        assert_eq!(with[8 + 8], 2, "flags: timing present");
        assert_eq!(without[8 + 8], 0);
        let mut bad = with.clone();
        bad[8 + 8] = 4; // an unknown flag stays an error
        let mut d = Decoder::new();
        d.push(&bad);
        assert!(d.next_message().is_err());
    }
}
