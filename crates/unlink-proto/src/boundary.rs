//! The headset's play-area boundary, as returned to a RUNTIMEIPC call (protocol note 12, third
//! pass). The outline lies in one horizontal plane, and that plane's height is the floor in the
//! headset's tracking space, which differs from session to session.
//!
//! Layout of the reply body: an 11-byte header (`05 00 01`, a 4-byte type hash, a `u16` whose
//! meaning is unknown, `19 00`), then N points of three little-endian `f32` (x, y, z), then one
//! pad byte. Status: decoded from official captures (three distinct sessions, N = 358 and 388,
//! the same y in every point of a message). That the outline is the guardian boundary and its y
//! is the floor is inferred, not confirmed on a headset. The parser rejects anything that does
//! not fit, so a layout surprise is an error, never a wrong floor.

use crate::error::ProtoError;

const HEADER: usize = 11;
const MAX_POINTS: usize = 4096;
const MAX_ABS_Y: f32 = 20.0;

/// What the PC needs from a boundary reply.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Boundary {
    /// Height of the floor plane in the headset's tracking space, metres.
    pub floor_y: f32,
    /// Number of outline points.
    pub points: usize,
}

fn invalid(detail: impl Into<String>) -> ProtoError {
    ProtoError::Invalid {
        what: "boundary reply",
        detail: detail.into(),
    }
}

/// A description of a reply body that did not parse, for the console: sizes, the 11-byte header
/// (a type tag, not user data) and how the body divides into points. Never the points themselves.
pub fn describe(body: &[u8]) -> String {
    let header: String = body
        .iter()
        .take(HEADER)
        .map(|b| format!("{b:02x}"))
        .collect();
    let rest = body.len().saturating_sub(HEADER);
    format!(
        "{} bytes, header {header}, {} bytes after it ({} points of 12 with {} left over)",
        body.len(),
        rest,
        rest / 12,
        rest % 12
    )
}

pub fn parse_boundary(body: &[u8]) -> Result<Boundary, ProtoError> {
    if body.len() < HEADER + 3 * 12 + 1 {
        return Err(invalid(format!("{} bytes is too short", body.len())));
    }
    if body[..3] != [0x05, 0x00, 0x01] || body[9..HEADER] != [0x19, 0x00] {
        return Err(invalid("unexpected header"));
    }
    let tail = body.len() - HEADER - 1; // one pad byte after the points
    if tail % 12 != 0 {
        return Err(invalid(format!(
            "{} point bytes is not a whole number of points",
            tail
        )));
    }
    let points = tail / 12;
    if points > MAX_POINTS {
        return Err(invalid(format!("{points} points is too many")));
    }
    let f = |at: usize| f32::from_le_bytes(body[at..at + 4].try_into().expect("4 bytes"));
    let first = HEADER + 4;
    let floor_y = f(first);
    if !floor_y.is_finite() || floor_y.abs() > MAX_ABS_Y {
        return Err(invalid("floor height out of range"));
    }
    for i in 0..points {
        let at = HEADER + i * 12;
        let (x, y, z) = (f(at), f(at + 4), f(at + 8));
        if !x.is_finite() || !z.is_finite() || y != floor_y {
            return Err(invalid("the points are not in one horizontal plane"));
        }
    }
    Ok(Boundary { floor_y, points })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A square 2 m outline at height `y` in the documented layout, invented values.
    fn body(y: f32, n: usize) -> Vec<u8> {
        let mut b = vec![0x05, 0x00, 0x01, 1, 2, 3, 4, 0x86, 0x02, 0x19, 0x00];
        for i in 0..n {
            let t = i as f32 / n as f32 * std::f32::consts::TAU;
            for v in [t.cos(), y, t.sin()] {
                b.extend(v.to_le_bytes());
            }
        }
        b.push(1);
        b
    }

    #[test]
    fn a_planar_outline_gives_its_height() {
        let r = parse_boundary(&body(-0.882, 358)).unwrap();
        assert_eq!(
            r,
            Boundary {
                floor_y: -0.882,
                points: 358
            }
        );
        assert_eq!(body(-1.2, 388).len(), 11 + 388 * 12 + 1);
        assert_eq!(parse_boundary(&body(0.5, 388)).unwrap().points, 388);
    }

    #[test]
    fn anything_unexpected_is_an_error_not_a_floor() {
        let good = body(-0.6, 20);
        let mut bad_header = good.clone();
        bad_header[1] = 9;
        assert!(parse_boundary(&bad_header).is_err());
        let mut no_tag = good.clone();
        no_tag[9] = 0;
        assert!(parse_boundary(&no_tag).is_err());
        let mut tilted = good.clone();
        let at = 11 + 5 * 12 + 4;
        tilted[at..at + 4].copy_from_slice(&(-0.5f32).to_le_bytes());
        assert!(parse_boundary(&tilted).is_err(), "one point off the plane");
        let mut nan = good.clone();
        nan[11 + 4..11 + 8].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(parse_boundary(&nan).is_err());
        assert!(
            parse_boundary(&good[..good.len() - 1]).is_err(),
            "missing pad byte"
        );
        assert!(parse_boundary(&good[..20]).is_err());
        assert!(parse_boundary(&[]).is_err());
        assert!(
            parse_boundary(&body(99.0, 20)).is_err(),
            "implausible height"
        );
        assert!(
            parse_boundary(&body(-0.6, 5000)).is_err(),
            "too many points"
        );
    }
}

#[cfg(test)]
mod describe_tests {
    use super::*;

    #[test]
    fn the_description_has_sizes_and_the_header_but_no_points() {
        let mut b = vec![
            0x05, 0x00, 0x01, 0xaa, 0xbb, 0xcc, 0xdd, 0x01, 0x02, 0x19, 0x00,
        ];
        b.extend([0x11; 26]);
        let d = describe(&b);
        assert!(d.contains("37 bytes") && d.contains("0500 01".replace(' ', "").as_str()));
        assert!(d.contains("2 points of 12 with 2 left over"), "{d}");
        assert!(!d.contains("1111"), "point bytes never appear: {d}");
        assert!(describe(&[]).contains("0 bytes"));
    }
}
