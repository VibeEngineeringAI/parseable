// SPDX-License-Identifier: AGPL-3.0-or-later

use std::time::UNIX_EPOCH;

use promql_parser::parser::{AtModifier, Offset, VectorSelector};

use super::{PromqlError, Selector, limit};

#[derive(Clone, Copy, Debug)]
enum Anchor {
    Step,
    Start,
    End,
    Fixed(i64),
}

#[derive(Clone, Copy, Debug)]
pub(super) struct SelectorTime {
    anchor: Anchor,
    offset_ms: i64,
    window_ms: i64,
}

impl SelectorTime {
    pub(super) fn new(vs: &VectorSelector, window_ms: i64) -> Result<Self, PromqlError> {
        let anchor = match &vs.at {
            None => Anchor::Step,
            Some(AtModifier::Start) => Anchor::Start,
            Some(AtModifier::End) => Anchor::End,
            Some(AtModifier::At(t)) => {
                let ms = match t.duration_since(UNIX_EPOCH) {
                    Ok(d) => d.as_millis() as i128,
                    Err(e) => -(e.duration().as_millis() as i128),
                };
                Anchor::Fixed(
                    i64::try_from(ms).map_err(|_| limit("@ timestamp overflows milliseconds"))?,
                )
            }
        };
        let offset_ms = match &vs.offset {
            None => 0,
            Some(Offset::Pos(d)) => d.as_millis() as i128,
            Some(Offset::Neg(d)) => -(d.as_millis() as i128),
        };
        Ok(Self {
            anchor,
            offset_ms: i64::try_from(offset_ms)
                .map_err(|_| limit("offset overflows milliseconds"))?,
            window_ms,
        })
    }

    // Both the storage planner and evaluator use the same (left, right] window.
    pub(super) fn window(
        self,
        start: i64,
        end: i64,
        step_time: i64,
    ) -> Result<(i64, i64), PromqlError> {
        let anchor = match self.anchor {
            Anchor::Step => step_time,
            Anchor::Start => start,
            Anchor::End => end,
            Anchor::Fixed(ms) => ms,
        };
        let right = anchor
            .checked_sub(self.offset_ms)
            .ok_or_else(|| limit("offset timestamp overflows"))?;
        let left = right
            .checked_sub(self.window_ms)
            .ok_or_else(|| limit("lookback timestamp overflows"))?;
        Ok((left, right))
    }
}

impl Selector {
    /// Inclusive sample bounds. An unaligned end still anchors @ end(), but
    /// an ordinary selector only needs data through the last evaluation step.
    pub fn sample_bounds(
        &self,
        start: i64,
        end: i64,
        step_ms: Option<i64>,
    ) -> Result<(i64, i64), PromqlError> {
        let span = end
            .checked_sub(start)
            .filter(|span| *span >= 0)
            .ok_or_else(|| limit("invalid evaluation span"))?;
        let last = match step_ms {
            Some(step) if step > 0 => end - span % step,
            Some(_) => return Err(PromqlError::Invalid("step must be positive".into())),
            None => end,
        };
        let (left, _) = self.time.window(start, end, start)?;
        let (_, right) = self.time.window(start, end, last)?;
        Ok((left + 1, right))
    }
}
