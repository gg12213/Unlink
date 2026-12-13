//! Still-image video delivery on the `SLICE0` topic: media key, slice metadata record, HEVC
//! Annex B splitting, and chunk sealing.
//!
//! Source: protocol notes 11 sections 30, 38 and 40 plus the prototype's behaviour, re-derived
//! here field by field. Verification status: structure and round-trip tests, and a
//! byte-identity comparison against the prototype's output run locally (not committed).
//! Whether a headset displays what this builds is unverified until a hardware run. The names
//! of the metadata fields are guesses from their values; the meanings of the constants (`18`,
//! `68`, `25`, the `0`/`3`/`1` bytes) are unknown and sent as observed.
//!
//! A frame is sent as up to four sealed chunks, each its own slice frame with consecutive
//! sequence numbers (the same value for topic and crypto sequence): an 8-byte table record,
//! the 200-byte metadata record, the HEVC parameter sets, and the picture data.

use crate::error::ProtoError;
use crate::slice::{EncryptedSlice, SliceKey};
use crate::transport::Frame;

/// Length of the metadata record.
pub const METADATA_LEN: usize = 200;
/// HEVC NAL unit types for the parameter sets (VPS, SPS, PPS).
const PARAMETER_SETS: [u8; 3] = [32, 33, 34];
/// IDR NAL unit types (`IDR_W_RADL`, `IDR_N_LP`).
const IDR: [u8; 2] = [19, 20];
const TABLE_RECORD: [u32; 2] = [0, 25];
/// Offsets from the observed 30 ms and 60 ms render/encode stamps (ns).
const STAMP_OFFSETS_NS: [i64; 2] = [30_000_000, 60_000_000];

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// The 16-byte media key: the first 16 characters of the standard base64 of the 64-byte
/// streaming secret (`SHA512(clientValue XOR serverValue)`), used as ASCII bytes.
pub fn media_key(streaming_secret: &[u8; 64]) -> SliceKey {
    let mut key = [0u8; 16];
    for (i, chunk) in streaming_secret[..12].chunks_exact(3).enumerate() {
        let n = u32::from(chunk[0]) << 16 | u32::from(chunk[1]) << 8 | u32::from(chunk[2]);
        for j in 0..4 {
            key[i * 4 + j] = B64[((n >> (18 - 6 * j)) & 63) as usize];
        }
    }
    let k = SliceKey::from_slice(&key).expect("16 bytes");
    key.fill(0);
    k
}

/// An HEVC still image split into parameter sets and picture data (Annex B, start codes kept).
#[derive(Clone, PartialEq, Eq)]
pub struct Image {
    pub config: Vec<u8>,
    pub video: Vec<u8>,
}

impl std::fmt::Debug for Image {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Image")
            .field("config_len", &self.config.len())
            .field("video_len", &self.video.len())
            .finish()
    }
}

