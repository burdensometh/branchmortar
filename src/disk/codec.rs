use super::{Error, Result};

const fn crc_table() -> [u32; 256] {
    let mut table = [0; 256];
    let mut i = 0;
    while i < table.len() {
        let mut entry = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if entry & 1 == 1 {
                entry = (entry >> 1) ^ 0xedb88320;
            } else {
                entry >>= 1;
            }
            bit += 1;
        }
        table[i] = entry;
        i += 1;
    }
    table
}

pub fn checksum(bytes: &[u8]) -> u32 {
    const TABLE: [u32; 256] = crc_table();
    let mut current = u32::MAX;
    for byte in bytes {
        let index = ((current ^ u32::from(*byte)) & 255) as usize;
        current = (current >> 8) ^ TABLE[index];
    }
    !current
}

#[derive(Default)]
pub struct Encoder {
    bytes: Vec<u8>,
}

impl Encoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn u8(&mut self, value: u8) {
        self.bytes.push(value);
    }

    pub fn u32(&mut self, value: u32) {
        self.raw(&value.to_le_bytes());
    }

    pub fn u64(&mut self, value: u64) {
        self.raw(&value.to_le_bytes());
    }

    pub fn raw(&mut self, bytes: &[u8]) {
        self.bytes.extend_from_slice(bytes);
    }

    pub fn bytes(&mut self, bytes: &[u8]) -> Result<()> {
        self.count(bytes.len())?;
        self.raw(bytes);
        Ok(())
    }

    pub fn string(&mut self, value: &str) -> Result<()> {
        self.bytes(value.as_bytes())
    }

    pub fn count(&mut self, len: usize) -> Result<()> {
        let len = u32::try_from(len).map_err(|_| Error::limit("encoded length overflows u32"))?;
        self.u32(len);
        Ok(())
    }

    pub fn finish(self) -> Vec<u8> {
        self.bytes
    }
}

pub struct Decoder<'a> {
    original: &'a [u8],
    remaining: &'a [u8],
}

impl<'a> Decoder<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self {
            original: bytes,
            remaining: bytes,
        }
    }

    pub fn position(&self) -> usize {
        self.original.len() - self.remaining.len()
    }

    pub fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let (bytes, rest) = self.remaining.split_at_checked(len).ok_or_else(|| {
            Error::corrupt(format!("truncated field at byte {}", self.position()))
        })?;
        self.remaining = rest;
        Ok(bytes)
    }

    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    pub fn u32(&mut self) -> Result<u32> {
        let mut bytes = [0; 4];
        bytes.copy_from_slice(self.take(4)?);
        Ok(u32::from_le_bytes(bytes))
    }

    pub fn u64(&mut self) -> Result<u64> {
        let mut bytes = [0; 8];
        bytes.copy_from_slice(self.take(8)?);
        Ok(u64::from_le_bytes(bytes))
    }

    pub fn count(&mut self, max: usize) -> Result<usize> {
        let count = self.u32()? as usize;
        if count > max {
            return Err(Error::corrupt(format!(
                "count {count} exceeds {max} at byte {}",
                self.position() - 4
            )));
        }
        Ok(count)
    }

    pub fn bytes(&mut self, max: usize) -> Result<&'a [u8]> {
        let len = self.count(max)?;
        self.take(len)
    }

    pub fn string(&mut self, max: usize) -> Result<String> {
        let raw = self.bytes(max)?;
        String::from_utf8(raw.to_vec()).map_err(|_| Error::corrupt("expected UTF-8"))
    }

    pub fn expect(&mut self, expected: &[u8]) -> Result<()> {
        if self.take(expected.len())? != expected {
            return Err(Error::corrupt("unexpected format header"));
        }
        Ok(())
    }

    pub fn finish(self) -> Result<()> {
        if !self.remaining.is_empty() {
            return Err(Error::corrupt(format!(
                "{} unexpected bytes at offset {}",
                self.remaining.len(),
                self.position()
            )));
        }
        Ok(())
    }
}
