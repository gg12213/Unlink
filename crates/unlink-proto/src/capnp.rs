//! Minimal, bounds-checked Cap'n Proto reader and builder for the single-segment
//! messages used by the pairing channel (protocol note 11, section 3).
//!
//! Scope is deliberately small: one segment, struct pointers, and `List(UInt8)`.
//! Far pointers, multi-segment messages, capabilities and other list kinds are
//! rejected, never guessed at. Reads past the end of a struct's data section
//! return zero, as Cap'n Proto specifies for older/shorter structs.
//! The builder output is cross-checked in tests against hand-derived bytes of
//! the standard encoding; it has not been fed to a headset yet.

use crate::ProtoError;

const WORD: usize = 8;

fn invalid(detail: impl Into<String>) -> ProtoError {
    ProtoError::Invalid {
        what: "capnp message",
        detail: detail.into(),
    }
}

/// A parsed single-segment message, borrowing the caller's bytes.
#[derive(Debug, Clone, Copy)]
pub struct Message<'a> {
    segment: &'a [u8],
}

impl<'a> Message<'a> {
    /// Parse the 8-byte segment table and validate the declared length.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, ProtoError> {
        if bytes.len() < 8 {
            return Err(ProtoError::Truncated {
                what: "capnp segment table",
                needed: 8,
                have: bytes.len(),
            });
        }
        let segments_minus_one = u32::from_le_bytes(bytes[0..4].try_into().expect("4 bytes"));
        if segments_minus_one != 0 {
            return Err(ProtoError::Unsupported {
                what: "capnp message",
                detail: format!("{} segments", u64::from(segments_minus_one) + 1),
            });
        }
        let words = u32::from_le_bytes(bytes[4..8].try_into().expect("4 bytes")) as usize;
        let expected = words
            .checked_mul(WORD)
            .ok_or_else(|| invalid("segment length overflow"))?;
        let body = &bytes[8..];
        if body.len() < expected {
            return Err(ProtoError::Truncated {
                what: "capnp segment",
                needed: expected,
                have: body.len(),
            });
        }
        if body.len() > expected {
            return Err(invalid(format!("{} trailing bytes", body.len() - expected)));
        }
        if words == 0 {
            return Err(invalid("empty segment has no root pointer"));
        }
        Ok(Self { segment: body })
    }

    /// Wrap a bare segment (no segment table), as the tracking topics carry.
    pub fn from_segment(segment: &'a [u8]) -> Result<Self, ProtoError> {
        if segment.is_empty() || segment.len() % WORD != 0 {
            return Err(invalid("segment is not a whole number of words"));
        }
        Ok(Self { segment })
    }

    /// The root struct of a table-less segment (see [`Message::from_segment`]) is the same as
    /// [`Message::root`]; this alias keeps call sites explicit.
    pub fn root_bare(&self) -> Result<StructReader<'a>, ProtoError> {
        self.root()
    }

    /// The root struct.
    pub fn root(&self) -> Result<StructReader<'a>, ProtoError> {
        self.struct_at(0)?
            .ok_or_else(|| invalid("null root pointer"))
    }

    /// Decode the pointer at word index `ptr_word`. `None` means a null pointer.
    fn struct_at(&self, ptr_word: usize) -> Result<Option<StructReader<'a>>, ProtoError> {
        let p = self.pointer(ptr_word)?;
        if p == 0 {
            return Ok(None);
        }
        if p & 3 != 0 {
            return Err(invalid(format!(
                "pointer kind {} where a struct was expected",
                p & 3
            )));
        }
        let start = self.target(ptr_word, p)?;
        let data_words = ((p >> 32) & 0xffff) as usize;
        let ptr_words = ((p >> 48) & 0xffff) as usize;
        self.check_range(start, data_words + ptr_words)?;
        Ok(Some(StructReader {
            msg: *self,
            start,
            data_words,
            ptr_words,
        }))
    }

    fn pointer(&self, word: usize) -> Result<u64, ProtoError> {
        self.segment
            .get(word * WORD..word * WORD + WORD)
            .map(|b| u64::from_le_bytes(b.try_into().expect("8 bytes")))
            .ok_or_else(|| invalid("pointer outside segment"))
    }

    /// Word index a pointer at `ptr_word` points to (offset is signed, 30 bits).
    fn target(&self, ptr_word: usize, p: u64) -> Result<usize, ProtoError> {
        let offset = ((p as u32) as i32) >> 2;
        let t = (ptr_word as i64) + 1 + i64::from(offset);
        usize::try_from(t).map_err(|_| invalid("pointer before segment start"))
    }

    fn check_range(&self, start: usize, words: usize) -> Result<(), ProtoError> {
        match start.checked_add(words) {
            Some(end) if end * WORD <= self.segment.len() => Ok(()),
            _ => Err(invalid("object extends past segment end")),
        }
    }
}

