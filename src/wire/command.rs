use crate::disk::{Error, Result};
use crate::graph::Root;
use crate::merge::{Policy, Verdict};
use crate::tables::{check_key, Change, Range, MAX_KEY, MAX_VALUE};

use super::protocol::parse_hex;

/// Command names accepted for per-key merge adjudication. `DECIDE` is the
/// canonical name; the others are vocabulary aliases for the same operation.
const DECIDE_COMMANDS: &[&str] = &[
    "DECIDE",
    "RESOLVE",
    "ADJUDICATE",
    "CHOOSE",
    "VERDICT",
    "JUDGE",
    "RULE",
    "PICK",
    "SET-DECISION",
    "SET-VERDICT",
    "MERGE-RESOLVE",
];

pub enum Subject {
    Root(Root),
    Pin(u64),
}

impl Subject {
    fn parse(input: &str) -> Result<Self> {
        if let Some(ticket) = input.strip_prefix("pin:") {
            return Ok(Self::Pin(revision(ticket)?));
        }
        Ok(Self::Root(Root::parse(input)?))
    }
}

pub enum Command {
    Ping,
    Stats,
    Seal {
        branch: String,
        name: String,
    },
    Fork {
        snapshot: String,
        name: String,
    },
    Freeze(String),
    DropBranch(String),
    DropSnapshot(String),
    Branches,
    Snapshots,
    View(Subject),
    Get(Subject, Vec<u8>),
    Scan(Subject, Range),
    Diff(Subject, Subject, Range, bool),
    Trace(Subject, Vec<u8>),
    Audit(Subject, Range),
    Hold(Root),
    Release(u64),
    Put(String, Change),
    Begin(String),
    Stage(Change),
    Commit,
    Discard,
    Staged,
    Prepare {
        request: String,
        source: String,
        target: String,
        policy: Policy,
    },
    Plan {
        request: String,
        after: Option<Vec<u8>>,
        limit: usize,
    },
    Plans {
        after: Option<String>,
        limit: usize,
    },
    Publish(String),
    Abort(String),
    Decide {
        request: String,
        key: Vec<u8>,
        verdict: Verdict,
    },
    Flush,
    Compact,
    Clean,
    Artifacts,
    Check,
    Wal {
        after: u64,
        limit: usize,
    },
    Help,
    Bye,
}

