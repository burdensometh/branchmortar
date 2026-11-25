use std::ffi::OsString;
use std::fs;
use std::io::{self, BufReader, BufWriter};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::disk::{DirectoryLock, Error, Kind, Result};
use crate::engine::Database;

use super::command::Command;
use super::protocol::{as_text, read_request, Input, Reply};
use super::session::Session;

#[derive(Clone, Copy, Debug)]
pub struct ServerOptions {
    pub clients: usize,
    pub idle_timeout: Duration,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            clients: 32,
            idle_timeout: Duration::from_secs(60),
        }
    }
}

impl ServerOptions {
    fn validate(self) -> Result<()> {
        if self.clients == 0 || self.clients > 128 {
            return Err(Error::invalid("server client limit must be 1 to 128"));
        }
        if self.idle_timeout.is_zero() || self.idle_timeout > Duration::from_secs(3600) {
            return Err(Error::invalid(
                "server timeout must be positive and no more than one hour",
            ));
        }
        Ok(())
    }
}

struct BoundSocket {
    path: PathBuf,
    inode: (u64, u64),
    listener: UnixListener,
    _owner: DirectoryLock,
}

impl BoundSocket {
    fn open(path: &Path) -> Result<Self> {
        let filename = path
            .file_name()
            .ok_or_else(|| Error::invalid("socket must have a filename"))?;
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut lockname = OsString::from(".");
        lockname.push(filename);
        lockname.push(".owner");
        let owner = DirectoryLock::acquire_path(&parent.join(lockname))?;
        Self::clear_stale(path)?;
        let listener =
            UnixListener::bind(path).map_err(|err| Error::io("bind service socket", err))?;
        let metadata =
            fs::symlink_metadata(path).map_err(|err| Error::io("inspect bound socket", err))?;
        let socket = Self {
            path: path.to_owned(),
            inode: (metadata.dev(), metadata.ino()),
            listener,
            _owner: owner,
        };
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .map_err(|err| Error::io("restrict service socket permissions", err))?;
        Ok(socket)
    }

    fn clear_stale(path: &Path) -> Result<()> {
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(Error::io("inspect socket path", err)),
        };
        if !metadata.file_type().is_socket() {
            return Err(Error::invalid(
                "socket path already holds a non-socket entry",
            ));
        }
        match UnixStream::connect(path) {
            Ok(_) => return Err(Error::new(Kind::Busy, "socket already accepts connections")),
            Err(err) if err.kind() == io::ErrorKind::ConnectionRefused => (),
            Err(err) => return Err(Error::io("check for a live socket", err)),
        }
        fs::remove_file(path).map_err(|err| Error::io("remove stale socket", err))
    }
}

impl Drop for BoundSocket {
    fn drop(&mut self) {
        if let Ok(metadata) = fs::symlink_metadata(&self.path) {
            if (metadata.dev(), metadata.ino()) == self.inode {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

struct ClientLease {
    active: Arc<AtomicUsize>,
}

impl ClientLease {
    fn reserve(active: &Arc<AtomicUsize>, limit: usize) -> Option<Self> {
        active
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                (used < limit).then_some(used + 1)
            })
            .ok()
            .map(|_| Self {
                active: Arc::clone(active),
            })
    }
}

impl Drop for ClientLease {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

pub fn serve(
    db: Database,
    path: impl AsRef<Path>,
    options: ServerOptions,
    ready: impl FnOnce(),
) -> Result<()> {
    options.validate()?;
    let bound = BoundSocket::open(path.as_ref())?;
    let db = Arc::new(db);
    let active = Arc::new(AtomicUsize::new(0));
    ready();
    loop {
        let (mut stream, _) = match bound.listener.accept() {
            Ok(client) => client,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(Error::io("accept client", err)),
        };
        let Some(lease) = ClientLease::reserve(&active, options.clients) else {
            let _ = stream.set_write_timeout(Some(Duration::from_millis(100)));
            let _ = Reply::error(&Error::new(
                Kind::Busy,
                "server reached its connection limit",
            ))
            .write_to(&mut stream);
            continue;
        };
        let db = Arc::clone(&db);
        if let Err(err) = thread::Builder::new()
            .name("branchmortar-client".to_owned())
            .spawn(move || {
                let _lease = lease;
                if let Err(err) = serve_client(&db, stream, options.idle_timeout) {
                    if !quiet_disconnect(&err) {
                        eprintln!("client I/O: {err}");
                    }
                }
            })
        {
            eprintln!("start client worker: {err}");
        }
    }
}

fn serve_client(db: &Database, stream: UnixStream, timeout: Duration) -> io::Result<()> {
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let mut reader = BufReader::new(&stream);
    let mut writer = BufWriter::new(&stream);
    let mut session = Session::new(db);
    loop {
        let bytes = match read_request(&mut reader)? {
            Input::End => return Ok(()),
            Input::TooLong => {
                Reply::error(&Error::limit("request line exceeds its byte budget"))
                    .write_to(&mut writer)?;
                return Ok(());
            }
            Input::Line(bytes) => bytes,
        };
        let command = as_text(bytes).and_then(|text| Command::parse(&text));
        let bye = matches!(command, Ok(Command::Bye));
        let reply = command
            .and_then(|command| session.run(command))
            .unwrap_or_else(|error| Reply::error(&error));
        reply.write_to(&mut writer)?;
        if bye {
            return Ok(());
        }
    }
}

fn quiet_disconnect(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::TimedOut
    )
}
