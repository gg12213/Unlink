//! Sans-IO state machine for the raw launch connection that follows pairing.
//!
//! After `Pairing` the headset opens two plain TCP connections to the launch port. This
//! session reads the bytes the headset sends on its *client* socket, and produces the bytes to
//! write on the *server* socket. It performs the built-in handshake
//! `Invite -> OK -> InviteAck -> CodeGeneration -> CodeGenerationAck -> Pairing -> PairingAck ->
//! Echo` (note 11 section 19), then counts the topic frames that follow (section 35). It owns
//! no sockets or clock: callers pass `now`, nanoseconds on any monotonic clock.
//!
//! Status: the handshake follows the prototype and captured layouts; it is verified against a
//! simulated headset only. Topic traffic is counted, not interpreted; no reply to RUNTIMEIPC,
//! pose or audio topics exists yet, so a headset will stay on its loading screen.

use std::collections::BTreeMap;
use std::time::Instant;

const NS_PER_MS: u64 = 1_000_000;
/// Delay between the RUNTIMEIPC confirmation and the still image (the prototype waited 2 s).
const VIDEO_DELAY_NS: u64 = 2_000_000_000;
const AUDIO_DELAY_NS: u64 = 1_000_000_000;
/// The boundary request starts this long after the RUNTIMEIPC confirmation.
const FLOOR_DELAY_NS: u64 = 1_000_000_000;
/// The headset has this long to answer the whole boundary exchange.
const FLOOR_TIMEOUT_NS: u64 = 10_000_000_000;
const AUDIO_BLOCK_NS: u64 = 10_000_000;
const TONE_HZ: f32 = 440.0;
const TONE_AMPLITUDE: f32 = 0.05;
/// Frame period for the repeated still image (15 frames/s, the prototype's software rate).
const FRAME_INTERVAL_NS: u64 = 66_666_667;
/// Pictures sent per pass in stream mode; a full pass means more may be waiting.
const STREAM_BURST: usize = 4;
/// How long an idle stream waits before looking at its source again. Pictures normally wake the
/// session as events; this only covers a wake that never came.
const STREAM_WATCHDOG_NS: u64 = 20_000_000;
/// With this much already waiting to be written to the headset, no further picture is taken from
/// the source. Writes happen on their own thread, so this is the only thing that keeps a slow
/// network from collecting seconds of old pictures: they wait in the source instead, which drops
/// them when it overflows. About one maximum-size picture.
pub(crate) const VIDEO_BACKLOG_BYTES: usize = 256 * 1024;
/// Frames sent before slices start naming the mesh (the prototype's bootstrap).
const BOOTSTRAP_FRAMES: u64 = 15;
/// How long an unanswered clock probe blocks the next one.
const PROBE_TIMEOUT_NS: i64 = 1_000_000_000;
const MAX_CLOCK_SAMPLES: usize = 32;

use unlink_proto::audio;
use unlink_proto::builtin::{self, Builtin};
use unlink_proto::control::MessageType;
use unlink_proto::launch::{
    EchoBody, build_stream_code_generation, build_stream_ok, read_invite_session,
};
use unlink_proto::media::{self, FrameInfo, Image};
use unlink_proto::pairing::build_pairing;
use unlink_proto::ripc::{self, Capabilities, KIND_CONFIRM, KIND_PC_OFFER, StartupReceiver};
use unlink_proto::ripc_call;
use unlink_proto::slice::SliceKey;
use unlink_proto::tracking::{self, Poses, Reassembler};
use unlink_proto::transport::FrameDecoder;

/// Where the handshake stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stage {
    AwaitInvite,
    AwaitInviteAck,
    AwaitCodeGenerationAck,
    AwaitPairingAck,
    AwaitEcho,
    /// Handshake done; topic frames are flowing.
    Established,
}

impl Stage {
    pub fn describe(self) -> &'static str {
        match self {
            Stage::AwaitInvite => "waiting for the headset's launch invitation",
            Stage::AwaitInviteAck => "waiting for the headset to accept the launch reply",
            Stage::AwaitCodeGenerationAck => "waiting for the headset to acknowledge the code step",
            Stage::AwaitPairingAck => "waiting for the headset to finish the launch pairing step",
            Stage::AwaitEcho => "waiting for the headset's first clock-sync message",
            Stage::Established => "established",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    Timeout(Stage),
    PeerClosed(Stage),
    /// The headset sent `InviteError`.
    HeadsetRejected(Stage),
    /// The headset sent `Bye`.
    HeadsetClosed(Stage),
    Unexpected {
        got: MessageType,
        stage: Stage,
    },
    Malformed {
        stage: Stage,
        detail: String,
    },
}

impl Failure {
    pub fn guidance(&self) -> String {
        match self {
            Failure::Timeout(s) => format!("Timed out {}.", s.describe()),
            Failure::PeerClosed(s) => format!("The headset disconnected while {}.", s.describe()),
            Failure::HeadsetRejected(s) => {
                format!("The headset rejected the launch while {}.", s.describe())
            }
            Failure::HeadsetClosed(Stage::Established) => "The headset ended the session.".into(),
            Failure::HeadsetClosed(s) => {
                format!("The headset ended the session while {}.", s.describe())
            }
            Failure::Unexpected { got, stage } => {
                format!("Unexpected {got:?} message while {}.", stage.describe())
            }
            Failure::Malformed { stage, detail } => {
                format!(
                    "Unreadable data from the headset while {}: {detail}.",
                    stage.describe()
                )
            }
        }
    }
}

/// Progress of the RUNTIMEIPC startup exchange.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeIpc {
    OfferSent,
    HeadsetOfferReceived,
    ConfirmSent,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Notice {
    Reached(Stage),
    RuntimeIpc(RuntimeIpc),
    /// The first Echo reply was measured; the clock offset is known.
    ClockSynced,
    /// The still image was written to the headset.
    StillImageSent,
    /// The rectification mesh was written; repeated frames follow.
    MeshSent,
    /// A picture was too large for one slice frame and was not sent (`len` is the picture size).
    /// Reported for the 1st, 2nd, 4th, 8th... drop only.
    FrameTooLarge {
        len: usize,
    },
    /// A picture with timing was written to the headset's socket (only for pictures whose
    /// source measured them). The receiver reads the clock: this layer has none to offer.
    PictureSent(PictureTiming),
    /// Writing to the headset's socket blocked for `ms`: the network is slower than the stream.
    /// Raised by the socket layer, never by the session itself.
    WriteStalled {
        ms: u32,
    },
    /// A fresh tracking snapshot for the driver (at most every 4 ms).
    Tracking(Box<unlink_proto::driver_link::Tracking>),
    /// The headset reported the height of the floor in its tracking space (metres), and how
    /// many outline points the boundary had.
    Floor {
        y_m: f32,
        points: usize,
    },
    /// The test tone started.
    ToneStarted,
    /// A line about audio from the headset's own log.
    HeadsetAudioLog(String),
    /// The loudest microphone sample in the last second (signed 16-bit scale).
    Microphone {
        peak: u16,
    },
    /// A controller's press or touch bits changed (raw wire bits; most are unmapped).
    Input {
        device: u8,
        pressed: u32,
        touched: u32,
    },
    /// The boundary request got no usable answer; the fixed floor offset stays in effect.
    FloorUnavailable(&'static str),
    /// The headset answered the boundary request but the answer did not parse; carries a
    /// description of its shape (sizes and the type tag, never the outline).
    FloorBadReply(String),
    /// The head pose, at most once a second: millimetres and orientation in thousandths.
    Head {
        position_mm: [i32; 3],
        orientation_milli: [i32; 4],
    },
    Failed(Failure),
}

#[derive(Debug, Default, PartialEq)]
pub struct Output {
    /// Bytes to write on the server socket.
    pub to_peer: Vec<u8>,
    pub notices: Vec<Notice>,
}

/// Per-stage limits in milliseconds.
#[derive(Debug, Clone, Copy)]
pub struct Timeouts {
    pub invite_ms: u64,
    pub step_ms: u64,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            invite_ms: 30_000,
            step_ms: 10_000,
        }
    }
}

/// What to show once the headset is ready.
pub enum Video {
    /// No picture (audio only).
    None,
    /// One picture, repeated.
    Still(Image),
    /// A live source, polled when a frame is due (`None` repeats the last picture).
    Live(Box<dyn FnMut() -> Option<Picture> + Send>),
    /// An ordered stream with inter-frame prediction: every picture exactly once, in order,
    /// sent as soon as it is available, never repeated (a repeated delta picture corrupts the
    /// headset decoder). The first picture must be a keyframe with parameter sets.
    Stream(Box<dyn FnMut() -> Option<Picture> + Send>),
}

impl std::fmt::Debug for Video {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Video::None => "Video::None",
            Video::Still(_) => "Video::Still",
            Video::Live(_) => "Video::Live",
            Video::Stream(_) => "Video::Stream",
        })
    }
}

/// Video to send: the media key (from this run's pairing), the pictures and the frame rate.
#[derive(Debug)]
pub struct Media {
    pub key: SliceKey,
    pub video: Video,
    pub fps: u32,
    /// Display refresh rate announced to the headset in the raw `OK` (72, 80, 90 or 120).
    pub refresh_hz: u32,
    /// Vibration requests to forward to the headset's controllers.
    pub haptics: Option<HapticSource>,
    /// PC audio to play on the headset (instead of the test tone).
    pub audio: Option<AudioSource>,
    /// Where the headset microphone's samples go.
    pub mic: Option<crate::audio_mic::MicSink>,
    /// Also play the diagnostic tone.
    pub tone: bool,
    /// Ask the headset for its play-area boundary and report the floor height (unverified on
    /// a headset).
    pub floor: bool,
}

/// One encoded picture from a live source, with what the source knows about it.
#[derive(Clone, PartialEq)]
pub struct Picture {
    pub image: Image,
    /// The head pose it was rendered for (headset clock); `None` uses the latest tracked pose.
    pub pose: Option<unlink_proto::tracking::Pose>,
    /// Width and height in pixels of both eyes together; `None` assumes 1920x1088.
    pub size: Option<(u32, u32)>,
    /// What is known about the picture's journey so far; `None` for sources that do not measure.
    pub timing: Option<PictureTiming>,
}

/// A picture's journey up to the session: the driver's own durations and two instants taken in
/// this process (the session itself never reads a clock).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PictureTiming {
    pub driver: Option<unlink_proto::driver_link::FrameTiming>,
    /// When the server's link thread received the picture.
    pub received_at: Instant,
    /// When the session took it from the queue.
    pub popped_at: Option<Instant>,
}

impl std::fmt::Debug for Picture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Picture")
            .field("video_len", &self.image.video.len())
            .field("pose", &self.pose.is_some())
            .field("size", &self.size)
            .finish()
    }
}

impl Picture {
    pub fn new(image: Image) -> Self {
        Self {
            image,
            pose: None,
            size: None,
            timing: None,
        }
    }
}

/// One vibration request from the SteamVR driver.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HapticEvent {
    /// 0 = left hand, 1 = right.
    pub hand: u8,
    /// How long to vibrate; the session sends a stop after it. 0 means until the next event.
    pub duration_s: f32,
    pub frequency_hz: f32,
    pub amplitude: f32,
}

/// Where haptic requests come from (polled; `None` when there are none).
pub struct HapticSource(pub Box<dyn FnMut() -> Option<HapticEvent> + Send>);

impl std::fmt::Debug for HapticSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HapticSource")
    }
}

/// The topic the headset sends its own log on, as records with embedded text.
const LOG_CHANNEL: u8 = 0x21;

/// Picks the audio player's lines out of the headset's log, a bounded number of them: enough to
/// see whether playback started, unmuted and receives blocks. Nothing else is read or kept.
#[derive(Debug, Default)]
struct HeadsetAudioLog {
    shown: u32,
    metrics: u32,
}

impl HeadsetAudioLog {
    fn lines(&mut self, payload: &[u8]) -> Vec<String> {
        const WANTED: [&str; 2] = ["AudioPlayer", "audio control type"];
        let mut found = Vec::new();
        for run in payload.split(|b| !(0x20..0x7f).contains(b)) {
            if self.shown >= 60 || run.len() < 11 {
                continue;
            }
            let text = String::from_utf8_lossy(run);
            let Some(at) = WANTED.iter().find_map(|w| text.find(w)) else {
                continue;
            };
            let line: String = text[at..].chars().take(160).collect();
            if line.contains("Metrics") {
                self.metrics += 1;
                if self.metrics > 12 {
                    continue;
                }
            }
            self.shown += 1;
            found.push(line);
        }
        found
    }
}

