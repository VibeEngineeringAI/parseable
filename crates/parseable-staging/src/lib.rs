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
 *
 */

//! Local staging for ingested Arrow data: the in-memory and on-disk writers,
//! the Arrow IPC readers that serve staged data to queries, and the
//! process-wide memory staging budget.

#[cfg(test)]
parseable_test_util::install_global_allocator!();

use std::sync::PoisonError;

use parseable_common::{StreamNotFound, TenantNotFound};

pub mod arrow;
pub mod disk_source;
pub mod memory_budget;
pub mod reader;
pub mod writer;

pub use disk_source::{StagingCapture, StagingDiskSource};
pub use memory_budget::{
    StagingMemoryBudget, configure_memory_staging_budget, memory_staging_budget_bytes,
    set_memory_staging_external_pressure, total_memory_staging_bytes,
};

/// File extension for arrow files in staging
pub const ARROW_FILE_EXTENSION: &str = "arrows";

/// Final extension segment for temporary staging files.
pub const PART_FILE_EXTENSION: &str = "part";

#[derive(Debug, thiserror::Error)]
pub enum StagingError {
    #[error(transparent)]
    CombinedPush(std::sync::Arc<StagingError>),
    #[error("Unable to create recordbatch stream: {0}")]
    Arrow(#[from] arrow_schema::ArrowError),
    // Only the root crate converts Parquet errors into staging errors; the
    // `parquet` feature keeps the staging crate itself free of Parquet.
    #[cfg(feature = "parquet")]
    #[error("Could not generate parquet file")]
    Parquet(#[from] parquet::errors::ParquetError),
    #[error("IO Error {0}")]
    ObjectStorage(#[from] std::io::Error),
    #[error("Could not generate parquet file")]
    Create,
    #[error("{0}")]
    StreamNotFound(#[from] StreamNotFound),
    #[error("{0}")]
    TenantNotFound(#[from] TenantNotFound),
    #[error("{0}")]
    PoisonError(#[from] PoisonError<String>),
    #[error("JSON Error {0}")]
    Json(#[from] serde_json::Error),
    #[error("Ingest staging queue overloaded: {0}")]
    Overloaded(String),
    /// Of the dataset named. An answer without them would silently lack rows.
    #[error("Starting: rows of {0} from before the restart cannot be read yet")]
    LeftoverRows(String),
}

const _: () = assert!(std::mem::size_of::<StagingError>() <= 96);

impl StagingError {
    pub fn is_overloaded(&self) -> bool {
        match self {
            StagingError::Overloaded(_) => true,
            StagingError::CombinedPush(inner) => inner.is_overloaded(),
            _ => false,
        }
    }
}
