use crate::store::ArenaIndex;
use serde::{Deserialize, Serialize};

pub const PIPE_NAME: &str = r"\\.\pipe\hyper_explorer_idx";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum IndexDelta {
    Upsert {
        volume: String,
        file_ref: u64,
        parent_ref: u64,
        name: String,
        flags: u16,
    },
    Delete {
        volume: String,
        file_ref: u64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ServiceMessage {
    FullSnapshot(ArenaIndex),
    DeltaBatch(Vec<IndexDelta>),
    Heartbeat,
}