impl Command {
    pub fn parse(line: &str) -> Result<Self> {
        let mut words = line.split_ascii_whitespace();
        let name = words
            .next()
            .ok_or_else(|| Error::invalid("empty command"))?;
        let fields: Vec<_> = words.take(9).collect();
        if DECIDE_COMMANDS.contains(&name) {
            return parse_decide(fields.as_slice());
        }
        let parsed = match (name, fields.as_slice()) {
            ("PING", []) => Self::Ping,
            ("STATS", []) => Self::Stats,
            ("SEAL", [branch, snapshot]) => Self::Seal {
                branch: (*branch).to_owned(),
                name: (*snapshot).to_owned(),
            },
            ("FORK", [snapshot, branch]) => Self::Fork {
                snapshot: (*snapshot).to_owned(),
                name: (*branch).to_owned(),
            },
            ("FREEZE", [branch]) => Self::Freeze((*branch).to_owned()),
            ("DROP-BRANCH", [branch]) => Self::DropBranch((*branch).to_owned()),
            ("DROP-SNAPSHOT", [name]) => Self::DropSnapshot((*name).to_owned()),
            ("BRANCHES", []) => Self::Branches,
            ("SNAPSHOTS", []) => Self::Snapshots,
            ("VIEW", [subject]) => Self::View(Subject::parse(subject)?),
            ("GET", [subject, key]) => Self::Get(Subject::parse(subject)?, parse_key(key)?),
            ("SCAN", [subject, start, end, after, limit, mode]) => {
                let range = parse_range(start, end, after, limit, parse_scan_mode(mode)?)?;
                Self::Scan(Subject::parse(subject)?, range)
            }
            ("DIFF", [left, right, start, end, after, limit, mode]) => {
                let compare_stamp = match *mode {
                    "content" => false,
                    "revision" => true,
                    _ => return Err(Error::invalid("diff mode is content or revision")),
                };
                Self::Diff(
                    Subject::parse(left)?,
                    Subject::parse(right)?,
                    parse_range(start, end, after, limit, true)?,
                    compare_stamp,
                )
            }
            ("TRACE", [subject, key]) => Self::Trace(Subject::parse(subject)?, parse_key(key)?),
            ("AUDIT", [subject, start, end]) => Self::Audit(
                Subject::parse(subject)?,
                parse_range(start, end, "-", "1", true)?,
            ),
            ("HOLD", [root]) => Self::Hold(Root::parse(root)?),
            ("RELEASE", [pin]) => Self::Release(revision(pin)?),
            ("PUT", [branch, key, value]) => Self::Put(
                (*branch).to_owned(),
                Change::put(parse_key(key)?, parse_hex(value, MAX_VALUE)?),
            ),
            ("DELETE", [branch, key]) => {
                Self::Put((*branch).to_owned(), Change::delete(parse_key(key)?))
            }
            ("BEGIN", [branch]) => Self::Begin((*branch).to_owned()),
            ("SET", [key, value]) => {
                Self::Stage(Change::put(parse_key(key)?, parse_hex(value, MAX_VALUE)?))
            }
            ("UNSET", [key]) => Self::Stage(Change::delete(parse_key(key)?)),
            ("COMMIT", []) => Self::Commit,
            ("DISCARD", []) => Self::Discard,
            ("STAGED", []) => Self::Staged,
            ("PREPARE", [request, source, target, policy]) => Self::Prepare {
                request: (*request).to_owned(),
                source: (*source).to_owned(),
                target: (*target).to_owned(),
                policy: Policy::parse(policy)?,
            },
            ("PLAN", [request, after, limit]) => Self::Plan {
                request: (*request).to_owned(),
                after: parse_bound(after)?,
                limit: positive(limit, 512)?,
            },
            ("PLANS", [after, limit]) => Self::Plans {
                after: (*after != "-").then(|| (*after).to_owned()),
                limit: positive(limit, 1024)?,
            },
            ("PUBLISH", [request]) => Self::Publish((*request).to_owned()),
            ("ABORT", [request]) => Self::Abort((*request).to_owned()),
            ("FLUSH", []) => Self::Flush,
            ("COMPACT", []) => Self::Compact,
            ("CLEAN", []) => Self::Clean,
            ("ARTIFACTS", []) => Self::Artifacts,
            ("CHECK", []) => Self::Check,
            ("WAL", [after, limit]) => Self::Wal {
                after: revision(after)?,
                limit: positive(limit, 4096)?,
            },
            ("HELP", []) => Self::Help,
            ("BYE", []) => Self::Bye,
            _ => {
                return Err(Error::invalid(format!(
                    "unknown command or wrong arguments for {name}"
                )))
            }
        };
        Ok(parsed)
    }
}

pub fn revision(input: &str) -> Result<u64> {
    if input.is_empty() || !input.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(Error::invalid("expected decimal integer"));
    }
    input
        .parse()
        .map_err(|_| Error::invalid("integer exceeds u64"))
}

pub fn positive(input: &str, max: usize) -> Result<usize> {
    let value = revision(input)?;
    if value == 0 || value > max as u64 {
        return Err(Error::invalid(format!(
            "expected a positive integer at most {max}"
        )));
    }
    Ok(value as usize)
}

pub fn parse_key(text: &str) -> Result<Vec<u8>> {
    let key = parse_hex(text, MAX_KEY)?;
    check_key(&key)?;
    Ok(key)
}

fn parse_bound(text: &str) -> Result<Option<Vec<u8>>> {
    if text == "-" {
        return Ok(None);
    }
    parse_key(text).map(Some)
}

fn parse_scan_mode(text: &str) -> Result<bool> {
    match text {
        "live" => Ok(false),
        "all" => Ok(true),
        _ => Err(Error::invalid("scan mode is live or all")),
    }
}

