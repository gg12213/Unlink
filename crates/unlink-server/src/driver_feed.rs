//! Connects the driver link to the headset session: frames from the driver become the session's
//! live picture source, and the session's tracking and state go back to the driver.
//!
//! The session thread never waits on the driver. A pump thread turns link events into a short
//! ordered queue of pictures (the stream uses inter-frame prediction, so pictures are never
//! reordered or repeated; when the queue overflows or a picture is lost the queue is cleared and
//! a keyframe is requested, and delta pictures are dropped until it arrives). Outgoing messages
//! use the link's bounded queue.
//!
//! Pictures reach the session as events: after queuing one the pump wakes the session loop (a
//! `NetEvent::Wake` on the loop's own channel), so a picture waits for no timer. The wake carries
//! nothing, so a late one for an ended session is ignored; the queue is cleared at every state
//! change, which is what rejects stale pictures.
//!
//! Every picture's journey is timed (driver durations plus this process's queue and write time)
//! and summarised as p50/p95 for the console and the driver's performance panel.
//!
//! Status: unit-tested with a fake driver over loopback; never run with a real driver.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use unlink_proto::driver_link::{LinkState, Message, Pose, StreamConfig};
use unlink_proto::media::Image;
use unlink_proto::tracking;

use crate::control_session::{HapticEvent, Notice, Picture, PictureTiming, Stage};
use crate::driver_link_io::{DriverLink, LinkEvent};
use crate::latency::Tracker;
use crate::listener::NetEvent;

/// Pictures buffered between the driver and the session before the stream is reset.
const MAX_QUEUE: usize = 6;

/// How often the driver's performance panel gets a latency summary, and the console a line.
const PANEL_EVERY: Duration = Duration::from_secs(1);
const CONSOLE_EVERY: Duration = Duration::from_secs(10);

