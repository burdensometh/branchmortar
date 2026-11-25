use std::io::{self, BufRead, Write};

use crate::disk::{Error, Kind, Result};

pub const MAX_REQUEST_BYTES: usize = 35 * 1024;
pub const MAX_REPLY_LINE: usize = 105 * 1024;
pub const MAX_REPLY_BYTES: usize = 42 * 1024 * 1024;
pub const MAX_REPLY_ROWS: usize = 8193;

pub enum Input {
    End,
    TooLong,
    Line(Vec<u8>),
}

fn read_limited(reader: &mut impl BufRead, limit: usize) -> io::Result<Input> {
    let mut input = Vec::new();
    loop {
        let part = reader.fill_buf()?;
        if part.is_empty() {
            return if input.is_empty() {
                Ok(Input::End)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "line has no newline",
                ))
            };
        }
        let delimiter = part.iter().position(|byte| *byte == b'\n');
        let consumed = delimiter.map_or(part.len(), |position| position + 1);
        if input.len() + consumed > limit + 1 {
            return Ok(Input::TooLong);
        }
        input.extend_from_slice(&part[..consumed]);
        reader.consume(consumed);
        if delimiter.is_some() {
            input.pop();
            if input.last() == Some(&b'\r') {
                input.pop();
            }
            return Ok(Input::Line(input));
        }
    }
}

pub fn read_request(reader: &mut impl BufRead) -> io::Result<Input> {
    read_limited(reader, MAX_REQUEST_BYTES)
}

pub fn read_reply_line(reader: &mut impl BufRead) -> Result<Option<String>> {
    match read_limited(reader, MAX_REPLY_LINE).map_err(|err| Error::io("read reply", err))? {
        Input::End => Ok(None),
        Input::TooLong => Err(Error::limit("reply line exceeds its limit")),
        Input::Line(bytes) => as_text(bytes).map(Some),
    }
}

pub fn as_text(data: Vec<u8>) -> Result<String> {
    let value = String::from_utf8(data).map_err(|_| Error::invalid("line is not valid UTF-8"))?;
    if value.chars().any(|ch| ch.is_control() && ch != '\t') {
        return Err(Error::invalid(
            "line contains unsupported control characters",
        ));
    }
    Ok(value)
}

pub fn hex(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return "~".to_owned();
    }
    const DIGITS: &[u8] = b"0123456789abcdef";
    let mut result = String::with_capacity(2 * bytes.len());
    for byte in bytes {
        result.push(char::from(DIGITS[usize::from(byte >> 4)]));
        result.push(char::from(DIGITS[usize::from(byte & 15)]));
    }
    result
}

pub fn parse_hex(text: &str, max: usize) -> Result<Vec<u8>> {
    if text == "~" {
        return Ok(Vec::new());
    }
    let bytes = text.as_bytes();
    if bytes.len() / 2 > max {
        return Err(Error::limit(format!(
            "hex field exceeds its {max}-byte limit"
        )));
    }
    if bytes.is_empty() || bytes.len() % 2 != 0 {
        return Err(Error::invalid(
            "hex fields use two digits per byte or '~' for empty",
        ));
    }
    let mut decoded = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        decoded.push((nibble(pair[0])? << 4) | nibble(pair[1])?);
    }
    Ok(decoded)
}

fn nibble(byte: u8) -> Result<u8> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(Error::invalid("hex field contains a non-hex digit")),
    }
}

#[derive(Debug)]
pub struct Reply {
    header: String,
    rows: Vec<String>,
    bytes: usize,
    ok: bool,
}

impl Reply {
    pub fn ok(kind: &str, fields: impl IntoIterator<Item = String>) -> Self {
        let mut header = format!("OK\t{kind}");
        for field in fields {
            header.push('\t');
            header.push_str(&field);
        }
        Self {
            bytes: header.len() + 1,
            header,
            rows: Vec::new(),
            ok: true,
        }
    }

    pub fn error(error: &Error) -> Self {
        let message: String = error
            .to_string()
            .chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .take(1024)
            .collect();
        let header = format!("ERR\t{}\t{message}", error.kind().as_str());
        Self {
            bytes: header.len() + 1,
            header,
            rows: Vec::new(),
            ok: false,
        }
    }

    pub fn from_header(header: String) -> Result<Self> {
        let ok = match header.split_once('\t') {
            Some(("OK", tail)) if !tail.is_empty() => true,
            Some(("ERR", tail)) if !tail.is_empty() => false,
            _ => return Err(Error::new(Kind::Corrupt, "response has an invalid header")),
        };
        Ok(Self {
            bytes: header.len() + 1,
            header,
            rows: Vec::new(),
            ok,
        })
    }

    pub fn row(&mut self, tag: &str, fields: impl IntoIterator<Item = String>) -> Result<()> {
        let mut row = tag.to_owned();
        for field in fields {
            row.push('\t');
            row.push_str(&field);
        }
        self.add(row)
    }

    pub fn add(&mut self, row: String) -> Result<()> {
        if !self.ok {
            return Err(Error::new(
                Kind::Corrupt,
                "error response cannot contain rows",
            ));
        }
        if row == "END" || row.is_empty() {
            return Err(Error::new(Kind::Corrupt, "reply has an invalid data row"));
        }
        if row.len() > MAX_REPLY_LINE
            || self.bytes + row.len() + 1 > MAX_REPLY_BYTES
            || self.rows.len() == MAX_REPLY_ROWS
        {
            return Err(Error::limit(
                "reply exceeds the protocol budget; use a smaller page",
            ));
        }
        self.bytes += row.len() + 1;
        self.rows.push(row);
        Ok(())
    }

    pub fn write_to(&self, writer: &mut impl Write) -> io::Result<()> {
        writeln!(writer, "{}", self.header)?;
        for row in &self.rows {
            writeln!(writer, "{row}")?;
        }
        writeln!(writer, "END")?;
        writer.flush()
    }

    pub fn is_ok(&self) -> bool {
        self.ok
    }

    pub fn header(&self) -> &str {
        &self.header
    }

    pub fn rows(&self) -> &[String] {
        &self.rows
    }
}
