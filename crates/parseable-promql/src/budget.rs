// SPDX-License-Identifier: AGPL-3.0-or-later

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use super::{Labels, PromqlError, Sample, Series, limit};

/// Arrow admission, working state and result payload each have an independent
/// ceiling. These are logical bytes, excluding allocator and JSON overhead.
pub const MAX_SCAN_BYTES: usize = 64 * 1024 * 1024;
const MAX_STATE_BYTES: usize = 64 * 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 64 * 1024 * 1024;

/// Keep this guard with the async caller. Dropping its future also signals
/// already-running blocking work, which cannot be stopped by aborting its task.
#[must_use]
pub struct CancelOnDrop(Arc<Cancellation>);

#[derive(Default)]
struct Cancellation {
    flag: AtomicBool,
    listeners: Mutex<Vec<Box<dyn FnOnce() + Send>>>,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.flag.store(true, Ordering::Release);
        let listeners =
            std::mem::take(&mut *self.0.listeners.lock().unwrap_or_else(|e| e.into_inner()));
        for wake in listeners {
            wake();
        }
    }
}

/// One budget per request. Persistent state includes selector indexes and
/// caches. Temporary allocations accumulate only within the current step.
#[derive(Default)]
pub struct ExecutionBudget {
    cancelled: Option<Arc<Cancellation>>,
    state: usize,
    peak: usize,
    scratch: usize,
    output: usize,
}

pub(super) fn label_bytes(labels: &Labels) -> usize {
    labels.iter().fold(0, |total, (name, value)| {
        total
            .saturating_add(size_of::<(String, String)>())
            .saturating_add(name.len())
            .saturating_add(value.len())
    })
}

impl ExecutionBudget {
    pub fn cancellable() -> (Self, CancelOnDrop) {
        let flag = Arc::new(Cancellation::default());
        (
            Self {
                cancelled: Some(flag.clone()),
                ..Self::default()
            },
            CancelOnDrop(flag),
        )
    }

    /// Register a nonblocking wakeup for an external I/O wait. The listener
    /// runs immediately when cancellation wins the registration race.
    pub fn on_cancel(&self, wake: impl FnOnce() + Send + 'static) {
        if let Some(state) = &self.cancelled {
            let mut listeners = state.listeners.lock().unwrap_or_else(|e| e.into_inner());
            if state.flag.load(Ordering::Acquire) {
                drop(listeners);
                wake();
            } else {
                listeners.push(Box::new(wake));
            }
        }
    }

    pub fn check(&self) -> Result<(), PromqlError> {
        if self
            .cancelled
            .as_ref()
            .is_some_and(|flag| flag.flag.load(Ordering::Acquire))
        {
            return Err(PromqlError::Cancelled);
        }
        Ok(())
    }

    pub fn charge_state(&mut self, bytes: usize) -> Result<(), PromqlError> {
        self.check()?;
        self.state = self.state.saturating_add(bytes);
        self.check_state()
    }

    pub(super) fn temporary(&mut self, bytes: usize) -> Result<(), PromqlError> {
        self.check()?;
        self.scratch = self.scratch.saturating_add(bytes);
        self.check_state()
    }

    pub fn peak_state_bytes(&self) -> usize {
        self.peak
    }

    pub(super) fn release(&mut self, bytes: usize) -> Result<(), PromqlError> {
        self.state = self
            .state
            .checked_sub(bytes)
            .ok_or_else(|| super::evaluation("inconsistent rolling input budget"))?;
        Ok(())
    }

    pub(super) fn remaining(&self) -> usize {
        MAX_STATE_BYTES.saturating_sub(self.state.saturating_add(self.scratch))
    }

    fn check_state(&mut self) -> Result<(), PromqlError> {
        let live = self.state.saturating_add(self.scratch);
        self.peak = self.peak.max(live);
        if live > MAX_STATE_BYTES {
            return Err(limit("working state exceeds 64 MiB"));
        }
        Ok(())
    }

    pub(super) fn scratch_bytes(&self) -> usize {
        self.scratch
    }

    pub(super) fn restore_scratch(&mut self, checkpoint: usize) {
        debug_assert!(checkpoint <= self.scratch);
        self.scratch = checkpoint;
    }