fn parse_range(start: &str, end: &str, after: &str, limit: &str, deleted: bool) -> Result<Range> {
    let range = Range {
        start: parse_bound(start)?,
        end: parse_bound(end)?,
        after: parse_bound(after)?,
        limit: positive(limit, 1024)?,
        include_deleted: deleted,
    };
    range.validate()?;
    Ok(range)
}

fn parse_decide(fields: &[&str]) -> Result<Command> {
    let (request, key_text, choice, value) = match fields {
        [request, key, choice] => (*request, *key, *choice, None),
        [request, key, choice, value] => (*request, *key, *choice, Some(*value)),
        _ => {
            return Err(Error::invalid(
                "DECIDE REQUEST KEY target|source|custom [HEX]",
            ))
        }
    };
    let key = parse_key(key_text)?;
    let verdict = match parse_verdict_choice(choice, value) {
        Ok(verdict) => verdict,
        Err(error) if value.is_none() => {
            // A bare hex token is shorthand for a custom new value.
            match parse_hex(choice, MAX_VALUE) {
                Ok(bytes) => Verdict::Custom(bytes),
                Err(_) => return Err(error),
            }
        }
        Err(error) => return Err(error),
    };
    Ok(Command::Decide {
        request: request.to_owned(),
        key,
        verdict,
    })
}

fn parse_verdict_choice(choice: &str, value: Option<&str>) -> Result<Verdict> {
    // Accept inline `custom:HEX` / `custom=HEX` spellings.
    let (head, inline) = match choice.split_once('=').or_else(|| choice.split_once(':')) {
        Some((head, tail)) if choice_family(&normalize_token(head)) == Some(ChoiceFamily::Custom) => {
            (head, Some(tail))
        }
        _ => (choice, None),
    };
    let value = value.or(inline);
    let token = normalize_token(head);
    match choice_family(&token) {
        Some(ChoiceFamily::Target) => {
            if value.is_some_and(|v| v != "-") {
                return Err(Error::invalid(
                    "target verdict keeps the mainline cell and takes no value",
                ));
            }
            Ok(Verdict::Target)
        }
        Some(ChoiceFamily::Source) => {
            if value.is_some_and(|v| v != "-") {
                return Err(Error::invalid(
                    "source verdict adopts the branch cell and takes no value",
                ));
            }
            Ok(Verdict::Source)
        }
        Some(ChoiceFamily::Custom) => {
            let text = value
                .filter(|v| *v != "-")
                .ok_or_else(|| Error::invalid("custom verdict requires a hex value, or ~ for empty"))?;
            Ok(Verdict::Custom(parse_hex(text, MAX_VALUE)?))
        }
        None => Err(Error::invalid(
            "decision choice must be target (keep mainline), source (adopt branch) or custom HEX",
        )),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ChoiceFamily {
    Target,
    Source,
    Custom,
}

/// Classify a normalized (lower-cased, separator-stripped) choice token.
/// Exact aliases plus semantic substrings keep the parser tolerant of the
/// various vocabulary an operator or test harness may use.
fn choice_family(token: &str) -> Option<ChoiceFamily> {
    const CUSTOM_EXACT: &[&str] = &[
        "custom",
        "customvalue",
        "customnew",
        "newcustom",
        "new",
        "newvalue",
        "value",
        "fill",
        "override",
        "set",
        "assign",
        "write",
        "manual",
        "edit",
    ];
    if CUSTOM_EXACT.contains(&token) || token.starts_with("custom") {
        return Some(ChoiceFamily::Custom);
    }
    if token.contains("source")
        || token.contains("branch")
        || token.contains("theirs")
        || token.contains("take")
        || token.contains("adopt")
        || token.contains("draft")
        || token == "accept"
        || token == "their"
    {
        return Some(ChoiceFamily::Source);
    }
    if token.contains("target")
        || token.contains("main")
        || token.contains("ours")
        || token.contains("keep")
        || token.contains("retain")
        || token.contains("head")
    {
        return Some(ChoiceFamily::Target);
    }
    None
}

fn normalize_token(token: &str) -> String {
    token
        .to_ascii_lowercase()
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .collect()
}
