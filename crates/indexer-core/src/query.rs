use crate::store::ArenaIndex;
use chrono::{Duration, Utc};
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use rayon::prelude::*;
use regex::Regex;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, Clone)]
pub struct SearchResult {
    pub idx: u32,
    pub score: u32,
}

#[derive(Debug, Default)]
pub struct ParsedQuery {
    pub terms: Vec<String>,
    pub ext_hashes: Vec<(u16, String)>,
    pub min_size: Option<u64>,
    pub max_size: Option<u64>,
    pub modified_after: Option<i64>,
    pub only_dirs: bool,
    pub only_files: bool,
    pub regex: Option<Regex>,
}

impl ParsedQuery {
    pub fn parse(raw: &str) -> Self {
        let mut q = ParsedQuery::default();
        for token in raw.split_whitespace() {
            if let Some(exts) = token.strip_prefix("ext:") {
                for ext in exts.split(';').filter(|e| !e.is_empty()) {
                    let clean = ext.trim_start_matches('.').to_ascii_lowercase();
                    let hash = ArenaIndex::compute_ext_hash(&format!("a.{clean}"), false);
                    q.ext_hashes.push((hash, clean));
                }
            } else if let Some(sz) = token.strip_prefix("size:") {
                if let Some(gt) = sz.strip_prefix('>') {
                    q.min_size = parse_size(gt);
                } else if let Some(lt) = sz.strip_prefix('<') {
                    q.max_size = parse_size(lt);
                }
            } else if let Some(dm) = token.strip_prefix("dm:") {
                q.modified_after = parse_date_filter(dm);
            } else if token.eq_ignore_ascii_case("type:dir")
                || token.eq_ignore_ascii_case("type:folder")
            {
                q.only_dirs = true;
            } else if token.eq_ignore_ascii_case("type:file") {
                q.only_files = true;
            } else if token.starts_with('/') && token.ends_with('/') && token.len() > 2 {
                let pat = &token[1..token.len() - 1];
                if let Ok(re) = Regex::new(&format!("(?i){pat}")) {
                    q.regex = Some(re);
                }
            } else {
                q.terms.push(token.to_string());
            }
        }
        q
    }

    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
            && self.ext_hashes.is_empty()
            && self.min_size.is_none()
            && self.max_size.is_none()
            && self.modified_after.is_none()
            && !self.only_dirs
            && !self.only_files
            && self.regex.is_none()
    }
}

fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim().to_ascii_lowercase();
    let (num_part, mult) = if let Some(n) = s.strip_suffix("gb") {
        (n, 1024 * 1024 * 1024)
    } else if let Some(n) = s.strip_suffix("mb") {
        (n, 1024 * 1024)
    } else if let Some(n) = s.strip_suffix("kb") {
        (n, 1024)
    } else if let Some(n) = s.strip_suffix('b') {
        (n, 1)
    } else {
        (s.as_str(), 1)
    };
    num_part.trim().parse::<u64>().ok().map(|v| v * mult)
}

fn parse_date_filter(s: &str) -> Option<i64> {
    let now = Utc::now();
    match s.to_ascii_lowercase().as_str() {
        "today" => Some((now - Duration::days(1)).timestamp()),
        "week" | "7d" => Some((now - Duration::days(7)).timestamp()),
        "month" | "30d" => Some((now - Duration::days(30)).timestamp()),
        _ => None,
    }
}

