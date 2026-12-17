//! The USB/IP device side, without sockets or clocks: takes decoded requests and the current time,
//! returns replies when they are due.
//!
//! Source: the Linux kernel's `usbip_protocol` document (version 1.1.1). Control transfers are
//! answered at once. Isochronous transfers complete one millisecond per packet after the previous
//! one on the same endpoint: for a virtual device this pacing is the audio clock.

use std::time::Duration;

use super::descriptors::{Layout, MIC_ENDPOINT, SPEAKER_ENDPOINT};

pub const HEADER_LEN: usize = 48;
pub const ISO_DESCRIPTOR_LEN: usize = 16;

const CMD_SUBMIT: u32 = 1;
const CMD_UNLINK: u32 = 2;
const RET_SUBMIT: u32 = 3;
const RET_UNLINK: u32 = 4;
const DIR_IN: u32 = 1;

const EPIPE: i32 = -32;
const ECONNRESET: i32 = -104;

/// One USB frame at full speed.
const FRAME: Duration = Duration::from_millis(1);
/// How far behind an endpoint's schedule may fall before it restarts from now. Shorter lateness
/// is made up, so scheduling jitter does not slow the audio clock down.
const MAX_LATE: Duration = Duration::from_millis(50);
/// Bytes in one millisecond of microphone audio (48 mono 16-bit samples).
const MIC_PACKET: u32 = 96;

const MAX_TRANSFER: u32 = 1 << 20;
const MAX_PACKETS: u32 = 1024;
const MAX_PENDING: usize = 512;

fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

/// A request header. `payload_len` says how many more bytes belong to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Header {
    Submit {
        seqnum: u32,
        is_in: bool,
        endpoint: u32,
        buffer_len: u32,
        /// Zero for control, bulk and interrupt transfers.
        packets: u32,
        setup: [u8; 8],
    },
    Unlink {
        seqnum: u32,
        target: u32,
    },
}

impl Header {
    pub fn parse(bytes: &[u8; HEADER_LEN]) -> Result<Self, &'static str> {
        match word(bytes, 0) {
            CMD_SUBMIT => {
                let buffer_len = word(bytes, 24);
                if buffer_len > MAX_TRANSFER {
                    return Err("transfer_buffer_length is too large");
                }
                let packets = match word(bytes, 32) {
                    u32::MAX => 0,
                    n if n > MAX_PACKETS => return Err("number_of_packets is too large"),
                    n => n,
                };
                let mut setup = [0; 8];
                setup.copy_from_slice(&bytes[40..48]);
                Ok(Self::Submit {
                    seqnum: word(bytes, 4),
                    is_in: word(bytes, 12) == DIR_IN,
                    endpoint: word(bytes, 16),
                    buffer_len,
                    packets,
                    setup,
                })
            }
            CMD_UNLINK => Ok(Self::Unlink {
                seqnum: word(bytes, 4),
                target: word(bytes, 20),
            }),
            _ => Err("unknown command"),
        }
    }

    pub fn payload_len(&self) -> usize {
        match *self {
            Self::Submit {
                is_in,
                buffer_len,
                packets,
                ..
            } => {
                let data = if is_in { 0 } else { buffer_len as usize };
                data + packets as usize * ISO_DESCRIPTOR_LEN
            }
            Self::Unlink { .. } => 0,
        }
    }
}

/// Where the audio goes and comes from. Samples are 16-bit little-endian PCM at 48 kHz.
pub trait Audio {
    /// Stereo samples Windows played.
    fn speaker(&mut self, pcm: &[u8]);
    /// Fill `pcm` with mono samples for Windows to record.
    fn microphone(&mut self, pcm: &mut [u8]);
}

#[derive(Debug)]
struct Pending {
    seqnum: u32,
    due: Duration,
    is_in: bool,
    /// OUT: the samples.
    data: Vec<u8>,
    /// (offset, length) of each packet in the host's buffer.
    packets: Vec<(u32, u32)>,
}

#[derive(Debug)]
pub struct Device {
    layout: Layout,
    configuration: u8,
    alternate: [u8; 3],
    pending: Vec<Pending>,
    /// When the last scheduled transfer ends, per direction (speaker, microphone).
    schedule: [Duration; 2],
}

fn reply_header(command: u32, seqnum: u32, status: i32) -> Vec<u8> {
    let mut out = vec![0; HEADER_LEN];
    out[0..4].copy_from_slice(&command.to_be_bytes());
    out[4..8].copy_from_slice(&seqnum.to_be_bytes());
    out[20..24].copy_from_slice(&status.to_be_bytes());
    out
}

