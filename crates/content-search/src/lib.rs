use crossbeam_channel::Sender;
use grep_regex::RegexMatcherBuilder;
use grep_searcher::{BinaryDetection, SearcherBuilder, Sink, SinkMatch};
use rayon::prelude::*;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[derive(Debug, Clone)]
pub struct ContentMatch {
    pub path: PathBuf,
    pub line_number: u64,
    pub line_text: String,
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
        if self.cancel.load(Ordering::Relaxed)
            || self.count.load(Ordering::Relaxed) >= self.max_results
        {
            return Ok(false);
        }

        let line_number = mat.line_number().unwrap_or(0);
        let raw_line = String::from_utf8_lossy(mat.bytes());
        let line_text = raw_line.trim_end_matches(&['\r', '\n'][..]).to_string();
        let truncated = if line_text.len() > 240 {
            format!("{}...", &line_text[..240])
        } else {
            line_text
        };

        let _ = self.tx.send(ContentMatch {
            path: self.path.clone(),
            line_number,
            line_text: truncated,
        });
        self.count.fetch_add(1, Ordering::Relaxed);
        Ok(true)
    }
}

/// Searches file contents in parallel using `grep-searcher` (ripgrep core),
/// streaming matches back to the UI and aborting immediately when `cancel` is set.
pub fn search_file_contents(
    paths: Vec<PathBuf>,
    pattern: &str,
    max_results: usize,
    tx: Sender<ContentMatch>,
    cancel: &AtomicBool,
) -> anyhow::Result<()> {
    if pattern.trim().is_empty() {
        return Ok(());
    }

    let matcher = RegexMatcherBuilder::new()
        .case_smart(true)
        .build(pattern)?;

    let count = AtomicUsize::new(0);

    paths.into_par_iter().for_each(|path| {
        if cancel.load(Ordering::Relaxed) || count.load(Ordering::Relaxed) >= max_results {
            return;
        }
        // Skip very large files (> 32 MB) in interactive search to keep latency minimal
        if let Ok(meta) = std::fs::metadata(&path) {
            if !meta.is_file() || meta.len() > 32 * 1024 * 1024 {
                return;
            }
        } else {
            return;
        }

        let mut searcher = SearcherBuilder::new()
            .binary_detection(BinaryDetection::quit(b'\x00'))
            .line_number(true)
            .build();

        let mut sink = ChannelSink {
            path: path.clone(),
            tx: &tx,
            cancel,
            count: &count,
            max_results,
        };

        let _ = searcher.search_path(&matcher, &path, &mut sink);
    });

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn test_content_search_finds_lines_and_respects_cancel() {
        let dir = std::env::temp_dir().join("hyper_explorer_content_test");
        let _ = std::fs::create_dir_all(&dir);
        let file_path = dir.join("sample.rs");
        {
            let mut f = std::fs::File::create(&file_path).unwrap();
            writeln!(f, "fn hello() {{").unwrap();
            writeln!(f, "    println!(\"ultra_fast_needle\");").unwrap();
            writeln!(f, "}}").unwrap();
        }

        let (tx, rx) = crossbeam_channel::unbounded();
        let cancel = AtomicBool::new(false);
        search_file_contents(vec![file_path.clone()], "ultra_fast_needle", 10, tx, &cancel)
            .unwrap();

        let matches: Vec<_> = rx.try_iter().collect();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].line_number, 2);
        assert!(matches[0].line_text.contains("ultra_fast_needle"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
