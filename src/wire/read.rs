use crate::disk::Result;
use crate::engine::{Database, ReadPoint};
use crate::graph::View;
use crate::tables::{Cell, Range};

use super::protocol::{hex, Reply};

pub fn properties(view: &View) -> [String; 2] {
    let head = view.head();
    [head.branch.to_string(), head.through.to_string()]
}

pub fn view(view: &View) -> Result<Reply> {
    let mut reply = Reply::ok("view", properties(view));
    for (index, layer) in view.layers().iter().enumerate() {
        reply.row(
            "layer",
            [
                index.to_string(),
                layer.branch.to_string(),
                layer.through.to_string(),
            ],
        )?;
    }
    for start in view.starts() {
        reply.row("segment", [start.to_string()])?;
    }
    Ok(reply)
}

pub fn cell_fields(cell: &Cell) -> [String; 4] {
    match cell {
        Cell::Missing => [
            "missing".to_owned(),
            "-".to_owned(),
            "-".to_owned(),
            "-".to_owned(),
        ],
        Cell::Deleted { stamp } => [
            "deleted".to_owned(),
            stamp.branch.to_string(),
            stamp.revision.to_string(),
            "-".to_owned(),
        ],
        Cell::Value { stamp, bytes } => [
            "value".to_owned(),
            stamp.branch.to_string(),
            stamp.revision.to_string(),
            hex(bytes),
        ],
    }
}

pub fn cell(cell: &Cell) -> Reply {
    Reply::ok("cell", cell_fields(cell))
}

pub fn scan(db: &Database, point: &ReadPoint, range: &Range) -> Result<Reply> {
    let page = match point {
        ReadPoint::Root(root) => db.scan(root, range)?,
        ReadPoint::Held(pin) => db.scan_pinned(*pin, range)?,
    };
    let mut reply = Reply::ok(
        "scan",
        [heading(&page.next_after), page.rows.len().to_string()],
    );
    for item in page.rows {
        reply.row(
            "row",
            [hex(&item.key)].into_iter().chain(cell_fields(&item.cell)),
        )?;
    }
    Ok(reply)
}

pub fn diff(
    db: &Database,
    left: &ReadPoint,
    right: &ReadPoint,
    range: &Range,
    compare_stamp: bool,
) -> Result<Reply> {
    let page = db.diff(left, right, range, compare_stamp)?;
    let mut reply = Reply::ok(
        "diff",
        [heading(&page.next_after), page.rows.len().to_string()],
    );
    for item in page.rows {
        reply.row(
            "delta",
            [hex(&item.key)]
                .into_iter()
                .chain(cell_fields(&item.left))
                .chain(cell_fields(&item.right)),
        )?;
    }
    Ok(reply)
}

pub fn trace(db: &Database, point: &ReadPoint, key: &[u8]) -> Result<Reply> {
    let trace = db.trace(point, key)?;
    let mut reply = Reply::ok("trace", [hex(&trace.key), trace.steps.len().to_string()]);
    for step in trace.steps {
        reply.row(
            "step",
            [
                step.layer.branch.to_string(),
                step.layer.through.to_string(),
                if step.selected { "selected" } else { "-" }.to_owned(),
            ]
            .into_iter()
            .chain(cell_fields(&step.cell)),
        )?;
    }
    Ok(reply)
}

pub fn heading(after: &Option<Vec<u8>>) -> String {
    after.as_deref().map_or_else(|| "-".to_owned(), hex)
}