fn submit_reply(seqnum: u32, status: i32, actual: usize, packets: u32) -> Vec<u8> {
    let mut out = reply_header(RET_SUBMIT, seqnum, status);
    out[24..28].copy_from_slice(&(actual as u32).to_be_bytes());
    out[32..36].copy_from_slice(&packets.to_be_bytes());
    out
}

impl Device {
    pub fn new(layout: Layout) -> Self {
        Self {
            layout,
            configuration: 0,
            alternate: [0; 3],
            pending: Vec::new(),
            schedule: [Duration::ZERO; 2],
        }
    }

    /// Takes one request and its payload (`header.payload_len()` bytes). Returns a reply if one
    /// is due immediately; isochronous replies come from [`Self::poll`].
    pub fn handle(
        &mut self,
        header: &Header,
        payload: &[u8],
        now: Duration,
    ) -> Result<Option<Vec<u8>>, &'static str> {
        match *header {
            Header::Unlink { seqnum, target } => {
                let before = self.pending.len();
                self.pending.retain(|p| p.seqnum != target);
                let status = if self.pending.len() < before {
                    ECONNRESET
                } else {
                    0
                };
                Ok(Some(reply_header(RET_UNLINK, seqnum, status)))
            }
            Header::Submit {
                seqnum,
                is_in,
                endpoint: 0,
                buffer_len,
                setup,
                ..
            } => Ok(Some(match self.control(setup) {
                Some(mut data) if is_in => {
                    let asked = usize::from(u16::from_le_bytes([setup[6], setup[7]]));
                    data.truncate(asked.min(buffer_len as usize));
                    let mut out = submit_reply(seqnum, 0, data.len(), 0);
                    out.extend(data);
                    out
                }
                Some(_) => submit_reply(seqnum, 0, buffer_len as usize, 0),
                None => submit_reply(seqnum, EPIPE, 0, 0),
            })),
            Header::Submit {
                seqnum,
                is_in,
                endpoint,
                buffer_len,
                packets,
                ..
            } => {
                let address = endpoint as u8 | if is_in { 0x80 } else { 0 };
                let slot = match address {
                    SPEAKER_ENDPOINT => 0,
                    MIC_ENDPOINT if self.layout.microphone => 1,
                    _ => return Ok(Some(submit_reply(seqnum, EPIPE, 0, 0))),
                };
                if packets == 0 {
                    return Ok(Some(submit_reply(seqnum, EPIPE, 0, 0)));
                }
                if self.pending.len() >= MAX_PENDING {
                    return Err("too many transfers in flight");
                }
                let data_len = if is_in { 0 } else { buffer_len as usize };
                let (data, table) = payload.split_at(data_len);
                let mut ranges = Vec::with_capacity(packets as usize);
                for d in table.chunks_exact(ISO_DESCRIPTOR_LEN) {
                    let (offset, length) = (word(d, 0), word(d, 4));
                    if offset
                        .checked_add(length)
                        .is_none_or(|end| end > buffer_len)
                    {
                        return Err("an isochronous packet lies outside its buffer");
                    }
                    ranges.push((offset, length));
                }
                let previous = self.schedule[slot];
                let start = if previous + MAX_LATE < now {
                    now
                } else {
                    previous
                };
                let due = start + FRAME * packets;
                self.schedule[slot] = due;
                self.pending.push(Pending {
                    seqnum,
                    due,
                    is_in,
                    data: data.to_vec(),
                    packets: ranges,
                });
                Ok(None)
            }
        }
    }

    /// When the next isochronous transfer completes.
    pub fn next_due(&self) -> Option<Duration> {
        self.pending.iter().map(|p| p.due).min()
    }

    /// Completes everything due by `now`, oldest first.
    pub fn poll(&mut self, now: Duration, audio: &mut impl Audio) -> Vec<Vec<u8>> {
        let (mut ready, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut self.pending)
            .into_iter()
            .partition(|p| p.due <= now);
        self.pending = waiting;
        ready.sort_by_key(|p| p.due);
        ready.into_iter().map(|p| complete(p, audio)).collect()
    }

    /// Answers a control request: the data for an IN request, empty for an accepted OUT request,
    /// `None` to stall.
    fn control(&mut self, setup: [u8; 8]) -> Option<Vec<u8>> {
        let [kind, request, value_lo, value_hi, index_lo, ..] = setup;
        match (kind, request) {
            (0x80, 6) => match value_hi {
                1 => Some(self.layout.device()),
                2 if value_lo == 0 => Some(self.layout.configuration()),
                3 => self.layout.string(value_lo),
                _ => None,
            },
            (0x00, 9) if value_lo <= 1 => {
                self.configuration = value_lo;
                self.alternate = [0; 3];
                Some(Vec::new())
            }
            (0x80, 8) => Some(vec![self.configuration]),
            (0x01, 11) => {
                let highest = u8::from(index_lo != 0);
                if index_lo >= self.layout.interfaces() || value_lo > highest {
                    return None;
                }
                self.alternate[usize::from(index_lo)] = value_lo;
                Some(Vec::new())
            }
            (0x81, 10) => Some(vec![*self.alternate.get(usize::from(index_lo))?]),
            (0x80..=0x82, 0) => Some(vec![0, 0]),
            (0x02, 1) => Some(Vec::new()),
            // Sampling frequency of an endpoint: there is only one.
            (0xA2, 0x81..=0x83) => Some(vec![0x80, 0xBB, 0x00]),
            (0x22, 0x01) => Some(Vec::new()),
            _ => None,
        }
    }
}