/// Split an Annex B stream. Needs VPS, SPS, PPS and an IDR picture.
pub fn split_annex_b(stream: &[u8]) -> Result<Image, ProtoError> {
    // (start of start code, offset of the NAL header byte)
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= stream.len() {
        if stream[i] == 0 && stream[i + 1] == 0 {
            if stream[i + 2] == 1 {
                starts.push((i, i + 3));
                i += 3;
                continue;
            }
            if stream.get(i + 2) == Some(&0) && stream.get(i + 3) == Some(&1) {
                starts.push((i, i + 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }
    let (mut config, mut video, mut kinds) = (Vec::new(), Vec::new(), Vec::new());
    for (n, &(begin, header)) in starts.iter().enumerate() {
        let end = starts.get(n + 1).map_or(stream.len(), |s| s.0);
        let Some(byte) = stream.get(header) else {
            continue;
        };
        let kind = (byte >> 1) & 63;
        kinds.push(kind);
        let part = &stream[begin..end];
        if PARAMETER_SETS.contains(&kind) {
            config.extend_from_slice(part);
        } else {
            video.extend_from_slice(part);
        }
    }
    let has = |k: &u8| kinds.contains(k);
    if !PARAMETER_SETS.iter().all(has) || !IDR.iter().any(has) {
        return Err(ProtoError::Invalid {
            what: "HEVC stream",
            detail: "needs VPS, SPS, PPS and an IDR picture".into(),
        });
    }
    Ok(Image { config, video })
}

/// Field-of-view overscan: the picture covers this much more than the headset's display, so
/// reprojection has picture to show beyond the edges. The driver renders with the same factor.
const OVERSCAN: f32 = 1.15;

/// Per-frame values for the metadata record.
#[derive(Debug, Clone, Copy)]
pub struct FrameInfo {
    pub frame_index: u64,
    pub mesh_id: u32,
    /// Quest-clock timestamp (ns): PC time plus the measured offset.
    pub timestamp_ns: i64,
    /// Field-of-view tangents for both eyes (observed order); each must be in `(0, 10)`.
    pub fov_tangents: [f32; 8],
    /// The head pose this frame was rendered for (headset clock). With it the headset reprojects
    /// the picture to the current head pose; without it the picture is head-locked.
    pub pose: Option<crate::tracking::Pose>,
}

impl FrameInfo {
    /// A symmetric placeholder field of view (tangent 1.0 on every side).
    pub const UNIT_FOV: [f32; 8] = [1.0; 8];

    /// The field of view SteamVR renders for (the driver reports the same numbers through
    /// `GetProjectionRaw`): the tangents the prototype sent for SteamVR, a Quest 3 approximation
    /// (about 110 by 96 degrees per eye). The headset shows a picture over the field of view named
    /// here, so a smaller value leaves visible edges.
    /// These are the Quest 3 tangents (1.428148, 1.110613) times 1.15 of overscan, as the driver
    /// reports through `GetProjectionRaw`, so reprojection has picture beyond the display edges.
    pub const STEAMVR_FOV: [f32; 8] = [
        1.428_148 * OVERSCAN,
        1.428_148 * OVERSCAN,
        1.110_613 * OVERSCAN,
        1.110_613 * OVERSCAN,
        1.428_148 * OVERSCAN,
        1.428_148 * OVERSCAN,
        1.110_613 * OVERSCAN,
        1.110_613 * OVERSCAN,
    ];
}

/// The 200-byte metadata record for one frame.
pub fn metadata(info: &FrameInfo, image: &Image) -> Result<[u8; METADATA_LEN], ProtoError> {
    if info.fov_tangents.iter().any(|v| !(*v > 0.0 && *v < 10.0)) {
        return Err(ProtoError::Invalid {
            what: "field of view",
            detail: "tangents must be in (0, 10)".into(),
        });
    }
    let len32 = |n: usize| {
        u32::try_from(n).map_err(|_| ProtoError::PayloadTooLarge {
            len: n,
            max: u32::MAX as usize,
        })
    };
    let mut m = [0u8; METADATA_LEN];
    let mut put = |at: usize, bytes: &[u8]| m[at..at + bytes.len()].copy_from_slice(bytes);
    put(0, &((2u64 << 48) | (18u64 << 32)).to_le_bytes());
    put(8, &info.frame_index.to_le_bytes());
    put(16, &info.mesh_id.to_le_bytes());
    match info.pose {
        Some(p) => {
            for (i, v) in p.orientation.iter().chain(&p.position).enumerate() {
                put(20 + 4 * i, &v.to_le_bytes());
            }
            put(48, &p.timestamp_ns.to_le_bytes());
        }
        None => {
            put(32, &1.0f32.to_le_bytes()); // unit quaternion w when no pose is attached
            put(48, &info.timestamp_ns.to_le_bytes());
        }
    }
    put(56, &[0, 3]);
    put(58, &1u16.to_le_bytes());
    put(60, &0u32.to_le_bytes());
    put(64, &68u32.to_le_bytes());
    put(68, &len32(image.config.len())?.to_le_bytes());
    put(72, &len32(image.video.len())?.to_le_bytes());
    put(80, &info.timestamp_ns.to_le_bytes());
    put(88, &0u64.to_le_bytes());
    put(96, &(info.timestamp_ns + STAMP_OFFSETS_NS[0]).to_le_bytes());
    put(
        104,
        &(info.timestamp_ns + STAMP_OFFSETS_NS[1]).to_le_bytes(),
    );
    put(128, &info.frame_index.to_le_bytes());
    put(152, &((2u64 << 32) | 4).to_le_bytes());
    put(160, &((2u64 << 32) | 8).to_le_bytes());
    for (i, v) in info.fov_tangents.iter().enumerate() {
        put(168 + 4 * i, &v.to_le_bytes());
    }
    Ok(m)
}

/// The plaintext chunks of one frame, in send order (the config chunk is skipped when empty).
pub fn frame_chunks(info: &FrameInfo, image: &Image) -> Result<Vec<Vec<u8>>, ProtoError> {
    let table: Vec<u8> = TABLE_RECORD.iter().flat_map(|w| w.to_le_bytes()).collect();
    let mut chunks = vec![table, metadata(info, image)?.to_vec()];
    if !image.config.is_empty() {
        chunks.push(image.config.clone());
    }
    if !image.video.is_empty() {
        chunks.push(image.video.clone());
    }
    Ok(chunks)
}

/// Seal chunks as consecutive slice frames starting at `first_sequence`. The caller must never
/// reuse a sequence number with the same key; returns the frames and the next free sequence.
pub fn seal_chunks(
    first_sequence: u32,
    chunks: &[Vec<u8>],
    key: &SliceKey,
) -> Result<(Vec<Frame>, u32), ProtoError> {
    let count = u32::try_from(chunks.len()).map_err(|_| ProtoError::PayloadTooLarge {
        len: chunks.len(),
        max: u32::MAX as usize,
    })?;
    let next = first_sequence
        .checked_add(count)
        .ok_or(ProtoError::Invalid {
            what: "slice sequence",
            detail: "exhausted".into(),
        })?;
    let frames = chunks
        .iter()
        .zip(first_sequence..)
        .map(|(c, seq)| EncryptedSlice::seal(seq, seq, c, key).to_frame())
        .collect::<Result<_, _>>()?;
    Ok((frames, next))
}

/// Topic that carries the rectification mesh.
pub const RECTIFY_MESH: u8 = 0x04;
/// The mesh id slice metadata refers to (observed value).
pub const MESH_ID: u32 = 1000;
/// Size of the still image the neutral mesh is built for.
pub const STILL_WIDTH: u32 = 1920;
pub const STILL_HEIGHT: u32 = 1088;
const MESH_SIDE: usize = 65;

/// A neutral two-eye rectification mesh (a flat grid per eye, split at the seam), as four
/// frames on the mesh topic: a segment table and three segments. Each frame starts with its
/// own sequence number counted from zero. The headset needs it before it will show slices
/// that name `mesh_id`.
pub fn rectify_mesh_frames(
    width: u32,
    height: u32,
    mesh_id: u32,
) -> Result<Vec<Frame>, ProtoError> {
    let eye_vertices = MESH_SIDE * MESH_SIDE;
    let (mut vertices, mut indices) = (Vec::new(), Vec::new());
    let last = (MESH_SIDE - 1) as f32;
    for eye in 0..2usize {
        for row in 0..MESH_SIDE {
            let v = row as f32 / last;
            for col in 0..MESH_SIDE {
                let u = (eye as f32 + col as f32 / last) / 2.0;
                for x in [2.0 * u - 1.0, 1.0 - 2.0 * v, u, v] {
                    vertices.extend_from_slice(&x.to_le_bytes());
                }
            }
        }
        for row in 0..MESH_SIDE - 1 {
            for col in 0..MESH_SIDE - 1 {
                let index = (eye * eye_vertices + row * MESH_SIDE + col) as u16;
                let below = index + MESH_SIDE as u16;
                for i in [index, index + 1, below, index + 1, below + 1, below] {
                    indices.extend_from_slice(&i.to_le_bytes());
                }
            }
        }
    }
    let vertex_count = (2 * eye_vertices) as u64;
    let vertex_list = 1 | ((vertex_count * 2) << 3 | 7) << 32;
    let vertex_tag = (vertex_count << 2) | (2 << 32);
    let index_list = 1 | (((indices.len() / 2) as u64) << 3 | 3) << 32;
    let mut head = Vec::new();
    head.extend(((3u64 << 32) | (2u64 << 48)).to_le_bytes());
    for v in [mesh_id, width, height, width, height, 0] {
        head.extend(v.to_le_bytes());
    }
    head.extend((2u64 | (1 << 32)).to_le_bytes());
    head.extend((2u64 | (2 << 32)).to_le_bytes());
    let mut segment1 = [vertex_list.to_le_bytes(), vertex_tag.to_le_bytes()].concat();
    segment1.extend(vertices);
    let mut segment2 = index_list.to_le_bytes().to_vec();
    segment2.extend(indices);
    let segments = [head, segment1, segment2];
    let mut table = 2u32.to_le_bytes().to_vec();
    for s in &segments {
        table.extend(((s.len() / 8) as u32).to_le_bytes());
    }
    [table]
        .into_iter()
        .chain(segments)
        .zip(0u32..)
        .map(|(part, seq)| {
            let mut payload = seq.to_le_bytes().to_vec();
            payload.extend(part);
            Frame::new(0x10, RECTIFY_MESH, payload)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nal(kind: u8, len: usize, long: bool) -> Vec<u8> {
        let mut v = if long {
            vec![0, 0, 0, 1]
        } else {
            vec![0, 0, 1]
        };
        v.extend([kind << 1, 1]);
        v.extend(std::iter::repeat_n(0x55, len));
        v
    }

    fn stream() -> Vec<u8> {
        [
            nal(32, 3, true),
            nal(33, 5, true),
            nal(34, 2, false),
            nal(19, 20, true),
        ]
        .concat()
    }

    #[test]
    fn mesh_is_four_sequenced_frames_with_the_id_and_size_in_the_header() {
        let f = rectify_mesh_frames(STILL_WIDTH, STILL_HEIGHT, MESH_ID).unwrap();
        assert_eq!(f.len(), 4);
        let seqs: Vec<u32> = f
            .iter()
            .map(|x| u32::from_le_bytes(x.payload[..4].try_into().unwrap()))
            .collect();
        assert_eq!(seqs, [0, 1, 2, 3]);
        assert!(f.iter().all(|x| x.header.channel == RECTIFY_MESH));
        let head = &f[1].payload;
        let word = |o: usize| u32::from_le_bytes(head[o..o + 4].try_into().unwrap());
        assert_eq!((word(12), word(16), word(20)), (MESH_ID, 1920, 1088));
        assert_eq!(f[0].payload.len(), 4 + 16, "segment table");
    }

    #[test]
    fn key_is_the_first_sixteen_base64_characters() {
        // Cross-check the encoder with RFC 4648 vectors via a 64-byte secret whose first 12
        // bytes spell "foobarfoobar".
        let mut secret = [0u8; 64];
        secret[..12].copy_from_slice(b"foobarfoobar");
        let key = media_key(&secret);
        let sealed = EncryptedSlice::seal(0, 0, b"x", &key);
        let expect = SliceKey::from_slice(b"Zm9vYmFyZm9vYmFy").unwrap();
        assert_eq!(sealed.open(&expect).unwrap(), b"x");
        assert_eq!(format!("{key:?}"), "SliceKey(<redacted>)");
    }

    #[test]
    fn splitter_separates_parameter_sets_from_pictures() {
        let image = split_annex_b(&stream()).unwrap();
        assert_eq!(image.config.len(), (4 + 2 + 3) + (4 + 2 + 5) + (3 + 2 + 2));
        assert_eq!(image.video.len(), 4 + 2 + 20);
        assert_eq!(&image.config[..4], [0, 0, 0, 1], "start codes are kept");
        assert!(
            split_annex_b(&nal(19, 4, true)).is_err(),
            "no parameter sets"
        );
        assert!(split_annex_b(&nal(32, 4, true)).is_err());
        assert!(split_annex_b(&[]).is_err());
        let mut no_idr = [nal(32, 1, true), nal(33, 1, true), nal(34, 1, true)].concat();
        no_idr.extend(nal(1, 9, true));
        assert!(split_annex_b(&no_idr).is_err());
    }

    #[test]
    fn an_attached_pose_replaces_the_identity_and_carries_its_own_clock() {
        let image = split_annex_b(&stream()).unwrap();
        let pose = crate::tracking::Pose {
            orientation: [0.1, 0.2, 0.3, 0.9],
            position: [1.0, 2.0, 3.0],
            timestamp_ns: 777,
        };
        let info = FrameInfo {
            frame_index: 1,
            mesh_id: 0,
            timestamp_ns: 1_000_000_000,
            fov_tangents: FrameInfo::UNIT_FOV,
            pose: Some(pose),
        };
        let m = metadata(&info, &image).unwrap();
        let f = |o: usize| f32::from_le_bytes(m[o..o + 4].try_into().unwrap());
        let t = |o: usize| i64::from_le_bytes(m[o..o + 8].try_into().unwrap());
        assert_eq!([f(20), f(24), f(28), f(32)], [0.1, 0.2, 0.3, 0.9]);
        assert_eq!([f(36), f(40), f(44)], [1.0, 2.0, 3.0]);
        assert_eq!(t(48), 777, "pose time, headset clock");
        assert_eq!(t(80), 1_000_000_000, "frame time is separate");
    }

    #[test]
    fn metadata_fields_land_at_their_offsets() {
        let image = split_annex_b(&stream()).unwrap();
        let info = FrameInfo {
            frame_index: 7,
            mesh_id: 3,
            timestamp_ns: 1_000_000_000,
            fov_tangents: FrameInfo::UNIT_FOV,
            pose: None,
        };
        let m = metadata(&info, &image).unwrap();
        let u64_at = |o: usize| u64::from_le_bytes(m[o..o + 8].try_into().unwrap());
        let u32_at = |o: usize| u32::from_le_bytes(m[o..o + 4].try_into().unwrap());
        assert_eq!(u64_at(0), (2 << 48) | (18 << 32));
        assert_eq!((u64_at(8), u32_at(16), u64_at(128)), (7, 3, 7));
        assert_eq!(u64_at(48), 1_000_000_000);
        assert_eq!(u32_at(68) as usize, image.config.len());
        assert_eq!(u32_at(72) as usize, image.video.len());
        assert_eq!(u64_at(96), 1_030_000_000);
        assert_eq!(u64_at(104), 1_060_000_000);
        assert_eq!(f32::from_le_bytes(m[196..200].try_into().unwrap()), 1.0);
        let bad = FrameInfo {
            fov_tangents: [0.0; 8],
            ..info
        };
        assert!(metadata(&bad, &image).is_err());
        let nan = FrameInfo {
            fov_tangents: [f32::NAN; 8],
            ..info
        };
        assert!(metadata(&nan, &image).is_err());
    }

    #[test]
    fn chunks_seal_with_consecutive_sequences_and_open_with_the_key() {
        let image = split_annex_b(&stream()).unwrap();
        let info = FrameInfo {
            frame_index: 1,
            mesh_id: 0,
            timestamp_ns: 5,
            fov_tangents: FrameInfo::UNIT_FOV,
            pose: None,
        };
        let chunks = frame_chunks(&info, &image).unwrap();
        assert_eq!(
            chunks.iter().map(Vec::len).collect::<Vec<_>>(),
            [8, 200, image.config.len(), image.video.len()]
        );
        let secret = [7u8; 64];
        let key = media_key(&secret);
        let (frames, next) = seal_chunks(10, &chunks, &key).unwrap();
        assert_eq!((frames.len(), next), (4, 14));
        for (i, f) in frames.iter().enumerate() {
            let slice = EncryptedSlice::from_frame(f).unwrap();
            assert_eq!(
                (slice.topic_sequence, slice.crypto_sequence),
                (10 + i as u32, 10 + i as u32)
            );
            assert_eq!(
                slice.open(&key).unwrap()[..chunks[i].len().min(8)],
                chunks[i][..chunks[i].len().min(8)]
            );
        }
        assert!(seal_chunks(u32::MAX - 1, &chunks, &key).is_err());
    }
}
