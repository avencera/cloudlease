//! The exact durable identities one phase hands to the next
//!
//! The full phase writes this file before the control plane is restarted, and
//! the post-restart phase reads it to assert that the same Durable Object came
//! back with the same durable state.

use std::path::Path;

use cloudlease_queue::{WorkQueueId, WorkerId};
use serde::{Deserialize, Serialize};

use crate::SmokeError;

/// Durable identities and counts carried across the control-plane restart
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmokeState {
    /// Queue the full phase drove
    pub queue_id: WorkQueueId,
    /// Queue-scoped worker credential
    pub worker_token: String,
    /// Worker that claimed and completed work
    pub worker_id: WorkerId,
    /// Operator label written into the catalog
    pub queue_label: String,
    /// Exact completion envelope bytes, replayed to prove mutation recall
    pub complete_envelope: String,
    /// Units in the manifest
    pub total_units: u64,
    /// Units completed before the restart
    pub completed_units: u64,
    /// Retained log lines the worker pushed
    pub log_line_count: usize,
    /// Highest retained log sequence
    pub last_log_sequence: u64,
}

impl SmokeState {
    /// Writes the state file the post-restart phase reads
    pub fn write(&self, path: &Path) -> Result<(), SmokeError> {
        let body = serde_json::to_string_pretty(self).map_err(SmokeError::Encode)?;
        std::fs::write(path, body).map_err(SmokeError::Io)
    }

    /// Reads the state the full phase left behind
    pub fn read(path: &Path) -> Result<Self, SmokeError> {
        let body = std::fs::read_to_string(path).map_err(SmokeError::Io)?;
        serde_json::from_str(&body).map_err(SmokeError::Decode)
    }
}
