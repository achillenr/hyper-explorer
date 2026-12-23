use indexer_core::search_index;
use indexer_core::store::{ArenaIndex, EntryInput, FLAG_IS_DIR};
use std::sync::atomic::AtomicBool;
use std::time::Instant;

#[test]
fn test_search_one_million_entries_latency() {
    let mut index = ArenaIndex::with_capacity(1_000_005);
    let vol = index.add_volume("C:\\");
    let root = index.insert_entry(EntryInput {
        volume_idx: vol,
        file_ref: 1,
        parent_idx: u32::MAX,
        name: "Projects",
        flags: FLAG_IS_DIR,
        size: 0,
        modified: 1_700_000_000,
    });

    for i in 2..1_000_002u64 {
        let name = if i % 50_000 == 0 {
            format!("hyper_secret_report_{i}.rs")
        } else {
            format!("document_asset_file_{i}.txt")
        };
        index.insert_entry(EntryInput {
            volume_idx: vol,
            file_ref: i,
            parent_idx: root,
            name: &name,
            flags: 0,
            size: (i % 100_000) * 1024,
            modified: 1_700_000_000,
        });
    }

    assert_eq!(index.live_count, 1_000_001);

    // Verify compact RAM footprint for 1M entries (< 120 MiB total across records, arena & map).
    let records_bytes = index.records.len() * std::mem::size_of::<indexer_core::FileEntry>();
    let arena_bytes = index.names_arena.len();
    let approx_map_bytes = index.ref_to_idx.len() * 24;
    let total_mib = (records_bytes + arena_bytes + approx_map_bytes) as f64 / (1024.0 * 1024.0);
    println!(
        "1M index memory footprint: {:.1} MiB (records: {:.1} MiB, arena: {:.1} MiB)",
        total_mib,
        records_bytes as f64 / (1024.0 * 1024.0),
        arena_bytes as f64 / (1024.0 * 1024.0)
    );
    assert!(
        total_mib < 120.0,
        "1M entries footprint {total_mib:.1} MiB exceeded 120 MiB budget"
    );

    let cancel = AtomicBool::new(false);
    let t0 = Instant::now();
    let results = search_index(&index, "hyper_secret ext:rs", 200, &cancel);
    let elapsed = t0.elapsed();

    println!(
        "Searched 1,000,001 entries in {:?}, found {} matches",
        elapsed,
        results.len()
    );
    assert_eq!(results.len(), 20);
    // Even in debug mode, should be fast; in release mode, < 10ms.
    assert!(elapsed.as_secs_f64() < 2.0);

    // Unranked broad filter query should short-circuit rapidly via atomic cap.
    let t1 = Instant::now();
    let broad = search_index(&index, "ext:txt", 100, &cancel);
    assert_eq!(broad.len(), 100);
    assert!(t1.elapsed().as_secs_f64() < 1.0);
}
