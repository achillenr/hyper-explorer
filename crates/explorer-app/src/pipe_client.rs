use directories::ProjectDirs;
use indexer_core::fallback::{default_fallback_roots, scan_directories_fallback};
use indexer_core::ipc::{IndexDelta, ServiceMessage, PIPE_NAME};
use indexer_core::ArenaIndex;
use std::fs::File;
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};
use tracing::{info, warn};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexStatus {
    Loading,
    NtfsLive(usize),
    Fallback(usize),
}

fn snapshot_path() -> Option<PathBuf> {
    ProjectDirs::from("com", "HyperExplorer", "HyperExplorer")
        .map(|d| d.data_local_dir().join("index.bin"))
}

/// Spawns a background thread that tries to connect to `ntfs-service` via Named Pipe.
/// If the service is unavailable, loads any cached snapshot and runs the multi-threaded
/// fallback scanner so the UI remains immediately usable.
pub fn start_index_sync(
    shared_index: Arc<RwLock<ArenaIndex>>,
    status: Arc<RwLock<IndexStatus>>,
    ctx: eframe::egui::Context,
) {
    std::thread::spawn(move || {
        // 1. Try connecting to the privileged NTFS service Named Pipe
        if let Ok(mut pipe) = File::open(PIPE_NAME) {
            info!("Connected to NTFS service pipe: {PIPE_NAME}");
            loop {
                match read_framed(&mut pipe) {
                    Ok(ServiceMessage::FullSnapshot(idx)) => {
                        let count = idx.live_count;
                        *shared_index.write().unwrap() = idx;
                        *status.write().unwrap() = IndexStatus::NtfsLive(count);
                        ctx.request_repaint();
                    }
                    Ok(ServiceMessage::DeltaBatch(deltas)) => {
                        let mut guard = shared_index.write().unwrap();
                        for d in deltas {
                            match d {
                                IndexDelta::Upsert {
                                    volume,
                                    file_ref,
                                    parent_ref,
                                    name,
                                    flags,
                                } => {
                                    let vol_idx = guard.add_volume(volume);
                                    let parent_idx = guard
                                        .ref_to_idx
                                        .get(&(vol_idx, parent_ref))
                                        .copied()
                                        .unwrap_or(u32::MAX);
                                    guard.insert_entry(
                                        vol_idx, file_ref, parent_idx, &name, flags, 0, 0,
                                    );
                                }
                                IndexDelta::Delete { volume, file_ref } => {
                                    let vol_idx = guard.add_volume(volume);
                                    guard.remove_by_ref(vol_idx, file_ref);
                                }
                            }
                        }
                        let count = guard.live_count;
                        drop(guard);
                        *status.write().unwrap() = IndexStatus::NtfsLive(count);
                        ctx.request_repaint();
                    }
                    Ok(ServiceMessage::Heartbeat) => {}
                    Err(e) => {
                        warn!("NTFS service pipe disconnected: {e:?}");
                        break;
                    }
                }
            }
        }

        // 2. Fallback: load cached snapshot for instant startup, then refresh in background
        if let Some(snap) = snapshot_path() {
            if snap.exists() {
                if let Ok(cached) = ArenaIndex::load_snapshot(&snap) {
                    let count = cached.live_count;
                    *shared_index.write().unwrap() = cached;
                    *status.write().unwrap() = IndexStatus::Fallback(count);
                    ctx.request_repaint();
                }
            }
        }

        let roots = default_fallback_roots();
        let cancel = AtomicBool::new(false);
        let fresh = scan_directories_fallback(&roots, &cancel);
        let count = fresh.live_count;
        if let Some(snap) = snapshot_path() {
            let _ = fresh.save_snapshot(&snap);
        }
        *shared_index.write().unwrap() = fresh;
        *status.write().unwrap() = IndexStatus::Fallback(count);
        ctx.request_repaint();
    });
}

fn read_framed(reader: &mut File) -> anyhow::Result<ServiceMessage> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;
    let msg: ServiceMessage = bincode::deserialize(&payload)?;
    Ok(msg)
}
