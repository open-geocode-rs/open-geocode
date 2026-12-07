use std::{collections::BTreeSet, ops::RangeInclusive};

use serde::{Deserialize, Serialize};

use crate::{
    error::{Error, Result},
    memory::Reservation,
    search::structured::{box_rows, cell},
};

use super::{areas::Bounds, containment::fixed};

const BTREE_BASE_BYTES: usize = 128;
const BTREE_BYTES_PER_CELL: usize = 32;
const CHECKPOINT_BYTES_PER_CELL: usize = 2 * (10 + 1);

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub(super) struct Footprint(BTreeSet<u32>);

impl Footprint {
    #[cfg(test)]
    pub(super) fn extend(&mut self, cells: impl IntoIterator<Item = u32>) {
        self.0.extend(cells);
    }

    pub(super) fn extend_tracked(
        &mut self,
        cells: impl IntoIterator<Item = u32>,
        memory: &mut Reservation,
        force: bool,
    ) -> Result<()> {
        for cell in cells {
            if !self.0.contains(&cell) {
                let bytes =
                    BTREE_BYTES_PER_CELL + usize::from(self.0.is_empty()) * BTREE_BASE_BYTES;
                reserve(memory, bytes, force)?;
                self.0.insert(cell);
            }
        }
        Ok(())
    }

    pub(super) fn resident_bytes(&self) -> usize {
        self.0
            .len()
            .saturating_mul(BTREE_BYTES_PER_CELL)
            .saturating_add(usize::from(!self.0.is_empty()) * BTREE_BASE_BYTES)
    }

    pub(super) fn checkpoint_bytes(&self) -> usize {
        self.0.len().saturating_mul(CHECKPOINT_BYTES_PER_CELL)
    }

    pub(super) fn cell(lon: f64, lat: f64) -> u32 {
        cell(fixed(lon), fixed(lat))
    }

    pub(super) fn contains(&self, [lon, lat]: [f64; 2]) -> bool {
        self.0.contains(&Self::cell(lon, lat))
    }

    pub(super) fn clip(&mut self, bounds: [f64; 4]) {
        if bounds == [-180.0, -90.0, 180.0, 90.0] {
            return;
        }
        let [west, _, east, _] = bounds;
        let mut spans = box_rows(bounds.map(fixed)).peekable();
        self.0.retain(|key| {
            let (row, column) = (key >> 16, key & 0xffff);
            while spans.next_if(|&(span_row, _, _)| span_row < row).is_some() {}
            spans.peek().is_some_and(|&(span_row, first, last)| {
                span_row == row
                    && if west <= east {
                        (first..=last).contains(&column)
                    } else {
                        column >= first || column <= last
                    }
            })
        });
    }

    pub(super) fn intersects(&self, bounds: Bounds) -> bool {
        Self::rows(bounds).any(|row| self.0.range(row).next().is_some())
    }

    pub(super) fn cells(&self) -> impl Iterator<Item = u32> + '_ {
        self.0.iter().copied()
    }

    fn rows(bounds: Bounds) -> impl Iterator<Item = RangeInclusive<u32>> {
        box_rows(bounds.array().map(fixed))
            .map(|(row, west, east)| ((row << 16) | west)..=((row << 16) | east))
    }
}

pub(super) fn reserve(memory: &mut Reservation, bytes: usize, force: bool) -> Result<()> {
    if bytes != 0 && !memory.try_grow(bytes) {
        if !force {
            return Err(Error::OutOfResources(format!(
                "tracking occupied map cells needs {bytes} more bytes. Raise --memory-budget-mb or pass --force"
            )));
        }
        memory.force_grow(bytes);
    }
    Ok(())
}