/// Where PC audio comes from: 10 ms stereo `f32` blocks (3,840 bytes), `None` when none is ready.
pub struct AudioSource(pub Box<dyn FnMut() -> Option<Vec<u8>> + Send>);

impl std::fmt::Debug for AudioSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AudioSource")
    }
}

/// A producer of encoded pictures (a live encoder behind a closure). Never `Debug`-printed.
struct FrameSource(Box<dyn FnMut() -> Option<Picture> + Send>);

impl std::fmt::Debug for FrameSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FrameSource")
    }
}

#[derive(Debug)]
pub struct ControlSession {
    stage: Stage,
    timeouts: Timeouts,
    decoder: FrameDecoder,
    next_seq: u32,
    session: (u16, u64),
    echo_id: u32,
    failure: Option<Failure>,
    deadline: Option<u64>,
    topics: BTreeMap<(u8, u8), u64>,
    pose_topic: Reassembler,
    input_topic: Reassembler,
    latest_poses: Option<Poses>,
    last_buttons: [Option<(u32, u32)>; 2],
    next_head_notice: u64,
    latest_inputs: [Option<tracking::ControllerInput>; 2],
    tracking_dirty: bool,
    tracking_seq: u32,
    next_tracking_at: u64,
    tone: bool,
    audio_due: Option<u64>,
    audio_started: bool,
    audio_next_at: u64,
    audio_seq: u32,
    audio_samples: u64,
    mic: Reassembler,
    mic_peak: u16,
    next_mic_notice: u64,
    local_caps: Capabilities,
    ripc_receiver: StartupReceiver,
    peer_caps: Option<Capabilities>,
    ripc_started: bool,
    ripc_confirmed: bool,
    ripc_seq: u32,
    floor_seeds: Option<[u32; 2]>,
    floor: Option<ripc_call::FloorExchange>,
    floor_due: Option<u64>,
    floor_deadline: Option<u64>,
    messages: ripc_call::MessageReader,
    /// `(round trip, offset)` per accepted Echo reply, newest last; offset is headset clock minus ours.
    clock_samples: Vec<(i64, i64)>,
    pending_echo: Option<(u32, i64)>,
    media_key: Option<SliceKey>,
    refresh_hz: u32,
    haptic_source: Option<HapticSource>,
    audio_source: Option<AudioSource>,
    mic_sink: Option<crate::audio_mic::MicSink>,
    headset_log: HeadsetAudioLog,
    haptic_seq: u32,
    /// Stops to send: `(due, hand)`.
    haptic_stops: Vec<(u64, u8)>,
    haptic_reset_sent: bool,
    /// The picture sent next (and repeated until the source supplies a newer one).
    current: Option<Image>,
    current_pose: Option<unlink_proto::tracking::Pose>,
    current_size: Option<(u32, u32)>,
    current_timing: Option<PictureTiming>,
    source: Option<FrameSource>,
    video_due: Option<u64>,
    video_started: bool,
    dropped_frames: u64,
    /// Bytes the caller still has to write to the headset.
    backlog: usize,
    /// A predicted picture was lost: nothing is sent until the next keyframe.
    awaiting_keyframe: bool,
    /// The parameter sets the headset has been given.
    sent_config: Vec<u8>,
    stream: bool,
    frame_index: u64,
    slice_seq: u32,
    next_frame_at: u64,
    frame_interval_ns: u64,
}

impl ControlSession {
    pub fn new(timeouts: Timeouts, now: u64) -> Self {
        Self {
            stage: Stage::AwaitInvite,
            deadline: Some(now.saturating_add(timeouts.invite_ms * NS_PER_MS)),
            timeouts,
            decoder: FrameDecoder::new(),
            next_seq: 0,
            session: (0, 0),
            echo_id: 1,
            failure: None,
            topics: BTreeMap::new(),
            pose_topic: Reassembler::new(),
            input_topic: Reassembler::new(),
            latest_poses: None,
            last_buttons: [None; 2],
            next_head_notice: 0,
            latest_inputs: [None; 2],
            tracking_dirty: false,
            tracking_seq: 0,
            next_tracking_at: 0,
            tone: false,
            audio_due: None,
            audio_started: false,
            audio_next_at: 0,
            audio_seq: 0,
            audio_samples: 0,
            mic: Reassembler::new(),
            mic_peak: 0,
            next_mic_notice: 0,
            local_caps: Capabilities {
                ids: ripc::PC_CAPABILITY_IDS.to_vec(),
                system_id: 1,
                process_id: 0,
                transport_name: ripc::TRANSPORT_NAME.to_vec(),
            },
            ripc_receiver: StartupReceiver::new(),
            peer_caps: None,
            ripc_started: false,
            ripc_confirmed: false,
            ripc_seq: 0,
            floor_seeds: None,
            floor: None,
            floor_due: None,
            floor_deadline: None,
            messages: ripc_call::MessageReader::new(),
            clock_samples: Vec::new(),
            pending_echo: None,
            media_key: None,
            refresh_hz: 72,
            haptic_source: None,
            audio_source: None,
            mic_sink: None,
            headset_log: HeadsetAudioLog::default(),
            haptic_seq: 0,
            haptic_stops: Vec::new(),
            haptic_reset_sent: false,
            current: None,
            current_pose: None,
            current_size: None,
            current_timing: None,
            source: None,
            video_due: None,
            video_started: false,
            dropped_frames: 0,
            backlog: 0,
            awaiting_keyframe: false,
            sent_config: Vec::new(),
            stream: false,
            frame_index: 0,
            slice_seq: 0,
            next_frame_at: 0,
            frame_interval_ns: FRAME_INTERVAL_NS,
        }
    }

    /// Send one still image on the video topic shortly after the RUNTIMEIPC exchange completes.
    pub fn with_still_image(mut self, key: SliceKey, image: Image) -> Self {
        self.media_key = Some(key);
        self.current = Some(image);
        self
    }

    /// Play a quiet 440 Hz tone on the headset once the session has started. Diagnostic.
    pub fn with_test_tone(mut self) -> Self {
        self.tone = true;
        self
    }

    /// Configure video from a [`Media`] description.
    pub fn with_media(self, media: Media) -> Self {
        let mut s = match media.video {
            Video::None => self,
            Video::Still(image) => self.with_still_image(media.key, image),
            Video::Live(source) => self.with_frame_source(media.key, source),
            Video::Stream(source) => {
                let mut s = self.with_frame_source(media.key, source);
                s.stream = true;
                s
            }
        };
        s.frame_interval_ns = 1_000_000_000 / u64::from(media.fps.clamp(1, 240));
        s.tone = media.tone;
        s.refresh_hz = media.refresh_hz;
        s.haptic_source = media.haptics;
        s.audio_source = media.audio;
        s.mic_sink = media.mic;
        if media.floor {
            let mut seeds = [0u8; 8];
            getrandom::fill(&mut seeds).expect("system randomness");
            s.floor_seeds = Some([
                u32::from_le_bytes(seeds[..4].try_into().expect("4")),
                u32::from_le_bytes(seeds[4..].try_into().expect("4")),
            ]);
        }
        s
    }

    /// Send frames from `source` (polled when a frame is due; `None` repeats the last picture).
    pub fn with_frame_source(
        mut self,
        key: SliceKey,
        source: Box<dyn FnMut() -> Option<Picture> + Send>,
    ) -> Self {
        self.media_key = Some(key);
        self.source = Some(FrameSource(source));
        self
    }

    /// Headset clock minus ours (ns), from the lowest-latency Echo sample so far.
    pub fn clock_offset(&self) -> Option<i64> {
        self.clock_samples.iter().min_by_key(|s| s.0).map(|s| s.1)
    }

    /// Set the endpoint identity announced to the headset (random per run; never logged).
    pub fn with_runtime_identity(mut self, system_id: u64, process_id: u32) -> Self {
        self.local_caps.system_id = system_id;
        self.local_caps.process_id = process_id;
        self
    }

    pub fn stage(&self) -> Stage {
        self.stage
    }

    pub fn failure(&self) -> Option<&Failure> {
        self.failure.as_ref()
    }

    pub fn is_finished(&self) -> bool {
        self.failure.is_some()
    }

    /// Tell the session how many bytes from earlier outputs are not yet written to the headset.
    /// Pictures are held back while this is high; call [`Self::tick`] again once it has fallen.
    pub fn set_backlog(&mut self, bytes: usize) {
        self.backlog = bytes;
    }

    pub fn next_deadline(&self) -> Option<u64> {
        let video = if self.video_started {
            Some(self.next_frame_at)
        } else {
            self.video_due
        };
        let audio = if self.audio_started {
            Some(self.audio_next_at)
        } else {
            self.audio_due
        };
        [self.deadline, video, audio].into_iter().flatten().min()
    }

    /// Frames seen on topic channels (not the built-in channel), by `(class, channel)`.
    pub fn topic_counts(&self) -> &BTreeMap<(u8, u8), u64> {
        &self.topics
    }

    pub fn on_bytes(&mut self, now: u64, bytes: &[u8]) -> Output {
        let mut out = Output::default();
        if self.is_finished() {
            return out;
        }
        self.decoder.push(bytes);
        while let Some(frame) = self.decoder.next_frame() {
            if self.is_finished() {
                break;
            }
            if (frame.header.class, frame.header.channel) != (builtin::CLASS, builtin::CHANNEL) {
                *self
                    .topics
                    .entry((frame.header.class, frame.header.channel))
                    .or_default() += 1;
                if frame.header.class == 0x10 {
                    self.on_tracking_frame(now, &frame, &mut out);
                }
                if frame.header.channel == ripc::RUNTIMEIPC {
                    if let Some(msg) = self.messages.receive(&frame) {
                        self.on_ripc_message(now, &msg, &mut out);
                    }
                    if let Some(caps) = self.ripc_receiver.receive(&frame) {
                        self.peer_caps = Some(caps);
                        out.notices
                            .push(Notice::RuntimeIpc(RuntimeIpc::HeadsetOfferReceived));
                        self.finish_ripc(now, &mut out);
                    }
                }
                continue;
            }
            match Builtin::parse(&frame) {
                Ok(m) => self.on_builtin(now, m, &mut out),
                Err(e) => self.fail(
                    Failure::Malformed {
                        stage: self.stage,
                        detail: e.to_string(),
                    },
                    &mut out,
                ),
            }
        }
        self.maybe_emit_tracking(now, &mut out);
        self.drive_video(now, &mut out);
        self.drive_audio(now, &mut out);
        self.drive_haptics(now, &mut out);
        self.drive_floor(now, &mut out);
        out
    }

    /// The most recent valid pose message from the headset.
    pub fn latest_poses(&self) -> Option<&Poses> {
        self.latest_poses.as_ref()
    }

    /// Hand the driver the latest state, at most every 4 ms, once the clock offset is known.
    fn maybe_emit_tracking(&mut self, now: u64, out: &mut Output) {
        if !self.tracking_dirty || now < self.next_tracking_at {
            return;
        }
        let (Some(offset), Some(poses)) = (self.clock_offset(), self.latest_poses.as_ref()) else {
            return;
        };
        use unlink_proto::driver_link as link;
        let pose = |p: &tracking::Pose| link::Pose {
            orientation: p.orientation,
            position: p.position,
            time_ns: p.timestamp_ns,
        };
        let hand = |d: u8| link::Controller {
            pose: poses
                .controllers
                .iter()
                .find(|(id, _)| *id == d)
                .map(|(_, p)| pose(p)),
            input: self.latest_inputs[usize::from(d)].map(|i| link::ControllerInput {
                pressed: i.pressed,
                touched: i.touched,
                trigger: i.trigger(),
                grip: i.grip(),
                stick: i.stick,
            }),
        };
        let head = poses.head.as_ref().map(pose);
        let age_ns = head.map_or(0, |h| (now as i64).saturating_add(offset) - h.time_ns);
        let snapshot = link::Tracking {
            velocities: poses.velocities,
            sequence: self.tracking_seq,
            age_ns,
            head,
            left: hand(0),
            right: hand(1),
        };
        self.tracking_seq = self.tracking_seq.wrapping_add(1);
        self.tracking_dirty = false;
        self.next_tracking_at = now + 4 * NS_PER_MS;
        out.notices.push(Notice::Tracking(Box::new(snapshot)));
    }

