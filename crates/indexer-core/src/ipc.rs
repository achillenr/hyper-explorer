use crate::store::ArenaIndex;
use anyhow::{bail, Context, Result};
use bincode::Options;
use serde::{Deserialize, Serialize};
use std::io::Read;

pub const PIPE_NAME: &str = r"\\.\pipe\hyper_explorer_idx";
pub const IPC_MAGIC: [u8; 4] = *b"HXIP";
pub const IPC_PROTOCOL_VERSION: u16 = 4;
/// Hard upper bound on a single IPC frame (512 MiB) to prevent OOM DoS from malformed headers.
pub const MAX_IPC_FRAME_BYTES: usize = 512 * 1024 * 1024;
const FRAME_HEADER_LEN: usize = 10; // 4 bytes magic + 2 bytes version + 4 bytes payload length

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum IndexDelta {
    Upsert {
        volume: String,
        file_ref: u64,
        parent_ref: u64,
        name: String,
        flags: u16,
        size: u64,
        modified: i64,
        is_hard_link: bool,
    },
    Delete {
        volume: String,
        file_ref: u64,
    },
    /// Removes a single hard link without deleting other surviving links for the same `file_ref`.
    DeleteLink {
        volume: String,
        file_ref: u64,
        parent_ref: u64,
        name: String,
    },
}

/// Compact metadata enrichment update (24 bytes) streamed in batches after MFT scan
/// so `size:` and `dm:` queries work across entire NTFS volumes without slowing startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetaUpdate {
    pub volume_idx: u16,
    pub file_ref: u64,
    pub size: u64,
    pub modified: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ServiceMessage {
    FullSnapshot(ArenaIndex),
    DeltaBatch(Vec<IndexDelta>),
    MetaBatch(Vec<MetaUpdate>),
    Heartbeat,
}