#[derive(Debug)]
struct LatencyStats {
    tracker: Tracker,
    last_panel: Instant,
    last_console: Instant,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

#[derive(Debug)]
pub struct DriverFeed {
    link: Arc<DriverLink>,
    queue: Arc<Mutex<VecDeque<Picture>>>,
    /// Set while delta pictures are useless: until the next keyframe arrives.
    need_key: Arc<AtomicBool>,
    config: Arc<Mutex<Option<StreamConfig>>>,
    state: Arc<Mutex<LinkState>>,
    stop: Arc<AtomicBool>,
    haptics: Arc<AtomicU64>,
    haptic_queue: Arc<Mutex<VecDeque<HapticEvent>>>,
    /// Wakes the session loop when a picture is queued.
    waker: Arc<Mutex<Option<Sender<NetEvent>>>>,
    latency: Arc<Mutex<LatencyStats>>,
    pump: Option<std::thread::JoinHandle<()>>,
}

impl DriverFeed {
    pub fn start(dir: &Path) -> Result<Self, String> {
        let link = Arc::new(DriverLink::start(dir)?);
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let need_key = Arc::new(AtomicBool::new(true));
        let config = Arc::new(Mutex::new(None));
        let state = Arc::new(Mutex::new(LinkState::Idle));
        let stop = Arc::new(AtomicBool::new(false));
        let haptics = Arc::new(AtomicU64::new(0));
        let haptic_queue = Arc::new(Mutex::new(VecDeque::new()));
        let waker: Arc<Mutex<Option<Sender<NetEvent>>>> = Arc::new(Mutex::new(None));
        let latency = Arc::new(Mutex::new(LatencyStats {
            tracker: Tracker::default(),
            last_panel: Instant::now(),
            last_console: Instant::now(),
        }));
        let pump = {
            let waker = Arc::clone(&waker);
            let (link, queue, need_key, config, state, stop, haptics, haptic_queue) = (
                Arc::clone(&link),
                Arc::clone(&queue),
                Arc::clone(&need_key),
                Arc::clone(&config),
                Arc::clone(&state),
                Arc::clone(&stop),
                Arc::clone(&haptics),
                Arc::clone(&haptic_queue),
            );
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let Some(event) = link.wait_event(Duration::from_millis(50)) else {
                        continue;
                    };
                    match event {
                        LinkEvent::Connected => {
                            need_key.store(true, Ordering::Relaxed);
                            lock(&queue).clear();
                            let s = *lock(&state);
                            link.send(Message::Status(s));
                        }
                        LinkEvent::Config(c) => *lock(&config) = Some(c),
                        LinkEvent::Frame(f) => {
                            let received_at = Instant::now();
                            let driver_timing = f.timing;
                            // Frames are useful only while the headset is ready for them.
                            if *lock(&state) != LinkState::Streaming
                                && *lock(&state) != LinkState::Starting
                            {
                                continue;
                            }
                            let image = if f.keyframe {
                                match unlink_proto::media::split_annex_b(&f.data) {
                                    Ok(image) => image,
                                    Err(_) => continue,
                                }
                            } else if need_key.load(Ordering::Relaxed)
                                || !(f.data.starts_with(&[0, 0, 1])
                                    || f.data.starts_with(&[0, 0, 0, 1]))
                            {
                                continue; // useless without its keyframe, or not an access unit
                            } else {
                                Image {
                                    config: Vec::new(),
                                    video: f.data,
                                }
                            };
                            let size = lock(&config).as_ref().map(|c| (c.width, c.height));
                            let picture = Picture {
                                image,
                                pose: f.render_pose.map(from_link_pose),
                                size,
                                timing: Some(PictureTiming {
                                    driver: driver_timing,
                                    received_at,
                                    popped_at: None,
                                }),
                            };
                            let mut q = lock(&queue);
                            if f.keyframe {
                                q.clear(); // everything before a keyframe is obsolete
                                need_key.store(false, Ordering::Relaxed);
                            }
                            q.push_back(picture);
                            if q.len() > MAX_QUEUE {
                                q.clear();
                                need_key.store(true, Ordering::Relaxed);
                                link.send(Message::KeyframeRequest);
                            } else if q.len() == 1 {
                                // The session was idle: wake it. A longer queue already has a
                                // wake pending, and a busy session drains the rest itself.
                                drop(q);
                                if let Some(tx) = lock(&waker).as_ref() {
                                    let _ = tx.send(NetEvent::Wake);
                                }
                            }
                        }
                        LinkEvent::Haptic(h) => {
                            haptics.fetch_add(1, Ordering::Relaxed);
                            let mut q = lock(&haptic_queue);
                            if q.len() >= 64 {
                                q.pop_front();
                            }
                            q.push_back(HapticEvent {
                                hand: h.device,
                                duration_s: h.duration_s,
                                frequency_hz: h.frequency_hz,
                                amplitude: h.amplitude,
                            });
                        }
                        LinkEvent::Disconnected => {
                            lock(&queue).clear();
                            need_key.store(true, Ordering::Relaxed);
                        }
                    }
                }
            })
        };
        Ok(Self {
            link,
            queue,
            need_key,
            config,
            state,
            stop,
            haptics,
            haptic_queue,
            waker,
            latency,
            pump: Some(pump),
        })
    }

    pub fn port(&self) -> u16 {
        self.link.port()
    }

    /// A picture source for the session: each driver frame once, in order.
    pub fn source(&self) -> Box<dyn FnMut() -> Option<Picture> + Send> {
        let queue = Arc::clone(&self.queue);
        Box::new(move || {
            let mut picture = lock(&queue).pop_front()?;
            if let Some(t) = picture.timing.as_mut() {
                t.popped_at = Some(Instant::now());
            }
            Some(picture)
        })
    }

    /// Where to send a wake-up when a picture is queued: the session loop's own channel.
    pub fn set_waker(&self, tx: Sender<NetEvent>) {
        *lock(&self.waker) = Some(tx);
    }

    /// A source of vibration requests for the session: each one once, in order.
    pub fn haptic_source(&self) -> Box<dyn FnMut() -> Option<HapticEvent> + Send> {
        let queue = Arc::clone(&self.haptic_queue);
        Box::new(move || lock(&queue).pop_front())
    }

    /// The frame rate the driver announced, if any.
    pub fn fps(&self) -> Option<u32> {
        lock(&self.config)
            .as_ref()
            .map(|c| (c.fps_milli / 1000).max(1))
    }

    /// Haptic requests received from the driver so far.
    pub fn haptic_requests(&self) -> u64 {
        self.haptics.load(Ordering::Relaxed)
    }

    pub fn connected(&self) -> bool {
        self.link.connected()
    }

    fn set_state(&self, s: LinkState) {
        let mut cur = lock(&self.state);
        if *cur != s {
            *cur = s;
            self.link.send(Message::Status(s));
        }
    }

    fn record_latency(&self, t: &PictureTiming) -> Option<String> {
        let mut line = None;
        let now = Instant::now();
        let mut stats = lock(&self.latency);
        stats.tracker.record(t, now);
        if now.duration_since(stats.last_panel) >= PANEL_EVERY {
            stats.last_panel = now;
            if let Some(s) = stats.tracker.summary() {
                self.link.send(Message::Latency(s.to_wire()));
            }
        }
        if now.duration_since(stats.last_console) >= CONSOLE_EVERY {
            stats.last_console = now;
            line = stats.tracker.summary().map(|s| s.describe());
        }
        line
    }

    /// The current latency percentiles, if any picture has been timed.
    pub fn latency_summary(&self) -> Option<crate::latency::Summary> {
        lock(&self.latency).tracker.summary()
    }

    /// Forward what the driver needs from a session notice. Returns a latency line for the
    /// console now and then.
    pub fn on_notice(&self, n: &Notice) -> Option<String> {
        match n {
            Notice::Tracking(t) => {
                self.link.send(Message::Tracking((**t).clone()));
            }
            Notice::Reached(Stage::Established) => {
                // Pictures before this point are useless; the stream must begin with a keyframe.
                lock(&self.latency).tracker.clear();
                lock(&self.queue).clear();
                self.need_key.store(true, Ordering::Relaxed);
                self.set_state(LinkState::Starting);
                self.link.send(Message::KeyframeRequest);
            }
            Notice::Floor { y_m, .. } => {
                self.link.send(Message::Floor { y_m: *y_m });
            }
            Notice::StillImageSent => self.set_state(LinkState::Streaming),
            Notice::PictureSent(t) => return self.record_latency(t),
            Notice::WriteStalled { .. } => {
                // Pictures that waited behind a full socket are stale, and dropping one breaks the
                // prediction chain: start again from a fresh keyframe.
                lock(&self.queue).clear();
                self.need_key.store(true, Ordering::Relaxed);
                self.link.send(Message::KeyframeRequest);
            }
            Notice::FrameTooLarge { .. } => {
                // A skipped picture breaks the prediction chain: wait for a fresh keyframe.
                lock(&self.queue).clear();
                self.need_key.store(true, Ordering::Relaxed);
                self.link.send(Message::KeyframeRequest);
            }
            Notice::Failed(_) => self.set_state(LinkState::Disconnected),
            _ => {}
        }
        None
    }
}

fn from_link_pose(p: Pose) -> tracking::Pose {
    tracking::Pose {
        orientation: p.orientation,
        position: p.position,
        timestamp_ns: p.time_ns,
    }
}

impl Drop for DriverFeed {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.pump.take() {
            let _ = t.join();
        }
    }
}
