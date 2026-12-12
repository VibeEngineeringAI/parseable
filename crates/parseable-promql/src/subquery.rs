// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::{BTreeMap, btree_map::Entry};
use std::sync::Arc;

use super::{
    Context, EvalSeries, EvalValue, Expr, Labels, MAX_INPUT_SAMPLES, MAX_SERIES, MatrixLabels,
    PromqlError, Sample, evaluation, label_bytes, limit, parser::SubqueryExpr, step_count,
    time::Grid,
};

impl Context<'_> {
    /// Rate extrapolation needs the requested right boundary even when the
    /// last aligned inner sample precedes it.
    pub(super) fn range_window(&self, mut arg: &Expr) -> Result<(i64, i64), PromqlError> {
        while let Expr::Paren(p) = arg {
            arg = &p.expr;
        }
        let (time, range) = match arg {
            Expr::MatrixSelector(ms) => (
                self.selectors[self.selector_index(&ms.vs)].time,
                ms.range.as_millis() as i64,
            ),
            Expr::Subquery(sub) => {
                let grid = Grid::new(sub)?;
                (grid.time, grid.range)
            }
            _ => return Err(evaluation("function requires a range vector")),
        };
        let (_, right) = time.window(self.start_ms, self.end_ms, self.timestamp_ms)?;
        Ok((range, right))
    }

    pub(super) fn subquery(&mut self, sub: &SubqueryExpr) -> Result<EvalValue, PromqlError> {
        let grid = Grid::new(sub)?;
        let outer = self.timestamp_ms;
        let Some((first, last)) = grid.bounds(self.start_ms, self.end_ms, outer, outer)? else {
            return Ok(EvalValue::Matrix(Vec::new()));
        };
        let steps = step_count(first, last, grid.step)?;
        self.charge(steps as usize)?;
        let mut rows = BTreeMap::<Arc<Labels>, super::SampleBuffer>::new();
        let mut samples = 0;
        for step in 0..steps {
            let at = first + step * grid.step;
            // Only the evaluation timestamp moves. @ start() and @ end()
            // refer to the outer request, even for nested subqueries.
            let checkpoint = self.budget.scratch_bytes();
            self.timestamp_ms = at;
            let inner = self.eval(&sub.expr);
            self.timestamp_ms = outer;
            let EvalValue::Vector(points) = inner? else {
                return Err(evaluation("subquery requires an instant vector"));
            };
            self.charge(points.len())?;
            samples += points.len();
            if samples > MAX_INPUT_SAMPLES {
                return Err(limit("subquery exceeds intermediate sample limit"));
            }
            let mut retained = points.len() * size_of::<Sample>();
            self.budget.temporary(retained)?;
            for point in points {
                let entry = rows.entry(point.labels);
                if let Entry::Vacant(v) = &entry {
                    let bytes = size_of::<EvalSeries>() + label_bytes(v.key());
                    self.budget.temporary(bytes)?;
                    retained += bytes;
                }
                let values = entry.or_default();
                if values.floats.last().is_some_and(|s| s.timestamp_ms == at)
                    || values
                        .histograms
                        .last()
                        .is_some_and(|s| s.timestamp_ms == at)
                {
                    return Err(evaluation("subquery returned duplicate label sets"));
                }
                if let Some(h) = &point.histogram {
                    self.budget.temporary(h.bytes())?;
                    retained += h.bytes();
                }
                values.push(at, point.sample.value, point.histogram);
            }
            if rows.len() > MAX_SERIES {
                return Err(limit("subquery exceeds series limit"));
            }
            // Release only this inner step's temporaries. Keep the outer
            // state, persistent selector caches and all accumulated samples.
            self.budget.restore_scratch(checkpoint);
            self.budget.temporary(retained)?;
        }
        Ok(EvalValue::Matrix(
            rows.into_iter()
                .map(|(labels, samples)| EvalSeries {
                    labels: MatrixLabels::Computed(labels),
                    samples: samples.floats,
                    histograms: samples.histograms,
                })
                .collect(),
        ))
    }
}
