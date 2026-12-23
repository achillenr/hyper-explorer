use crate::store::ArenaIndex;
use chrono::{Duration, NaiveDate, Utc};
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use rayon::prelude::*;
use regex::{Regex, RegexBuilder};
use std::cmp::Reverse;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[derive(Debug, Clone)]
pub struct SearchResult {
    pub idx: u32,
    pub score: u32,
}

#[derive(Debug, Default)]
pub struct ParsedQuery {
    pub terms: Vec<String>,
    pub ext_hashes: Vec<(u16, String)>,
    pub path_filters: Vec<String>,
    pub min_size: Option<u64>,
    pub max_size: Option<u64>,
    pub modified_after: Option<i64>,
    pub only_dirs: bool,
    pub only_files: bool,
    pub impossible: bool,
    pub regexes: Vec<Regex>,
}

impl ParsedQuery {
    pub fn parse(raw: &str) -> Self {
        let mut q = ParsedQuery::default();
        for token in tokenize_query(raw) {
            if let Some(exts) = strip_prefix_ignore_ascii_case(&token, "ext:") {
                for ext in exts
                    .split([';', ','])
                    .map(str::trim)
                    .filter(|e| !e.is_empty())
                {
                    let clean = ext.trim_start_matches('.').to_ascii_lowercase();
                    if !clean.is_empty() {
                        let hash = ArenaIndex::compute_ext_hash(&format!("a.{clean}"), false);
                        q.ext_hashes.push((hash, clean));
                    }
                }
            } else if let Some(sz) = strip_prefix_ignore_ascii_case(&token, "size:") {
                if let Some(gte) = sz.strip_prefix(">=") {
                    if let Some(v) = parse_size(gte) {
                        q.min_size = Some(q.min_size.map_or(v, |cur| cur.max(v)));
                    }
                } else if let Some(lte) = sz.strip_prefix("<=") {
                    if let Some(v) = parse_size(lte) {
                        q.max_size = Some(q.max_size.map_or(v, |cur| cur.min(v)));
                    }
                } else if let Some(gt) = sz.strip_prefix('>') {
                    if let Some(v) = parse_size(gt) {
                        if let Some(bound) = v.checked_add(1) {
                            q.min_size = Some(q.min_size.map_or(bound, |cur| cur.max(bound)));
                        } else {
                            q.impossible = true;
                        }
                    }
                } else if let Some(lt) = sz.strip_prefix('<') {
                    if let Some(v) = parse_size(lt) {
                        if let Some(bound) = v.checked_sub(1) {
                            q.max_size = Some(q.max_size.map_or(bound, |cur| cur.min(bound)));
                        } else {
                            // `size:<0` can never match any file size (u64 >= 0).
                            q.impossible = true;
                        }
                    }
                } else if let Some(v) = parse_size(sz) {
                    q.min_size = Some(q.min_size.map_or(v, |cur| cur.max(v)));
                }
            } else if let Some(dm) = strip_prefix_ignore_ascii_case(&token, "dm:") {
                if let Some(ts) = parse_date_filter(dm) {
                    q.modified_after = Some(q.modified_after.map_or(ts, |cur| cur.max(ts)));
                }
            } else if let Some(path_sub) = strip_prefix_ignore_ascii_case(&token, "path:") {
                if !path_sub.is_empty() {
                    // Use full Unicode lowercase so non-ASCII folders like "Téléchargements" match.
                    q.path_filters.push(path_sub.to_lowercase());
                }
            } else if token.eq_ignore_ascii_case("type:dir")
                || token.eq_ignore_ascii_case("type:folder")
            {
                q.only_dirs = true;
            } else if token.eq_ignore_ascii_case("type:file") {
                q.only_files = true;
            } else if token.starts_with('/') && token.ends_with('/') && token.len() > 2 {
                let pat = &token[1..token.len() - 1];
                if let Ok(re) = RegexBuilder::new(pat)
                    .case_insensitive(true)
                    .size_limit(10 * 1024 * 1024)
                    .build()
                {
                    q.regexes.push(re);
                } else {
                    // Fall back to literal term if regex is incomplete or exceeds memory limit.
                    q.terms.push(pat.to_string());
                }
            } else {
                q.terms.push(token);
            }
        }
        q
    }

    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
            && self.ext_hashes.is_empty()
            && self.path_filters.is_empty()
            && self.min_size.is_none()
            && self.max_size.is_none()
            && self.modified_after.is_none()
            && !self.only_dirs
            && !self.only_files
            && self.regexes.is_empty()
    }

    pub fn is_contradictory(&self) -> bool {
        if self.impossible || (self.only_dirs && self.only_files) {
            return true;
        }
        if let (Some(min_sz), Some(max_sz)) = (self.min_size, self.max_size) {
            if min_sz > max_sz {
                return true;
            }
        }
        false
    }
}

