/*
 * Parseable Server (C) 2022 - 2025 Parseable, Inc.
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU Affero General Public License as
 * published by the Free Software Foundation, either version 3 of the
 * License, or (at your option) any later version.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 * GNU Affero General Public License for more details.
 *
 * You should have received a copy of the GNU Affero General Public License
 * along with this program.  If not, see <http://www.gnu.org/licenses/>.
 *
 */

//! Leaf plan over a staging-disk scan, exposing time-bounded slices to
//! [`crate::ordered_topk::ProgressiveTopKRule`].

use std::sync::Arc;

use datafusion::common::tree_node::TreeNodeRecursion;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::{SendableRecordBatchStream, TaskContext};
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, PhysicalExpr, PlanProperties,
};

/// Certified inclusive `(min_ms, max_ms)` `p_timestamp` bounds of a slice, if
/// every row in it is known to fall inside them.
pub type CertifiedTimeBounds = Option<(i64, i64)>;
/// One chronological single-partition slice of a staging-disk scan.
pub type StagingTopKUnit = (CertifiedTimeBounds, Arc<dyn ExecutionPlan>);

/// Leaf wrapper over a parallel `StreamingTable` staging-disk scan that also
/// exposes chronologically sliced, `p_timestamp`-bounded single-partition plans
/// to `ProgressiveTopKRule`. Non-TopK queries execute `inner` directly with zero
/// overhead; `ORDER BY p_timestamp DESC/ASC LIMIT N` splits into bounded slices
/// so the newest slice fills the TopK threshold and prunes older slices unopened.
#[derive(Debug)]
pub struct StagingDiskScanExec {
    inner: Arc<dyn ExecutionPlan>,
    topk_units: Vec<StagingTopKUnit>,
}

impl StagingDiskScanExec {
    #[inline]
    pub fn new(inner: Arc<dyn ExecutionPlan>, topk_units: Vec<StagingTopKUnit>) -> Self {
        Self { inner, topk_units }
    }

    #[inline]
    pub fn topk_units(&self) -> &[StagingTopKUnit] {
        &self.topk_units
    }
}

impl DisplayAs for StagingDiskScanExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "StagingDiskScanExec: topk_units={}",
            self.topk_units.len()
        )
    }
}

impl ExecutionPlan for StagingDiskScanExec {
    fn name(&self) -> &str {
        "StagingDiskScanExec"
    }

    fn properties(&self) -> &Arc<PlanProperties> {
        self.inner.properties()
    }

    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        vec![]
    }

    fn apply_expressions(
        &self,
        _f: &mut dyn FnMut(&Arc<dyn PhysicalExpr>) -> DataFusionResult<TreeNodeRecursion>,
    ) -> DataFusionResult<TreeNodeRecursion> {
        Ok(TreeNodeRecursion::Continue)
    }

    fn with_new_children(
        self: Arc<Self>,
        children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        if !children.is_empty() {
            return Err(DataFusionError::Internal(
                "StagingDiskScanExec does not accept children".to_string(),
            ));
        }
        Ok(self)
    }

    fn execute(
        &self,
        partition: usize,
        context: Arc<TaskContext>,
    ) -> DataFusionResult<SendableRecordBatchStream> {
        self.inner.execute(partition, context)
    }
}
