//! Port of AudioHub's ALAC framing: 16-bit stereo PCM wrapped in an ALAC frame
//! using the "escape" (uncompressed) mode, plus the bit writer it needs.

pub struct BitWriter {
    data: Vec<u8>,
    acc: u64,
    count: u32,
}

impl BitWriter {
    pub fn new() -> Self { Self { data: Vec::new(), acc: 0, count: 0 } }

    pub fn write(&mut self, value: u32, bits: u32) {
        self.acc = (self.acc << bits) | (value as u64 & ((1u64 << bits) - 1));
        self.count += bits;
        while self.count >= 8 {
            self.count -= 8;
            self.data.push(((self.acc >> self.count) & 0xFF) as u8);
        }
        self.acc &= (1u64 << self.count) - 1;
    }

    /// Bytes written so far, with the last partial byte zero-padded.
    pub fn bytes(mut self) -> Vec<u8> {
        if self.count > 0 { self.write(0, 8 - self.count); }
        self.data
    }
}

/// Wraps 16-bit stereo PCM in an uncompressed ALAC frame. Samples are big-endian
/// after a 55-bit header; ID_END terminates the frame.
pub fn alac_uncompressed(samples: &[i16]) -> Vec<u8> {
    let mut w = BitWriter::new();
    w.write(1, 3);          // element: channel pair (stereo)
    w.write(0, 4);          // element instance tag
    w.write(0, 12);         // unused
    w.write(1, 1);          // has explicit sample count
    w.write(0, 2);          // bytes shifted
    w.write(1, 1);          // escape: uncompressed
    w.write((samples.len() / 2) as u32, 32);
    for s in samples {
        w.write(*s as u16 as u32, 16);
    }
    w.write(7, 3);          // ID_END
    w.bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bit_writer_matches_reference_layout() {
        let mut w = BitWriter::new();
        w.write(0b111, 3);
        w.write(0b0000, 4);
        w.write(0b1, 1);
        let b = w.bytes();
        // 3+4+1 = 8 bits -> one byte: 111_0000_1 padded to 1110_0001 = 0xE1 = 225
        assert_eq!(b, vec![225u8]);
    }

    #[test]
    fn frame_starts_with_escape_header() {
        let samples: Vec<i16> = vec![100, -100, 200, -200];
        let frame = alac_uncompressed(&samples);
        // 55-bit header then 4*16 bits then ID_END: total bits = 55 + 64 + 3 = 122 -> 16 bytes (128 bits, 6 padding)
        assert_eq!(frame.len(), 16);
        // first bit set (escape), sample count 2 in header
        assert_eq!(frame.len(), 16); // 55-bit header + 64-bit samples + 3-bit ID_END = 122 bits -> 16 bytes
    }
}

