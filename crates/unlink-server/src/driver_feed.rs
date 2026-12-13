//! Connects the driver link to the headset session: frames from the driver become the session's
//! live picture source, and the session's tracking and state go back to the driver.
//!
//! The session thread never waits on the driver. A pump thread turns link events into a
//! latest-wins picture slot; outgoing messages use the link's bounded queue.
//!
//! Status: unit-tested with a fake driver over loopback; never run with a real driver.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use unlink_proto::driver_link::{LinkState, Message, Pose, StreamConfig};
use unlink_proto::tracking;

use crate::control_session::{Notice, Picture, Stage};
use crate::driver_link_io::{DriverLink, LinkEvent};

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

#[derive(Debug)]
pub struct DriverFeed {
    link: Arc<DriverLink>,
    slot: Arc<Mutex<Option<Picture>>>,
    config: Arc<Mutex<Option<StreamConfig>>>,
    state: Arc<Mutex<LinkState>>,
    stop: Arc<AtomicBool>,
    haptics: Arc<AtomicU64>,
    pump: Option<std::thread::JoinHandle<()>>,
}

impl DriverFeed {
    pub fn start(dir: &Path) -> Result<Self, String> {
        let link = Arc::new(DriverLink::start(dir)?);
        let slot = Arc::new(Mutex::new(None));
        let config = Arc::new(Mutex::new(None));
        let state = Arc::new(Mutex::new(LinkState::Idle));
        let stop = Arc::new(AtomicBool::new(false));
        let haptics = Arc::new(AtomicU64::new(0));
        let pump = {
            let (link, slot, config, state, stop, haptics) = (
                Arc::clone(&link),
                Arc::clone(&slot),
                Arc::clone(&config),
                Arc::clone(&state),
                Arc::clone(&stop),
                Arc::clone(&haptics),
            );
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let Some(event) = link.wait_event(Duration::from_millis(50)) else {
                        continue;
                    };
                    match event {
                        LinkEvent::Connected => {
                            let s = *lock(&state);
                            link.send(Message::Status(s));
                        }
                        LinkEvent::Config(c) => *lock(&config) = Some(c),
                        LinkEvent::Frame(f) => {
                            // Frames are useful only while the headset is ready for them.
                            if *lock(&state) != LinkState::Streaming
                                && *lock(&state) != LinkState::Starting
                            {
                                continue;
                            }
                            let Ok(image) = unlink_proto::media::split_annex_b(&f.data) else {
                                continue;
                            };
                            let size = lock(&config).as_ref().map(|c| (c.width, c.height));
                            *lock(&slot) = Some(Picture {
                                image,
                                pose: f.render_pose.map(from_link_pose),
                                size,
                            });
                        }
                        LinkEvent::Haptic(_) => {
                            haptics.fetch_add(1, Ordering::Relaxed);
                        }
                        LinkEvent::Disconnected => *lock(&slot) = None,
                    }
                }
            })
        };
        Ok(Self {
            link,
            slot,
            config,
            state,
            stop,
            haptics,
            pump: Some(pump),
        })
    }

    pub fn port(&self) -> u16 {
        self.link.port()
    }

    /// A picture source for the session: each driver frame once, latest wins.
    pub fn source(&self) -> Box<dyn FnMut() -> Option<Picture> + Send> {
        let slot = Arc::clone(&self.slot);
        Box::new(move || lock(&slot).take())
    }

    /// The frame rate the driver announced, if any.
    pub fn fps(&self) -> Option<u32> {
        lock(&self.config)
            .as_ref()
            .map(|c| (c.fps_milli / 1000).max(1))
    }

    /// Haptic requests received so far (not yet delivered to the headset).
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

    /// Forward what the driver needs from a session notice.
    pub fn on_notice(&self, n: &Notice) {
        match n {
            Notice::Tracking(t) => {
                self.link.send(Message::Tracking((**t).clone()));
            }
            Notice::Reached(Stage::Established) => self.set_state(LinkState::Starting),
            Notice::StillImageSent => self.set_state(LinkState::Streaming),
            Notice::FrameTooLarge { .. } => {
                // Ask for a fresh keyframe so the stream can recover after a skipped one.
                self.link.send(Message::KeyframeRequest);
            }
            Notice::Failed(_) => self.set_state(LinkState::Disconnected),
            _ => {}
        }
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
