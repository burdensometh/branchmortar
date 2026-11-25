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
        state.history.diff(from, to, range, compare_stamp)
    }

    pub fn trace(&self, point: &ReadPoint, key: &[u8]) -> Result<Trace> {
        check_key(key)?;
        let state = self.read_state()?;
        let view = point.view(&state)?;
        let mut steps = Vec::with_capacity(view.layers().len());
        let mut decided = false;
        for layer in view.layers() {
            let cell = state.history.local_cell(*layer, key);
            let selected = !decided && cell.stamp().is_some();
            decided |= selected;
            steps.push(TraceStep {
                layer: *layer,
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