fn complete(p: Pending, audio: &mut impl Audio) -> Vec<u8> {
    let count = p.packets.len();
    let sizes: Vec<u32> = p
        .packets
        .iter()
        .map(|&(_, length)| {
            if p.is_in {
                length.min(MIC_PACKET)
            } else {
                length
            }
        })
        .collect();
    let mut body = Vec::new();
    if p.is_in {
        // USB/IP carries IN packets back to back, without the gaps of the host's buffer.
        body = vec![0; sizes.iter().map(|&s| s as usize).sum()];
        audio.microphone(&mut body);
    } else {
        for &(offset, length) in &p.packets {
            audio.speaker(&p.data[offset as usize..(offset + length) as usize]);
        }
    }
    let mut actual = 0;
    let mut table = Vec::with_capacity(count * ISO_DESCRIPTOR_LEN);
    for (&(offset, length), &size) in p.packets.iter().zip(&sizes) {
        actual += size as usize;
        for field in [offset, length, size, 0] {
            table.extend(field.to_be_bytes());
        }
    }
    let mut out = submit_reply(p.seqnum, 0, actual, count as u32);
    out.extend(body);
    out.extend(table);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fake {
        played: Vec<u8>,
    }

    impl Audio for Fake {
        fn speaker(&mut self, pcm: &[u8]) {
            self.played.extend(pcm);
        }
        fn microphone(&mut self, pcm: &mut [u8]) {
            pcm.fill(7);
        }
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn submit(seqnum: u32, is_in: bool, endpoint: u32, buffer_len: u32, packets: u32) -> Header {
        Header::Submit {
            seqnum,
            is_in,
            endpoint,
            buffer_len,
            packets,
            setup: [0; 8],
        }
    }

    fn table(packets: &[(u32, u32)]) -> Vec<u8> {
        packets
            .iter()
            .flat_map(|&(o, l)| [o, l, 0, 0])
            .flat_map(u32::to_be_bytes)
            .collect()
    }

    fn control(d: &mut Device, is_in: bool, setup: [u8; 8]) -> Vec<u8> {
        let h = Header::Submit {
            seqnum: 9,
            is_in,
            endpoint: 0,
            buffer_len: u32::from(u16::from_le_bytes([setup[6], setup[7]])),
            packets: 0,
            setup,
        };
        d.handle(&h, &[], ms(0)).unwrap().unwrap()
    }

    fn status(reply: &[u8]) -> i32 {
        word(reply, 20) as i32
    }

    const BOTH: Layout = Layout { microphone: true };

    #[test]
    fn a_descriptor_read_is_cut_to_the_requested_length() {
        let mut d = Device::new(BOTH);
        let short = control(&mut d, true, [0x80, 6, 0, 2, 0, 0, 9, 0]);
        assert_eq!(short.len(), HEADER_LEN + 9);
        let full = control(&mut d, true, [0x80, 6, 0, 2, 0, 0, 0xFF, 0]);
        assert_eq!(&full[HEADER_LEN..], BOTH.configuration());
    }

    #[test]
    fn unknown_requests_stall() {
        let mut d = Device::new(BOTH);
        let qualifier = control(&mut d, true, [0x80, 6, 0, 6, 0, 0, 10, 0]);
        assert_eq!(status(&qualifier), EPIPE);
        let vendor = control(&mut d, true, [0xC0, 1, 0, 0, 0, 0, 8, 0]);
        assert_eq!(status(&vendor), EPIPE);
    }

    #[test]
    fn alternate_settings_are_kept() {
        let mut d = Device::new(BOTH);
        let set = control(&mut d, false, [0x01, 11, 1, 0, 2, 0, 0, 0]);
        assert_eq!(status(&set), 0);
        let got = control(&mut d, true, [0x81, 10, 0, 0, 2, 0, 1, 0]);
        assert_eq!(got[HEADER_LEN..], [1]);
        let bad = control(&mut d, false, [0x01, 11, 1, 0, 9, 0, 0, 0]);
        assert_eq!(status(&bad), EPIPE);
    }

    #[test]
    fn speaker_audio_is_delivered_when_its_time_has_passed() {
        let mut d = Device::new(BOTH);
        let mut payload = vec![1, 2, 3, 4, 5, 6, 7, 8];
        payload.extend(table(&[(0, 4), (4, 4)]));
        let h = submit(5, false, 1, 8, 2);
        assert_eq!(h.payload_len(), payload.len());
        assert_eq!(d.handle(&h, &payload, ms(1000)).unwrap(), None);
        let mut audio = Fake::default();
        assert!(d.poll(ms(1001), &mut audio).is_empty());
        let replies = d.poll(ms(1002), &mut audio);
        assert_eq!(audio.played, [1, 2, 3, 4, 5, 6, 7, 8]);
        let r = &replies[0];
        assert_eq!(r.len(), HEADER_LEN + 32, "no data comes back for OUT");
        assert_eq!(
            (word(r, 0), word(r, 4), word(r, 24), word(r, 32)),
            (3, 5, 8, 2)
        );
    }

    #[test]
    fn microphone_packets_come_back_packed() {
        let mut d = Device::new(BOTH);
        let payload = table(&[(0, 100), (100, 100)]);
        d.handle(&submit(6, true, 2, 200, 2), &payload, ms(0))
            .unwrap();
        let r = d.poll(ms(2), &mut Fake::default()).remove(0);
        assert_eq!(word(&r, 24), 192);
        assert_eq!(r.len(), HEADER_LEN + 192 + 32);
        assert!(r[HEADER_LEN..HEADER_LEN + 192].iter().all(|b| *b == 7));
        let second = &r[HEADER_LEN + 192 + 16..];
        assert_eq!(
            (word(second, 0), word(second, 4), word(second, 8)),
            (100, 100, 96)
        );
    }

    #[test]
    fn back_to_back_transfers_keep_real_time_even_if_they_arrive_late() {
        let mut d = Device::new(BOTH);
        let ten: Vec<(u32, u32)> = (0..10).map(|i| (i * 100, 100)).collect();
        let mut audio = Fake::default();
        d.handle(&submit(1, true, 2, 1000, 10), &table(&ten), ms(100))
            .unwrap();
        assert_eq!(d.next_due(), Some(ms(110)));
        d.poll(ms(110), &mut audio);
        d.handle(&submit(2, true, 2, 1000, 10), &table(&ten), ms(117))
            .unwrap();
        assert_eq!(d.next_due(), Some(ms(120)), "7 ms of lateness is made up");
        d.poll(ms(120), &mut audio);
        d.handle(&submit(3, true, 2, 1000, 10), &table(&ten), ms(900))
            .unwrap();
        assert_eq!(d.next_due(), Some(ms(910)), "a real gap starts over");
    }

    #[test]
    fn unlink_cancels_a_waiting_transfer_once() {
        let mut d = Device::new(BOTH);
        d.handle(&submit(7, true, 2, 100, 1), &table(&[(0, 100)]), ms(0))
            .unwrap();
        let unlink = Header::Unlink {
            seqnum: 8,
            target: 7,
        };
        let r = d.handle(&unlink, &[], ms(0)).unwrap().unwrap();
        assert_eq!((word(&r, 0), status(&r)), (4, ECONNRESET));
        assert!(d.poll(ms(100), &mut Fake::default()).is_empty());
        let r = d.handle(&unlink, &[], ms(0)).unwrap().unwrap();
        assert_eq!(status(&r), 0);
    }

    #[test]
    fn a_speaker_only_device_has_no_microphone_endpoint() {
        let mut d = Device::new(Layout { microphone: false });
        let r = d
            .handle(&submit(1, true, 2, 100, 1), &table(&[(0, 100)]), ms(0))
            .unwrap()
            .unwrap();
        assert_eq!(status(&r), EPIPE);
    }

    #[test]
    fn hostile_sizes_are_refused() {
        let mut bytes = [0u8; HEADER_LEN];
        bytes[3] = 1;
        bytes[24..28].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(Header::parse(&bytes).is_err());
        bytes[24..28].copy_from_slice(&0u32.to_be_bytes());
        bytes[32..36].copy_from_slice(&5000u32.to_be_bytes());
        assert!(Header::parse(&bytes).is_err());
        let mut d = Device::new(BOTH);
        let outside = table(&[(u32::MAX, 8)]);
        assert!(
            d.handle(&submit(1, true, 2, 100, 1), &outside, ms(0))
                .is_err()
        );
    }
}