/// Read access to one struct.
#[derive(Debug, Clone, Copy)]
pub struct StructReader<'a> {
    msg: Message<'a>,
    start: usize,
    data_words: usize,
    ptr_words: usize,
}

impl<'a> StructReader<'a> {
    pub fn data_words(&self) -> usize {
        self.data_words
    }

    pub fn pointer_count(&self) -> usize {
        self.ptr_words
    }

    fn data_bytes<const N: usize>(&self, byte_offset: usize) -> [u8; N] {
        let mut out = [0u8; N];
        if byte_offset + N <= self.data_words * WORD {
            let at = self.start * WORD + byte_offset;
            out.copy_from_slice(&self.msg.segment[at..at + N]);
        }
        out
    }

    /// Little-endian scalars at a byte offset inside the data section (0 if absent).
    pub fn u16_at(&self, byte_offset: usize) -> u16 {
        u16::from_le_bytes(self.data_bytes(byte_offset))
    }

    pub fn u32_at(&self, byte_offset: usize) -> u32 {
        u32::from_le_bytes(self.data_bytes(byte_offset))
    }

    pub fn u64_at(&self, byte_offset: usize) -> u64 {
        u64::from_le_bytes(self.data_bytes(byte_offset))
    }

    /// Follow struct pointer `index`; `None` if the pointer is null or absent.
    pub fn struct_ptr(&self, index: usize) -> Result<Option<StructReader<'a>>, ProtoError> {
        if index >= self.ptr_words {
            return Ok(None);
        }
        self.msg.struct_at(self.start + self.data_words + index)
    }

    pub fn i64_at(&self, byte_offset: usize) -> i64 {
        i64::from_le_bytes(self.data_bytes(byte_offset))
    }

    pub fn f32_at(&self, byte_offset: usize) -> f32 {
        f32::from_le_bytes(self.data_bytes(byte_offset))
    }

    /// Follow an inline-composite struct list at pointer `index`; `None` if null or absent.
    pub fn struct_list_ptr(
        &self,
        index: usize,
    ) -> Result<Option<Vec<StructReader<'a>>>, ProtoError> {
        if index >= self.ptr_words {
            return Ok(None);
        }
        let ptr_word = self.start + self.data_words + index;
        let p = self.msg.pointer(ptr_word)?;
        if p == 0 {
            return Ok(None);
        }
        if p & 3 != 1 || (p >> 32) & 7 != 7 {
            return Err(invalid("pointer is not an inline-composite list"));
        }
        let words = (p >> 35) as usize;
        let at = self.msg.target(ptr_word, p)?;
        self.msg.check_range(at, 1 + words)?;
        let tag = self.msg.pointer(at)?;
        if tag & 3 != 0 {
            return Err(invalid("list tag is not a struct tag"));
        }
        let count = ((tag as u32) >> 2) as usize;
        let data_words = ((tag >> 32) & 0xffff) as usize;
        let ptr_words = ((tag >> 48) & 0xffff) as usize;
        let stride = data_words + ptr_words;
        if count.checked_mul(stride).is_none_or(|n| n > words) {
            return Err(invalid("list elements extend past the list"));
        }
        Ok(Some(
            (0..count)
                .map(|i| StructReader {
                    msg: self.msg,
                    start: at + 1 + i * stride,
                    data_words,
                    ptr_words,
                })
                .collect(),
        ))
    }

    /// Follow a `List(UInt8)`/`Data` pointer; `None` if null or absent.
    pub fn byte_list_ptr(&self, index: usize) -> Result<Option<&'a [u8]>, ProtoError> {
        if index >= self.ptr_words {
            return Ok(None);
        }
        let ptr_word = self.start + self.data_words + index;
        let p = self.msg.pointer(ptr_word)?;
        if p == 0 {
            return Ok(None);
        }
        if p & 3 != 1 {
            return Err(invalid(format!(
                "pointer kind {} where a list was expected",
                p & 3
            )));
        }
        let size_code = (p >> 32) & 7;
        if size_code != 2 {
            return Err(invalid(format!(
                "list element size code {size_code}, expected bytes"
            )));
        }
        let count = (p >> 35) as usize;
        let start = self.msg.target(ptr_word, p)?;
        self.msg.check_range(start, count.div_ceil(WORD))?;
        Ok(Some(&self.msg.segment[start * WORD..start * WORD + count]))
    }
}

