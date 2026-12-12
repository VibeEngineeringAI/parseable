// SPDX-License-Identifier: AGPL-3.0-or-later

use std::time::{Duration, UNIX_EPOCH};

use promql_parser::parser::{AtModifier, Offset, SubqueryExpr, VectorSelector};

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
    pub(super) fn anchored(self) -> bool {
        !matches!(self.anchor, Anchor::Step)
    }
    pub(super) fn new(vs: &VectorSelector, window_ms: i64) -> Result<Self, PromqlError> {
        Self::from_modifiers(&vs.at, &vs.offset, window_ms)
    }

    fn from_modifiers(
        at: &Option<AtModifier>,
        offset: &Option<Offset>,
        window_ms: i64,
    ) -> Result<Self, PromqlError> {
        let anchor = match at {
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
        let offset_ms = match offset {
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

/// Subqueries align to the Unix epoch independently of the outer grid.
/// With no explicit resolution, use the default Prometheus evaluation interval.
#[derive(Clone, Copy, Debug)]
pub(super) struct Grid {
    pub(super) time: SelectorTime,
    pub(super) step: i64,
    pub(super) range: i64,
}

impl Grid {
    pub(super) fn new(sub: &SubqueryExpr) -> Result<Self, PromqlError> {
        let duration = |d: Duration| {
            i64::try_from(d.as_millis())
                .ok()
                .filter(|ms| *ms > 0)
                .ok_or_else(|| PromqlError::Invalid("invalid subquery range or resolution".into()))
        };
        let range = duration(sub.range)?;
        let step = duration(sub.step.unwrap_or(Duration::from_secs(60)))?;
        if (range - 1) / step >= super::MAX_STEPS as i64 {
            return Err(limit("more than 11000 subquery steps"));
        }
        Ok(Self {
            time: SelectorTime::from_modifiers(&sub.at, &sub.offset, range)?,
            step,
            range,
        })
    }

    // First aligned instant strictly after the left boundary, through the
    // final aligned instant at or before the right boundary.
    pub(super) fn bounds(
        self,
        start: i64,
        end: i64,
        first: i64,
        last: i64,
    ) -> Result<Option<(i64, i64)>, PromqlError> {
        let (left, _) = self.time.window(start, end, first)?;
        let (_, right) = self.time.window(start, end, last)?;
        let Some(first) = left.checked_add(self.step - left.rem_euclid(self.step)) else {
            return Ok(None);
        };
        if first > right {
            return Ok(None);
        }
        Ok(Some((first, right - right.rem_euclid(self.step))))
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
        let mut first = start;
        let mut last = match step_ms {
            Some(step) if step > 0 => end - span % step,
            Some(_) => return Err(PromqlError::Invalid("step must be positive".into())),
            None => end,
        };
        // Grids were collected from innermost to outermost during planning.
        for grid in self.grids.iter().rev() {
            let Some(bounds) = grid.bounds(start, end, first, last)? else {
                // No evaluation instant. Keep an empty inclusive interval.
                return Ok((1, 0));
            };
            (first, last) = bounds;
        }
        let (left, _) = self.time.window(start, end, first)?;
        let (_, right) = self.time.window(start, end, last)?;
        Ok((left + 1, right))
    }
}
