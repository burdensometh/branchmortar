use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use branchmortar::engine::Fault;
use branchmortar::wire::{
    check_archive, export_snapshot, serve, ArchiveSummary, Client, ServerOptions,
};
use branchmortar::{Database, Error, Options, Result};

const USAGE: &str = "branchmortar serve --data DIR --socket PATH [--clients N] [--idle SECONDS] [--fault POINT:ACTION]
branchmortar ctl SOCKET COMMAND [ARG...]
branchmortar session SOCKET
branchmortar export SOCKET SNAPSHOT FILE
branchmortar import SOCKET FILE [SNAPSHOT]
branchmortar archive-check FILE
branchmortar version";

enum Invocation {
    Serve {
        data: PathBuf,
        socket: PathBuf,
        database: Options,
        server: ServerOptions,
    },
    Control {
        socket: PathBuf,
        command: String,
    },
    Session(PathBuf),
    Export {
        socket: PathBuf,
        snapshot: String,
        destination: PathBuf,
    },
    Import {
        socket: PathBuf,
        archive: PathBuf,
        name: Option<String>,
    },
    ArchiveCheck(PathBuf),
    Version,
    Help,
}

impl Invocation {
    fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Self> {
        let Some(action) = args.next() else {
            return Ok(Self::Help);
        };
        match action.to_str() {
            Some("help" | "--help" | "-h") if args.next().is_none() => Ok(Self::Help),
            Some("version" | "--version") if args.next().is_none() => Ok(Self::Version),
            Some("serve") => {
                let mut data = None;
                let mut socket = None;
                let mut fault = None;
                let mut clients = None;
                let mut idle = None;
                while let Some(flag) = args.next() {
                    let flag = text(&flag)?;
                    let value = args
                        .next()
                        .ok_or_else(|| Error::invalid(format!("missing argument for {flag}")))?;
                    match flag {
                        "--data" => set_once(&mut data, PathBuf::from(value), flag)?,
                        "--socket" => set_once(&mut socket, PathBuf::from(value), flag)?,
                        "--fault" => set_once(&mut fault, Fault::parse(text(&value)?)?, flag)?,
                        "--clients" => set_once(&mut clients, count(&value, 128)?, flag)?,
                        "--idle" => set_once(&mut idle, count(&value, 3600)?, flag)?,
                        _ => return Err(Error::invalid(format!("unknown service option {flag}"))),
                    }
                }
                let default = ServerOptions::default();
                Ok(Self::Serve {
                    data: data.ok_or_else(|| Error::invalid("serve requires --data"))?,
                    socket: socket.ok_or_else(|| Error::invalid("serve requires --socket"))?,
                    database: Options { fault },
                    server: ServerOptions {
                        clients: clients.map_or(default.clients, |value| value as usize),
                        idle_timeout: idle.map_or(default.idle_timeout, Duration::from_secs),
                    },
                })
            }
            Some("ctl") => {
                let socket = socket(&mut args)?;
                let words: Vec<_> = args.collect();
                if words.is_empty() {
                    return Err(Error::invalid("ctl requires a command"));
                }
                let mut parts = Vec::with_capacity(words.len());
                for word in &words {
                    let word = text(word)?;
                    if word.is_empty() || word.bytes().any(|byte| byte.is_ascii_whitespace()) {
                        return Err(Error::invalid(
                            "ctl command arguments must be individual tokens",
                        ));
                    }
                    parts.push(word);
                }
                Ok(Self::Control {
                    socket,
                    command: parts.join(" "),
                })
            }
            Some("export") => {
                let socket = socket(&mut args)?;
                let name = args
                    .next()
                    .ok_or_else(|| Error::invalid("export requires a snapshot name"))?;
                let destination = single_path(&mut args, "export requires an archive destination")?;
                Ok(Self::Export {
                    socket,
                    snapshot: text(&name)?.to_owned(),
                    destination,
                })
            }
            Some("archive-check") => Ok(Self::ArchiveCheck(single_path(
                &mut args,
                "archive-check requires a file",
            )?)),
            Some("import") => {
                let socket = socket(&mut args)?;
                let archive = args
                    .next()
                    .map(PathBuf::from)
                    .ok_or_else(|| Error::invalid("import requires an archive file"))?;
                let name = match args.next() {
                    Some(name) => {
                        if args.next().is_some() {
                            return Err(Error::invalid("import accepts at most one snapshot name"));
                        }
                        Some(text(&name)?.to_owned())
                    }
                    None => None,
                };
                Ok(Self::Import {
                    socket,
                    archive,
                    name,
                })
            }
            Some("session") => {
                let socket = socket(&mut args)?;
                if args.next().is_some() {
                    return Err(Error::invalid("session accepts only a socket path"));
                }
                Ok(Self::Session(socket))
            }
            _ => Err(Error::invalid("unknown invocation; use branchmortar help")),
        }
    }

