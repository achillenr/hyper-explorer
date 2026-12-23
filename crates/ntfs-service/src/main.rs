use anyhow::{Context, Result};
use crossbeam_channel::{bounded, RecvTimeoutError, Sender, TrySendError};
use indexer_core::ipc::{encode_frame, IndexDelta, MetaUpdate, ServiceMessageRef, PIPE_NAME};
use indexer_core::ntfs::{
    enumerate_ntfs_drives, poll_usn_journal, scan_volume_mft, UsnEvent, UsnPollOutcome,
};
use indexer_core::ArenaIndex;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant, UNIX_EPOCH};
use tracing::{error, info, warn};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, LocalFree, BOOL, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, HANDLE, HLOCAL,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::{
    WriteFile, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_OUTBOUND,
};
use windows::Win32::System::Console::SetConsoleCtrlHandler;
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_service::service::{
    ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::{define_windows_service, service_dispatcher};

const SERVICE_NAME: &str = "HyperExplorerNTFS";
/// Explicit DACL: SYSTEM and Administrators have full access; local Authenticated Users
/// receive read-only access so non-elevated `explorer-app` can read the index while remote
/// or unprivileged processes cannot write or tamper with the pipe.
const PIPE_SDDL: &str = "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GR;;;AU)";
const CLIENT_QUEUE_CAPACITY: usize = 256;
/// Upper bound on concurrent IPC clients to prevent local thread/memory exhaustion DoS.
const MAX_CONCURRENT_CLIENTS: usize = 16;
/// Maximum time allowed for a client to drain a single framed write before disconnection.
const PIPE_WRITE_TIMEOUT: Duration = Duration::from_secs(15);
const ENRICH_BATCH_SIZE: usize = 2_048;
const HOTPLUG_CHECK_INTERVAL: Duration = Duration::from_secs(15);

static CONSOLE_RUNNING: OnceLock<Arc<AtomicBool>> = OnceLock::new();

define_windows_service!(ffi_service_main, service_main);

/// RAII wrapper for kernel HANDLEs (events, pipes) guaranteeing `CloseHandle` on drop.
struct OwnedHandle(HANDLE);

impl OwnedHandle {
    #[inline]
    fn raw(&self) -> HANDLE {
        self.0
    }
}

// SAFETY: Windows kernel HANDLEs are safe to transfer across threads once exclusively owned.
unsafe impl Send for OwnedHandle {}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// RAII guard for a connected Named Pipe that disconnects before closing its handle.
struct ConnectedPipe(OwnedHandle);

impl ConnectedPipe {
    #[inline]
    fn raw(&self) -> HANDLE {
        self.0.raw()
    }
}

impl Drop for ConnectedPipe {
    fn drop(&mut self) {
        unsafe {
            let _ = DisconnectNamedPipe(self.0.raw());
        }
    }
}

struct ActiveClientGuard(Arc<AtomicUsize>);

impl Drop for ActiveClientGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

unsafe extern "system" fn console_ctrl_handler(_ctrl_type: u32) -> BOOL {
    if let Some(flag) = CONSOLE_RUNNING.get() {
        flag.store(false, Ordering::Release);
    }
    BOOL(1)
}

struct PipeSecurity {
    sd: PSECURITY_DESCRIPTOR,
}

impl PipeSecurity {
    fn new() -> Result<Self> {
        let wide_sddl: Vec<u16> = std::ffi::OsStr::new(PIPE_SDDL)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut sd = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(wide_sddl.as_ptr()),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
        }
        .context("Failed to build Named Pipe SDDL security descriptor")?;
        Ok(Self { sd })
    }

    fn as_attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.sd.0,
            bInheritHandle: false.into(),
        }
    }
}

impl Drop for PipeSecurity {
    fn drop(&mut self) {
        if !self.sd.0.is_null() {
            unsafe {
                let _ = LocalFree(HLOCAL(self.sd.0));
            }
        }
    }
}

type ClientList = Arc<Mutex<Vec<(u64, Sender<Arc<Vec<u8>>>)>>>;

