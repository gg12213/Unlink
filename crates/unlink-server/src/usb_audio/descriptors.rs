//! USB descriptors for the virtual headset: a full-speed USB Audio Class 1.0 device with a
//! 48 kHz 16-bit stereo headphone output and, optionally, a 48 kHz 16-bit mono microphone.
//!
//! Source: the USB Audio Class 1.0 specification (device class, formats, terminal types). There
//! are no feature units, so Windows does volume and mute in software.

pub const MANUFACTURER: &str = "Unlink";
pub const PRODUCT: &str = "Unlink Virtual Audio Device";

/// pid.codes' vendor id and one of its product ids reserved for testing. A release should
/// register its own.
pub const VENDOR_ID: u16 = 0x1209;
pub const PRODUCT_ID: u16 = 0x0001;
pub const DEVICE_VERSION: u16 = 0x0100;

pub const SPEAKER_ENDPOINT: u8 = 0x01;
pub const MIC_ENDPOINT: u8 = 0x82;

const RATE: [u8; 3] = [0x80, 0xBB, 0x00]; // 48000, 24-bit little-endian

/// What the device exposes. The two layouts use different serial numbers, because Windows caches
/// descriptors per serial number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    pub microphone: bool,
}

impl Layout {
    pub fn interfaces(self) -> u8 {
        2 + u8::from(self.microphone)
    }

    fn serial(self) -> &'static str {
        if self.microphone {
            "UNLINK-SPEAKER-1"
        } else {
            "UNLINK-AUDIO-TEST"
        }
    }

    pub fn device(self) -> Vec<u8> {
        let [v0, v1] = VENDOR_ID.to_le_bytes();
        let [p0, p1] = PRODUCT_ID.to_le_bytes();
        let [d0, d1] = DEVICE_VERSION.to_le_bytes();
        vec![
            18, 1, 0x10, 0x01, 0, 0, 0, 64, v0, v1, p0, p1, d0, d1, 1, 2, 3, 1,
        ]
    }

    pub fn configuration(self) -> Vec<u8> {
        let mut terminals = Vec::new();
        // USB stream in (1) -> headphones (2).
        terminals.extend([12, 0x24, 2, 1, 0x01, 0x01, 0, 2, 0x03, 0x00, 0, 0]);
        terminals.extend([9, 0x24, 3, 2, 0x02, 0x03, 0, 1, 0]);
        let mut streams = vec![1u8];
        if self.microphone {
            // Microphone (3) -> USB stream out (4).
            terminals.extend([12, 0x24, 2, 3, 0x01, 0x02, 0, 1, 0x00, 0x00, 0, 0]);
            terminals.extend([9, 0x24, 3, 4, 0x01, 0x01, 0, 3, 0]);
            streams.push(2);
        }
        let header_len = 8 + streams.len() as u8;
        let control_len = u16::from(header_len) + terminals.len() as u16;
        let [c0, c1] = control_len.to_le_bytes();

        let mut body = vec![9, 4, 0, 0, 0, 1, 1, 0, 2];
        body.extend([header_len, 0x24, 1, 0x00, 0x01, c0, c1, streams.len() as u8]);
        body.extend(&streams);
        body.extend(&terminals);
        // Adaptive OUT: the device follows the host. 196 bytes leaves room for a 49-frame packet.
        body.extend(stream_interface(1, 1, 2, SPEAKER_ENDPOINT, 0x09, 196));
        if self.microphone {
            body.extend(stream_interface(2, 4, 1, MIC_ENDPOINT, 0x05, 100));
        }
        let [t0, t1] = (9 + body.len() as u16).to_le_bytes();
        let mut out = vec![9, 2, t0, t1, self.interfaces(), 1, 0, 0x80, 50];
        out.extend(body);
        out
    }

    /// String descriptor `index`, or `None` for one the device does not have.
    pub fn string(self, index: u8) -> Option<Vec<u8>> {
        let text = match index {
            0 => return Some(vec![4, 3, 0x09, 0x04]), // US English
            1 => MANUFACTURER,
            2 => PRODUCT,
            3 => self.serial(),
            _ => return None,
        };
        let mut out = vec![0, 3];
        out.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        out[0] = out.len() as u8;
        Some(out)
    }
}

/// One streaming interface: an idle alternate setting with no endpoint, and the working one.
fn stream_interface(
    interface: u8,
    terminal: u8,
    channels: u8,
    endpoint: u8,
    attributes: u8,
    max_packet: u16,
) -> Vec<u8> {
    let [m0, m1] = max_packet.to_le_bytes();
    let mut out = vec![9, 4, interface, 0, 0, 1, 2, 0, 0];
    out.extend([9, 4, interface, 1, 1, 1, 2, 0, 0]);
    out.extend([7, 0x24, 1, terminal, 1, 0x01, 0x00]);
    out.extend([11, 0x24, 2, 1, channels, 2, 16, 1]);
    out.extend(RATE);
    out.extend([9, 5, endpoint, attributes, m0, m1, 1, 0, 0]);
    out.extend([7, 0x25, 1, 0, 0, 0, 0]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Splits a configuration into its descriptors by their length bytes.
    fn walk(mut bytes: &[u8]) -> Vec<&[u8]> {
        let mut out = Vec::new();
        while let Some(&len) = bytes.first() {
            assert!(len >= 2 && usize::from(len) <= bytes.len());
            let (head, tail) = bytes.split_at(usize::from(len));
            out.push(head);
            bytes = tail;
        }
        out
    }

    #[test]
    fn lengths_add_up() {
        for microphone in [false, true] {
            let c = Layout { microphone }.configuration();
            assert_eq!(usize::from(u16::from_le_bytes([c[2], c[3]])), c.len());
            let parts = walk(&c);
            let header = parts.iter().position(|d| d[1..3] == [0x24, 1]).unwrap();
            let declared = usize::from(u16::from_le_bytes([parts[header][5], parts[header][6]]));
            let terminals = if microphone { 4 } else { 2 };
            let actual: usize = parts[header..header + 1 + terminals]
                .iter()
                .map(|d| d.len())
                .sum();
            assert_eq!(declared, actual);
        }
    }

    #[test]
    fn it_is_uac_1_and_only_has_the_endpoints_asked_for() {
        for microphone in [false, true] {
            let c = Layout { microphone }.configuration();
            let parts = walk(&c);
            let header = parts.iter().find(|d| d[1..3] == [0x24, 1]).unwrap();
            assert_eq!(header[3..5], [0x00, 0x01], "bcdADC 1.00");
            let endpoints: Vec<u8> = parts.iter().filter(|d| d[1] == 5).map(|d| d[2]).collect();
            let expected: &[u8] = if microphone { &[0x01, 0x82] } else { &[0x01] };
            assert_eq!(endpoints, expected);
        }
    }

    #[test]
    fn strings_name_the_device() {
        let l = Layout { microphone: true };
        let text = |i| {
            let d = l.string(i).unwrap();
            assert_eq!(usize::from(d[0]), d.len());
            let units: Vec<u16> = d[2..]
                .chunks_exact(2)
                .map(|b| u16::from_le_bytes([b[0], b[1]]))
                .collect();
            String::from_utf16(&units).unwrap()
        };
        assert_eq!(text(1), "Unlink");
        assert_eq!(text(2), "Unlink Virtual Audio Device");
        assert!(l.string(0xEE).is_none());
    }
}
