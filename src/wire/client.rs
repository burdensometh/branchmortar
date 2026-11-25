use std::io::{BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use crate::disk::{Error, Result};

use super::protocol::{read_reply_line, Reply, MAX_REQUEST_BYTES};

pub struct Client {
    reader: BufReader<UnixStream>,
    usable: bool,
}

impl Client {
    pub fn connect(socket: impl AsRef<Path>, timeout: Duration) -> Result<Self> {
        let path = socket.as_ref();
        let stream = UnixStream::connect(path)
            .map_err(|err| Error::io(format!("connect to {}", path.display()), err))?;
        stream
            .set_read_timeout(Some(timeout))
            .map_err(|err| Error::io("set client read deadline", err))?;
        stream
            .set_write_timeout(Some(timeout))
            .map_err(|err| Error::io("set client write deadline", err))?;
        Ok(Self {
            reader: BufReader::new(stream),
            usable: true,
        })
    }

    pub fn request(&mut self, line: &str) -> Result<Reply> {
        if !self.usable {
            return Err(Error::invalid(
                "previous exchange failed; open a new connection",
            ));
        }
        if line.is_empty() || line.len() > MAX_REQUEST_BYTES {
            return Err(Error::invalid("command length outside protocol bounds"));
        }
        if line.chars().any(|ch| ch.is_control() && ch != '\t') {
            return Err(Error::invalid(
                "command contains a line delimiter or control character",
            ));
        }
        let response = self.exchange(line);
        if response.is_err() {
            self.usable = false;
        }
        response
    }

    fn exchange(&mut self, line: &str) -> Result<Reply> {
        let stream = self.reader.get_mut();
        writeln!(stream, "{line}").map_err(|err| Error::io("send command", err))?;
        stream
            .flush()
            .map_err(|err| Error::io("flush client socket", err))?;
        let header = read_reply_line(&mut self.reader)?
            .ok_or_else(|| Error::corrupt("connection ended before a response header"))?;
        let mut response = Reply::from_header(header)?;
        loop {
            let line = read_reply_line(&mut self.reader)?
                .ok_or_else(|| Error::corrupt("connection ended before END"))?;
            if line == "END" {
                return Ok(response);
            }
            response.add(line)?;
        }
    }
}