/// Builds a single-segment message with a struct root.
#[derive(Debug)]
pub struct Builder {
    words: Vec<u64>,
    data_words: usize,
    ptr_words: usize,
}

impl Builder {
    /// Start a message whose root struct has the given section sizes.
    pub fn new(data_words: u16, ptr_words: u16) -> Self {
        let (d, p) = (usize::from(data_words), usize::from(ptr_words));
        let mut words = vec![0u64; 1 + d + p];
        // Root struct pointer: offset 0, then section sizes.
        words[0] = (u64::from(data_words) << 32) | (u64::from(ptr_words) << 48);
        Self {
            words,
            data_words: d,
            ptr_words: p,
        }
    }

    /// Write a scalar into the root's data section. Panics on an out-of-range
    /// offset: that is a programming error in a fixed message layout.
    fn put(&mut self, byte_offset: usize, bytes: &[u8]) {
        assert!(
            byte_offset + bytes.len() <= self.data_words * WORD,
            "data field outside struct"
        );
        let mut raw: Vec<u8> = self.words[1..1 + self.data_words]
            .iter()
            .flat_map(|w| w.to_le_bytes())
            .collect();
        raw[byte_offset..byte_offset + bytes.len()].copy_from_slice(bytes);
        for (i, c) in raw.chunks(WORD).enumerate() {
            self.words[1 + i] = u64::from_le_bytes(c.try_into().expect("8 bytes"));
        }
    }

    pub fn set_u16(&mut self, byte_offset: usize, v: u16) -> &mut Self {
        self.put(byte_offset, &v.to_le_bytes());
        self
    }

    pub fn set_u64(&mut self, byte_offset: usize, v: u64) -> &mut Self {
        self.put(byte_offset, &v.to_le_bytes());
        self
    }

    /// Store `bytes` as a `List(UInt8)` in root pointer slot `index`.
    pub fn set_bytes(&mut self, index: usize, bytes: &[u8]) -> &mut Self {
        assert!(index < self.ptr_words, "pointer slot outside struct");
        let slot = 1 + self.data_words + index;
        let target = self.words.len();
        let offset = target as i64 - (slot as i64 + 1);
        self.words[slot] = (((offset as u32) << 2) as u64 & 0xffff_ffff)
            | 1
            | (2 << 32)
            | ((bytes.len() as u64) << 35);
        self.words.extend(bytes.chunks(WORD).map(|c| {
            let mut w = [0u8; WORD];
            w[..c.len()].copy_from_slice(c);
            u64::from_le_bytes(w)
        }));
        self
    }

    fn point_to_end(&mut self, index: usize, kind_and_size: u64) {
        assert!(index < self.ptr_words, "pointer slot outside struct");
        let slot = 1 + self.data_words + index;
        let offset = self.words.len() as i64 - (slot as i64 + 1);
        self.words[slot] = ((offset as u32 as u64) << 2) & 0xffff_ffff | kind_and_size;
    }

    /// Store `values` as a `List(UInt16)` in root pointer slot `index`.
    pub fn set_u16_list(&mut self, index: usize, values: &[u16]) -> &mut Self {
        self.point_to_end(index, 1 | (3 << 32) | ((values.len() as u64) << 35));
        self.words.extend(values.chunks(4).map(|c| {
            c.iter()
                .enumerate()
                .fold(0u64, |w, (i, v)| w | (u64::from(*v) << (16 * i)))
        }));
        self
    }

    /// Store a one-data-word, no-pointer struct holding `value` in its first
    /// four bytes, in root pointer slot `index`.
    pub fn set_u32_struct(&mut self, index: usize, value: u32) -> &mut Self {
        self.point_to_end(index, 1 << 32);
        self.words.push(u64::from(value));
        self
    }