    pub(super) fn start_step(&mut self) {
        self.scratch = 0;
    }

    pub(super) fn begin_evaluation(&mut self, input: &[Series]) -> Result<(), PromqlError> {
        self.check()?;
        // Grouping has finished. Recount the deduplicated input in place of
        // the grouping buffers so direct evaluator callers get the same bound.
        self.state = 0;
        self.scratch = 0;
        self.output = 0;
        for series in input {
            for h in &series.histograms {
                self.charge_state(size_of::<crate::HistogramSample>() + h.histogram.bytes())?;
            }
            self.charge_state(
                size_of::<Series>()
                    + label_bytes(&series.labels)
                    + size_of_val(series.samples.as_slice()),
            )?;
        }
        Ok(())
    }

    pub(super) fn output_histogram(
        &mut self,
        h: &crate::NativeHistogram,
    ) -> Result<(), PromqlError> {
        self.output = self
            .output
            .saturating_add(size_of::<crate::HistogramSample>() + h.bytes());
        self.output(None, 0)
    }

    pub(super) fn output(
        &mut self,
        labels: Option<&Labels>,
        samples: usize,
    ) -> Result<(), PromqlError> {
        self.check()?;
        if let Some(labels) = labels {
            self.output = self
                .output
                .saturating_add(size_of::<Series>() + label_bytes(labels));
        }
        self.output = self
            .output
            .saturating_add(samples.saturating_mul(size_of::<Sample>()));
        if self.output > MAX_OUTPUT_BYTES {
            return Err(limit("result data exceeds 64 MiB"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{QueryPlan, evaluate_range_with_budget, evaluate_with_budget};

    #[test]
    fn state_and_output_account_independently_and_only_scratch_resets() {
        let mut budget = ExecutionBudget::default();
        budget.charge_state(MAX_STATE_BYTES - 1).unwrap();
        budget.temporary(1).unwrap();
        budget
            .output(None, MAX_OUTPUT_BYTES / size_of::<Sample>())
            .unwrap();
        assert!(matches!(budget.temporary(1), Err(PromqlError::Limit(_))));
        budget.start_step();
        budget.temporary(1).unwrap();
        assert!(matches!(
            budget.output(Some(&Labels::new()), 0),
            Err(PromqlError::Limit(_))
        ));
        assert!(matches!(
            budget.charge_state(usize::MAX),
            Err(PromqlError::Limit(_))
        ));
    }

    #[test]
    fn range_bills_labels_once_and_samples_at_every_step() {
        let mut budget = ExecutionBudget::default();
        let plan = QueryPlan::parse("up").unwrap();
        let input = [Series {
            histograms: Vec::new(),
            labels: Labels::from([("__name__".into(), "up".into())]),
            samples: vec![Sample {
                timestamp_ms: 0,
                value: 1.,
            }],
        }];
        evaluate_range_with_budget(&plan, &input, 0, 9, 1, &mut budget).unwrap();
        assert_eq!(
            budget.output,
            size_of::<Series>() + label_bytes(&input[0].labels) + 10 * size_of::<Sample>()
        );
        assert!(budget.state >= size_of::<Series>() + 2 * label_bytes(&input[0].labels));
        assert_eq!(budget.scratch, size_of::<crate::EvalSample>());
    }

    #[test]
    fn cancellation_stops_both_entry_points_and_in_progress_evaluation() {
        let (mut budget, guard) = ExecutionBudget::cancellable();
        let plan = QueryPlan::parse("vector(1)").unwrap();
        let mut ctx = crate::Context::new(&plan, &[], 0, 0, &mut budget).unwrap();
        ctx.eval(&plan.expr).unwrap();
        drop(guard);
        assert!(matches!(ctx.eval(&plan.expr), Err(PromqlError::Cancelled)));
        assert!(matches!(
            evaluate_with_budget(&plan, &[], 0, &mut budget),
            Err(PromqlError::Cancelled)
        ));
        assert!(matches!(
            evaluate_range_with_budget(&plan, &[], 0, 9, 1, &mut budget),
            Err(PromqlError::Cancelled)
        ));
    }
}
