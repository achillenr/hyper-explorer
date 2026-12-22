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