    /// Serialize with the 8-byte segment table.
    pub fn finish(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + self.words.len() * WORD);
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(self.words.len() as u32).to_le_bytes());
        out.extend(self.words.iter().flat_map(|w| w.to_le_bytes()));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builder_matches_hand_derived_encoding() {
        // Root: data 2 words, 1 pointer. Pointer -> 3-byte list placed right after.
        let mut b = Builder::new(2, 1);
        b.set_u16(0, 9)
            .set_u64(8, 0x1122_3344_5566_7788)
            .set_bytes(0, &[1, 2, 3]);
        let bytes = b.finish();
        let w = |i: usize| u64::from_le_bytes(bytes[8 + i * 8..16 + i * 8].try_into().unwrap());
        assert_eq!(&bytes[..8], &[0, 0, 0, 0, 5, 0, 0, 0]); // 1 segment, 5 words
        assert_eq!(w(0), 0x0001_0002_0000_0000); // struct ptr: offset 0, 2 data, 1 ptr
        assert_eq!(w(1), 9);
        assert_eq!(w(2), 0x1122_3344_5566_7788);
        assert_eq!(w(3), (3 << 35) | (2 << 32) | 1); // list of 3 bytes, offset 0
        assert_eq!(w(4), 0x0003_0201);
    }

    #[test]
    fn round_trips_scalars_and_lists() {
        let blob: Vec<u8> = (0..64).collect();
        let mut b = Builder::new(2, 2);
        b.set_u16(0, 1).set_u64(8, 42).set_bytes(1, &blob);
        let bytes = b.finish();
        let root = Message::parse(&bytes).unwrap().root().unwrap();
        assert_eq!((root.u16_at(0), root.u64_at(8)), (1, 42));
        assert_eq!(root.byte_list_ptr(0).unwrap(), None); // null slot
        assert_eq!(root.byte_list_ptr(1).unwrap(), Some(blob.as_slice()));
        assert_eq!(root.byte_list_ptr(7).unwrap(), None); // beyond the pointer section
    }

    #[test]
    fn reads_past_data_section_return_zero() {
        let bytes = Builder::new(1, 0).finish();
        let root = Message::parse(&bytes).unwrap().root().unwrap();
        assert_eq!(root.u64_at(8), 0);
        assert_eq!(root.u16_at(100), 0);
    }

    #[test]
    fn rejects_malformed_messages() {
        let good = Builder::new(1, 1).set_bytes(0, &[7; 9]).finish();
        assert!(Message::parse(&good).is_ok());
        assert!(matches!(
            Message::parse(&good[..7]),
            Err(ProtoError::Truncated { .. })
        ));
        assert!(matches!(
            Message::parse(&good[..good.len() - 8]),
            Err(ProtoError::Truncated { .. })
        ));
        let mut extra = good.clone();
        extra.extend_from_slice(&[0; 8]);
        assert!(matches!(
            Message::parse(&extra),
            Err(ProtoError::Invalid { .. })
        ));
        let mut multi = good.clone();
        multi[0] = 1;
        assert!(matches!(
            Message::parse(&multi),
            Err(ProtoError::Unsupported { .. })
        ));
        assert!(Message::parse(&[0, 0, 0, 0, 0, 0, 0, 0]).is_err()); // zero words
    }

    #[test]
    fn rejects_hostile_pointers() {
        // List length claiming far more data than the segment holds.
        let mut b = Builder::new(0, 1).set_bytes(0, &[1]).finish();
        let huge = (u64::from(u32::MAX) << 35) | (2 << 32) | 1;
        b[16..24].copy_from_slice(&huge.to_le_bytes());
        let root = Message::parse(&b).unwrap().root().unwrap();
        assert!(root.byte_list_ptr(0).is_err());
        // Pointer with a huge negative offset.
        let mut b = Builder::new(0, 1).set_bytes(0, &[1]).finish();
        let neg = ((-100i32 as u32 as u64) << 2 & 0xffff_ffff) | 1 | (2 << 32) | (1 << 35);
        b[16..24].copy_from_slice(&neg.to_le_bytes());
        let root = Message::parse(&b).unwrap().root().unwrap();
        assert!(root.byte_list_ptr(0).is_err());
        // Struct where a list is expected, and far pointers.
        let mut b = Builder::new(0, 1).finish();
        b[16..24].copy_from_slice(&2u64.to_le_bytes()); // far pointer
        let root = Message::parse(&b).unwrap().root().unwrap();
        assert!(root.byte_list_ptr(0).is_err());
        assert!(root.struct_ptr(0).is_err());
        // Root pointing outside the segment.
        let mut b = Builder::new(1, 0).finish();
        b[8..16].copy_from_slice(&0x0000_0009_0000_0000u64.to_le_bytes());
        assert!(Message::parse(&b).unwrap().root().is_err());
    }

    #[test]
    fn nested_struct_pointers_resolve() {
        // Hand-built: root(0 data,1 ptr) -> child(1 data, 0 ptr) = 0xabcd.
        let mut seg = Vec::new();
        for w in [0x0001_0000_0000_0000u64, 0x0000_0001_0000_0000, 0xabcd] {
            seg.extend_from_slice(&w.to_le_bytes());
        }
        let mut bytes = vec![0, 0, 0, 0, 3, 0, 0, 0];
        bytes.extend(seg);
        let root = Message::parse(&bytes).unwrap().root().unwrap();
        let child = root.struct_ptr(0).unwrap().unwrap();
        assert_eq!(child.u64_at(0), 0xabcd);
    }
}
