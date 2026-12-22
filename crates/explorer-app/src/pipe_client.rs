use directories::ProjectDirs;
use indexer_core::fallback::{default_fallback_roots, scan_directories_fallback};
use indexer_core::ipc::{read_frame, ServiceMessage, PIPE_NAME};
use indexer_core::ArenaIndex;
use std::fs::File;
use std::io::BufReader;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tracing::{info, warn};

const RECONNECT_POLL_INTERVAL: Duration = Duration::from_secs(10);
const SLEEP_SLICE: Duration = Duration::from_millis(500);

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

/// Spawns a background thread that connects to `ntfs-service` via Named Pipe.
/// If the service is unavailable, it immediately loads any cached snapshot and runs
/// the multi-threaded fallback scanner, then periodically retries connecting so starting
/// `ntfs-service` later upgrades the session to `NtfsLive` automatically.
pub fn start_index_sync(
    shared_index: Arc<RwLock<ArenaIndex>>,
    status: Arc<RwLock<IndexStatus>>,
    index_version: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
    ctx: eframe::egui::Context,
) {
    std::thread::spawn(move || {
        // 1. Try connecting immediately to the privileged NTFS service Named Pipe
        if try_pipe_session(&shared_index, &status, &index_version, &shutdown, &ctx)
            && shutdown.load(Ordering::Relaxed)
        {
            return;
        }

        // 2. Fallback: load cached snapshot for instant startup, then refresh in background
        if !shutdown.load(Ordering::Relaxed) {
            if let Some(snap) = snapshot_path() {
                if snap.exists() {
                    match ArenaIndex::load_snapshot(&snap) {
                        Ok(cached) => {
                            let count = cached.live_count;
                            *shared_index.write().unwrap_or_else(|e| e.into_inner()) = cached;
                            *status.write().unwrap_or_else(|e| e.into_inner()) =
                                IndexStatus::Fallback(count);
                            index_version.fetch_add(1, Ordering::Relaxed);
                            ctx.request_repaint();
                        }
                        Err(e) => {
                            warn!("Ignoring incompatible or corrupted snapshot cache: {e}");
                        }
                    }
                }
            }
        }

        if !shutdown.load(Ordering::Relaxed) {
            let roots = default_fallback_roots();
            let fresh = scan_directories_fallback(&roots, &shutdown);
            // Never overwrite cache or replace index with a cancelled partial scan.
            if !shutdown.load(Ordering::Relaxed) {
                let count = fresh.live_count;
                if let Some(snap) = snapshot_path() {
                    if let Err(e) = fresh.save_snapshot(&snap) {
                        warn!("Failed to persist fallback snapshot: {e}");
                    }
                }
                *shared_index.write().unwrap_or_else(|e| e.into_inner()) = fresh;
                *status.write().unwrap_or_else(|e| e.into_inner()) = IndexStatus::Fallback(count);
                index_version.fetch_add(1, Ordering::Relaxed);
                ctx.request_repaint();
            }
        }

        // 3. Periodically retry connecting to `ntfs-service` in case it is started/restarted later
        while !shutdown.load(Ordering::Relaxed) {
            let mut waited = Duration::ZERO;
            while waited < RECONNECT_POLL_INTERVAL {
                if shutdown.load(Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(SLEEP_SLICE);
                waited += SLEEP_SLICE;
            }

            if try_pipe_session(&shared_index, &status, &index_version, &shutdown, &ctx) {
                // Pipe connected and later disconnected; keep existing index usable while retrying
                let count = shared_index
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .live_count;
                *status.write().unwrap_or_else(|e| e.into_inner()) = IndexStatus::Fallback(count);
                ctx.request_repaint();
            }
        }
    });
}

fn try_pipe_session(
    shared_index: &Arc<RwLock<ArenaIndex>>,
    status: &Arc<RwLock<IndexStatus>>,
    index_version: &Arc<AtomicU64>,
    shutdown: &Arc<AtomicBool>,
    ctx: &eframe::egui::Context,
) -> bool {
    let Ok(pipe) = File::open(PIPE_NAME) else {
        return false;
    };

    info!("Connected to NTFS service pipe: {PIPE_NAME}");
    let mut reader = BufReader::with_capacity(256 * 1024, pipe);

    while !shutdown.load(Ordering::Relaxed) {
        match read_frame(&mut reader) {
            Ok(ServiceMessage::FullSnapshot(idx)) => {
                let count = idx.live_count;
                *shared_index.write().unwrap_or_else(|e| e.into_inner()) = idx;
                *status.write().unwrap_or_else(|e| e.into_inner()) = IndexStatus::NtfsLive(count);
                index_version.fetch_add(1, Ordering::Relaxed);
                ctx.request_repaint();
            }
            Ok(ServiceMessage::DeltaBatch(deltas)) => {
                let mut guard = shared_index.write().unwrap_or_else(|e| e.into_inner());
                guard.apply_deltas(&deltas);
                let count = guard.live_count;
                drop(guard);
                *status.write().unwrap_or_else(|e| e.into_inner()) = IndexStatus::NtfsLive(count);
                index_version.fetch_add(1, Ordering::Relaxed);
                ctx.request_repaint();
            }
            Ok(ServiceMessage::Heartbeat) => {}
            Err(e) => {
                warn!("NTFS service pipe disconnected: {e:?}");
                break;
            }
        }
    }

    true
}
