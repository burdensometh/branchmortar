use std::collections::BTreeSet;
use std::path::Path;

use crate::disk::{
    atomic_replace, checksum, read_checked, Decoder, Encoder, Error, Result, SegmentFile,
};
use crate::graph::Revision;

const MAGIC: &[u8] = b"BMMAN001";
pub const NAME: &str = "MANIFEST";
pub const MAX_SEGMENTS: usize = 1024;
const MAX_MANIFEST_BYTES: usize = 65536;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SegmentMeta {
    pub file: SegmentFile,
    pub first: Revision,
    pub last: Revision,
    pub rows: usize,
    pub bytes: u64,
    pub checksum: u32,
}

impl SegmentMeta {
    fn encode(&self, encoder: &mut Encoder) -> Result<()> {
        encoder.u64(self.file.generation);
        encoder.u8(self.file.level);
        encoder.u64(self.first);
        encoder.u64(self.last);
        encoder.count(self.rows)?;
        encoder.u64(self.bytes);
        encoder.u32(self.checksum);
        Ok(())
    }

    fn decode(decoder: &mut Decoder<'_>) -> Result<Self> {
        Ok(Self {
            file: SegmentFile {
                generation: decoder.u64()?,
                level: decoder.u8()?,
            },
            first: decoder.u64()?,
            last: decoder.u64()?,
            rows: decoder.u32()? as usize,
            bytes: decoder.u64()?,
            checksum: decoder.u32()?,
        })
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Manifest {
    pub generation: u64,
    pub through: Revision,
    pub segments: Vec<SegmentMeta>,
}

impl Manifest {
    pub fn open(root: &Path) -> Result<Self> {
        let path = root.join(NAME);
        if !path
            .try_exists()
            .map_err(|e| Error::io("inspect manifest path", e))?
        {
            return Ok(Self::default());
        }
        let bytes = read_checked(&path, MAX_MANIFEST_BYTES)?;
        let mut decoder = Decoder::new(&bytes);
        decoder.expect(MAGIC)?;
        let generation = decoder.u64()?;
        let through = decoder.u64()?;
        let count = decoder.count(MAX_SEGMENTS)?;
        let mut segments = Vec::with_capacity(count);
        for _ in 0..count {
            segments.push(SegmentMeta::decode(&mut decoder)?);
        }
        decoder.finish()?;
        let manifest = Self {
            generation,
            through,
            segments,
        };
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn publish(&self, root: &Path) -> Result<()> {
        self.validate()?;
        let mut encoder = Encoder::new();
        encoder.raw(MAGIC);
        encoder.u64(self.generation);
        encoder.u64(self.through);
        encoder.count(self.segments.len())?;
        for segment in &self.segments {
            segment.encode(&mut encoder)?;
        }
        let mut bytes = encoder.finish();
        bytes.extend_from_slice(&checksum(&bytes).to_le_bytes());
        atomic_replace(root, NAME, &bytes)
    }

    pub fn next_generation(&self) -> Result<u64> {
        self.generation
            .checked_add(1)
            .ok_or_else(|| Error::limit("manifest generations exhausted"))
    }

    pub fn active(&self) -> BTreeSet<SegmentFile> {
        self.segments.iter().map(|table| table.file).collect()
    }

    fn validate(&self) -> Result<()> {
        if self.segments.len() > MAX_SEGMENTS {
            return Err(Error::limit(
                "manifest has too many immutable files; compact the store",
            ));
        }
        if self.generation == 0 && (self.through != 0 || !self.segments.is_empty()) {
            return Err(Error::corrupt(
                "initial manifest describes nonempty storage",
            ));
        }
        let mut previous_generation = 0;
        let mut previous_last = 0;
        for (position, segment) in self.segments.iter().enumerate() {
            if segment.file.generation <= previous_generation
                || segment.file.generation > self.generation
                || segment.file.level > 1
                || (segment.file.level == 1 && position != 0)
            {
                return Err(Error::corrupt("invalid table order or level in manifest"));
            }
            if segment.first <= previous_last
                || segment.first > segment.last
                || segment.last > self.through
                || segment.rows == 0
                || segment.bytes == 0
            {
                return Err(Error::corrupt(
                    "table revision interval outside active manifest",
                ));
            }
            previous_generation = segment.file.generation;
            previous_last = segment.last;
        }
        Ok(())
    }
}