fn broadcast_frame(clients: &ClientList, frame: Arc<Vec<u8>>) {
    let mut guard = clients.lock().unwrap_or_else(|e| e.into_inner());
    guard.retain(|(_, tx)| match tx.try_send(frame.clone()) {
        Ok(()) => true,
        Err(TrySendError::Full(_)) => {
            warn!("Dropping slow IPC client whose delta queue filled up");
            false
        }
        Err(TrySendError::Disconnected(_)) => false,
    });
}

fn has_connected_clients(clients: &ClientList) -> bool {
    !clients.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
}

fn main() -> Result<()> {
    tracing_subscriber::fmt::init();

    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--console") {
        info!("Starting HyperExplorer NTFS Service in console mode (press Ctrl+C to stop)...");
        let running = Arc::new(AtomicBool::new(true));
        let _ = CONSOLE_RUNNING.set(running.clone());
        unsafe {
            let _ = SetConsoleCtrlHandler(Some(console_ctrl_handler), true);
        }
        run_service_loop(running)?;
        return Ok(());
    }

    service_dispatcher::start(SERVICE_NAME, ffi_service_main)?;
    Ok(())
}

fn service_main(_arguments: Vec<OsString>) {
    let running = Arc::new(AtomicBool::new(true));
    let running_ctrl = running.clone();

    let status_handle =
        service_control_handler::register(SERVICE_NAME, move |control_event| match control_event {
            ServiceControl::Stop | ServiceControl::Shutdown => {
                running_ctrl.store(false, Ordering::Release);
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        });

    let Ok(status_handle) = status_handle else {
        return;
    };

    let _ = status_handle.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::Running,
        controls_accepted: ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 0,
        wait_hint: Duration::default(),
        process_id: None,
    });

    if let Err(e) = run_service_loop(running) {
        error!("Service loop failed: {e:?}");
    }

    let _ = status_handle.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::Stopped,
        controls_accepted: ServiceControlAccept::empty(),
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 0,
        wait_hint: Duration::default(),
        process_id: None,
    });
}