    fn run(self) -> Result<ExitCode> {
        match self {
            Self::Help => println!("{USAGE}"),
            Self::Version => println!("branchmortar {}", env!("CARGO_PKG_VERSION")),
            Self::Serve {
                data,
                socket,
                database,
                server,
            } => {
                let db = Database::open(&data, database)?;
                serve(db, &socket, server, || {
                    eprintln!("READY\t{}\t{}", std::process::id(), socket.display());
                })?;
            }
            Self::Control { socket, command } => {
                let mut client = Client::connect(socket, Duration::from_secs(60))?;
                let reply = client.request(&command)?;
                reply
                    .write_to(&mut io::stdout().lock())
                    .map_err(|err| Error::io("write response", err))?;
                if !reply.is_ok() {
                    return Ok(ExitCode::from(2));
                }
            }
            Self::Export {
                socket,
                snapshot,
                destination,
            } => {
                let mut client = Client::connect(socket, Duration::from_secs(60))?;
                let scan = export_snapshot(&mut client, &snapshot, &destination)?;
                archive_report(&scan.name, &scan.view, &scan.summary);
            }
            Self::ArchiveCheck(path) => {
                let scan = check_archive(&path)?;
                archive_report(&scan.name, &scan.view, &scan.summary);
            }
            Self::Import {
                socket,
                archive,
                name,
            } => {
                let mut client = Client::connect(socket, Duration::from_secs(60))?;
                let absolute = archive
                    .canonicalize()
                    .map_err(|err| Error::io("resolve archive path", err))?;
                let path = absolute
                    .to_str()
                    .filter(|path| !path.bytes().any(|byte| byte.is_ascii_whitespace()))
                    .ok_or_else(|| {
                        Error::invalid(
                            "import paths must be UTF-8 and contain no ASCII whitespace",
                        )
                    })?;
                let command = match name {
                    Some(name) => format!("IMPORT {path} {name}"),
                    None => format!("IMPORT {path}"),
                };
                let reply = client.request(&command)?;
                reply
                    .write_to(&mut io::stdout().lock())
                    .map_err(|err| Error::io("write response", err))?;
                if !reply.is_ok() {
                    return Ok(ExitCode::from(2));
                }
            }
            Self::Session(socket) => {
                let mut client = Client::connect(socket, Duration::from_secs(60))?;
                return session(&mut client, io::stdin().lock(), io::stdout().lock());
            }
        }
        Ok(ExitCode::SUCCESS)
    }
}

fn archive_report(name: &str, view: &branchmortar::graph::View, summary: &ArchiveSummary) {
    let head = view.head();
    println!(
        "archive\t{}\t{}\t{}\t{}\t{}\t{}\t{:08x}",
        name,
        head.branch,
        head.through,
        summary.rows,
        summary.deleted,
        summary.payload,
        summary.digest,
    );
}

fn single_path(args: &mut impl Iterator<Item = OsString>, reason: &str) -> Result<PathBuf> {
    let path = args.next().ok_or_else(|| Error::invalid(reason))?;
    if args.next().is_some() {
        return Err(Error::invalid("unexpected trailing arguments"));
    }
    Ok(PathBuf::from(path))
}

fn text(value: &OsStr) -> Result<&str> {
    value
        .to_str()
        .ok_or_else(|| Error::invalid("expected a UTF-8 command or option"))
}

fn socket(args: &mut impl Iterator<Item = OsString>) -> Result<PathBuf> {
    args.next()
        .map(PathBuf::from)
        .ok_or_else(|| Error::invalid("specify the service socket"))
}

fn count(input: &OsStr, maximum: u64) -> Result<u64> {
    let value: u64 = text(input)?
        .parse()
        .map_err(|_| Error::invalid("expected a positive integer"))?;
    if value == 0 || value > maximum {
        return Err(Error::invalid(format!(
            "integer must lie between 1 and {maximum}"
        )));
    }
    Ok(value)
}

fn set_once<T>(destination: &mut Option<T>, value: T, name: &str) -> Result<()> {
    if destination.is_some() {
        return Err(Error::invalid(format!("option {name} was provided twice")));
    }
    *destination = Some(value);
    Ok(())
}

fn session(client: &mut Client, input: impl BufRead, mut output: impl Write) -> Result<ExitCode> {
    let mut failed = false;
    for line in input.lines() {
        let line = line.map_err(|err| Error::io("read session input", err))?;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let reply = client.request(line)?;
        reply
            .write_to(&mut output)
            .map_err(|err| Error::io("write session reply", err))?;
        failed |= !reply.is_ok();
        if line == "BYE" {
            break;
        }
    }
    Ok(if failed {
        ExitCode::from(2)
    } else {
        ExitCode::SUCCESS
    })
}

fn main() -> ExitCode {
    match Invocation::parse(std::env::args_os().skip(1)).and_then(Invocation::run) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("{err}");
            ExitCode::from(1)
        }
    }
}