    fn on_tracking_frame(
        &mut self,
        now: u64,
        frame: &unlink_proto::transport::Frame,
        out: &mut Output,
    ) {
        match frame.header.channel {
            tracking::POSE_TOPIC => {
                if let Some(seg) = self.pose_topic.push(frame) {
                    // A malformed message is skipped; the next one replaces it.
                    if let Ok(poses) = tracking::decode_poses(&seg) {
                        if now >= self.next_head_notice {
                            if let Some(h) = poses.head {
                                self.next_head_notice = now + NS_PER_MS * 1000;
                                out.notices.push(Notice::Head {
                                    position_mm: h.position.map(|v| (v * 1000.0) as i32),
                                    orientation_milli: h.orientation.map(|v| (v * 1000.0) as i32),
                                });
                            }
                        }
                        self.latest_poses = Some(poses);
                        self.tracking_dirty = true;
                    }
                }
            }
            LOG_CHANNEL => {
                for line in self.headset_log.lines(&frame.payload) {
                    out.notices.push(Notice::HeadsetAudioLog(line));
                }
            }
            audio::CHANNEL => {
                if let Some(seg) = self.mic.push(frame) {
                    if let Ok((_, samples)) = audio::decode(&seg) {
                        if let Some(sink) = self.mic_sink.as_mut() {
                            (sink.0)(samples);
                        }
                        self.mic_peak = self.mic_peak.max(audio::peak_i16(samples));
                        if now >= self.next_mic_notice {
                            self.next_mic_notice = now + NS_PER_MS * 1000;
                            out.notices.push(Notice::Microphone {
                                peak: std::mem::take(&mut self.mic_peak),
                            });
                        }
                    }
                }
            }
            tracking::INPUT_TOPIC => {
                if let Some(seg) = self.input_topic.push(frame) {
                    for i in tracking::decode_inputs(&seg).unwrap_or_default() {
                        self.latest_inputs[usize::from(i.device)] = Some(i);
                        self.tracking_dirty = true;
                        let bits = (i.pressed, i.touched);
                        let slot = &mut self.last_buttons[usize::from(i.device)];
                        if *slot != Some(bits) {
                            let first = slot.is_none();
                            *slot = Some(bits);
                            if !first || bits != (0, 0) {
                                out.notices.push(Notice::Input {
                                    device: i.device,
                                    pressed: i.pressed,
                                    touched: i.touched,
                                });
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    pub fn tick(&mut self, now: u64) -> Output {
        let mut out = Output::default();
        if !self.is_finished() && self.deadline.is_some_and(|d| now >= d) {
            self.fail(Failure::Timeout(self.stage), &mut out);
        } else {
            self.drive_video(now, &mut out);
            self.drive_audio(now, &mut out);
            self.drive_haptics(now, &mut out);
            self.drive_floor(now, &mut out);
        }
        out
    }

    /// Start the boundary request when due, and give up when the headset does not answer.
    fn drive_floor(&mut self, now: u64, out: &mut Output) {
        if let (Some(due), Some(seeds), true) = (
            self.floor_due,
            self.floor_seeds,
            self.clock_offset().is_some(),
        ) && now >= due
        {
            self.floor_due = None;
            let mut x = ripc_call::FloorExchange::new(seeds[0], seeds[1]);
            match x.begin(&mut self.ripc_seq) {
                Ok(bytes) => {
                    out.to_peer.extend(bytes);
                    self.floor = Some(x);
                    self.floor_deadline = Some(now.saturating_add(FLOOR_TIMEOUT_NS));
                }
                Err(_) => out
                    .notices
                    .push(Notice::FloorUnavailable("could not build the request")),
            }
        }
        if self.floor_deadline.is_some_and(|d| now >= d) {
            self.floor_deadline = None;
            self.floor = None;
            out.notices.push(Notice::FloorUnavailable(
                "the headset did not answer in time",
            ));
        }
    }

    fn on_ripc_message(&mut self, now: u64, msg: &ripc_call::Message, out: &mut Output) {
        let Some(x) = self.floor.as_mut() else {
            return;
        };
        let stamp = i64::try_from(now)
            .unwrap_or(0)
            .saturating_sub(100_000_000_000_000);
        match x.on_message(msg, stamp, &mut self.ripc_seq) {
            Ok((bytes, outcome)) => {
                out.to_peer.extend(bytes);
                match outcome {
                    Some(ripc_call::FloorOutcome::Found(b)) => {
                        self.floor = None;
                        self.floor_deadline = None;
                        out.notices.push(Notice::Floor {
                            y_m: b.floor_y,
                            points: b.points,
                        });
                    }
                    Some(ripc_call::FloorOutcome::BadReply(shape)) => {
                        self.floor = None;
                        self.floor_deadline = None;
                        out.notices.push(Notice::FloorBadReply(shape));
                    }
                    None => {}
                }
            }
            Err(_) => {
                self.floor = None;
                self.floor_deadline = None;
                out.notices
                    .push(Notice::FloorUnavailable("could not build the request"));
            }
        }
    }

    pub fn peer_closed(&mut self, _now: u64) -> Output {
        let mut out = Output::default();
        if !self.is_finished() {
            self.fail(Failure::PeerClosed(self.stage), &mut out);
        }
        out
    }

    fn fail(&mut self, f: Failure, out: &mut Output) {
        self.deadline = None;
        out.notices.push(Notice::Failed(f.clone()));
        self.failure = Some(f);
    }

    fn advance(&mut self, now: u64, to: Stage, out: &mut Output) {
        self.stage = to;
        self.deadline = (to != Stage::Established)
            .then(|| now.saturating_add(self.timeouts.step_ms * NS_PER_MS));
        out.notices.push(Notice::Reached(to));
    }

    fn send(
        &mut self,
        message_type: MessageType,
        body: Vec<u8>,
        flags: u32,
        id: u32,
        out: &mut Output,
    ) {
        let m = Builtin {
            seq: self.next_seq,
            message_type,
            flags,
            id,
            body,
        };
        self.next_seq += 1;
        out.to_peer
            .extend(m.encode().expect("bodies are small and 4-aligned"));
    }

    fn send_plain(&mut self, t: MessageType, body: Vec<u8>, out: &mut Output) {
        self.send(t, body, builtin::DEFAULT_FLAGS, 1, out);
    }

    fn on_builtin(&mut self, now: u64, m: Builtin, out: &mut Output) {
        let stage = self.stage;
        match (stage, m.message_type) {
            (_, MessageType::InviteError) => self.fail(Failure::HeadsetRejected(stage), out),
            (_, MessageType::Bye) => self.fail(Failure::HeadsetClosed(stage), out),
            (Stage::AwaitInvite, MessageType::Invite) => match read_invite_session(&m.body) {
                Ok(s) => {
                    self.session = s;
                    self.send_plain(MessageType::InviteOk, build_stream_ok(self.refresh_hz), out);
                    self.advance(now, Stage::AwaitInviteAck, out);
                }
                Err(e) => self.fail(
                    Failure::Malformed {
                        stage,
                        detail: e.to_string(),
                    },
                    out,
                ),
            },
            (Stage::AwaitInviteAck, MessageType::InviteAck) => {
                let (t, id) = self.session;
                self.send_plain(
                    MessageType::CodeGeneration,
                    build_stream_code_generation(t, id),
                    out,
                );
                self.advance(now, Stage::AwaitCodeGenerationAck, out);
            }
            (Stage::AwaitCodeGenerationAck, MessageType::CodeGenerationAck) => {
                let (t, id) = self.session;
                // The launch Pairing carries no port: the headset is already connected.
                self.send_plain(MessageType::Pairing, build_pairing(t, id, 0), out);
                self.advance(now, Stage::AwaitPairingAck, out);
            }
            // PairingAck is message nibble 0.
            (Stage::AwaitPairingAck, MessageType::Other(0)) => {
                self.send_echo_request(now, out);
                self.advance(now, Stage::AwaitEcho, out);
            }
            (Stage::AwaitEcho | Stage::Established, MessageType::Echo) => {
                // An empty body (the headset's first message) is neither answered nor measured.
                if let Some(body) = EchoBody::parse(&m.body) {
                    let now_ns = now as i64;
                    if m.flags & 0x10 != 0 {
                        self.on_echo_reply(now_ns, m.id, body, out);
                    } else {
                        let reply = EchoBody {
                            request_timestamp: body.sent_at,
                            received_at: now_ns,
                            sent_at: now_ns,
                            clock_offset: self.clock_offset().unwrap_or(0),
                        };
                        self.send(MessageType::Echo, reply.encode(), 0x10, m.id, out);
                        let stale = self
                            .pending_echo
                            .is_none_or(|(_, at)| now_ns - at >= PROBE_TIMEOUT_NS);
                        if stale {
                            self.send_echo_request(now, out);
                        }
                    }
                }
                if stage == Stage::AwaitEcho {
                    self.advance(now, Stage::Established, out);
                    self.start_topics(now, out);
                }
            }
            (_, got) => self.fail(Failure::Unexpected { got, stage }, out),
        }
    }

    /// Begin the topics once the handshake is done: audio control and our RUNTIMEIPC offer.
    fn start_topics(&mut self, now: u64, out: &mut Output) {
        for f in ripc::audio_control_startup() {
            out.to_peer.extend(f.encode());
        }
        self.send_ripc(KIND_PC_OFFER, self.local_caps.clone(), out);
        self.ripc_started = true;
        out.notices.push(Notice::RuntimeIpc(RuntimeIpc::OfferSent));
        self.finish_ripc(now, out);
    }

    fn send_ripc(&mut self, kind: u16, caps: Capabilities, out: &mut Output) {
        let body = caps.encode().expect("capability lists are short");
        let frames = ripc::message_frames(self.ripc_seq, kind, &body).expect("small body");
        self.ripc_seq += 4;
        for f in frames {
            out.to_peer.extend(f.encode());
        }
    }

    /// Confirm once both our offer is out and the headset's has arrived.
    fn finish_ripc(&mut self, now: u64, out: &mut Output) {
        let (true, false, Some(peer)) = (
            self.ripc_started,
            self.ripc_confirmed,
            self.peer_caps.as_ref(),
        ) else {
            return;
        };
        let ids = ripc::negotiate(&self.local_caps, peer);
        self.ripc_confirmed = true;
        self.audio_due =
            (self.tone || self.audio_source.is_some()).then(|| now.saturating_add(AUDIO_DELAY_NS));
        self.video_due = self
            .media_key
            .is_some()
            .then(|| now.saturating_add(VIDEO_DELAY_NS));
        self.floor_due = self.floor_seeds.map(|_| now.saturating_add(FLOOR_DELAY_NS));
        self.send_ripc(KIND_CONFIRM, Capabilities::ids_only(ids), out);
        out.notices
            .push(Notice::RuntimeIpc(RuntimeIpc::ConfirmSent));
    }

    fn on_echo_reply(&mut self, now_ns: i64, id: u32, body: EchoBody, out: &mut Output) {
        let EchoBody {
            request_timestamp: origin,
            received_at: peer_received,
            sent_at: peer_sent,
            ..
        } = body;
        let round_trip = (now_ns - origin) - (peer_sent - peer_received);
        if self.pending_echo != Some((id, origin))
            || !(0 < peer_received && peer_received <= peer_sent)
            || round_trip <= 0
        {
            return;
        }
        let delta = (peer_received - origin) + (peer_sent - now_ns);
        self.clock_samples.push((round_trip, delta / 2));
        if self.clock_samples.len() > MAX_CLOCK_SAMPLES {
            self.clock_samples.remove(0);
        }
        if self.clock_samples.len() == 1 {
            out.notices.push(Notice::ClockSynced);
        }
        self.pending_echo = None;
    }

    /// Send the image when it is due and the clock offset is known, then the mesh, then keep
    /// repeating video-only frames at a fixed rate. The first frames name no mesh; later ones name
    /// [`media::MESH_ID`] (the sequence the prototype used before the headset showed a picture).
    /// Send queued vibration requests (the newest per hand) and the stops that fell due.
    fn drive_haptics(&mut self, now: u64, out: &mut Output) {
        use unlink_proto::haptics::{self, Hand};
        let (true, Some(offset)) = (self.ripc_confirmed, self.clock_offset()) else {
            return;
        };
        let mut latest: [Option<HapticEvent>; 2] = [None, None];
        if let Some(source) = self.haptic_source.as_mut() {
            for _ in 0..64 {
                match (source.0)() {
                    Some(e) if e.hand < 2 => latest[usize::from(e.hand)] = Some(e),
                    Some(_) => {}
                    None => break,
                }
            }
        }
        let mut sends: Vec<(u8, f32, f32)> = Vec::new();
        if self.haptic_source.is_some() && !self.haptic_reset_sent {
            // Start from silence: a vibration left over from before this session must not stick.
            self.haptic_reset_sent = true;
            sends.push((0, 0.0, 0.0));
            sends.push((1, 0.0, 0.0));
        }
        for (hand, event) in latest.iter().enumerate() {
            let Some(e) = event else { continue };
            self.haptic_stops.retain(|(_, h)| usize::from(*h) != hand);
            sends.push((hand as u8, e.frequency_hz, e.amplitude));
            if e.amplitude > 0.0 {
                // A request without a duration is a short pulse, never an open-ended vibration.
                let secs = if e.duration_s > 0.0 {
                    e.duration_s.min(30.0)
                } else {
                    0.1
                };
                let due = now.saturating_add((f64::from(secs) * 1e9) as u64);
                self.haptic_stops.push((due, hand as u8));
            }
        }
        let mut i = 0;
        while i < self.haptic_stops.len() {
            if self.haptic_stops[i].0 <= now {
                sends.push((self.haptic_stops.remove(i).1, 0.0, 0.0));
            } else {
                i += 1;
            }
        }
        let stamp = (now as i64).saturating_add(offset).max(0) as u64;
        for (hand, frequency, amplitude) in sends {
            let hand = if hand == 0 { Hand::Left } else { Hand::Right };
            let amplitude = amplitude.clamp(0.0, 1.0);
            if let Ok(frames) =
                haptics::simple_frames(self.haptic_seq, stamp, hand, frequency.max(0.0), amplitude)
            {
                for f in &frames {
                    out.to_peer.extend(f.encode());
                }
                self.haptic_seq = self.haptic_seq.wrapping_add(2);
            }
        }
    }

    /// Send due 10 ms tone blocks. A stall longer than 100 ms restarts the schedule instead of
    /// bursting, so playback never receives a pile of old blocks.
    fn drive_audio(&mut self, now: u64, out: &mut Output) {
        let (Some(due), Some(offset)) = (self.audio_due, self.clock_offset()) else {
            return;
        };
        if now < due || (self.audio_started && now < self.audio_next_at) {
            return;
        }
        if !self.audio_started {
            self.audio_started = true;
            self.audio_next_at = now;
            out.notices.push(Notice::ToneStarted);
        } else if now - self.audio_next_at > 10 * AUDIO_BLOCK_NS {
            self.audio_next_at = now;
        }
        while now >= self.audio_next_at {
            let block = match self.audio_source.as_mut() {
                Some(source) => match (source.0)() {
                    Some(b) if b.len() == audio::BLOCK_BYTES => b,
                    Some(_) => continue,
                    None => {
                        // Nothing playing on the PC: send nothing, do not build up a backlog, and
                        // look again shortly (a deadline of `now` would spin the session loop).
                        self.audio_next_at = now + AUDIO_BLOCK_NS / 2;
                        break;
                    }
                },
                None => audio::tone_block(self.audio_samples, TONE_HZ, TONE_AMPLITUDE),
            };
            let stamp = (self.audio_next_at as i64).saturating_add(offset).max(0) as u64;
            match audio::playback_frames(self.audio_seq, stamp, &block) {
                Ok(frames) => {
                    for f in &frames {
                        out.to_peer.extend(f.encode());
                    }
                }
                Err(e) => {
                    let stage = self.stage;
                    self.fail(
                        Failure::Malformed {
                            stage,
                            detail: e.to_string(),
                        },
                        out,
                    );
                    return;
                }
            }
            self.audio_seq = self.audio_seq.wrapping_add(2);
            self.audio_samples += audio::BLOCK_FRAMES as u64;
            self.audio_next_at += AUDIO_BLOCK_NS;
        }
    }

    fn drive_video(&mut self, now: u64, out: &mut Output) {
        let Some(offset) = self.clock_offset() else {
            return;
        };
        let Some(due) = self.video_due else {
            return;
        };
        if self.stream {
            if now < due {
                return;
            }
            // Send everything that is ready, in order (a small backlog drains at once).
            let mut taken = 0;
            while taken < STREAM_BURST {
                if self.backlog + out.to_peer.len() >= VIDEO_BACKLOG_BYTES {
                    break;
                }
                let Some(next) = self.source.as_mut().and_then(|s| (s.0)()) else {
                    break;
                };
                taken += 1;
                // Only a keyframe carries parameter sets; anything else predicts from a picture
                // the headset never received.
                if self.awaiting_keyframe && next.image.config.is_empty() {
                    continue;
                }
                self.awaiting_keyframe = false;
                self.current = Some(next.image);
                self.current_pose = next.pose;
                self.current_size = next.size;
                self.current_timing = next.timing;
                self.send_current(now, offset, out);
                if self.failure.is_some() {
                    break;
                }
            }
            // Pictures arrive as events (the source wakes the loop), so an idle stream only keeps
            // a slow watchdog. A full burst may have left more behind: come back at once.
            let next = now.saturating_add(if taken == STREAM_BURST {
                1_000_000
            } else {
                STREAM_WATCHDOG_NS
            });
            if self.video_started {
                self.next_frame_at = next;
            } else {
                self.video_due = Some(next);
            }
            return;
        }
        if now < due || (self.video_started && now < self.next_frame_at) {
            return;
        }
        if self.backlog >= VIDEO_BACKLOG_BYTES {
            self.next_frame_at = now.saturating_add(self.frame_interval_ns);
            if !self.video_started {
                self.video_due = Some(self.next_frame_at);
            }
            return;
        }
        if let Some(source) = self.source.as_mut() {
            if let Some(next) = (source.0)() {
                self.current = Some(next.image);
                self.current_pose = next.pose;
                self.current_size = next.size;
                self.current_timing = next.timing;
            }
        }
        self.send_current(now, offset, out);
    }

    fn send_current(&mut self, now: u64, offset: i64, out: &mut Output) {
        let (Some(key), Some(image)) = (self.media_key.as_ref(), self.current.as_ref()) else {
            return;
        };
        let first = !self.video_started;
        let frame_index = self.frame_index + 1;
        let info = FrameInfo {
            frame_index,
            mesh_id: if frame_index > BOOTSTRAP_FRAMES {
                media::MESH_ID
            } else {
                0
            },
            timestamp_ns: (now as i64).saturating_add(offset),
            fov_tangents: FrameInfo::STEAMVR_FOV,
            pose: self
                .current_pose
                .or_else(|| self.latest_poses.as_ref().and_then(|p| p.head)),
        };
        // Parameter sets travel with the first frame, and again whenever they change (the driver
        // rebuilds its encoder when a picture comes out too large).
        let new_config = first || (!image.config.is_empty() && image.config != self.sent_config);
        let config = new_config.then(|| image.config.clone());
        let current;
        let image = if new_config {
            image
        } else {
            current = Image {
                config: Vec::new(),
                video: image.video.clone(),
            };
            &current
        };
        let sealed = media::frame_chunks(&info, image)
            .and_then(|c| media::seal_chunks(self.slice_seq, &c, key));
        let mesh = if first {
            let (w, h) = self
                .current_size
                .unwrap_or((media::STILL_WIDTH, media::STILL_HEIGHT));
            media::rectify_mesh_frames(w, h, media::MESH_ID)
        } else {
            Ok(Vec::new())
        };
        match sealed.and_then(|s| mesh.map(|m| (s, m))) {
            Ok(((frames, next), mesh)) => {
                for f in frames.iter().chain(&mesh) {
                    out.to_peer.extend(f.encode());
                }
                if let Some(config) = config {
                    self.sent_config = config;
                }
                self.slice_seq = next;
                self.frame_index = frame_index;
                self.video_started = true;
                self.next_frame_at =
                    if now.saturating_sub(self.next_frame_at) >= self.frame_interval_ns || first {
                        now.saturating_add(self.frame_interval_ns)
                    } else {
                        self.next_frame_at + self.frame_interval_ns
                    };
                if let Some(t) = self.current_timing.take() {
                    out.notices.push(Notice::PictureSent(t));
                }
                if first {
                    out.notices.push(Notice::StillImageSent);
                    out.notices.push(Notice::MeshSent);
                }
            }
            Err(unlink_proto::error::ProtoError::PayloadTooLarge { len, .. }) => {
                // One slice frame holds at most 262,140 bytes. Skip the picture and keep the
                // session: the headset sees a repeat of the last one.
                self.dropped_frames += 1;
                // In a stream every loss breaks prediction, so every one is reported (the source
                // has to ask for a keyframe); the pictures after it are skipped, which also keeps
                // the reports rare.
                self.awaiting_keyframe = self.stream;
                if self.stream || self.dropped_frames.is_power_of_two() {
                    out.notices.push(Notice::FrameTooLarge { len });
                }
                self.next_frame_at = now.saturating_add(self.frame_interval_ns);
            }
            Err(e) => {
                let stage = self.stage;
                self.fail(
                    Failure::Malformed {
                        stage,
                        detail: e.to_string(),
                    },
                    out,
                );
            }
        }
    }

    fn send_echo_request(&mut self, now: u64, out: &mut Output) {
        let now_ns = now as i64;
        let body = EchoBody {
            request_timestamp: now_ns,
            received_at: 0,
            sent_at: now_ns,
            clock_offset: 0,
        };
        let id = self.echo_id;
        self.echo_id += 1;
        self.pending_echo = Some((id, now_ns));
        self.send(MessageType::Echo, body.encode(), 0, id, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;
    use unlink_proto::capnp::Builder;
    use unlink_proto::media;
    use unlink_proto::transport::Frame;

    fn quest(seq: u32, t: MessageType, body: Vec<u8>) -> Vec<u8> {
        Builtin::new(seq, t, body).encode().unwrap()
    }

    fn invite_body(session_type: u16, id: u64) -> Vec<u8> {
        let mut b = Builder::new(7, 13);
        b.set_u16(0, session_type).set_u64(48, id);
        b.finish()
    }

    fn frames(bytes: &[u8]) -> Vec<Builtin> {
        let mut d = FrameDecoder::new();
        d.push(bytes);
        std::iter::from_fn(|| d.next_frame())
            .filter(|f| (f.header.class, f.header.channel) == (builtin::CLASS, builtin::CHANNEL))
            .map(|f| Builtin::parse(&f).unwrap())
            .collect()
    }

    fn handshake(s: &mut ControlSession) -> Vec<Builtin> {
        let mut sent = Vec::new();
        for (seq, t, body) in [
            (0, MessageType::Invite, invite_body(3, 0xabcd)),
            (1, MessageType::InviteAck, Builder::new(2, 2).finish()),
            (
                2,
                MessageType::CodeGenerationAck,
                Builder::new(2, 0).finish(),
            ),
            (3, MessageType::Other(0), Builder::new(2, 0).finish()),
        ] {
            sent.extend(frames(&s.on_bytes(10 * MS, &quest(seq, t, body)).to_peer));
        }
        sent
    }

    #[test]
    fn full_handshake_sends_the_documented_sequence() {
        let mut s = ControlSession::new(Timeouts::default(), 0);
        let sent = handshake(&mut s);
        let kinds: Vec<_> = sent.iter().map(|m| (m.seq, m.message_type)).collect();
        assert_eq!(
            kinds,
            [
                (0, MessageType::InviteOk),
                (1, MessageType::CodeGeneration),
                (2, MessageType::Pairing),
                (3, MessageType::Echo)
            ]
        );
        assert_eq!(sent[0].body, build_stream_ok(72));
        assert_eq!(read_invite_session(&sent[1].body).unwrap().0, 3);
        let root = unlink_proto::capnp::Message::parse(&sent[1].body)
            .unwrap()
            .root()
            .unwrap();
        assert_eq!(root.u64_at(8), 0xabcd, "session id echoed");
        assert_eq!(
            unlink_proto::pairing::parse_pairing_port(&sent[2].body).unwrap(),
            0
        );
        assert_eq!(
            (sent[3].flags & 0x10, sent[3].body.len()),
            (0, 32),
            "request"
        );
        assert_eq!(s.stage(), Stage::AwaitEcho);
        // The first Echo from the headset (a request, even an empty one) completes the handshake.
        let out = s.on_bytes(20 * MS, &quest(4, MessageType::Echo, vec![]));
        assert_eq!(
            out.notices,
            [
                Notice::Reached(Stage::Established),
                Notice::RuntimeIpc(RuntimeIpc::OfferSent)
            ]
        );
        assert!(
            frames(&out.to_peer).is_empty(),
            "an unreadable request body is not answered; only topics start"
        );
        assert_eq!(s.next_deadline(), None);
    }

    fn headset_offer(seq: u32) -> Vec<u8> {
        let caps = Capabilities {
            ids: vec![1, 2],
            system_id: 99,
            process_id: 7,
            transport_name: b"link".to_vec(),
        };
        ripc::message_frames(seq, ripc::KIND_HEADSET_OFFER, &caps.encode().unwrap())
            .unwrap()
            .iter()
            .flat_map(Frame::encode)
            .collect()
    }

    fn topic_frames(bytes: &[u8]) -> Vec<Frame> {
        let mut d = FrameDecoder::new();
        d.push(bytes);
        std::iter::from_fn(|| d.next_frame()).collect()
    }

    #[test]
    fn topics_start_when_established_and_confirm_after_the_headset_offer() {
        let mut s = ControlSession::new(Timeouts::default(), 0).with_runtime_identity(5, 6);
        handshake(&mut s);
        let started = s.on_bytes(20 * MS, &quest(4, MessageType::Echo, vec![]));
        assert!(
            started
                .notices
                .contains(&Notice::RuntimeIpc(RuntimeIpc::OfferSent))
        );
        let sent = topic_frames(&started.to_peer);
        let tags: Vec<_> = sent.iter().map(|f| f.header.channel).collect();
        assert_eq!(tags, [0x1a, 0x1a, 0x1f, 0x1f, 0x1f, 0x1f]);
        assert_eq!(sent[5].header.class, 0x18, "capabilities body");
        let out = s.on_bytes(30 * MS, &headset_offer(0));
        assert_eq!(
            out.notices,
            [
                Notice::RuntimeIpc(RuntimeIpc::HeadsetOfferReceived),
                Notice::RuntimeIpc(RuntimeIpc::ConfirmSent)
            ]
        );
        let confirm = topic_frames(&out.to_peer);
        let seqs: Vec<u32> = confirm
            .iter()
            .map(|f| u32::from_le_bytes(f.payload[..4].try_into().unwrap()))
            .collect();
        assert_eq!(seqs, [4, 5, 6, 7], "continues after our offer");
        let kind = u16::from_le_bytes(confirm[2].payload[10..12].try_into().unwrap());
        assert_eq!(kind, ripc::KIND_CONFIRM);
        // Only once.
        assert!(s.on_bytes(40 * MS, &headset_offer(0)).to_peer.is_empty());
    }

    #[test]
    fn a_headset_offer_arriving_with_the_echo_is_confirmed_too() {
        let mut s = ControlSession::new(Timeouts::default(), 0);
        handshake(&mut s);
        let mut wire = quest(4, MessageType::Echo, vec![]);
        wire.extend(headset_offer(0));
        let out = s.on_bytes(20 * MS, &wire);
        assert_eq!(
            out.notices.last(),
            Some(&Notice::RuntimeIpc(RuntimeIpc::ConfirmSent))
        );
    }

    #[test]
    fn runtime_ipc_frames_are_still_counted_and_never_panic_on_junk() {
        let mut s = ControlSession::new(Timeouts::default(), 0);
        handshake(&mut s);
        s.on_bytes(20 * MS, &quest(4, MessageType::Echo, vec![]));
        let junk = Frame::new(0x18, ripc::RUNTIMEIPC, vec![0xff; 8])
            .unwrap()
            .encode();
        assert!(s.on_bytes(30 * MS, &junk).to_peer.is_empty());
        assert_eq!(s.topic_counts().get(&(0x18, 0x1f)), Some(&1));
        assert!(!s.is_finished());
    }

    #[test]
    fn echo_requests_are_answered_and_replies_are_not() {
        let mut s = ControlSession::new(Timeouts::default(), 0);
        handshake(&mut s);
        let req = EchoBody {
            request_timestamp: 0,
            received_at: 0,
            sent_at: 777,
            clock_offset: 0,
        };
        let m = Builtin {
            seq: 4,
            message_type: MessageType::Echo,
            flags: 0,
            id: 9,
            body: req.encode(),
        };
        let out = s.on_bytes(50 * MS, &m.encode().unwrap());
        let reply = &frames(&out.to_peer)[0];
        assert_eq!((reply.flags & 0x10, reply.id, reply.seq), (0x10, 9, 4));
        let body = EchoBody::parse(&reply.body).unwrap();
        assert_eq!(
            (body.request_timestamp, body.received_at),
            (777, 50_000_000)
        );
        let as_reply = Builtin { flags: 0x10, ..m };
        assert!(
            s.on_bytes(60 * MS, &as_reply.encode().unwrap())
                .to_peer
                .is_empty()
        );
    }

    fn input_message(seq: u32, device: u32, pressed: u32) -> Vec<u8> {
        // root(2 data, 1 ptr) at word 0; list pointer at word 3; tag at word 4; one entry of
        // eight data words from word 5.
        let mut w = [0u64; 13];
        w[0] = (2u64 << 32) | (1u64 << 48);
        w[3] = 1 | (7u64 << 32) | (8u64 << 35);
        w[4] = (1u64 << 2) | (8u64 << 32);
        w[5] = u64::from(device) | (u64::from(pressed) << 32);
        let seg: Vec<u8> = w.iter().flat_map(|x| x.to_le_bytes()).collect();
        let mut header = seq.to_le_bytes().to_vec();
        header.extend(0u32.to_le_bytes());
        header.extend(((seg.len() / 8) as u32).to_le_bytes());
        let mut body = (seq + 1).to_le_bytes().to_vec();
        body.extend(seg);
        let mut out = Frame::new(0x10, 0x23, header).unwrap().encode();
        out.extend(Frame::new(0x10, 0x23, body).unwrap().encode());
        out
    }

    /// A topic-0x22 message with only a head pose (identity orientation) at `time_ns`.
    fn pose_message(seq: u32, time_ns: i64) -> Vec<u8> {
        let mut w = [0u64; 32];
        w[0] = (18u64 << 32) | (2u64 << 48);
        w[20] = 11u64 << 32; // pointer 1: struct of 11 data words at word 21
        let mut pose = [0u8; 88];
        pose[60..64].copy_from_slice(&1.0f32.to_le_bytes());
        pose[80..88].copy_from_slice(&time_ns.to_le_bytes());
        for (i, c) in pose.chunks(8).enumerate() {
            w[21 + i] = u64::from_le_bytes(c.try_into().unwrap());
        }
        let seg: Vec<u8> = w.iter().flat_map(|x| x.to_le_bytes()).collect();
        let mut header = seq.to_le_bytes().to_vec();
        header.extend(0u32.to_le_bytes());
        header.extend(((seg.len() / 8) as u32).to_le_bytes());
        let mut body = (seq + 1).to_le_bytes().to_vec();
        body.extend(seg);
        let mut out = Frame::new(0x10, 0x22, header).unwrap().encode();
        out.extend(Frame::new(0x10, 0x22, body).unwrap().encode());
        out
    }

    fn snapshots(o: &Output) -> Vec<unlink_proto::driver_link::Tracking> {
        o.notices
            .iter()
            .filter_map(|n| match n {
                Notice::Tracking(t) => Some((**t).clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn tracking_snapshots_wait_for_the_clock_and_are_throttled_with_an_age() {
        let mut s = ControlSession::new(Timeouts::default(), 0);
        // Before the clock offset is known nothing is emitted.
        assert!(snapshots(&s.on_bytes(5 * MS, &pose_message(0, 1_000))).is_empty());
        let offset = started_session(&mut s);
        let t1 = 100 * MS;
        let sample = t1 as i64 + offset - 7_000_000;
        let first = snapshots(&s.on_bytes(t1, &pose_message(10, sample)));
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].age_ns, 7_000_000);
        assert_eq!(first[0].head.unwrap().time_ns, sample);
        assert_eq!((first[0].left.pose, first[0].left.input), (None, None));
        // Within 4 ms: held back; once the window passes, the newest state goes out.
        assert!(snapshots(&s.on_bytes(t1 + 2 * MS, &pose_message(12, sample + 2))).is_empty());
        let next = snapshots(&s.on_bytes(t1 + 5 * MS, &pose_message(14, sample + 5)));
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].sequence, first[0].sequence + 1);
        assert_eq!(next[0].head.unwrap().time_ns, sample + 5);
        // Nothing new, nothing sent.
        assert!(snapshots(&s.tick(t1 + 50 * MS)).is_empty());
    }

    #[test]
    fn button_changes_are_reported_once_and_idle_state_is_silent() {
        let mut s = ControlSession::new(Timeouts::default(), 0);
        handshake(&mut s);
        let mut notices = Vec::new();
        for (i, pressed) in [0u32, 0, 0x100, 0x100, 0x100, 0].into_iter().enumerate() {
            let o = s.on_bytes(10 * MS, &input_message(100 + 2 * i as u32, 0, pressed));
            notices.extend(o.notices);
        }
        let changes: Vec<_> = notices
            .iter()
            .filter_map(|n| match n {
                Notice::Input {
                    device, pressed, ..
                } => Some((*device, *pressed)),
                _ => None,
            })
            .collect();
        assert_eq!(changes, [(0, 0x100), (0, 0)]);
    }

    #[test]
    fn topic_frames_are_counted_not_interpreted() {
        let mut s = ControlSession::new(Timeouts::default(), 0);
        handshake(&mut s);
        s.on_bytes(20 * MS, &quest(4, MessageType::Echo, vec![]));
        let mut bytes = Vec::new();
        for (class, tag) in [(0x10, 0x1a), (0x10, 0x1a), (0x18, 0x22)] {
            bytes.extend(Frame::new(class, tag, vec![0; 8]).unwrap().encode());
        }
        let out = s.on_bytes(30 * MS, &bytes);
        assert_eq!(out, Output::default());
        assert_eq!(s.topic_counts().get(&(0x10, 0x1a)), Some(&2));
        assert_eq!(s.topic_counts().get(&(0x18, 0x22)), Some(&1));
        assert!(!s.is_finished());
    }

    #[test]
    fn chunking_never_changes_the_result() {
        let mut whole = ControlSession::new(Timeouts::default(), 0);
        let wire: Vec<u8> = [
            quest(0, MessageType::Invite, invite_body(3, 5)),
            quest(1, MessageType::InviteAck, Builder::new(2, 2).finish()),
        ]
        .concat();
        let a = whole.on_bytes(MS, &wire);
        let mut split = ControlSession::new(Timeouts::default(), 0);
        let mut b = Output::default();
        for byte in &wire {
            let o = split.on_bytes(MS, std::slice::from_ref(byte));
            b.to_peer.extend(o.to_peer);
            b.notices.extend(o.notices);
        }
        assert_eq!(a, b);
    }

    #[test]
    fn every_stage_times_out() {
        let t = Timeouts::default();
        let mut s = ControlSession::new(t, 0);
        assert_eq!(s.next_deadline(), Some(t.invite_ms * MS));
        assert!(s.tick(t.invite_ms * MS - 1).notices.is_empty());
        assert_eq!(
            s.tick(t.invite_ms * MS).notices,
            [Notice::Failed(Failure::Timeout(Stage::AwaitInvite))]
        );
        let mut s = ControlSession::new(t, 0);
        s.on_bytes(5 * MS, &quest(0, MessageType::Invite, invite_body(3, 1)));
        assert_eq!(s.next_deadline(), Some(5 * MS + t.step_ms * MS));
        s.tick(5 * MS + t.step_ms * MS);
        assert_eq!(s.failure(), Some(&Failure::Timeout(Stage::AwaitInviteAck)));
        // Terminal: nothing revives it.
        assert_eq!(
            s.on_bytes(6 * MS, &quest(1, MessageType::InviteAck, vec![])),
            Output::default()
        );
    }

    #[test]
    fn errors_bye_close_and_disorder_are_reported_with_the_stage() {
        let mut s = ControlSession::new(Timeouts::default(), 0);
        s.on_bytes(MS, &quest(0, MessageType::InviteError, vec![]));
        assert_eq!(
            s.failure(),
            Some(&Failure::HeadsetRejected(Stage::AwaitInvite))
        );

        let mut s = ControlSession::new(Timeouts::default(), 0);
        handshake(&mut s);
        s.on_bytes(2 * MS, &quest(9, MessageType::Bye, vec![]));
        assert_eq!(s.failure(), Some(&Failure::HeadsetClosed(Stage::AwaitEcho)));

        let mut s = ControlSession::new(Timeouts::default(), 0);
        s.on_bytes(MS, &quest(0, MessageType::Pairing, vec![]));
        assert_eq!(
            s.failure(),
            Some(&Failure::Unexpected {
                got: MessageType::Pairing,
                stage: Stage::AwaitInvite
            })
        );

        let mut s = ControlSession::new(Timeouts::default(), 0);
        s.on_bytes(
            1,
            &quest(0, MessageType::Invite, vec![1, 2, 3, 4, 5, 6, 7, 8]),
        );
        assert!(matches!(
            s.failure(),
            Some(Failure::Malformed {
                stage: Stage::AwaitInvite,
                ..
            })
        ));

        let mut s = ControlSession::new(Timeouts::default(), 0);
        s.peer_closed(MS);
        assert_eq!(s.failure(), Some(&Failure::PeerClosed(Stage::AwaitInvite)));
        assert!(s.failure().unwrap().guidance().contains("disconnected"));
    }

    #[test]
    fn inconsistent_builtin_framing_is_malformed() {
        let mut s = ControlSession::new(Timeouts::default(), 0);
        let mut payload = vec![0u8; 16];
        payload[4..8].copy_from_slice(&((100u32 << 12) | 0xc81).to_le_bytes());
        s.on_bytes(
            1,
            &Frame::new(builtin::CLASS, builtin::CHANNEL, payload)
                .unwrap()
                .encode(),
        );
        assert!(matches!(s.failure(), Some(Failure::Malformed { .. })));
    }
    fn echo_reply(id: u32, origin: i64, received: i64, sent: i64) -> Vec<u8> {
        let body = EchoBody {
            request_timestamp: origin,
            received_at: received,
            sent_at: sent,
            clock_offset: 0,
        };
        Builtin {
            seq: 9,
            message_type: MessageType::Echo,
            flags: 0x10,
            id,
            body: body.encode(),
        }
        .encode()
        .unwrap()
    }

    fn probe_origin(sent: &[Builtin]) -> i64 {
        EchoBody::parse(&sent[3].body).unwrap().request_timestamp
    }

    fn tiny_image() -> Image {
        let nal = |k: u8, n: usize| [&[0u8, 0, 0, 1][..], &[k << 1, 1], &vec![0x42; n]].concat();
        media::split_annex_b(&[nal(32, 2), nal(33, 3), nal(34, 2), nal(19, 9)].concat()).unwrap()
    }

    #[test]
    fn echo_replies_give_a_clock_offset_from_the_fastest_sample() {
        let mut s = ControlSession::new(Timeouts::default(), 0);
        let sent = handshake(&mut s);
        let origin = probe_origin(&sent);
        assert_eq!(origin, 10 * MS as i64);
        assert_eq!(s.clock_offset(), None);
        // Headset clock runs 1000 ms ahead; symmetric 10 ms round trip.
        let ahead = 1000 * MS as i64;
        let out = s.on_bytes(
            20 * MS,
            &echo_reply(
                1,
                origin,
                origin + 5 * MS as i64 + ahead,
                origin + 5 * MS as i64 + ahead,
            ),
        );
        assert!(out.notices.contains(&Notice::ClockSynced));
        assert_eq!(s.clock_offset(), Some(ahead));
        // A reply for a different request, or with an impossible round trip, is ignored.
        s.on_bytes(30 * MS, &echo_reply(7, origin, 1, 2));
        s.on_bytes(30 * MS, &echo_reply(1, origin, 5, 4));
        assert_eq!(s.clock_offset(), Some(ahead));
    }

    #[test]
    fn the_still_image_is_sent_once_when_due_and_decrypts_with_the_media_key() {
        let secret = [7u8; 64];
        let mut s = ControlSession::new(Timeouts::default(), 0)
            .with_still_image(media::media_key(&secret), tiny_image());
        let sent = handshake(&mut s);
        let origin = probe_origin(&sent);
        s.on_bytes(20 * MS, &quest(4, MessageType::Echo, vec![]));
        s.on_bytes(30 * MS, &headset_offer(0));
        assert_eq!(
            s.next_deadline(),
            Some(2030 * MS),
            "two seconds after the confirmation"
        );
        assert!(
            s.tick(2030 * MS).to_peer.is_empty(),
            "due, but the clock offset is unknown"
        );
        let ahead = 500 * MS as i64;
        let theirs = origin + 5 * MS as i64 + ahead;
        let out = s.on_bytes(2040 * MS, &echo_reply(1, origin, theirs, theirs));
        assert!(
            out.notices.contains(&Notice::StillImageSent),
            "sent as soon as the clock is known"
        );
        let offset = s.clock_offset().unwrap();
        assert!(out.notices.contains(&Notice::MeshSent));
        let all = topic_frames(&out.to_peer);
        let mesh: Vec<_> = all
            .iter()
            .filter(|f| f.header.channel == media::RECTIFY_MESH)
            .collect();
        assert_eq!(mesh.len(), 4, "the mesh follows the first image");
        let sent: Vec<Frame> = all
            .into_iter()
            .filter(|f| f.header.channel == unlink_proto::slice::CHANNEL)
            .collect();
        assert!(
            s.tick(2100 * MS).to_peer.is_empty(),
            "next frame is a period later"
        );
        assert_eq!(sent.len(), 4);
        let key = media::media_key(&secret);
        let plain: Vec<Vec<u8>> = sent
            .iter()
            .enumerate()
            .map(|(i, f)| {
                assert_eq!(f.header.channel, unlink_proto::slice::CHANNEL);
                let slice = unlink_proto::slice::EncryptedSlice::from_frame(f).unwrap();
                assert_eq!(slice.topic_sequence, i as u32);
                slice.open(&key).unwrap()
            })
            .collect();
        assert_eq!(plain[1].len(), media::METADATA_LEN);
        let stamp = i64::from_le_bytes(plain[1][48..56].try_into().unwrap());
        assert_eq!(
            stamp,
            2040 * MS as i64 + offset,
            "PC time plus the measured offset"
        );
        assert_eq!(plain[3][..4], [0, 0, 0, 1]);
    }

    fn decrypt_slices(
        frames: &[Frame],
        key: &unlink_proto::slice::SliceKey,
    ) -> Vec<(u32, Vec<u8>)> {
        frames
            .iter()
            .filter(|f| f.header.channel == unlink_proto::slice::CHANNEL)
            .map(|f| {
                let s = unlink_proto::slice::EncryptedSlice::from_frame(f).unwrap();
                (s.topic_sequence, s.open(key).unwrap())
            })
            .collect()
    }

    #[test]
    fn the_image_repeats_without_parameter_sets_and_names_the_mesh_after_the_bootstrap() {
        let secret = [7u8; 64];
        let image = tiny_image();
        let config_len = image.config.len();
        let mut s = ControlSession::new(Timeouts::default(), 0)
            .with_still_image(media::media_key(&secret), image);
        let sent = handshake(&mut s);
        let origin = probe_origin(&sent);
        s.on_bytes(20 * MS, &quest(4, MessageType::Echo, vec![]));
        let theirs = origin + 5 * MS as i64;
        s.on_bytes(25 * MS, &echo_reply(1, origin, theirs, theirs));
        s.on_bytes(30 * MS, &headset_offer(0));
        let key = media::media_key(&secret);
        let mut now = 2030 * MS;
        let first = decrypt_slices(&topic_frames(&s.tick(now).to_peer), &key);
        assert_eq!(first.len(), 4);
        assert_eq!(
            first[2].1.len(),
            config_len,
            "parameter sets ride with the first frame"
        );
        let mut next_seq = 4;
        let mut mesh_ids = Vec::new();
        for _ in 0..16 {
            now += 67 * MS;
            let frames = decrypt_slices(&topic_frames(&s.tick(now).to_peer), &key);
            assert_eq!(frames.len(), 3, "table, metadata, picture only");
            assert_eq!(frames[0].0, next_seq, "slice sequences never repeat");
            next_seq += 3;
            mesh_ids.push(u32::from_le_bytes(frames[1].1[16..20].try_into().unwrap()));
        }
        // Frame indices 2..=15 name no mesh; from 16 on they name it.
        assert_eq!(&mesh_ids[..14], &[0; 14]);
        assert_eq!(&mesh_ids[14..], &[media::MESH_ID; 2]);
        assert!(
            s.tick(now + 10 * MS).to_peer.is_empty(),
            "paced, not flooding"
        );
    }

    #[test]
    fn a_live_source_supplies_each_picture_and_sets_the_frame_rate() {
        let secret = [7u8; 64];
        let key = media::media_key(&secret);
        let mut n = 0u8;
        let source: Box<dyn FnMut() -> Option<Picture> + Send> = Box::new(move || {
            n += 1;
            // The encoder is slow: no picture on every third poll, so the last one repeats.
            (n % 3 != 0).then(|| {
                Picture::new(Image {
                    config: tiny_image().config,
                    video: vec![n; 16],
                })
            })
        });
        let mut s = ControlSession::new(Timeouts::default(), 0).with_media(Media {
            key: media::media_key(&secret),
            video: Video::Live(source),
            fps: 30,
            refresh_hz: 72,
            haptics: None,
            audio: None,
            mic: None,
            floor: false,
            tone: false,
        });
        let sent = handshake(&mut s);
        let origin = probe_origin(&sent);
        s.on_bytes(20 * MS, &quest(4, MessageType::Echo, vec![]));
        let theirs = origin + 5 * MS as i64;
        s.on_bytes(25 * MS, &echo_reply(1, origin, theirs, theirs));
        s.on_bytes(30 * MS, &headset_offer(0));
        let mut now = 2030 * MS;
        let first = decrypt_slices(&topic_frames(&s.tick(now).to_peer), &key);
        assert_eq!(first[3].1, vec![1u8; 16], "first picture");
        let mut pictures = Vec::new();
        for _ in 0..4 {
            now += 34 * MS;
            let f = decrypt_slices(&topic_frames(&s.tick(now).to_peer), &key);
            assert_eq!(f.len(), 3, "one frame per 33 ms");
            pictures.push(f[2].1[0]);
        }
        // Polls 2, 3 (none: repeats), 4, 5: pictures 2, 2, 4, 5.
        assert_eq!(pictures, [2, 2, 4, 5]);
        assert!(
            s.tick(now + 10 * MS).to_peer.is_empty(),
            "not before the next frame"
        );
    }

    #[test]
    fn a_picture_over_the_frame_limit_is_skipped_and_the_session_survives() {
        let secret = [7u8; 64];
        let key = media::media_key(&secret);
        let mut n = 0u8;
        let source: Box<dyn FnMut() -> Option<Picture> + Send> = Box::new(move || {
            n += 1;
            let len = if n == 1 { 300_000 } else { 16 };
            Some(Picture::new(Image {
                config: tiny_image().config,
                video: vec![n; len],
            }))
        });
        let mut s = ControlSession::new(Timeouts::default(), 0).with_media(Media {
            key: media::media_key(&secret),
            video: Video::Live(source),
            fps: 30,
            refresh_hz: 72,
            haptics: None,
            audio: None,
            mic: None,
            floor: false,
            tone: false,
        });
        let sent = handshake(&mut s);
        let origin = probe_origin(&sent);
        s.on_bytes(20 * MS, &quest(4, MessageType::Echo, vec![]));
        let theirs = origin + 5 * MS as i64;
        s.on_bytes(25 * MS, &echo_reply(1, origin, theirs, theirs));
        s.on_bytes(30 * MS, &headset_offer(0));
        let mut now = 2030 * MS;
        let out = s.tick(now);
        assert!(out.to_peer.is_empty(), "nothing partial is written");
        assert!(
            out.notices
                .iter()
                .any(|n| matches!(n, Notice::FrameTooLarge { len } if *len >= 300_000)),
            "{:?}",
            out.notices
        );
        assert!(s.failure().is_none(), "the session is still up");
        now += 34 * MS;
        let frames = decrypt_slices(&topic_frames(&s.tick(now).to_peer), &key);
        assert_eq!(
            frames.len(),
            4,
            "the next small picture goes out as a first frame"
        );
    }

    #[test]
    fn a_stream_sends_each_picture_once_in_order_and_never_repeats() {
        let secret = [7u8; 64];
        let key = media::media_key(&secret);
        let mut queue: std::collections::VecDeque<u8> = [1u8, 2, 3].into();
        let source: Box<dyn FnMut() -> Option<Picture> + Send> = Box::new(move || {
            queue.pop_front().map(|n| {
                Picture::new(Image {
                    config: if n == 1 {
                        tiny_image().config
                    } else {
                        Vec::new()
                    },
                    video: vec![n; 16],
                })
            })
        });
        let mut s = ControlSession::new(Timeouts::default(), 0).with_media(Media {
            key: media::media_key(&secret),
            video: Video::Stream(source),
            fps: 30,
            refresh_hz: 72,
            haptics: None,
            audio: None,
            mic: None,
            floor: false,
            tone: false,
        });
        let sent = handshake(&mut s);
        let origin = probe_origin(&sent);
        s.on_bytes(20 * MS, &quest(4, MessageType::Echo, vec![]));
        let theirs = origin + 5 * MS as i64;
        s.on_bytes(25 * MS, &echo_reply(1, origin, theirs, theirs));
        s.on_bytes(30 * MS, &headset_offer(0));
        let now = 2030 * MS;
        // The whole backlog goes out in one tick, in order.
        let frames = decrypt_slices(&topic_frames(&s.tick(now).to_peer), &key);
        let pictures: Vec<u8> = frames
            .iter()
            .filter(|f| f.1.len() == 16)
            .map(|f| f.1[0])
            .collect();
        assert_eq!(pictures, [1, 2, 3]);
        // Nothing new: nothing is sent, however long we wait.
        for k in 1..=5 {
            assert!(s.tick(now + k * 100 * MS).to_peer.is_empty(), "no repeats");
        }
    }

    /// A stream session fed from a queue the test fills; `(number, keyframe config, size)`.
    #[allow(clippy::type_complexity)]
    fn queued_stream() -> (
        ControlSession,
        std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<Picture>>>,
    ) {
        let queue: std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<Picture>>> =
            std::sync::Arc::default();
        let source: Box<dyn FnMut() -> Option<Picture> + Send> = {
            let queue = std::sync::Arc::clone(&queue);
            Box::new(move || queue.lock().unwrap().pop_front())
        };
        let mut s = ControlSession::new(Timeouts::default(), 0).with_media(Media {
            key: media::media_key(&[7u8; 64]),
            video: Video::Stream(source),
            fps: 72,
            refresh_hz: 72,
            haptics: None,
            audio: None,
            mic: None,
            floor: false,
            tone: false,
        });
        started_session(&mut s);
        (s, queue)
    }

    fn key_picture(n: u8, len: usize) -> Picture {
        Picture::new(Image {
            config: tiny_image().config,
            video: vec![n; len],
        })
    }

    fn delta_picture(n: u8, len: usize) -> Picture {
        Picture::new(Image {
            config: Vec::new(),
            video: vec![n; len],
        })
    }

    #[test]
    fn a_slow_network_holds_pictures_in_the_source_instead_of_queuing_them() {
        let key = media::media_key(&[7u8; 64]);
        let (mut s, queue) = queued_stream();
        let now = 2030 * MS;
        queue.lock().unwrap().push_back(key_picture(1, 16));
        assert!(!s.tick(now).to_peer.is_empty());

        // The writer is behind: nothing is taken, for as long as that lasts.
        queue.lock().unwrap().push_back(delta_picture(2, 16));
        s.set_backlog(VIDEO_BACKLOG_BYTES);
        for k in 1..=50 {
            assert!(s.tick(now + k * 100 * MS).to_peer.is_empty());
        }
        assert_eq!(queue.lock().unwrap().len(), 1);

        // It drained: the waiting picture goes at once.
        s.set_backlog(0);
        let frames = decrypt_slices(&topic_frames(&s.tick(now + 6000 * MS).to_peer), &key);
        assert!(frames.iter().any(|f| f.1 == vec![2u8; 16]));

        // One tick cannot add more than about one limit's worth either.
        for n in 3..=6u8 {
            queue
                .lock()
                .unwrap()
                .push_back(delta_picture(n, VIDEO_BACKLOG_BYTES * 3 / 4));
        }
        s.tick(now + 6010 * MS);
        assert_eq!(queue.lock().unwrap().len(), 2);
    }

    #[test]
    fn every_oversized_picture_stops_the_stream_until_a_keyframe() {
        let key = media::media_key(&[7u8; 64]);
        let (mut s, queue) = queued_stream();
        let mut now = 2030 * MS;
        let mut tick = |s: &mut ControlSession, p: Picture| {
            queue.lock().unwrap().push_back(p);
            now += 20 * MS;
            s.tick(now)
        };
        let dropped = |o: &Output| {
            o.notices
                .iter()
                .any(|n| matches!(n, Notice::FrameTooLarge { .. }))
        };
        tick(&mut s, key_picture(1, 16));
        for n in 0..5u8 {
            // The third and fifth loss are reported too.
            assert!(dropped(&tick(&mut s, delta_picture(9, 300_000))));
            let o = tick(&mut s, delta_picture(40 + n, 16));
            assert!(o.to_peer.is_empty(), "predicts from the lost picture");
            let o = tick(&mut s, key_picture(80 + n, 16));
            let frames = decrypt_slices(&topic_frames(&o.to_peer), &key);
            assert!(frames.iter().any(|f| f.1 == vec![80 + n; 16]));
        }
    }

    #[test]
    fn changed_parameter_sets_are_sent_again() {
        let key = media::media_key(&[7u8; 64]);
        let (mut s, queue) = queued_stream();
        let first_config = tiny_image().config;
        let mut other = first_config.clone();
        other.push(0x55);
        let mut now = 2030 * MS;
        let mut send = |s: &mut ControlSession, config: &[u8]| {
            queue.lock().unwrap().push_back(Picture::new(Image {
                config: config.to_vec(),
                video: vec![3; 16],
            }));
            now += 20 * MS;
            decrypt_slices(&topic_frames(&s.tick(now).to_peer), &key)
                .iter()
                .any(|f| f.1 == config)
        };
        assert!(send(&mut s, &first_config));
        assert!(!send(&mut s, &first_config), "unchanged: not repeated");
        assert!(send(&mut s, &other), "a new encoder's sets are delivered");
        assert!(!send(&mut s, &other));
    }

    #[test]
    fn an_idle_stream_waits_for_a_wake_and_sends_the_new_picture_at_once() {
        use std::sync::{Arc, Mutex};
        let secret = [7u8; 64];
        let key = media::media_key(&secret);
        let queue: Arc<Mutex<std::collections::VecDeque<Picture>>> = Arc::default();
        let source: Box<dyn FnMut() -> Option<Picture> + Send> = {
            let queue = Arc::clone(&queue);
            Box::new(move || queue.lock().unwrap().pop_front())
        };
        let mut s = ControlSession::new(Timeouts::default(), 0).with_media(Media {
            key: media::media_key(&secret),
            video: Video::Stream(source),
            fps: 72,
            refresh_hz: 72,
            haptics: None,
            audio: None,
            mic: None,
            floor: false,
            tone: false,
        });
        started_session(&mut s);
        // The pose the headset reported last is NOT the pose of the picture below.
        s.on_bytes(40 * MS, &pose_message(0, 5_000_000_000));
        let picture = |n: u8, pose_time: i64| {
            let mut p = Picture::new(Image {
                config: if n == 1 {
                    tiny_image().config
                } else {
                    Vec::new()
                },
                video: vec![n; 16],
            });
            p.pose = Some(unlink_proto::tracking::Pose {
                orientation: [0.0, 0.0, 0.0, 1.0],
                position: [0.0, 1.0, 0.0],
                timestamp_ns: pose_time,
            });
            p.timing = Some(PictureTiming {
                driver: None,
                received_at: Instant::now(),
                popped_at: None,
            });
            p
        };
        let now = 2030 * MS;
        queue.lock().unwrap().push_back(picture(1, 123));
        let out = s.tick(now);
        assert!(
            out.notices
                .iter()
                .any(|n| matches!(n, Notice::PictureSent(_))),
            "a timed picture is reported once it is written"
        );
        let frames = decrypt_slices(&topic_frames(&out.to_peer), &key);
        // The second chunk is the metadata record; its pose time is at bytes 48 to 56.
        let meta = &frames[1].1;
        let time = i64::from_le_bytes(meta[48..56].try_into().unwrap());
        assert_eq!(
            time, 123,
            "the picture's own pose, not the latest tracked one"
        );

        // Idle: no 1 ms polling. The next look is a slow watchdog.
        let next = s.next_deadline().expect("a deadline exists");
        assert!(
            next >= now + STREAM_WATCHDOG_NS,
            "idle stream polls every {} ms",
            (next - now) / MS
        );

        // A new picture is sent by the very next tick, however far from any timer.
        queue.lock().unwrap().push_back(picture(2, 456));
        let out = s.tick(now + 3 * MS);
        let frames = decrypt_slices(&topic_frames(&out.to_peer), &key);
        assert!(frames.iter().any(|f| f.1 == vec![2u8; 16]));
        let meta = &frames[1].1;
        assert_eq!(i64::from_le_bytes(meta[48..56].try_into().unwrap()), 456);
        // A full burst asks to come back at once; a short one does not.
        for n in 3..=8u8 {
            queue
                .lock()
                .unwrap()
                .push_back(picture(n, 1_000 + i64::from(n)));
        }
        let out = s.tick(now + 6 * MS);
        let sent = decrypt_slices(&topic_frames(&out.to_peer), &key)
            .iter()
            .filter(|f| f.1.len() == 16)
            .count();
        assert_eq!(sent, STREAM_BURST);
        assert!(s.next_deadline().unwrap() <= now + 6 * MS + MS);
        let out = s.tick(now + 7 * MS);
        let sent = decrypt_slices(&topic_frames(&out.to_peer), &key)
            .iter()
            .filter(|f| f.1.len() == 16)
            .count();
        assert_eq!(sent, 2, "the rest of the backlog follows");
    }

    fn started_session(s: &mut ControlSession) -> i64 {
        let sent = handshake(s);
        let origin = probe_origin(&sent);
        s.on_bytes(20 * MS, &quest(4, MessageType::Echo, vec![]));
        let theirs = origin + 5 * MS as i64;
        s.on_bytes(25 * MS, &echo_reply(1, origin, theirs, theirs));
        s.on_bytes(30 * MS, &headset_offer(0));
        s.clock_offset().unwrap()
    }

    fn audio_messages(bytes: &[u8]) -> Vec<(u32, u64)> {
        let mut r = unlink_proto::tracking::Reassembler::new();
        let mut out = Vec::new();
        for f in topic_frames(bytes).iter().filter(|f| f.header.channel == 6) {
            let seq = u32::from_le_bytes(f.payload[0..4].try_into().unwrap());
            if let Some(seg) = r.push(f) {
                let (ts, samples) = unlink_proto::audio::decode(&seg).unwrap();
                assert_eq!(samples.len(), 3840);
                out.push((seq - 1, ts));
            }
        }
        out
    }

    #[test]
    fn the_tone_starts_after_startup_in_ten_millisecond_blocks_without_bursting() {
        let mut s = ControlSession::new(Timeouts::default(), 0).with_test_tone();
        let offset = started_session(&mut s);
        assert!(
            audio_messages(&s.tick(500 * MS).to_peer).is_empty(),
            "not yet"
        );
        let first = s.tick(1030 * MS);
        assert!(first.notices.contains(&Notice::ToneStarted));
        let m = audio_messages(&first.to_peer);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].0, 0);
        assert_eq!(m[0].1 as i64, 1030 * MS as i64 + offset);
        let m = audio_messages(&s.tick(1060 * MS).to_peer);
        assert_eq!(
            m.iter().map(|x| x.0).collect::<Vec<_>>(),
            [2, 4, 6],
            "10 ms apart"
        );
        assert!(s.next_deadline().is_some_and(|d| d <= 1070 * MS));
        // A 2 s stall restarts the schedule: one block, not 200.
        let m = audio_messages(&s.tick(3060 * MS).to_peer);
        assert_eq!(m.len(), 1);
        assert!(
            !s.tick(3061 * MS).notices.contains(&Notice::ToneStarted),
            "announced once"
        );
    }

    /// `(hand code, amplitude)` of every haptic message in `bytes` (the second frame of each).
    fn haptic_messages(bytes: &[u8]) -> Vec<(u16, f32)> {
        topic_frames(bytes)
            .iter()
            .filter(|f| f.header.channel == 7 && f.payload.len() == 44)
            .map(|f| {
                let hand = u16::from_le_bytes(f.payload[20..22].try_into().unwrap());
                let amp = f32::from_le_bytes(f.payload[28..32].try_into().unwrap());
                (hand, amp)
            })
            .collect()
    }

    #[test]
    fn haptic_requests_reach_the_headset_with_a_stop_after_their_duration() {
        let queue = std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
        let source = {
            let q = std::sync::Arc::clone(&queue);
            Box::new(move || q.lock().unwrap().pop_front())
        };
        let mut s = ControlSession::new(Timeouts::default(), 0).with_media(Media {
            key: media::media_key(&[0u8; 64]),
            video: Video::None,
            fps: 30,
            refresh_hz: 72,
            haptics: Some(HapticSource(source)),
            audio: None,
            mic: None,
            floor: false,
            tone: false,
        });
        started_session(&mut s);
        assert!(
            haptic_messages(&s.tick(110 * MS).to_peer).is_empty(),
            "nothing asked"
        );
        {
            let mut q = queue.lock().unwrap();
            q.push_back(HapticEvent {
                hand: 1,
                duration_s: 0.5,
                frequency_hz: 120.0,
                amplitude: 0.8,
            });
            q.push_back(HapticEvent {
                hand: 0,
                duration_s: 0.0,
                frequency_hz: 80.0,
                amplitude: 0.3,
            });
            q.push_back(HapticEvent {
                hand: 1,
                duration_s: 0.5,
                frequency_hz: 120.0,
                amplitude: 0.6,
            });
        }
        let m = haptic_messages(&s.tick(200 * MS).to_peer);
        assert_eq!(m, [(1, 0.3), (2, 0.6)], "the newest per hand, left first");
        assert!(
            haptic_messages(&s.tick(250 * MS).to_peer).is_empty(),
            "still vibrating"
        );
        assert_eq!(
            haptic_messages(&s.tick(500 * MS).to_peer),
            [(1, 0.0)],
            "a request without a duration is a 0.1 s pulse"
        );
        let m = haptic_messages(&s.tick(701 * MS).to_peer);
        assert_eq!(m, [(2, 0.0)], "a stop for the timed one");
        assert!(
            haptic_messages(&s.tick(900 * MS).to_peer).is_empty(),
            "stopped once"
        );
        // A new event for a hand cancels its pending stop.
        queue.lock().unwrap().push_back(HapticEvent {
            hand: 0,
            duration_s: 1.0,
            frequency_hz: 1.0,
            amplitude: 1.0,
        });
        s.tick(1000 * MS);
        queue.lock().unwrap().push_back(HapticEvent {
            hand: 0,
            duration_s: 0.0,
            frequency_hz: 0.0,
            amplitude: 0.0,
        });
        assert_eq!(haptic_messages(&s.tick(1100 * MS).to_peer), [(1, 0.0)]);
        assert!(
            haptic_messages(&s.tick(2100 * MS).to_peer).is_empty(),
            "the old stop was cancelled"
        );
    }

    #[test]
    fn pc_audio_blocks_are_sent_as_they_arrive_without_building_a_backlog() {
        let queue = std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
        let source = {
            let q = std::sync::Arc::clone(&queue);
            Box::new(move || q.lock().unwrap().pop_front())
        };
        let mut s = ControlSession::new(Timeouts::default(), 0).with_media(Media {
            key: media::media_key(&[0u8; 64]),
            video: Video::None,
            fps: 30,
            refresh_hz: 72,
            haptics: None,
            audio: Some(AudioSource(source)),
            mic: None,
            tone: false,
            floor: false,
        });
        started_session(&mut s);
        // Nothing is sent while the PC is silent, however long that lasts.
        assert!(audio_messages(&s.tick(1100 * MS).to_peer).is_empty());
        assert!(audio_messages(&s.tick(5000 * MS).to_peer).is_empty());
        {
            let mut q = queue.lock().unwrap();
            for _ in 0..3 {
                q.push_back(vec![0u8; unlink_proto::audio::BLOCK_BYTES]);
            }
            q.push_back(vec![0u8; 12]); // a wrong-sized block is skipped, not sent
        }
        let m = audio_messages(&s.tick(5015 * MS).to_peer);
        assert_eq!(m.len(), 2, "paced 10 ms apart, not in a burst");
        let m = audio_messages(&s.tick(5030 * MS).to_peer);
        assert_eq!(m.len(), 1, "the third; the wrong-sized block is skipped");
        assert!(audio_messages(&s.tick(5100 * MS).to_peer).is_empty());
    }

    #[test]
    fn only_bounded_audio_player_lines_are_taken_from_the_headset_log() {
        let mut log = HeadsetAudioLog::default();
        let record =
            b"\x01\x02SomeOtherThing: not for us\x00\x07AudioPlayer: start muting\x00\x03short";
        assert_eq!(log.lines(record), ["AudioPlayer: start muting"]);
        let metrics = b"\x00AudioPlayer: NetworkMetrics: [5.6,14.6]9.8\x00";
        let shown: usize = (0..100).map(|_| log.lines(metrics).len()).sum();
        assert_eq!(shown, 12);
        let other = b"\x00AudioPlayer: end muting\x00";
        let shown: usize = (0..100).map(|_| log.lines(other).len()).sum();
        assert_eq!(shown, 60 - 13);
    }

    #[test]
    fn no_tone_is_sent_unless_asked_for() {
        let mut s = ControlSession::new(Timeouts::default(), 0);
        started_session(&mut s);
        assert!(audio_messages(&s.tick(5000 * MS).to_peer).is_empty());
    }

    #[test]
    fn microphone_peak_is_reported_about_once_a_second() {
        let mut s = ControlSession::new(Timeouts::default(), 0);
        started_session(&mut s);
        let mic = |seq: u32, peak: i16| {
            let mut samples = vec![0u8; 960];
            samples[10..12].copy_from_slice(&peak.to_le_bytes());
            let mut seg = ((1u64 << 48) | (1u64 << 32)).to_le_bytes().to_vec();
            seg.extend(5u64.to_le_bytes());
            seg.extend((1u64 | (2u64 << 32) | (960u64 << 35)).to_le_bytes());
            seg.extend(samples);
            let mut prefix = seq.to_le_bytes().to_vec();
            prefix.extend(0u32.to_le_bytes());
            prefix.extend(((seg.len() / 8) as u32).to_le_bytes());
            let mut body = (seq + 1).to_le_bytes().to_vec();
            body.extend(seg);
            let mut out = Frame::new(0x10, 6, prefix).unwrap().encode();
            out.extend(Frame::new(0x10, 6, body).unwrap().encode());
            out
        };
        let peaks = |o: &Output| {
            o.notices
                .iter()
                .filter_map(|n| match n {
                    Notice::Microphone { peak } => Some(*peak),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(peaks(&s.on_bytes(100 * MS, &mic(0, -1605))), [1605]);
        assert!(peaks(&s.on_bytes(500 * MS, &mic(2, 900))).is_empty());
        assert_eq!(
            peaks(&s.on_bytes(1200 * MS, &mic(4, 20))),
            [900],
            "max since the last report"
        );
    }

    #[test]
    fn a_due_image_waits_for_the_clock_and_is_sent_by_tick_when_the_clock_is_ready() {
        let secret = [7u8; 64];
        let mut s = ControlSession::new(Timeouts::default(), 0)
            .with_still_image(media::media_key(&secret), tiny_image());
        let sent = handshake(&mut s);
        let origin = probe_origin(&sent);
        s.on_bytes(20 * MS, &quest(4, MessageType::Echo, vec![]));
        let theirs = origin + 5 * MS as i64;
        s.on_bytes(25 * MS, &echo_reply(1, origin, theirs, theirs));
        s.on_bytes(30 * MS, &headset_offer(0));
        assert!(
            s.tick(2029 * MS).to_peer.is_empty(),
            "not due before two seconds"
        );
        assert!(s.tick(2030 * MS).notices.contains(&Notice::StillImageSent));
    }

    #[test]
    fn without_a_configured_image_nothing_is_ever_sent() {
        let mut s = ControlSession::new(Timeouts::default(), 0);
        handshake(&mut s);
        s.on_bytes(20 * MS, &quest(4, MessageType::Echo, vec![]));
        s.on_bytes(30 * MS, &headset_offer(0));
        assert_eq!(s.next_deadline(), None);
        assert!(s.tick(10_000 * MS).to_peer.is_empty());
    }

    fn ripc_messages(bytes: &[u8]) -> Vec<unlink_proto::ripc_call::Message> {
        let mut r = unlink_proto::ripc_call::MessageReader::new();
        topic_frames(bytes)
            .iter()
            .filter(|f| f.header.channel == ripc::RUNTIMEIPC)
            .filter_map(|f| r.receive(f))
            .collect()
    }

    fn headset_reply(
        seq: u32,
        handle: u64,
        kind: u32,
        counter: u32,
        method: u32,
        body: &[u8],
    ) -> Vec<u8> {
        let h = ripc_call::call_header(kind, body.len() as u32, handle, counter, method, true);
        ripc_call::raw_frames(seq, &h, body)
            .unwrap()
            .iter()
            .flat_map(|f| f.encode())
            .collect()
    }

    fn floor_media() -> Media {
        Media {
            key: media::media_key(&[0u8; 64]),
            video: Video::None,
            fps: 30,
            refresh_hz: 72,
            haptics: None,
            audio: None,
            mic: None,
            tone: false,
            floor: true,
        }
    }

    #[test]
    fn the_boundary_request_follows_the_observed_order_and_reports_the_floor() {
        let mut s = ControlSession::new(Timeouts::default(), 0).with_media(floor_media());
        s.floor_seeds = Some([0x1111, 0x2222]);
        started_session(&mut s);
        // Nothing before the delay.
        assert!(ripc_messages(&s.tick(500 * MS).to_peer).is_empty());
        // Then the bind and the first lookup, without waiting for the headset.
        let sent = ripc_messages(&s.tick(1100 * MS).to_peer);
        let kinds: Vec<_> = sent.iter().map(|m| m.view().unwrap().kind).collect();
        assert_eq!(kinds, [4, 1]);
        let root = sent[1].view().unwrap().handle;
        // The root table arrives: the second lookup goes out on the session handle.
        let out = s.on_bytes(1150 * MS, &headset_reply(0x100, root, 1, 1, 0, &[0; 8]));
        let sent = ripc_messages(&out.to_peer);
        assert_eq!(sent.len(), 1);
        let v = sent[0].view().unwrap();
        assert_eq!((v.kind, v.counter), (1, 2));
        let session = v.handle;
        // The session table: a stamp, then the call.
        let out = s.on_bytes(1160 * MS, &headset_reply(0x104, session, 1, 2, 0, &[0; 8]));
        let kinds: Vec<_> = ripc_messages(&out.to_peer)
            .iter()
            .map(|m| m.view().unwrap().kind)
            .collect();
        assert_eq!(kinds, [0x11, 2]);
        // The polygon comes back.
        let mut body = vec![0x05, 0x00, 0x01, 1, 2, 3, 4, 0x86, 0x02, 0x19, 0x00];
        for i in 0..6 {
            for v in [i as f32, -0.882f32, 2.0] {
                body.extend(v.to_le_bytes());
            }
        }
        body.push(1);
        let out = s.on_bytes(
            1170 * MS,
            &headset_reply(0x108, session, 2, 3, ripc_call::METHOD_BOUNDARY, &body),
        );
        assert!(out.notices.contains(&Notice::Floor {
            y_m: -0.882,
            points: 6
        }));
        // Done: later ticks do nothing more.
        assert!(s.tick(20_000 * MS).notices.is_empty());
    }

    #[test]
    fn the_boundary_request_gives_up_quietly_when_the_headset_stays_silent() {
        let mut s = ControlSession::new(Timeouts::default(), 0).with_media(floor_media());
        started_session(&mut s);
        assert!(!ripc_messages(&s.tick(1100 * MS).to_peer).is_empty());
        let late = s.tick(12_000 * MS);
        assert!(
            late.notices
                .iter()
                .any(|n| matches!(n, Notice::FloorUnavailable(_)))
        );
        assert!(s.tick(30_000 * MS).notices.is_empty());
    }
}