/// Splits a query string on whitespace while preserving `"quoted phrases"`.
fn tokenize_query(raw: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;

    for ch in raw.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
            }
            c if c.is_whitespace() && !in_quotes => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

#[inline]
fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.as_bytes().get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix.as_bytes()) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

/// Parses sizes like `10mb`, `1.5gb`, `500ko`, `100m`, `1024b` with overflow protection.
fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim().to_ascii_lowercase();
    if s.is_empty() {
        return None;
    }

    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;
    const TB: u64 = GB * 1024;

    let (num_part, mult) = if let Some(n) = s.strip_suffix("tb").or_else(|| s.strip_suffix("to")) {
        (n, TB)
    } else if let Some(n) = s.strip_suffix("gb").or_else(|| s.strip_suffix("go")) {
        (n, GB)
    } else if let Some(n) = s.strip_suffix("mb").or_else(|| s.strip_suffix("mo")) {
        (n, MB)
    } else if let Some(n) = s.strip_suffix("kb").or_else(|| s.strip_suffix("ko")) {
        (n, KB)
    } else if let Some(n) = s.strip_suffix('t') {
        (n, TB)
    } else if let Some(n) = s.strip_suffix('g') {
        (n, GB)
    } else if let Some(n) = s.strip_suffix('m') {
        (n, MB)
    } else if let Some(n) = s.strip_suffix('k') {
        (n, KB)
    } else if let Some(n) = s.strip_suffix('b').or_else(|| s.strip_suffix('o')) {
        (n, 1)
    } else {
        (s.as_str(), 1)
    };

    let num_part = num_part.trim();
    if let Ok(v) = num_part.parse::<u64>() {
        return v.checked_mul(mult);
    }
    if let Ok(f) = num_part.parse::<f64>() {
        if f.is_finite() && f >= 0.0 {
            let scaled = f * (mult as f64);
            if scaled.is_finite() && scaled <= (u64::MAX as f64) {
                return Some(scaled.round() as u64);
            }
        }
    }
    None
}

fn parse_date_filter(s: &str) -> Option<i64> {
    let now = Utc::now();
    let lower = s.trim().to_ascii_lowercase();
    match lower.as_str() {
        "1h" | "hour" => Some((now - Duration::hours(1)).timestamp()),
        "today" | "24h" | "1d" => Some((now - Duration::days(1)).timestamp()),
        "week" | "7d" => Some((now - Duration::days(7)).timestamp()),
        "month" | "30d" => Some((now - Duration::days(30)).timestamp()),
        "year" | "365d" => Some((now - Duration::days(365)).timestamp()),
        _ => NaiveDate::parse_from_str(&lower, "%Y-%m-%d")
            .ok()
            .and_then(|d| d.and_hms_opt(0, 0, 0))
            .map(|dt| dt.and_utc().timestamp()),
    }
}

#[inline]
fn starts_with_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    haystack
        .as_bytes()
        .get(..needle.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(needle.as_bytes()))
}

#[inline]
fn contains_ignore_ascii_case(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if haystack.is_ascii() && needle_lower.is_ascii() {
        haystack
            .as_bytes()
            .windows(needle_lower.len())
            .any(|w| w.eq_ignore_ascii_case(needle_lower.as_bytes()))
    } else {
        haystack.to_lowercase().contains(needle_lower)
    }
}

