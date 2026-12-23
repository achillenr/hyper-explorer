use crossbeam_channel::Sender;
use grep_regex::RegexMatcherBuilder;
use grep_searcher::{BinaryDetection, SearcherBuilder, Sink, SinkMatch};
use rayon::prelude::*;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const MAX_SNIPPET_BYTES: usize = 240;
const MAX_SEARCHABLE_FILE_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct ContentMatch {
    pub path: PathBuf,
    pub line_number: u64,
    pub line_text: String,
}

/// Truncates a UTF-8 string to at most `max_bytes` bytes without splitting a multi-byte char.
fn truncate_utf8_with_ellipsis(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &s[..end])
}

struct ChannelSink<'a> {
    path: PathBuf,
    tx: &'a Sender<ContentMatch>,
    cancel: &'a AtomicBool,
    count: &'a AtomicUsize,
    max_results: usize,
}

impl<'a> Sink for ChannelSink<'a> {
    type Error = std::io::Error;

    fn matched(
        &mut self,
        _searcher: &grep_searcher::Searcher,
        mat: &SinkMatch<'_>,
    ) -> Result<bool, Self::Error> {
        if self.cancel.load(Ordering::Relaxed) {
            return Ok(false);
        }

        // Atomically reserve a result slot before allocating or sending to avoid
        // overshooting `max_results` across parallel Rayon workers.
        let slot = self.count.fetch_add(1, Ordering::Relaxed);
        if slot >= self.max_results {
            return Ok(false);
        }

        let line_number = mat.line_number().unwrap_or(0);
        let raw_line = String::from_utf8_lossy(mat.bytes());
        let line_text = raw_line.trim_end_matches(&['\r', '\n'][..]);
        let truncated = truncate_utf8_with_ellipsis(line_text, MAX_SNIPPET_BYTES);

        if self
            .tx
            .send(ContentMatch {
                path: self.path.clone(),
                line_number,
                line_text: truncated,
            })
            .is_err()
        {
            return Ok(false);
        }

        Ok(slot + 1 < self.max_results)
    }
}