/// Zero-copy borrowed mirror of [`ServiceMessage`] for serialization without cloning
/// multi-million-entry indexes. Variant order and payload layouts MUST match [`ServiceMessage`].
#[derive(Debug, Serialize)]
pub enum ServiceMessageRef<'a> {
    FullSnapshot(&'a ArenaIndex),
    DeltaBatch(&'a [IndexDelta]),
    MetaBatch(&'a [MetaUpdate]),
    Heartbeat,
}

#[inline]
pub fn ipc_bincode_options() -> impl Options {
    bincode::DefaultOptions::new().with_limit(MAX_IPC_FRAME_BYTES as u64)
}

/// Encodes a [`ServiceMessageRef`] into a versioned, length-prefixed binary frame.
pub fn encode_frame(msg: &ServiceMessageRef<'_>) -> Result<Vec<u8>> {
    let payload = ipc_bincode_options()
        .serialize(msg)
        .context("Failed to serialize IPC message")?;
    if payload.len() > MAX_IPC_FRAME_BYTES {
        bail!(
            "IPC payload size {} exceeds maximum allowed frame size {}",
            payload.len(),
            MAX_IPC_FRAME_BYTES
        );
    }

    let payload_len = u32::try_from(payload.len()).context("IPC payload exceeds u32::MAX")?;
    let mut frame = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    frame.extend_from_slice(&IPC_MAGIC);
    frame.extend_from_slice(&IPC_PROTOCOL_VERSION.to_le_bytes());
    frame.extend_from_slice(&payload_len.to_le_bytes());
    frame.extend_from_slice(&payload);
    Ok(frame)
}

/// Reads and validates a framed [`ServiceMessage`] from an IPC stream.
pub fn read_frame<R: Read>(reader: &mut R) -> Result<ServiceMessage> {
    let mut header = [0u8; FRAME_HEADER_LEN];
    reader.read_exact(&mut header)?;

    if header[0..4] != IPC_MAGIC {
        bail!("Invalid IPC frame magic");
    }

    let version = u16::from_le_bytes([header[4], header[5]]);
    if version != IPC_PROTOCOL_VERSION {
        bail!("Incompatible IPC protocol version {version} (expected {IPC_PROTOCOL_VERSION})");
    }

    let payload_len = u32::from_le_bytes([header[6], header[7], header[8], header[9]]) as usize;
    if payload_len > MAX_IPC_FRAME_BYTES {
        bail!("IPC frame size {payload_len} exceeds safety limit {MAX_IPC_FRAME_BYTES}");
    }

    let mut payload = vec![0u8; payload_len];
    reader.read_exact(&mut payload)?;

    let msg: ServiceMessage = ipc_bincode_options()
        .deserialize(&payload)
        .context("Failed to deserialize IPC payload")?;

    if let ServiceMessage::FullSnapshot(ref idx) = msg {
        idx.validate()
            .context("Received invalid ArenaIndex snapshot over IPC")?;
    }

    Ok(msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{EntryInput, FLAG_IS_DIR};
    use std::io::Cursor;

    #[test]
    fn test_borrowed_frame_roundtrip_matches_owned() {
        let mut idx = ArenaIndex::new();
        let vol = idx.add_volume("C:\\");
        let dir = idx.insert_entry(EntryInput {
            volume_idx: vol,
            file_ref: 100,
            parent_idx: u32::MAX,
            name: "Projects",
            flags: FLAG_IS_DIR,
            size: 0,
            modified: 1_700_000_000,
        });
        idx.insert_entry(EntryInput {
            volume_idx: vol,
            file_ref: 101,
            parent_idx: dir,
            name: "main.rs",
            flags: 0,
            size: 1234,
            modified: 1_700_000_123,
        });

        let frame = encode_frame(&ServiceMessageRef::FullSnapshot(&idx)).unwrap();
        let mut cursor = Cursor::new(frame);
        let decoded = read_frame(&mut cursor).unwrap();
        match decoded {
            ServiceMessage::FullSnapshot(got) => {
                assert_eq!(got.live_count, 2);
                assert_eq!(got.full_path_of(1), r"C:\Projects\main.rs");
            }
            _ => panic!("Expected FullSnapshot"),
        }

        let deltas = vec![IndexDelta::Upsert {
            volume: "C:\\".to_string(),
            file_ref: 102,
            parent_ref: 100,
            name: "lib.rs".to_string(),
            flags: 0,
            size: 512,
            modified: 1_700_000_500,
            is_hard_link: false,
        }];
        let delta_frame = encode_frame(&ServiceMessageRef::DeltaBatch(&deltas)).unwrap();
        let mut cursor = Cursor::new(delta_frame);
        match read_frame(&mut cursor).unwrap() {
            ServiceMessage::DeltaBatch(got) => assert_eq!(got, deltas),
            _ => panic!("Expected DeltaBatch"),
        }

        let metas = vec![MetaUpdate {
            volume_idx: vol,
            file_ref: 101,
            size: 9999,
            modified: 1_700_000_999,
        }];
        let meta_frame = encode_frame(&ServiceMessageRef::MetaBatch(&metas)).unwrap();
        let mut cursor = Cursor::new(meta_frame);
        match read_frame(&mut cursor).unwrap() {
            ServiceMessage::MetaBatch(got) => assert_eq!(got, metas),
            _ => panic!("Expected MetaBatch"),
        }
    }

    #[test]
    fn test_read_frame_rejects_oversized_and_bad_magic() {
        let mut oversized = Vec::new();
        oversized.extend_from_slice(&IPC_MAGIC);
        oversized.extend_from_slice(&IPC_PROTOCOL_VERSION.to_le_bytes());
        oversized.extend_from_slice(&u32::MAX.to_le_bytes());
        let mut cursor = Cursor::new(oversized);
        assert!(read_frame(&mut cursor).is_err());

        let bad_magic = b"NOPE\x04\x00\x00\x00\x00\x00";
        let mut cursor = Cursor::new(bad_magic.as_slice());
        assert!(read_frame(&mut cursor).is_err());
    }

    #[test]
    fn test_read_frame_fuzz_corrupted_inputs_never_panic() {
        let cases: &[&[u8]] = &[
            b"",
            b"HX",
            b"HXIP",
            b"HXIP\x01\x00\x00\x00\x00\x00",    // wrong version
            b"HXIP\x04\x00\x05\x00\x00\x00abc", // truncated payload
            b"HXIP\x04\x00\x04\x00\x00\x00\xFF\xFF\xFF\xFF", // bogus bincode variant
            b"HXIP\x04\x00\x09\x00\x00\x00\x00\xFF\xFF\xFF\xFF\xFF\xFF\xFF\xFF", // huge varint len
        ];
        for raw in cases {
            let mut cursor = Cursor::new(*raw);
            assert!(read_frame(&mut cursor).is_err());
        }
    }
}
