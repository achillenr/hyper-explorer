use anyhow::Result;
use indexer_core::ipc::{IndexDelta, ServiceMessage, PIPE_NAME};
use indexer_core::ntfs::{enumerate_ntfs_drives, poll_usn_journal, scan_volume_mft, UsnEvent};
use indexer_core::ArenaIndex;
use std::ffi::OsString;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tracing::{error, info};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{FlushFileBuffers, WriteFile, PIPE_ACCESS_OUTBOUND};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
    PIPE_WAIT,
};
use windows_service::service::{
    ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::{define_windows_service, service_dispatcher};

const SERVICE_NAME: &str = "HyperExplorerNTFS";

define_windows_service!(ffi_service_main, service_main);

fn main() -> Result<()> {
    tracing_subscriber::fmt::init();

    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--console") {
        info!("Starting HyperExplorer NTFS Service in console mode...");
        let running = Arc::new(AtomicBool::new(true));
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
                running_ctrl.store(false, Ordering::SeqCst);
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
    let mut index = ArenaIndex::new();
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
    let (delta_tx, delta_rx) = std::sync::mpsc::channel::<Vec<IndexDelta>>();

    // Background USN Journal watcher thread
    let watcher_index = shared_index.clone();
    let watcher_running = running.clone();
    std::thread::spawn(move || {
        while watcher_running.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(250));
            let mut cursors = {
                let guard = watcher_index.read().unwrap();
                guard.usn_cursors.clone()
            };

            let mut deltas = Vec::new();
            for (drive, next_usn, journal_id) in &mut cursors {
                if let Ok((updated_usn, events)) = poll_usn_journal(drive, *journal_id, *next_usn) {
                    if updated_usn != *next_usn {
                        *next_usn = updated_usn;
                        for ev in events {
                            match ev {
                                UsnEvent::CreateOrUpdate {
                                    file_ref,
                                    parent_ref,
                                    name,
                                    flags,
                                } => {
                                    deltas.push(IndexDelta::Upsert {
                                        volume: drive.clone(),
                                        file_ref,
                                        parent_ref,
                                        name,
                                        flags,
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
            }

            if !deltas.is_empty() {
                {
                    let mut guard = watcher_index.write().unwrap();
                    guard.usn_cursors = cursors;
                    for d in &deltas {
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
                                    .get(&(vol_idx, *parent_ref))
                                    .copied()
                                    .unwrap_or(u32::MAX);
                                guard.insert_entry(
                                    vol_idx,
                                    *file_ref,
                                    parent_idx,
                                    name,
                                    *flags,
                                    0,
                                    0,
                                );
                            }
                            IndexDelta::Delete { volume, file_ref } => {
                                let vol_idx = guard.add_volume(volume);
                                guard.remove_by_ref(vol_idx, *file_ref);
                            }
                        }
                    }
                }
                let _ = delta_tx.send(deltas);
            }
        }
    });

    // Named Pipe server loop
    let wide_pipe: Vec<u16> = std::ffi::OsStr::new(PIPE_NAME)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    use std::os::windows::ffi::OsStrExt;

    while running.load(Ordering::Relaxed) {
        let pipe = unsafe {
            CreateNamedPipeW(
                PCWSTR(wide_pipe.as_ptr()),
                PIPE_ACCESS_OUTBOUND,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                4,
                1024 * 1024,
                64 * 1024,
                0,
                None,
            )
        };

        if pipe == INVALID_HANDLE_VALUE {
            std::thread::sleep(Duration::from_secs(1));
            continue;
        }

        let connected = unsafe { ConnectNamedPipe(pipe, None) }.is_ok();
        if connected {
            // Send full snapshot
            let snapshot_bytes = {
                let guard = shared_index.read().unwrap();
                bincode::serialize(&ServiceMessage::FullSnapshot(guard.clone()))
            };
            if let Ok(payload) = snapshot_bytes {
                let _ = write_framed(pipe, &payload);
            }

            // Stream delta batches until client disconnects
            while running.load(Ordering::Relaxed) {
                match delta_rx.recv_timeout(Duration::from_secs(2)) {
                    Ok(batch) => {
                        if let Ok(payload) = bincode::serialize(&ServiceMessage::DeltaBatch(batch)) {
                            if write_framed(pipe, &payload).is_err() {
                                break;
                            }
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        if let Ok(payload) = bincode::serialize(&ServiceMessage::Heartbeat) {
                            if write_framed(pipe, &payload).is_err() {
                                break;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }

            unsafe {
                let _ = DisconnectNamedPipe(pipe);
            }
        }

        unsafe {
            let _ = CloseHandle(pipe);
        }
    }

    Ok(())
}

fn write_framed(handle: HANDLE, payload: &[u8]) -> Result<()> {
    let len_bytes = (payload.len() as u32).to_le_bytes();
    write_all(handle, &len_bytes)?;
    write_all(handle, payload)?;
    unsafe {
        let _ = FlushFileBuffers(handle);
    }
    Ok(())
}

fn write_all(handle: HANDLE, mut data: &[u8]) -> Result<()> {
    while !data.is_empty() {
        let mut written = 0u32;
        unsafe { WriteFile(handle, Some(data), Some(&mut written), None) }?;
        if written == 0 {
            anyhow::bail!("Zero bytes written to pipe");
        }
        data = &data[written as usize..];
    }
    Ok(())
}
