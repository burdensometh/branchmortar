use std::sync::atomic::{AtomicBool, Ordering};

use crate::disk::{Error, Result};
use crate::graph::Revision;
use crate::journal::WritePhase;
use crate::tables::FilePhase;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Point {
    PrepareSynced,
    PublishBeforeAppend,
    PublishSynced,
    CloseBeforeAppend,
    CloseSynced,
    WriteSynced,
    TableSynced,
    ManifestSynced,
}

impl Point {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PrepareSynced => "prepare-synced",
            Self::PublishBeforeAppend => "publish-before-append",
            Self::PublishSynced => "publish-synced",
            Self::CloseBeforeAppend => "close-before-append",
            Self::CloseSynced => "close-synced",
            Self::WriteSynced => "write-synced",
            Self::TableSynced => "table-synced",
            Self::ManifestSynced => "manifest-synced",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        match value {
            "prepare-synced" => Ok(Self::PrepareSynced),
            "publish-before-append" => Ok(Self::PublishBeforeAppend),
            "publish-synced" => Ok(Self::PublishSynced),
            "close-before-append" => Ok(Self::CloseBeforeAppend),
            "close-synced" => Ok(Self::CloseSynced),
            "write-synced" => Ok(Self::WriteSynced),
            "table-synced" => Ok(Self::TableSynced),
            "manifest-synced" => Ok(Self::ManifestSynced),
            _ => Err(Error::invalid("unknown storage fault boundary")),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    Exit,
    Pause,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Fault {
    pub point: Point,
    pub action: Action,
}

impl Fault {
    pub fn parse(value: &str) -> Result<Self> {
        let (point, action) = value
            .split_once(':')
            .ok_or_else(|| Error::invalid("fault uses POINT:exit or POINT:pause"))?;
        let action = match action {
            "exit" => Action::Exit,
            "pause" => Action::Pause,
            _ => return Err(Error::invalid("unknown fault action")),
        };
        Ok(Self {
            point: Point::parse(point)?,
            action,
        })
    }
}

pub struct Gate {
    fault: Option<Fault>,
    triggered: AtomicBool,
}

impl Gate {
    pub fn new(fault: Option<Fault>) -> Self {
        Self {
            fault,
            triggered: AtomicBool::new(false),
        }
    }

    pub fn wal(&self, phase: WritePhase, revision: Revision, event: &str) {
        let point = match (phase, event) {
            (WritePhase::AfterSync, "prepare") => Point::PrepareSynced,
            (WritePhase::BeforeAppend, "publish") => Point::PublishBeforeAppend,
            (WritePhase::AfterSync, "publish") => Point::PublishSynced,
            (WritePhase::BeforeAppend, "close") => Point::CloseBeforeAppend,
            (WritePhase::AfterSync, "close") => Point::CloseSynced,
            (WritePhase::AfterSync, "write") => Point::WriteSynced,
            _ => return,
        };
        self.reach(point, revision);
    }

    pub fn files(&self, phase: FilePhase, revision: Revision) {
        let point = match phase {
            FilePhase::TableSynced => Point::TableSynced,
            FilePhase::ManifestSynced => Point::ManifestSynced,
        };
        self.reach(point, revision);
    }

    fn reach(&self, point: Point, revision: Revision) {
        let Some(fault) = self.fault else {
            return;
        };
        if fault.point != point || self.triggered.swap(true, Ordering::AcqRel) {
            return;
        }
        eprintln!("FAULT\t{}\t{revision}", point.as_str());
        match fault.action {
            Action::Exit => std::process::exit(86),
            Action::Pause => loop {
                std::thread::park();
            },
        }
    }
}
