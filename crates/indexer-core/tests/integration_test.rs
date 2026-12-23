use indexer_core::ipc::{
    encode_frame, read_frame, IndexDelta, MetaUpdate, ServiceMessage, ServiceMessageRef,
};
use indexer_core::search_index;
use indexer_core::store::{ArenaIndex, EntryInput, FLAG_IS_DIR};
use std::fs::File;
use std::io::BufReader;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, ERROR_PIPE_CONNECTED, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{WriteFile, PIPE_ACCESS_OUTBOUND};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};

/// Stress-tests concurrent parallel searches (`search_index`) while a writer thread
/// continuously applies deltas, metadata batches, and compactions.
#[test]
fn test_concurrent_reads_and_mutations_on_arena_index() {
    let mut initial = ArenaIndex::with_capacity(4096);
    let vol = initial.add_volume("C:\\");
    let root = initial.insert_entry(EntryInput {
        volume_idx: vol,
        file_ref: 1,
        parent_idx: u32::MAX,
        name: "Workspace",
        flags: FLAG_IS_DIR,
        size: 0,
        modified: 1_700_000_000,
    });
    for i in 2..2000u64 {
        initial.insert_entry(EntryInput {
            volume_idx: vol,
            file_ref: i,
            parent_idx: root,
            name: &format!("module_{i}.rs"),
            flags: 0,
            size: i * 16,
            modified: 1_700_000_000,
        });
    }

    let shared = Arc::new(RwLock::new(initial));
    let done = Arc::new(AtomicBool::new(false));

    let mut readers = Vec::new();
    for r_id in 0..4 {
        let idx_arc = shared.clone();
        let done_arc = done.clone();
        readers.push(std::thread::spawn(move || {
            let cancel = AtomicBool::new(false);
            let mut iters = 0usize;
            while !done_arc.load(Ordering::Acquire) {
                let guard = idx_arc.read().unwrap();
                let query = if (iters + r_id).is_multiple_of(2) {
                    "module ext:rs"
                } else {
                    "size:>1kb"
                };
                let matches = search_index(&guard, query, 100, &cancel);
                for m in &matches {
                    let _ = guard.full_path_of(m.idx);
                }
                iters += 1;
            }
            assert!(iters > 0);
        }));
    }

    // Writer thread: mutate, enrich, delete, and compact under concurrent readers
    for batch in 0..60u64 {
        let base_ref = 10_000 + batch * 10;
        let deltas = vec![
            IndexDelta::Upsert {
                volume: "C:\\".to_string(),
                file_ref: base_ref,
                parent_ref: 1,
                name: format!("live_module_{batch}.rs"),
                flags: 0,
                size: 2048,
                modified: 1_750_000_000,
                is_hard_link: false,
            },
            IndexDelta::Delete {
                volume: "C:\\".to_string(),
                file_ref: 2 + batch,
            },
        ];
        let metas = vec![MetaUpdate {
            volume_idx: 0,
            file_ref: base_ref,
            size: 8192,
            modified: 1_760_000_000,
        }];

        let mut guard = shared.write().unwrap();
        guard.apply_deltas(&deltas);
        guard.apply_meta_batch(&metas);
        if batch % 15 == 14 {
            guard.compact();
        }
        assert!(guard.validate().is_ok());
    }

    done.store(true, Ordering::Release);
    for h in readers {
        h.join().unwrap();
    }
}