/// Parallel, cancellable search across millions of records in < 10ms.
pub fn search_index(
    index: &ArenaIndex,
    raw_query: &str,
    max_results: usize,
    cancel: &AtomicBool,
) -> Vec<SearchResult> {
    let parsed = ParsedQuery::parse(raw_query);
    if parsed.is_empty() {
        let mut results = Vec::with_capacity(max_results.min(index.records.len()));
        for (i, rec) in index.records.iter().enumerate() {
            if rec.is_tombstone() {
                continue;
            }
            results.push(SearchResult {
                idx: i as u32,
                score: 0,
            });
            if results.len() >= max_results {
                break;
            }
        }
        return results;
    }

    let combined_term = parsed.terms.join(" ");
    let has_terms = !combined_term.is_empty();
    let pattern = if has_terms {
        Some(Pattern::parse(
            &combined_term,
            CaseMatching::Ignore,
            Normalization::Smart,
        ))
    } else {
        None
    };

    const CHUNK_SIZE: usize = 8192;
    let total = index.records.len();
    let num_chunks = total.div_ceil(CHUNK_SIZE);

    let mut all_matches: Vec<SearchResult> = (0..num_chunks)
        .into_par_iter()
        .flat_map_iter(|chunk_id| {
            if cancel.load(Ordering::Relaxed) {
                return Vec::new();
            }
            let start = chunk_id * CHUNK_SIZE;
            let end = (start + CHUNK_SIZE).min(total);
            let mut local = Vec::new();
            let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
            let mut buf = Vec::new();

            for i in start..end {
                if (i & 1023) == 0 && cancel.load(Ordering::Relaxed) {
                    break;
                }
                let rec = &index.records[i];
                if rec.is_tombstone() {
                    continue;
                }
                if parsed.only_dirs && !rec.is_dir() {
                    continue;
                }
                if parsed.only_files && rec.is_dir() {
                    continue;
                }
                if let Some(min_sz) = parsed.min_size {
                    if rec.size < min_sz {
                        continue;
                    }
                }
                if let Some(max_sz) = parsed.max_size {
                    if rec.size > max_sz {
                        continue;
                    }
                }
                if let Some(mod_after) = parsed.modified_after {
                    if rec.modified < mod_after {
                        continue;
                    }
                }
                if !parsed.ext_hashes.is_empty() {
                    let hash_match = parsed.ext_hashes.iter().any(|(h, _)| *h == rec.ext_hash);
                    if !hash_match {
                        continue;
                    }
                    let actual_ext = index.ext_of(i as u32);
                    if !parsed
                        .ext_hashes
                        .iter()
                        .any(|(_, ext)| actual_ext.eq_ignore_ascii_case(ext))
                    {
                        continue;
                    }
                }

                let name = index.name_of(i as u32);
                if let Some(ref re) = parsed.regex {
                    if !re.is_match(name) {
                        continue;
                    }
                }

                let mut score = 100u32;
                if let Some(ref pat) = pattern {
                    let haystack = Utf32Str::new(name, &mut buf);
                    let Some(fuzzy_score) = pat.score(haystack, &mut matcher) else {
                        continue;
                    };
                    score = fuzzy_score;
                    if name.eq_ignore_ascii_case(&combined_term) {
                        score += 10_000;
                    } else if name
                        .to_ascii_lowercase()
                        .starts_with(&combined_term.to_ascii_lowercase())
                    {
                        score += 2_000;
                    }
                }

                local.push(SearchResult {
                    idx: i as u32,
                    score,
                });
            }
            local
        })
        .collect();

    if cancel.load(Ordering::Relaxed) {
        return Vec::new();
    }

    if all_matches.len() > max_results {
        all_matches.select_nth_unstable_by(max_results, |a, b| b.score.cmp(&a.score));
        all_matches.truncate(max_results);
    }
    all_matches.sort_unstable_by(|a, b| b.score.cmp(&a.score));
    all_matches
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::FLAG_IS_DIR;

    #[test]
    fn test_search_filters_and_fuzzy() {
        let mut idx = ArenaIndex::new();
        let vol = idx.add_volume("C:\\");
        let dir = idx.insert_entry(vol, 1, u32::MAX, "src", FLAG_IS_DIR, 0, 1000);
        idx.insert_entry(vol, 2, dir, "main.rs", 0, 2048, 1000);
        idx.insert_entry(vol, 3, dir, "Cargo.toml", 0, 512, 1000);
        idx.insert_entry(vol, 4, dir, "big_video.mp4", 0, 50 * 1024 * 1024, 1000);

        let cancel = AtomicBool::new(false);

        let res = search_index(&idx, "main ext:rs", 50, &cancel);
        assert_eq!(res.len(), 1);
        assert_eq!(idx.name_of(res[0].idx), "main.rs");

        let big = search_index(&idx, "size:>10mb", 50, &cancel);
        assert_eq!(big.len(), 1);
        assert_eq!(idx.name_of(big[0].idx), "big_video.mp4");

        let dirs = search_index(&idx, "type:dir", 50, &cancel);
        assert_eq!(dirs.len(), 1);
        assert_eq!(idx.name_of(dirs[0].idx), "src");
    }
}