/// Parallel, cancellable search across millions of records in milliseconds.
pub fn search_index(
    index: &ArenaIndex,
    raw_query: &str,
    max_results: usize,
    cancel: &AtomicBool,
) -> Vec<SearchResult> {
    if max_results == 0 || index.records.is_empty() {
        return Vec::new();
    }

    let parsed = ParsedQuery::parse(raw_query);
    if parsed.is_contradictory() {
        return Vec::new();
    }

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
    let pattern = if !combined_term.is_empty() {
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
    let unranked_found = AtomicUsize::new(0);
    let prune_threshold = max_results.saturating_mul(4).max(256);

    let mut all_matches: Vec<SearchResult> = (0..num_chunks)
        .into_par_iter()
        .flat_map_iter(|chunk_id| {
            if cancel.load(Ordering::Relaxed)
                || (pattern.is_none() && unranked_found.load(Ordering::Relaxed) >= max_results)
            {
                return Vec::new();
            }
            let start = chunk_id * CHUNK_SIZE;
            let end = (start + CHUNK_SIZE).min(total);
            let mut local = Vec::new();
            let mut matcher = pattern
                .as_ref()
                .map(|_| Matcher::new(Config::DEFAULT.match_paths()));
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
                    if !parsed.ext_hashes.iter().any(|(h, _)| *h == rec.ext_hash) {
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
                if !parsed.regexes.is_empty() && !parsed.regexes.iter().all(|re| re.is_match(name))
                {
                    continue;
                }

                let score = if let (Some(ref pat), Some(ref mut m)) = (&pattern, &mut matcher) {
                    let haystack = Utf32Str::new(name, &mut buf);
                    let Some(mut fuzzy_score) = pat.score(haystack, m) else {
                        continue;
                    };
                    if name.eq_ignore_ascii_case(&combined_term) {
                        fuzzy_score = fuzzy_score.saturating_add(10_000);
                    } else if starts_with_ignore_ascii_case(name, &combined_term) {
                        fuzzy_score = fuzzy_score.saturating_add(2_000);
                    }
                    fuzzy_score
                } else {
                    100
                };

                if !parsed.path_filters.is_empty() {
                    let full_path = index.full_path_of(i as u32);
                    if !parsed
                        .path_filters
                        .iter()
                        .all(|pf| contains_ignore_ascii_case(&full_path, pf))
                    {
                        continue;
                    }
                }

                if pattern.is_none() {
                    let slot = unranked_found.fetch_add(1, Ordering::Relaxed);
                    if slot >= max_results {
                        break;
                    }
                }

                local.push(SearchResult {
                    idx: i as u32,
                    score,
                });

                // Keep memory bounded per chunk on broad fuzzy queries (e.g. single letter).
                if pattern.is_some() && local.len() >= prune_threshold {
                    local.select_nth_unstable_by_key(max_results, |r| {
                        (
                            Reverse(r.score),
                            index.records[r.idx as usize].name_len,
                            r.idx,
                        )
                    });
                    local.truncate(max_results);
                }
            }
            local
        })
        .collect();

    if cancel.load(Ordering::Relaxed) {
        return Vec::new();
    }

    if all_matches.len() > max_results {
        all_matches.select_nth_unstable_by_key(max_results, |r| {
            (
                Reverse(r.score),
                index.records[r.idx as usize].name_len,
                r.idx,
            )
        });
        all_matches.truncate(max_results);
    }
    all_matches.sort_unstable_by_key(|r| {
        (
            Reverse(r.score),
            index.records[r.idx as usize].name_len,
            r.idx,
        )
    });
    all_matches
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{EntryInput, FLAG_IS_DIR};

    fn make_sample_index() -> ArenaIndex {
        let mut idx = ArenaIndex::new();
        let vol = idx.add_volume("C:\\");
        let dir = idx.insert_entry(EntryInput {
            volume_idx: vol,
            file_ref: 1,
            parent_idx: u32::MAX,
            name: "src",
            flags: FLAG_IS_DIR,
            size: 0,
            modified: 1_700_000_000,
        });
        idx.insert_entry(EntryInput {
            volume_idx: vol,
            file_ref: 2,
            parent_idx: dir,
            name: "main.rs",
            flags: 0,
            size: 2048,
            modified: 1_700_000_000,
        });
        idx.insert_entry(EntryInput {
            volume_idx: vol,
            file_ref: 3,
            parent_idx: dir,
            name: "Cargo.toml",
            flags: 0,
            size: 512,
            modified: 1_700_000_000,
        });
        idx.insert_entry(EntryInput {
            volume_idx: vol,
            file_ref: 4,
            parent_idx: dir,
            name: "big_video.mp4",
            flags: 0,
            size: 50 * 1024 * 1024,
            modified: 1_750_000_000,
        });
        idx.insert_entry(EntryInput {
            volume_idx: vol,
            file_ref: 5,
            parent_idx: dir,
            name: "my report 2026.pdf",
            flags: 0,
            size: 1_536 * 1024,
            modified: 1_780_000_000,
        });
        idx
    }

    #[test]
    fn test_search_filters_and_fuzzy() {
        let idx = make_sample_index();
        let cancel = AtomicBool::new(false);

        let res = search_index(&idx, "main EXT:rs", 50, &cancel);
        assert_eq!(res.len(), 1);
        assert_eq!(idx.name_of(res[0].idx), "main.rs");

        let big = search_index(&idx, "size:>10mb", 50, &cancel);
        assert_eq!(big.len(), 1);
        assert_eq!(idx.name_of(big[0].idx), "big_video.mp4");

        let decimal_sz = search_index(&idx, "size:>=1.5mo size:<=2mo", 50, &cancel);
        assert_eq!(decimal_sz.len(), 1);
        assert_eq!(idx.name_of(decimal_sz[0].idx), "my report 2026.pdf");

        let dirs = search_index(&idx, "type:dir", 50, &cancel);
        assert_eq!(dirs.len(), 1);
        assert_eq!(idx.name_of(dirs[0].idx), "src");

        let quoted = search_index(&idx, "\"my report\" path:src", 50, &cancel);
        assert_eq!(quoted.len(), 1);
        assert_eq!(idx.name_of(quoted[0].idx), "my report 2026.pdf");

        let date_filtered = search_index(&idx, "dm:2026-01-01", 50, &cancel);
        assert_eq!(date_filtered.len(), 1);
        assert_eq!(idx.name_of(date_filtered[0].idx), "my report 2026.pdf");
    }

    #[test]
    fn test_query_edge_cases_and_overflow_safety() {
        let idx = make_sample_index();
        let cancel = AtomicBool::new(false);

        // Must not overflow or panic on huge sizes
        let q = ParsedQuery::parse("size:>9999999999999999gb");
        assert!(q.min_size.is_none());

        // Contradictory filters short-circuit to empty
        assert!(search_index(&idx, "type:dir type:file", 50, &cancel).is_empty());
        assert!(search_index(&idx, "size:>100mb size:<1mb", 50, &cancel).is_empty());

        // max_results == 0 must not panic
        assert!(search_index(&idx, "main", 0, &cancel).is_empty());

        // Multiple extensions with comma separator
        let multi = search_index(&idx, "ext:rs,toml", 50, &cancel);
        assert_eq!(multi.len(), 2);

        // `size:<0` must match nothing (not 0-byte directories/files)
        assert!(search_index(&idx, "size:<0", 50, &cancel).is_empty());

        // Non-ASCII case-insensitive path filter (e.g. Téléchargements)
        let mut fr_idx = ArenaIndex::new();
        let vol = fr_idx.add_volume("C:\\");
        let dl = fr_idx.insert_entry(EntryInput {
            volume_idx: vol,
            file_ref: 1,
            parent_idx: u32::MAX,
            name: "Téléchargements",
            flags: FLAG_IS_DIR,
            size: 0,
            modified: 1_700_000_000,
        });
        fr_idx.insert_entry(EntryInput {
            volume_idx: vol,
            file_ref: 2,
            parent_idx: dl,
            name: "facture.pdf",
            flags: 0,
            size: 1024,
            modified: 1_700_000_000,
        });
        let fr_res = search_index(&fr_idx, "path:TÉLÉCHARGEMENTS ext:pdf", 50, &cancel);
        assert_eq!(fr_res.len(), 1);

        // Pathological regex must hit size_limit and fall back cleanly without OOM/panic
        let huge_re = ParsedQuery::parse("/a{9999999}/");
        assert!(huge_re.regexes.is_empty());
        assert_eq!(huge_re.terms, vec!["a{9999999}"]);
    }
}
