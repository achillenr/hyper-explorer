use anyhow::{bail, Result};
use directories::ProjectDirs;
use indexer_core::fallback::{default_fallback_roots, scan_directories_fallback};
use indexer_core::ipc::{read_frame, ServiceMessage, PIPE_NAME};
use indexer_core::ArenaIndex;
use std::fs::File;
use std::io::BufReader;
use std::os::windows::io::AsRawHandle;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tracing::{info, warn};
use windows::Win32::Foundation::{LocalFree, ERROR_SUCCESS, HANDLE, HLOCAL};
use windows::Win32::Security::Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT};
use windows::Win32::Security::{
    CreateWellKnownSid, EqualSid, WinBuiltinAdministratorsSid, WinLocalSystemSid,
    OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, WELL_KNOWN_SID_TYPE,
};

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

struct OwnedSd(PSECURITY_DESCRIPTOR);

impl Drop for OwnedSd {
    fn drop(&mut self) {
        if !self.0 .0.is_null() {
            unsafe {
                let _ = LocalFree(HLOCAL(self.0 .0));
            }
        }
    }
}

fn sid_matches_well_known(owner: PSID, kind: WELL_KNOWN_SID_TYPE) -> bool {
    let mut sid_buf = [0u8; 68];
    let mut sid_len = sid_buf.len() as u32;
    let well_known = PSID(sid_buf.as_mut_ptr() as *mut _);
    unsafe {
        CreateWellKnownSid(kind, None, well_known, &mut sid_len).is_ok()
            && EqualSid(owner, well_known).is_ok()
    }
}

/// Verifies that the Named Pipe kernel object is owned by `LOCAL SYSTEM` or
/// `BUILTIN\Administrators` before trusting any serialized index frames from it,
/// defending against local non-privileged pipe squatting / MitM attacks.
fn verify_pipe_server_is_privileged(pipe: &File) -> Result<()> {
    let handle = HANDLE(pipe.as_raw_handle());
    let mut owner_sid = PSID::default();
    let mut raw_sd = PSECURITY_DESCRIPTOR::default();

    let err = unsafe {
        GetSecurityInfo(
            handle,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner_sid),
            None,
            None,
            None,
            Some(&mut raw_sd),
        )
    };
    let _sd_guard = OwnedSd(raw_sd);

    if err != ERROR_SUCCESS {
        bail!("GetSecurityInfo failed on Named Pipe (code {})", err.0);
    }
    if owner_sid.0.is_null() {
        bail!("Named Pipe has no owner SID");
    }

    if sid_matches_well_known(owner_sid, WinLocalSystemSid)
        || sid_matches_well_known(owner_sid, WinBuiltinAdministratorsSid)
    {
        return Ok(());
    }

    bail!("Refusing untrusted Named Pipe server (owner is neither SYSTEM nor Administrators)")
}

