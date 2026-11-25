use std::io::Read;

use crate::disk::{checksum, Decoder, Encoder, Error, Result};
use crate::graph::Revision;

use super::Event;

pub const MAGIC: &[u8] = b"BMWAL001";
const FRAME_MAGIC: &[u8] = b"BMFR";
const FIXED: usize = 8;
const CHECKSUM: usize = 4;
const MIN_BODY: usize = 9;
const MAX_BODY: usize = 32 * 1024 * 1024;

pub struct Frame {
    pub revision: Revision,
    pub bytes: u64,
    pub event: Event,
}

pub fn encode(revision: Revision, event: &Event) -> Result<Vec<u8>> {
    let mut encoder = Encoder::new();
    encoder.u64(revision);
    event.encode(&mut encoder)?;
    let body = encoder.finish();
    if body.len() > MAX_BODY {
        return Err(Error::limit(
            "event exceeds the 32 MiB journal frame budget",
        ));
    }
    let mut frame = Encoder::new();
    frame.raw(FRAME_MAGIC);
    frame.count(body.len())?;
    frame.raw(&body);
    frame.u32(checksum(&body));
    Ok(frame.finish())
}

pub fn read(reader: &mut impl Read, remaining: u64) -> Result<Option<Frame>> {
    if remaining < FIXED as u64 {
        return Ok(None);
    }
    let mut prefix = [0; FIXED];
    reader
        .read_exact(&mut prefix)
        .map_err(|err| Error::io("read WAL frame prefix", err))?;
    let mut decoder = Decoder::new(&prefix);
    decoder.expect(FRAME_MAGIC)?;
    let body_size = decoder.count(MAX_BODY)?;
    if body_size < MIN_BODY {
        return Err(Error::corrupt("WAL event cannot fit in frame body"));
    }
    let frame_size = FIXED + body_size + CHECKSUM;
    if remaining < frame_size as u64 {
        return Ok(None);
    }
    let mut body = vec![0; body_size];
    reader
        .read_exact(&mut body)
        .map_err(|err| Error::io("read WAL frame body", err))?;
    let mut check = [0; CHECKSUM];
    reader
        .read_exact(&mut check)
        .map_err(|err| Error::io("read WAL frame checksum", err))?;
    if u32::from_le_bytes(check) != checksum(&body) {
        return Err(Error::corrupt("complete WAL frame checksum mismatch"));
    }
    let mut decoder = Decoder::new(&body);
    let revision = decoder.u64()?;
    let event = Event::decode(&mut decoder)?;
    decoder.finish()?;
    Ok(Some(Frame {
        revision,
        bytes: frame_size as u64,
        event,
    }))
}
