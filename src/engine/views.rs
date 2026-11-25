use std::collections::{BTreeMap, BTreeSet};

use crate::disk::{Error, Result};
use crate::graph::View;

const MAX_PINS: usize = 2048;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Pin(pub u64);

#[derive(Default)]
pub struct Pins {
    next: u64,
    active: BTreeMap<Pin, View>,
}

impl Pins {
    pub fn add(&mut self, view: View) -> Result<Pin> {
        if self.active.len() == MAX_PINS {
            return Err(Error::limit("too many held views"));
        }
        self.next = self
            .next
            .checked_add(1)
            .ok_or_else(|| Error::limit("view tickets exhausted"))?;
        let pin = Pin(self.next);
        self.active.insert(pin, view);
        Ok(pin)
    }

    pub fn get(&self, pin: Pin) -> Result<&View> {
        self.active
            .get(&pin)
            .ok_or_else(|| Error::missing("unknown held view"))
    }

    pub fn release(&mut self, pin: Pin) -> bool {
        self.active.remove(&pin).is_some()
    }

    pub fn extend_roots(&self, views: &mut BTreeSet<View>) {
        views.extend(self.active.values().cloned());
    }

    pub fn len(&self) -> usize {
        self.active.len()
    }
}