/// Spawns a background thread that connects to `ntfs-service` via Named Pipe.
/// If the service is unavailable, it immediately loads any cached snapshot and runs
/// the multi-threaded fallback scanner, then periodically retries connecting so starting
/// `ntfs-service` later upgrades the session to `NtfsLive` automatically.
pub fn start_index_sync(
    shared_index: Arc<RwLock<ArenaIndex>>,
    status: Arc<RwLock<IndexStatus>>,
    index_version: Arc<AtomicU64>,
    meta_version: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
    ctx: eframe::egui::Context,
) {
    std::thread::spawn(move || {
        // 1. Try connecting immediately to the privileged NTFS service Named Pipe
        if try_pipe_session(
            &shared_index,
            &status,
            &index_version,
            &meta_version,
            &shutdown,
            &ctx,
        ) && shutdown.load(Ordering::Acquire)
        {
            return;
        }

        // 2. Fallback: load cached snapshot for instant startup, then refresh in background
        if !shutdown.load(Ordering::Acquire) {
            if let Some(snap) = snapshot_path() {
                if snap.exists() {
                    match ArenaIndex::load_snapshot(&snap) {
                        Ok(cached) => {
                            let count = cached.live_count;
                            *shared_index.write().unwrap_or_else(|e| e.into_inner()) = cached;
                            *status.write().unwrap_or_else(|e| e.into_inner()) =
                                IndexStatus::Fallback(count);
                            index_version.fetch_add(1, Ordering::Release);
                            ctx.request_repaint();
                        }
                        Err(e) => {
                            warn!("Ignoring incompatible or corrupted snapshot cache: {e}");
                        }
                    }
                }
            }
        }

        if !shutdown.load(Ordering::Acquire) {
            let roots = default_fallback_roots();
            let fresh = scan_directories_fallback(&roots, &shutdown);
            // Never overwrite cache or replace index with a cancelled partial scan.
            if !shutdown.load(Ordering::Acquire) {
                let count = fresh.live_count;
                if let Some(snap) = snapshot_path() {
                    if let Err(e) = fresh.save_snapshot(&snap) {
                        warn!("Failed to persist fallback snapshot: {e}");
                    }
                }
                *shared_index.write().unwrap_or_else(|e| e.into_inner()) = fresh;
                *status.write().unwrap_or_else(|e| e.into_inner()) = IndexStatus::Fallback(count);
                index_version.fetch_add(1, Ordering::Release);
                ctx.request_repaint();
            }
        }

        // 3. Periodically retry connecting to `ntfs-service` in case it is started/restarted later
        while !shutdown.load(Ordering::Acquire) {
            let mut waited = Duration::ZERO;
            while waited < RECONNECT_POLL_INTERVAL {
                if shutdown.load(Ordering::Acquire) {
                    return;
                }
                std::thread::sleep(SLEEP_SLICE);
                waited += SLEEP_SLICE;
            }

            if try_pipe_session(
                &shared_index,
                &status,
                &index_version,
                &meta_version,
                &shutdown,
                &ctx,
            ) {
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
    meta_version: &Arc<AtomicU64>,
    shutdown: &Arc<AtomicBool>,
    ctx: &eframe::egui::Context,
) -> bool {
    let Ok(pipe) = File::open(PIPE_NAME) else {
        return false;
    };

    if let Err(e) = verify_pipe_server_is_privileged(&pipe) {
        warn!("{e}");
        return false;
    }

    info!("Connected to verified NTFS service pipe: {PIPE_NAME}");
    let mut reader = BufReader::with_capacity(256 * 1024, pipe);

    while !shutdown.load(Ordering::Acquire) {
        match read_frame(&mut reader) {
            Ok(ServiceMessage::FullSnapshot(idx)) => {
                let count = idx.live_count;
                *shared_index.write().unwrap_or_else(|e| e.into_inner()) = idx;
                *status.write().unwrap_or_else(|e| e.into_inner()) = IndexStatus::NtfsLive(count);
                index_version.fetch_add(1, Ordering::Release);
                ctx.request_repaint();
            }
            Ok(ServiceMessage::DeltaBatch(deltas)) => {
                let mut guard = shared_index.write().unwrap_or_else(|e| e.into_inner());
                guard.apply_deltas(&deltas);
                let count = guard.live_count;
                drop(guard);
                *status.write().unwrap_or_else(|e| e.into_inner()) = IndexStatus::NtfsLive(count);
                index_version.fetch_add(1, Ordering::Release);
                ctx.request_repaint();
            }
            Ok(ServiceMessage::MetaBatch(updates)) => {
                if !updates.is_empty() {
                    let mut guard = shared_index.write().unwrap_or_else(|e| e.into_inner());
                    guard.apply_meta_batch(&updates);
                    drop(guard);
                    // Bump `meta_version` instead of `index_version` so streaming size enrichment
                    // does not cancel active filename searches or trigger directory reloads every 20ms.
                    meta_version.fetch_add(1, Ordering::Release);
                }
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