/// Searches file contents in parallel using `grep-searcher` (ripgrep core),
/// streaming matches back to the UI and aborting immediately when `cancel` is set.
///
/// If `pattern` is not a valid regex (e.g. `fn(arg)` or `C:\path`), this falls back
/// transparently to a case-smart literal search instead of failing silently.
pub fn search_file_contents(
    paths: Vec<PathBuf>,
    pattern: &str,
    max_results: usize,
    tx: Sender<ContentMatch>,
    cancel: &AtomicBool,
) -> anyhow::Result<()> {
    if pattern.trim().is_empty() || max_results == 0 || paths.is_empty() {
        return Ok(());
    }

    let matcher = RegexMatcherBuilder::new()
        .case_smart(true)
        .size_limit(10 * 1024 * 1024)
        .build(pattern)
        .or_else(|_| {
            RegexMatcherBuilder::new()
                .case_smart(true)
                .fixed_strings(true)
                .build(pattern)
        })?;

    let count = AtomicUsize::new(0);

    paths.into_par_iter().for_each_init(
        || {
            SearcherBuilder::new()
                .binary_detection(BinaryDetection::quit(b'\x00'))
                .line_number(true)
                .build()
        },
        |searcher, path| {
            if cancel.load(Ordering::Relaxed) || count.load(Ordering::Relaxed) >= max_results {
                return;
            }
            // Use symlink_metadata to avoid following symlinks into huge/network targets.
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                return;
            };
            if !meta.is_file() || meta.len() > MAX_SEARCHABLE_FILE_BYTES {
                return;
            }

            let mut sink = ChannelSink {
                path: path.clone(),
                tx: &tx,
                cancel,
                count: &count,
                max_results,
            };

            let _ = searcher.search_path(&matcher, &path, &mut sink);
        },
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "hyper_explorer_content_test_{label}_{}_{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_content_search_finds_lines_and_respects_cancel() {
        let dir = unique_temp_dir("basic");
        let file_path = dir.join("sample.rs");
        {
            let mut f = std::fs::File::create(&file_path).unwrap();
            writeln!(f, "fn hello() {{").unwrap();
            writeln!(f, "    println!(\"ultra_fast_needle\");").unwrap();
            writeln!(f, "}}").unwrap();
        }

        let (tx, rx) = crossbeam_channel::unbounded();
        let cancel = AtomicBool::new(false);
        search_file_contents(vec![file_path], "ultra_fast_needle", 10, tx, &cancel).unwrap();

        let matches: Vec<_> = rx.try_iter().collect();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].line_number, 2);
        assert!(matches[0].line_text.contains("ultra_fast_needle"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_utf8_long_line_truncation_does_not_panic() {
        let dir = unique_temp_dir("utf8");
        let file_path = dir.join("accents.txt");
        // 239 ASCII bytes followed by a 2-byte UTF-8 char ('é') so byte 240 splits the char.
        let line = format!("{}ééé_needle_fin", "a".repeat(239));
        std::fs::write(&file_path, format!("{line}\n")).unwrap();

        let (tx, rx) = crossbeam_channel::unbounded();
        let cancel = AtomicBool::new(false);
        search_file_contents(vec![file_path], "needle", 10, tx, &cancel).unwrap();

        let matches: Vec<_> = rx.try_iter().collect();
        assert_eq!(matches.len(), 1);
        assert!(matches[0].line_text.ends_with("..."));
        assert!(matches[0].line_text.len() <= MAX_SNIPPET_BYTES + 3);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_invalid_regex_falls_back_to_literal() {
        let dir = unique_temp_dir("literal");
        let file_path = dir.join("code.rs");
        std::fs::write(&file_path, "let x = call_fn(unclosed_paren;\n").unwrap();

        let (tx, rx) = crossbeam_channel::unbounded();
        let cancel = AtomicBool::new(false);
        search_file_contents(vec![file_path], "call_fn(", 10, tx, &cancel).unwrap();

        let matches: Vec<_> = rx.try_iter().collect();
        assert_eq!(matches.len(), 1);
        assert!(matches[0].line_text.contains("call_fn("));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_exact_max_results_cap_in_parallel() {
        let dir = unique_temp_dir("cap");
        let mut paths = Vec::new();
        for i in 0..20 {
            let p = dir.join(format!("f{i}.txt"));
            std::fs::write(&p, "match_me\nmatch_me\nmatch_me\n").unwrap();
            paths.push(p);
        }

        let (tx, rx) = crossbeam_channel::unbounded();
        let cancel = AtomicBool::new(false);
        search_file_contents(paths, "match_me", 7, tx, &cancel).unwrap();

        let matches: Vec<_> = rx.try_iter().collect();
        assert_eq!(matches.len(), 7);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_cancel_stops_immediately() {
        let dir = unique_temp_dir("cancel");
        let file_path = dir.join("sample.txt");
        std::fs::write(&file_path, "needle\n").unwrap();

        let (tx, rx) = crossbeam_channel::unbounded();
        let cancel = AtomicBool::new(true);
        search_file_contents(vec![file_path], "needle", 10, tx, &cancel).unwrap();

        assert_eq!(rx.try_iter().count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_pathological_regex_falls_back_without_oom() {
        let dir = unique_temp_dir("pathological");
        let file_path = dir.join("sample.txt");
        std::fs::write(&file_path, "a{9999999} literal match\n").unwrap();

        let (tx, rx) = crossbeam_channel::unbounded();
        let cancel = AtomicBool::new(false);
        search_file_contents(vec![file_path], "a{9999999}", 10, tx, &cancel).unwrap();

        let matches: Vec<_> = rx.try_iter().collect();
        assert_eq!(matches.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
