use crate::disk::{Error, Result};
use crate::graph::{Layer, Root, View};
use crate::tables::{check_key, Cell, DeltaPage, Range};

use super::state::State;
use super::{Database, Pin};

pub enum ReadPoint {
    Root(Root),
    Held(Pin),
}

impl ReadPoint {
    pub(super) fn view<'a>(&self, state: &'a State) -> Result<&'a View> {
        match self {
            Self::Root(root) => state.catalog.graph.view(root),
            Self::Held(pin) => state.pins.get(*pin),
        }
    }
}

#[derive(Debug)]
pub struct TraceStep {
    pub layer: Layer,
    pub cell: Cell,
    pub selected: bool,
}

#[derive(Debug)]
pub struct Trace {
    pub key: Vec<u8>,
    pub steps: Vec<TraceStep>,
}

impl Database {
    pub fn diff(
        &self,
        from: &ReadPoint,
        to: &ReadPoint,
        range: &Range,
        compare_stamp: bool,
    ) -> Result<DeltaPage> {
        let state = self.read_state()?;
        let from = from.view(&state)?;
        let to = to.view(&state)?;
        if range.limit > 256 {
            return Err(Error::limit("diff pages may contain up to 256 changes"));
        }
        let mut page = state.history.diff(from, to, range, compare_stamp)?;
        for row in &mut page.rows {
            row.left = state.catalog.imports.translate_cell(from, &row.left);
            row.right = state.catalog.imports.translate_cell(to, &row.right);
        }
        Ok(page)
    }

    pub fn trace(&self, point: &ReadPoint, key: &[u8]) -> Result<Trace> {
        check_key(key)?;
        let state = self.read_state()?;
        let view = point.view(&state)?;
        let imported = state.catalog.imports.record_for_view(view).is_some();
        let mut steps = Vec::with_capacity(view.layers().len());
        let mut decided = false;
        for layer in view.layers() {
            // The synthetic empty root only separates local main from the
            // imported chain; it is not part of the source ancestry.
            if imported && layer.branch == 0 && layer.through == 0 {
                continue;
            }
            let cell = state
                .catalog
                .imports
                .translate_cell(view, &state.history.local_cell(*layer, key));
            let selected = !decided && cell.stamp().is_some();
            decided |= selected;
            steps.push(TraceStep {
                layer: state.catalog.imports.translate_layer(view, *layer),
                cell,
                selected,
            });
        }
        Ok(Trace {
            key: key.to_vec(),
            steps,
        })
    }
}
