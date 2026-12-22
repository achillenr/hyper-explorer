use indexer_core::store::{ArenaIndex, FLAG_IS_DIR};
use indexer_core::search_index;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

#[test]
fn test_search_one_million_entries_latency() {
    let mut index = ArenaIndex::new();
    let vol = index.add_volume("C:\\");
    let root = index.insert_entry(vol, 1, u32::MAX, "Projects", FLAG_IS_DIR, 0, 1_700_000_000);

    for i in 2..1_000_002u64 {
        let name = if i % 50_000 == 0 {
            format!("hyper_secret_report_{i}.rs")
        } else {
            format!("document_asset_file_{i}.txt")
        };
        index.insert_entry(vol, i, root, &name, 0, (i % 100_000) * 1024, 1_700_000_000);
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
}
