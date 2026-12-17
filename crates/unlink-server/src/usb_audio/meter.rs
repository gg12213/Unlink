//! Peak and RMS of 16-bit samples, for the once-a-second level line.

#[derive(Debug, Default)]
pub struct Meter {
    peak: u16,
    squares: f64,
    samples: u64,
}

impl Meter {
    pub fn add(&mut self, pcm: &[u8]) {
        for b in pcm.chunks_exact(2) {
            let v = i16::from_le_bytes([b[0], b[1]]);
            self.peak = self.peak.max(v.unsigned_abs());
            self.squares += f64::from(v) * f64::from(v);
            self.samples += 1;
        }
    }

    /// The levels since the last call, or `None` if no samples went by.
    pub fn take(&mut self) -> Option<String> {
        let m = std::mem::take(self);
        (m.samples > 0).then(|| {
            format!(
                "peak {:5.1}% rms {:5.1}%",
                f64::from(m.peak) / 327.68,
                (m.squares / m.samples as f64).sqrt() / 327.68
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_reports_and_resets() {
        let mut m = Meter::default();
        m.add(&16_384i16.to_le_bytes().repeat(100));
        assert_eq!(m.take().as_deref(), Some("peak  50.0% rms  50.0%"));
        assert_eq!(m.take(), None);
    }
}
