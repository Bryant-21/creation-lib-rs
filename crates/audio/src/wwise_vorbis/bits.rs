pub(crate) struct BitReader<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> BitReader<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    pub(crate) fn read(&mut self, bit_count: u32) -> Result<u32, String> {
        if self.position + bit_count as usize > self.bytes.len() * 8 {
            return Err(format!(
                "bitstream ended: wanted {bit_count} bits at bit {} of {}",
                self.position,
                self.bytes.len() * 8
            ));
        }
        // The field lies within the 5 bytes from the one it starts in.
        let rest = &self.bytes[self.position / 8..];
        let mut window = [0; 8];
        window[..rest.len().min(8)].copy_from_slice(&rest[..rest.len().min(8)]);
        let value = (u64::from_le_bytes(window) >> (self.position % 8)) & ((1 << bit_count) - 1);
        self.position += bit_count as usize;
        Ok(value as u32)
    }

    pub(crate) fn skip(&mut self, bit_count: usize) {
        self.position += bit_count;
    }

    pub(crate) fn bits_read(&self) -> usize {
        self.position
    }
}

pub(crate) struct BitWriter {
    bytes: Vec<u8>,
    position: usize,
}

impl BitWriter {
    pub(crate) fn new() -> Self {
        Self {
            bytes: Vec::new(),
            position: 0,
        }
    }

    pub(crate) fn write(&mut self, value: u32, bit_count: u32) {
        if bit_count == 0 {
            return;
        }
        let used = (self.position % 8) as u32;
        // The field, placed above the `used` bits of the last byte: 39 bits at most, so 5 bytes.
        let bits = ((u64::from(value) & ((1 << bit_count) - 1)) << used).to_le_bytes();
        let bytes = (used + bit_count).div_ceil(8) as usize;
        if used == 0 {
            self.bytes.extend_from_slice(&bits[..bytes]);
        } else {
            *self.bytes.last_mut().expect("a byte is partly used") |= bits[0];
            self.bytes.extend_from_slice(&bits[1..bytes]);
        }
        self.position += bit_count as usize;
    }

    pub(crate) fn bits_written(&self) -> usize {
        self.position
    }

    pub(crate) fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

pub(crate) fn ilog(value: u32) -> u32 {
    u32::BITS - value.leading_zeros()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reader_returns_what_writer_wrote() {
        let mut writer = BitWriter::new();
        writer.write(0b101, 3);
        writer.write(0b11111, 5);
        writer.write(1, 1);
        assert_eq!(writer.into_bytes(), vec![0xFD, 0x01]);

        let fields = [
            (1, 1),
            (0x3F, 6),
            (0x564342, 24),
            (0xDEADBEEF, 32),
            (0, 7),
            (0x1234, 16),
        ];
        let mut writer = BitWriter::new();
        for (value, bits) in fields {
            writer.write(value, bits);
        }
        let bytes = writer.into_bytes();
        let mut reader = BitReader::new(&bytes);
        for (value, bits) in fields {
            assert_eq!(reader.read(bits).unwrap(), value, "{bits}-bit field");
        }
        assert_eq!(reader.bits_read(), 86);

        let mut reader = BitReader::new(&[0xFF]);
        assert_eq!(reader.read(7).unwrap(), 0x7F);
        assert!(reader.read(2).is_err());
    }

}