fn run_service_loop(running: Arc<AtomicBool>) -> Result<()> {
    let mut index = ArenaIndex::with_capacity(250_000);
    let drives = enumerate_ntfs_drives();
    info!("Detected NTFS drives: {:?}", drives);

    for drive in &drives {
        if let Err(e) = scan_volume_mft(drive, &mut index) {
            error!("MFT scan failed for {drive}: {e:?}");
        } else {
            info!("Scanned {drive} (total entries: {})", index.live_count);
        }
    }

    let shared_index = Arc::new(RwLock::new(index));
    let clients: ClientList = Arc::new(Mutex::new(Vec::new()));
    let active_clients = Arc::new(AtomicUsize::new(0));
    let enrich_reset = Arc::new(AtomicBool::new(false));

    // Background USN Journal watcher thread
    let watcher_index = shared_index.clone();
    let watcher_clients = clients.clone();
    let watcher_running = running.clone();
    let watcher_enrich_reset = enrich_reset.clone();
    let watcher_handle = std::thread::spawn(move || {
        run_usn_watcher(
            watcher_index,
            watcher_clients,
            watcher_running,
            watcher_enrich_reset,
        );
    });

    // Background progressive metadata enricher (populates MFT file sizes & exact mtimes
    // without slowing initial startup, streaming compact MetaBatch updates to UI clients)
    let enricher_index = shared_index.clone();
    let enricher_clients = clients.clone();
    let enricher_running = running.clone();
    let enricher_handle = std::thread::spawn(move || {
        run_metadata_enricher(
            enricher_index,
            enricher_clients,
            enricher_running,
            enrich_reset,
        );
    });

    // Hardened Named Pipe server loop (multi-client + OVERLAPPED clean shutdown)
    let pipe_security = PipeSecurity::new()?;
    let wide_pipe: Vec<u16> = std::ffi::OsStr::new(PIPE_NAME)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let connect_event = OwnedHandle(
        unsafe { CreateEventW(None, true, false, None) }
            .context("Failed to create connect event")?,
    );

    let mut is_first_instance = true;
    let mut next_client_id: u64 = 1;
    while running.load(Ordering::Acquire) {
        if active_clients.load(Ordering::Acquire) >= MAX_CONCURRENT_CLIENTS {
            std::thread::sleep(Duration::from_millis(200));
            continue;
        }

        let mut open_mode = PIPE_ACCESS_OUTBOUND | FILE_FLAG_OVERLAPPED;
        if is_first_instance {
            // Prevents pipe squatting / MitM by refusing to attach to a pre-existing rogue pipe.
            open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }
        let sa = pipe_security.as_attributes();
        let raw_pipe = unsafe {
            CreateNamedPipeW(
                PCWSTR(wide_pipe.as_ptr()),
                open_mode,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                1024 * 1024,
                64 * 1024,
                0,
                Some(&sa),
            )
        };

        if raw_pipe == INVALID_HANDLE_VALUE {
            if is_first_instance {
                error!(
                    "Failed to create first instance of {PIPE_NAME} (possible pipe squatting or duplicate service)"
                );
            }
            std::thread::sleep(Duration::from_secs(1));
            continue;
        }
        is_first_instance = false;
        let pipe = OwnedHandle(raw_pipe);

        match wait_for_pipe_client(pipe.raw(), connect_event.raw(), &running) {
            Ok(true) => {
                let prev = active_clients.fetch_add(1, Ordering::AcqRel);
                if prev >= MAX_CONCURRENT_CLIENTS {
                    active_clients.fetch_sub(1, Ordering::AcqRel);
                    warn!(
                        "Max concurrent IPC clients ({MAX_CONCURRENT_CLIENTS}) reached; rejecting connection"
                    );
                    let _connected = ConnectedPipe(pipe);
                    continue;
                }
                let client_id = next_client_id;
                next_client_id = next_client_id.wrapping_add(1);
                let connected = ConnectedPipe(pipe);
                let slot_guard = ActiveClientGuard(active_clients.clone());
                let client_index = shared_index.clone();
                let client_list = clients.clone();
                let client_running = running.clone();
                std::thread::spawn(move || {
                    let _slot = slot_guard;
                    handle_client(
                        client_id,
                        connected,
                        client_index,
                        client_list,
                        client_running,
                    );
                });
            }
            Ok(false) => {
                break;
            }
            Err(e) => {
                warn!("ConnectNamedPipe error: {e:?}");
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }

    let _ = watcher_handle.join();
    let _ = enricher_handle.join();
    Ok(())
}

/// Low-priority background worker that progressively populates exact file sizes and
/// timestamps for MFT entries (`FSCTL_ENUM_USN_DATA` does not carry file sizes).
/// Uses `symlink_metadata` so symlinks and OneDrive cloud placeholders are never hydrated.
fn run_metadata_enricher(
    shared_index: Arc<RwLock<ArenaIndex>>,
    clients: ClientList,
    running: Arc<AtomicBool>,
    enrich_reset: Arc<AtomicBool>,
) {
    let mut cursor: usize = 0;
    let mut enriched_total: usize = 0;
    let mut seen_refs: HashSet<(u16, u64)> = HashSet::with_capacity(ENRICH_BATCH_SIZE);

    while running.load(Ordering::Acquire) {
        if enrich_reset.swap(false, Ordering::AcqRel) {
            cursor = 0;
            enriched_total = 0;
        }

        let batch: Vec<(u16, u64, String)> = {
            let guard = shared_index.read().unwrap_or_else(|e| e.into_inner());
            let total = guard.records.len();
            if cursor >= total {
                drop(guard);
                if enriched_total > 0 {
                    info!(
                        "Background MFT metadata enrichment pass complete ({enriched_total} files updated)"
                    );
                    enriched_total = 0;
                }
                // Idle cleanly until a volume rescan or compaction requests a fresh pass.
                std::thread::sleep(Duration::from_millis(500));
                continue;
            }
            seen_refs.clear();
            let mut out = Vec::with_capacity(ENRICH_BATCH_SIZE);
            while cursor < total && out.len() < ENRICH_BATCH_SIZE {
                let idx = cursor;
                cursor += 1;
                let rec = &guard.records[idx];
                if rec.is_tombstone() || rec.is_dir() || rec.size > 0 {
                    continue;
                }
                if seen_refs.insert((rec.volume_idx, rec.file_ref)) {
                    let full_path = guard.full_path_of(idx as u32);
                    if !full_path.is_empty() {
                        out.push((rec.volume_idx, rec.file_ref, full_path));
                    }
                }
            }
            out
        };

        if batch.is_empty() {
            continue;
        }

        let mut updates = Vec::with_capacity(batch.len());
        for (volume_idx, file_ref, path) in batch {
            if !running.load(Ordering::Acquire) {
                return;
            }
            if let Ok(meta) = std::fs::symlink_metadata(&path) {
                if meta.is_file() {
                    let size = meta.len();
                    let modified = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    if size > 0 || modified > 0 {
                        updates.push(MetaUpdate {
                            volume_idx,
                            file_ref,
                            size,
                            modified,
                        });
                    }
                }
            }
        }

        if !updates.is_empty() {
            enriched_total += updates.len();
            {
                let mut guard = shared_index.write().unwrap_or_else(|e| e.into_inner());
                guard.apply_meta_batch(&updates);
            }
            if has_connected_clients(&clients) {
                if let Ok(frame) = encode_frame(&ServiceMessageRef::MetaBatch(&updates)) {
                    broadcast_frame(&clients, Arc::new(frame));
                }
            }
        }

        // Stay gentle on disk I/O so interactive user workloads remain unaffected.
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn run_usn_watcher(
    shared_index: Arc<RwLock<ArenaIndex>>,
    clients: ClientList,
    running: Arc<AtomicBool>,
    enrich_reset: Arc<AtomicBool>,
) {
    let mut error_backoff: HashMap<String, Instant> = HashMap::new();
    let mut last_hotplug_check = Instant::now();

    while running.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(250));
        if !running.load(Ordering::Acquire) {
            break;
        }

        // Periodically detect hot-plugged or unmounted NTFS volumes (e.g. external USB SSDs).
        if last_hotplug_check.elapsed() >= HOTPLUG_CHECK_INTERVAL {
            last_hotplug_check = Instant::now();
            handle_volume_hotplug(&shared_index, &clients, &enrich_reset);
        }

        let mut cursors = {
            let guard = shared_index.read().unwrap_or_else(|e| e.into_inner());
            guard.usn_cursors.clone()
        };

        let mut cursors_changed = false;
        let mut invalidated_drives: Vec<String> = Vec::new();
        let mut deltas: Vec<IndexDelta> = Vec::new();
        let now = Instant::now();

        for (drive, next_usn, journal_id) in &mut cursors {
            if let Some(&retry_after) = error_backoff.get(drive) {
                if now < retry_after {
                    continue;
                }
            }
            match poll_usn_journal(drive, *journal_id, *next_usn) {
                Ok(UsnPollOutcome::Events {
                    next_usn: updated_usn,
                    events,
                }) => {
                    error_backoff.remove(drive);
                    if updated_usn != *next_usn {
                        *next_usn = updated_usn;
                        cursors_changed = true;
                        for ev in events {
                            match ev {
                                UsnEvent::CreateOrUpdate {
                                    file_ref,
                                    parent_ref,
                                    name,
                                    flags,
                                    modified,
                                    is_hard_link,
                                } => {
                                    deltas.push(IndexDelta::Upsert {
                                        volume: drive.clone(),
                                        file_ref,
                                        parent_ref,
                                        name,
                                        flags,
                                        size: 0,
                                        modified,
                                        is_hard_link,
                                    });
                                }
                                UsnEvent::Delete { file_ref } => {
                                    deltas.push(IndexDelta::Delete {
                                        volume: drive.clone(),
                                        file_ref,
                                    });
                                }
                            }
                        }
                    }
                }
                Ok(UsnPollOutcome::JournalInvalidated) => {
                    error_backoff.remove(drive);
                    warn!("USN journal invalidated on {drive}; scheduling full volume rescan");
                    invalidated_drives.push(drive.clone());
                }
                Err(e) => {
                    warn!("USN poll error on {drive} (backing off 5s): {e:?}");
                    error_backoff.insert(drive.clone(), now + Duration::from_secs(5));
                }
            }
        }

        if !invalidated_drives.is_empty() {
            let mut guard = shared_index.write().unwrap_or_else(|e| e.into_inner());
            for drive in &invalidated_drives {
                let vol_idx = guard.add_volume(drive.as_str());
                guard.tombstone_volume(vol_idx);
                if let Err(e) = scan_volume_mft(drive, &mut guard) {
                    error!("Volume rescan failed for {drive}: {e:?}");
                } else {
                    info!("Rescanned volume {drive} (live: {})", guard.live_count);
                }
            }
            if guard.needs_compaction() {
                guard.compact();
            }
            // Trigger a fresh metadata enrichment pass for newly rescanned volume entries.
            enrich_reset.store(true, Ordering::Release);
            if has_connected_clients(&clients) {
                if let Ok(frame) = encode_frame(&ServiceMessageRef::FullSnapshot(&guard)) {
                    drop(guard);
                    broadcast_frame(&clients, Arc::new(frame));
                }
            }
            continue;
        }

        if cursors_changed || !deltas.is_empty() {
            let mut guard = shared_index.write().unwrap_or_else(|e| e.into_inner());
            if cursors_changed {
                guard.usn_cursors = cursors;
            }

            if !deltas.is_empty() {
                // Step 1: Apply structural deltas under write lock and collect paths to stat.
                let paths_to_stat: Vec<(usize, u16, u64, String)> = {
                    let mut paths = Vec::new();
                    guard.apply_deltas(&deltas);
                    for (delta_i, d) in deltas.iter().enumerate() {
                        if let IndexDelta::Upsert {
                            volume,
                            file_ref,
                            flags,
                            ..
                        } = d
                        {
                            if (*flags & indexer_core::FLAG_IS_DIR) == 0 {
                                let vol_idx = guard.add_volume(volume.as_str());
                                if let Some(&idx) = guard.ref_to_idx.get(&(vol_idx, *file_ref)) {
                                    let full_path = guard.full_path_of(idx);
                                    if !full_path.is_empty() {
                                        paths.push((delta_i, vol_idx, *file_ref, full_path));
                                    }
                                }
                            }
                        }
                    }
                    paths
                };
                // Release write lock BEFORE performing disk syscalls so readers never stall.
                drop(guard);

                // Step 2: Stat changed files without holding any RwLock.
                // If a `USN_REASON_HARD_LINK_CHANGE` path no longer exists on disk, that specific
                // link was unlinked while other hard links survive -> convert to `DeleteLink`.
                let mut meta_updates: Vec<(usize, u16, u64, u64, i64)> = Vec::new();
                let mut unlinked_hard_links: Vec<(usize, u16, u64, u64, String)> = Vec::new();
                for (delta_i, vol_idx, file_ref, full_path) in paths_to_stat {
                    if !running.load(Ordering::Acquire) {
                        return;
                    }
                    match std::fs::symlink_metadata(&full_path) {
                        Ok(meta) if meta.is_file() => {
                            let real_size = meta.len();
                            let real_mtime = meta
                                .modified()
                                .ok()
                                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                                .map(|dur| dur.as_secs() as i64)
                                .unwrap_or(0);
                            meta_updates.push((delta_i, vol_idx, file_ref, real_size, real_mtime));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            if let IndexDelta::Upsert {
                                parent_ref,
                                name,
                                is_hard_link: true,
                                ..
                            } = &deltas[delta_i]
                            {
                                unlinked_hard_links.push((
                                    delta_i,
                                    vol_idx,
                                    file_ref,
                                    *parent_ref,
                                    name.clone(),
                                ));
                            }
                        }
                        _ => {}
                    }
                }

                // Step 3: Briefly re-acquire write lock to apply enriched sizes, remove unlinked
                // hard links, and compact if needed.
                {
                    let mut guard = shared_index.write().unwrap_or_else(|e| e.into_inner());
                    for (delta_i, vol_idx, file_ref, parent_ref, name) in unlinked_hard_links {
                        let parent_idx = guard
                            .ref_to_idx
                            .get(&(vol_idx, parent_ref))
                            .copied()
                            .unwrap_or(u32::MAX);
                        guard.remove_link(vol_idx, file_ref, parent_idx, &name);
                        if let IndexDelta::Upsert { volume, .. } = &deltas[delta_i] {
                            let vol_name = volume.clone();
                            deltas[delta_i] = IndexDelta::DeleteLink {
                                volume: vol_name,
                                file_ref,
                                parent_ref,
                                name,
                            };
                        }
                    }
                    for (delta_i, vol_idx, file_ref, real_size, real_mtime) in meta_updates {
                        if let IndexDelta::Upsert { size, modified, .. } = &mut deltas[delta_i] {
                            *size = real_size;
                            if real_mtime > 0 {
                                *modified = real_mtime;
                            }
                        }
                        guard.update_meta_by_ref(vol_idx, file_ref, real_size, real_mtime);
                    }

                    if guard.needs_compaction() {
                        info!(
                            "Compacting ArenaIndex (records: {}, live: {})",
                            guard.records.len(),
                            guard.live_count
                        );
                        guard.compact();
                        enrich_reset.store(true, Ordering::Release);
                    }
                }

                if has_connected_clients(&clients) {
                    if let Ok(frame) = encode_frame(&ServiceMessageRef::DeltaBatch(&deltas)) {
                        broadcast_frame(&clients, Arc::new(frame));
                    }
                }
            }
        }
    }
}

fn handle_volume_hotplug(
    shared_index: &Arc<RwLock<ArenaIndex>>,
    clients: &ClientList,
    enrich_reset: &Arc<AtomicBool>,
) {
    let current_drives = enumerate_ntfs_drives();
    let tracked: Vec<String> = {
        let guard = shared_index.read().unwrap_or_else(|e| e.into_inner());
        guard
            .usn_cursors
            .iter()
            .map(|(d, _, _)| d.clone())
            .collect()
    };

    let added: Vec<String> = current_drives
        .iter()
        .filter(|d| !tracked.iter().any(|t| t.eq_ignore_ascii_case(d)))
        .cloned()
        .collect();
    let removed: Vec<String> = tracked
        .iter()
        .filter(|t| !current_drives.iter().any(|d| d.eq_ignore_ascii_case(t)))
        .cloned()
        .collect();

    if added.is_empty() && removed.is_empty() {
        return;
    }

    let mut guard = shared_index.write().unwrap_or_else(|e| e.into_inner());
    for drive in &removed {
        info!("NTFS volume unmounted: {drive}; removing entries");
        let vol_idx = guard.add_volume(drive.as_str());
        guard.tombstone_volume(vol_idx);
        guard
            .usn_cursors
            .retain(|(d, _, _)| !d.eq_ignore_ascii_case(drive));
    }
    for drive in &added {
        info!("New NTFS volume detected: {drive}; scanning MFT");
        if let Err(e) = scan_volume_mft(drive, &mut guard) {
            warn!("Hot-plug MFT scan failed for {drive}: {e:?}");
        }
    }
    if guard.needs_compaction() {
        guard.compact();
    }
    if !added.is_empty() {
        enrich_reset.store(true, Ordering::Release);
    }
    if has_connected_clients(clients) {
        if let Ok(frame) = encode_frame(&ServiceMessageRef::FullSnapshot(&guard)) {
            drop(guard);
            broadcast_frame(clients, Arc::new(frame));
        }
    }
}

fn wait_for_pipe_client(pipe: HANDLE, event: HANDLE, running: &AtomicBool) -> Result<bool> {
    unsafe { ResetEvent(event) }?;
    let mut overlapped = OVERLAPPED {
        hEvent: event,
        ..Default::default()
    };

    match unsafe { ConnectNamedPipe(pipe, Some(&mut overlapped)) } {
        Ok(()) => return Ok(true),
        Err(err) => {
            let hr = err.code();
            if hr == ERROR_PIPE_CONNECTED.to_hresult() {
                return Ok(true);
            }
            if hr != ERROR_IO_PENDING.to_hresult() {
                return Err(err.into());
            }
        }
    }

    loop {
        if !running.load(Ordering::Acquire) {
            unsafe {
                let _ = CancelIoEx(pipe, Some(&overlapped));
            }
            return Ok(false);
        }
        let wait = unsafe { WaitForSingleObject(event, 250) };
        if wait == WAIT_OBJECT_0 {
            let mut transferred = 0u32;
            unsafe { GetOverlappedResult(pipe, &overlapped, &mut transferred, false) }?;
            return Ok(true);
        } else if wait != WAIT_TIMEOUT {
            unsafe {
                let _ = CancelIoEx(pipe, Some(&overlapped));
            }
            anyhow::bail!("WaitForSingleObject failed while awaiting pipe client");
        }
    }
}

fn handle_client(
    client_id: u64,
    pipe: ConnectedPipe,
    shared_index: Arc<RwLock<ArenaIndex>>,
    clients: ClientList,
    running: Arc<AtomicBool>,
) {
    let Ok(raw_event) = (unsafe { CreateEventW(None, true, false, None) }) else {
        return;
    };
    let write_event = OwnedHandle(raw_event);

    // Register client channel BEFORE taking the snapshot so no deltas occurring during
    // serialization are lost, and no pre-snapshot historical backlog ever builds up.
    let (tx, rx) = bounded::<Arc<Vec<u8>>>(CLIENT_QUEUE_CAPACITY);
    {
        let mut list = clients.lock().unwrap_or_else(|e| e.into_inner());
        list.push((client_id, tx));
    }

    // Zero-clone snapshot serialization under read lock.
    let snapshot_frame = {
        let guard = shared_index.read().unwrap_or_else(|e| e.into_inner());
        encode_frame(&ServiceMessageRef::FullSnapshot(&guard))
    };

    let heartbeat_frame = encode_frame(&ServiceMessageRef::Heartbeat).ok();

    if let Ok(frame) = snapshot_frame {
        if write_all_overlapped(pipe.raw(), write_event.raw(), &frame, &running).is_ok() {
            while running.load(Ordering::Acquire) {
                match rx.recv_timeout(Duration::from_secs(2)) {
                    Ok(batch_frame) => {
                        if write_all_overlapped(
                            pipe.raw(),
                            write_event.raw(),
                            &batch_frame,
                            &running,
                        )
                        .is_err()
                        {
                            break;
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        if let Some(ref hb) = heartbeat_frame {
                            if write_all_overlapped(pipe.raw(), write_event.raw(), hb, &running)
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        }
    }

    {
        let mut list = clients.lock().unwrap_or_else(|e| e.into_inner());
        list.retain(|(id, _)| *id != client_id);
    }
}

fn write_all_overlapped(
    handle: HANDLE,
    event: HANDLE,
    mut data: &[u8],
    running: &AtomicBool,
) -> Result<()> {
    let deadline = Instant::now() + PIPE_WRITE_TIMEOUT;
    while !data.is_empty() {
        unsafe { ResetEvent(event) }?;
        let mut overlapped = OVERLAPPED {
            hEvent: event,
            ..Default::default()
        };
        let mut written = 0u32;

        let res = unsafe {
            WriteFile(
                handle,
                Some(data),
                Some(&mut written),
                Some(&mut overlapped),
            )
        };
        match res {
            Ok(()) => {}
            Err(err) if err.code() == ERROR_IO_PENDING.to_hresult() => loop {
                if !running.load(Ordering::Acquire) {
                    unsafe {
                        let _ = CancelIoEx(handle, Some(&overlapped));
                    }
                    anyhow::bail!("Service stopping during pipe write");
                }
                if Instant::now() >= deadline {
                    unsafe {
                        let _ = CancelIoEx(handle, Some(&overlapped));
                    }
                    anyhow::bail!("IPC client write timed out (stalled client)");
                }
                let wait = unsafe { WaitForSingleObject(event, 250) };
                if wait == WAIT_OBJECT_0 {
                    unsafe { GetOverlappedResult(handle, &overlapped, &mut written, false) }?;
                    break;
                } else if wait != WAIT_TIMEOUT {
                    unsafe {
                        let _ = CancelIoEx(handle, Some(&overlapped));
                    }
                    anyhow::bail!("WaitForSingleObject failed during pipe write");
                }
            },
            Err(err) => return Err(err.into()),
        }

        if written == 0 {
            anyhow::bail!("Zero bytes written to pipe");
        }
        data = &data[written as usize..];
    }

    // Do NOT call `FlushFileBuffers` on a server Named Pipe: it blocks synchronously
    // until the client drains every byte, bypassing `PIPE_WRITE_TIMEOUT` and stalling shutdown.
    Ok(())
}