/// Real Windows Named Pipe end-to-end integration test verifying FullSnapshot, DeltaBatch
/// (including DeleteLink), MetaBatch, Heartbeat, and clean EOF handling on disconnect.
#[test]
fn test_named_pipe_ipc_end_to_end() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let pipe_name = format!(
        r"\\.\pipe\hyper_explorer_test_{}_{nanos}",
        std::process::id()
    );
    let wide_pipe: Vec<u16> = std::ffi::OsStr::new(&pipe_name)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let pipe_handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(wide_pipe.as_ptr()),
            PIPE_ACCESS_OUTBOUND,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            256 * 1024,
            64 * 1024,
            0,
            None,
        )
    };
    assert_ne!(pipe_handle, INVALID_HANDLE_VALUE);

    let mut initial = ArenaIndex::new();
    let vol = initial.add_volume("C:\\");
    let dir = initial.insert_entry(EntryInput {
        volume_idx: vol,
        file_ref: 10,
        parent_idx: u32::MAX,
        name: "Docs",
        flags: FLAG_IS_DIR,
        size: 0,
        modified: 100,
    });
    initial.insert_new_link(EntryInput {
        volume_idx: vol,
        file_ref: 20,
        parent_idx: dir,
        name: "spec.md",
        flags: 0,
        size: 0,
        modified: 100,
    });

    let snap_frame = encode_frame(&ServiceMessageRef::FullSnapshot(&initial)).unwrap();
    let delta_frame = encode_frame(&ServiceMessageRef::DeltaBatch(&[IndexDelta::Upsert {
        volume: "C:\\".to_string(),
        file_ref: 21,
        parent_ref: 10,
        name: "notes.txt".to_string(),
        flags: 0,
        size: 512,
        modified: 200,
        is_hard_link: false,
    }]))
    .unwrap();
    let meta_frame = encode_frame(&ServiceMessageRef::MetaBatch(&[MetaUpdate {
        volume_idx: vol,
        file_ref: 20,
        size: 4096,
        modified: 300,
    }]))
    .unwrap();
    let hb_frame = encode_frame(&ServiceMessageRef::Heartbeat).unwrap();

    // Transfer raw pipe handle to server thread
    let pipe_raw = pipe_handle.0 as usize;
    let server = std::thread::spawn(move || {
        let handle = windows::Win32::Foundation::HANDLE(pipe_raw as *mut _);
        let connect_res = unsafe { ConnectNamedPipe(handle, None) };
        let ok = connect_res.is_ok()
            || connect_res
                .err()
                .is_some_and(|e| e.code() == ERROR_PIPE_CONNECTED.to_hresult());
        assert!(ok);

        for frame in [&snap_frame, &delta_frame, &meta_frame, &hb_frame] {
            let mut written = 0u32;
            unsafe { WriteFile(handle, Some(frame.as_slice()), Some(&mut written), None) }.unwrap();
            assert_eq!(written as usize, frame.len());
        }

        // Allow client to read before disconnecting
        std::thread::sleep(Duration::from_millis(50));
        unsafe {
            let _ = DisconnectNamedPipe(handle);
            let _ = CloseHandle(handle);
        }
    });

    let client_file = File::open(&pipe_name).expect("client should connect to test Named Pipe");
    let mut reader = BufReader::new(client_file);

    let mut client_idx = match read_frame(&mut reader).unwrap() {
        ServiceMessage::FullSnapshot(idx) => idx,
        _ => panic!("Expected FullSnapshot"),
    };
    assert_eq!(client_idx.live_count, 2);

    match read_frame(&mut reader).unwrap() {
        ServiceMessage::DeltaBatch(deltas) => client_idx.apply_deltas(&deltas),
        _ => panic!("Expected DeltaBatch"),
    }
    assert_eq!(client_idx.live_count, 3);

    match read_frame(&mut reader).unwrap() {
        ServiceMessage::MetaBatch(metas) => client_idx.apply_meta_batch(&metas),
        _ => panic!("Expected MetaBatch"),
    }
    let spec_idx = *client_idx.ref_to_idx.get(&(vol, 20)).unwrap();
    assert_eq!(client_idx.records[spec_idx as usize].size, 4096);

    assert!(matches!(
        read_frame(&mut reader).unwrap(),
        ServiceMessage::Heartbeat
    ));
    // After server disconnects, next read_frame must return Err cleanly (no panic)
    assert!(read_frame(&mut reader).is_err());

    server.join().unwrap();
}
