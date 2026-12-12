// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{ApiError, QueryPlan, ScanLimits, ScanPlan, Value, json, promql};

pub(super) fn explain(
    plan: &QueryPlan,
    start: i64,
    end: i64,
    step: Option<i64>,
) -> Result<Value, ApiError> {
    let limits = ScanLimits::query(plan);
    let mut selectors = Vec::new();
    for selector in plan.selectors() {
        let (from, through) = selector
            .sample_bounds(start, end, step)
            .map_err(|e| ApiError::bad(e.to_string()))?;
        selectors.push(
            json!({"metric":selector.metric, "sampleFromMs": from, "sampleThroughMs":through}),
        );
    }
    let rolling = plan.rolling();
    let workers = rolling.as_ref().is_some_and(|p| p.supports_workers());
    Ok(json!({
        "strategy": if rolling.is_some() {"rolling"} else {"general"},
        "workerEligible":workers,
        "partitionable":step.is_some_and(|step|ScanPlan::new(plan,start,end,step,1).is_ok()),
        "steps":step.map_or(1,|step|(end-start)/step+1),
        "historyMs":plan.required_history_ms(),
        "selectors":selectors,
        "limits":{"scanRows":limits.rows_left,"scanBytes":limits.bytes_left,"batchBytes":limits.max_bytes}
    }))
}

#[derive(Default)]
pub(super) struct Profile {
    pub strategy: &'static str,
    pub scanned: usize,
    pub matched: usize,
    pub series: usize,
    pub spill: u64,
    pub peak: usize,
    pub queue: f64,
    pub scan: f64,
    pub eval: f64,
    pub workers: Vec<promql::WorkerStats>,
}

impl Profile {
    pub fn json(&self, reused: usize) -> Value {
        let workers:Vec<_>=self.workers.iter().map(|w| json!({
            "series":w.series, "samples":w.samples,"liveSamples":w.live_samples,
            "rates":w.rates, "partialSums":w.partial_sums,"peakStateBytes":w.peak_state_bytes
        })).collect();
        json!({
            "strategy":self.strategy,
            "timings":{"execQueueTime":self.queue,"scanAndGroupTime":self.scan,"evalTotalTime":self.eval},
            "samples":{"totalQueryableSamples":self.matched,"scannedRows":self.scanned,"inputSeries":self.series},
            "spilledBytes":self.spill,"peakStateBytes":self.peak,"workers":workers,"reusedSteps":reused
        })
    }
}
