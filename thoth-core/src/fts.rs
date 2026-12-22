//! Embedded BM25 full-text search index over local files (issue #151).
//!
//! Provides BM25-ranked search, phrase queries (`"connection refused"`),
//! boolean operators (`AND`, `OR`, `-term`), and field-scoped terms
//! (`host:prod`) over NDJSON, JSON, CSV, or plain-text/log files, with
//! optional on-disk index caching validated by file size, mtime, and
//! content fingerprint.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config_dir;

/// One document stored in the index (one line or JSON record).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FtsDocument {
    pub doc_id: usize,
    pub line_number: usize,
    pub text: String,
    pub doc_len: usize,
}

/// One ranked search hit.
#[derive(Clone, Debug, PartialEq)]
pub struct FtsHit {
    pub doc_id: usize,
    pub line_number: usize,
    pub score: f64,
    pub text: String,
}

/// Persisted file fingerprint so stale or corrupt cache entries are safely ignored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStamp {
    pub size: u64,
    pub mtime_nanos: u128,
    pub head_hash: u64,
}

/// Embedded inverted index with BM25 scoring.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FtsIndex {
    pub stamp: Option<FileStamp>,
    pub docs: Vec<FtsDocument>,
    pub avg_doc_len: f64,
    /// `term -> Vec<(doc_id, term_freq)>`
    pub postings: HashMap<String, Vec<(usize, u32)>>,
}

#[derive(Clone, Debug)]
enum QueryClause {
    Term {
        field: Option<String>,
        term: String,
    },
    Phrase {
        field: Option<String>,
        phrase: String,
        negated: bool,
    },
    NegatedTerm {
        field: Option<String>,
        term: String,
    },
}

impl FtsIndex {
    /// Build an in-memory index from an iterator of `(line_number, text)` pairs.
    pub fn from_lines<I, S>(lines: I) -> Self
    where
        I: IntoIterator<Item = (usize, S)>,
        S: Into<String>,
    {
        let mut docs = Vec::new();
        let mut postings: HashMap<String, Vec<(usize, u32)>> = HashMap::new();
        let mut total_len = 0usize;

        for (line_number, raw) in lines {
            let text: String = raw.into();
            let doc_id = docs.len();
            let tokens = extract_index_tokens(&text);
            let doc_len = tokens.len();
            total_len += doc_len;

            let mut tf: HashMap<String, u32> = HashMap::new();
            for tok in tokens {
                *tf.entry(tok).or_insert(0) += 1;
            }
            for (tok, freq) in tf {
                postings.entry(tok).or_default().push((doc_id, freq));
            }

            docs.push(FtsDocument {
                doc_id,
                line_number,
                text,
                doc_len,
            });
        }

        let avg_doc_len = if docs.is_empty() {
            1.0
        } else {
            (total_len as f64 / docs.len() as f64).max(1.0)
        };

        Self {
            stamp: None,
            docs,
            avg_doc_len,
            postings,
        }
    }

    /// Build or load a cached index for `path`. Cache misses or corrupt cache
    /// files never fail a read — they transparently rebuild from `path`.
    pub fn open_or_build(path: &Path) -> Result<Self, String> {
        let stamp = file_stamp(path).ok();
        if let Some(ref st) = stamp
            && let Some(cached) = try_load_cache(path, st)
        {
            return Ok(cached);
        }

        let file =
            File::open(path).map_err(|e| format!("Failed to open {}: {e}", path.display()))?;
        let reader = BufReader::new(file);
        let mut lines = Vec::new();
        for (idx, line) in reader.lines().enumerate() {
            let line = line.map_err(|e| format!("Failed reading {}: {e}", path.display()))?;
            if !line.trim().is_empty() {
                lines.push((idx + 1, line));
            }
        }

        let mut index = Self::from_lines(lines);
        index.stamp = stamp;
        let _ = try_save_cache(path, &index);
        Ok(index)
    }

    /// Search the index using BM25 ranking.
    ///
    /// Supports:
    ///   * bare terms (`connection refused`)
    ///   * `AND` / `OR` operators
    ///   * negated terms (`-debug`)
    ///   * quoted phrases with whole-word boundaries (`"connection refused"`,
    ///     `msg:"disk full"`, `-msg:"disk full"`). Whitespace and punctuation are literal.
    ///   * field-scoped terms (`host:prod`, `level:error`)
    pub fn search(&self, query: &str, limit: usize) -> Vec<FtsHit> {
        let parsed = parse_query(query);
        if parsed.groups.is_empty() || self.docs.is_empty() {
            return Vec::new();
        }

        let n = self.docs.len() as f64;
        let k1 = 1.2;
        let b = 0.75;

        let mut scores: HashMap<usize, f64> = HashMap::new();

        // Each OR-group is evaluated independently; documents matching any
        // OR-group are scored and merged by max/sum score.
        for group in &parsed.groups {
            let mut candidates: Option<HashSet<usize>> = None;
            let mut group_scores: HashMap<usize, f64> = HashMap::new();
            let mut excluded = HashSet::new();

            for clause in group {
                match clause {
                    QueryClause::Term { field, term } => {
                        let key = match field {
                            Some(f) => format!("{f}:{term}"),
                            None => term.clone(),
                        };
                        let Some(list) = self.postings.get(&key) else {
                            candidates = Some(HashSet::new());
                            break;
                        };
                        let df = list.len() as f64;
                        let idf = ((n - df + 0.5) / (df + 0.5) + 1.0).ln();

                        let mut set = HashSet::with_capacity(list.len());
                        for &(doc_id, tf) in list {
                            set.insert(doc_id);
                            let dl = self.docs[doc_id].doc_len as f64;
                            let tf_f = tf as f64;
                            let bm25 = idf * (tf_f * (k1 + 1.0))
                                / (tf_f + k1 * (1.0 - b + b * (dl / self.avg_doc_len)));
                            *group_scores.entry(doc_id).or_insert(0.0) += bm25;
                        }
                        candidates = Some(match candidates {
                            Some(prev) => prev.intersection(&set).copied().collect(),
                            None => set,
                        });
                    }
                    QueryClause::Phrase {
                        field,
                        phrase,
                        negated,
                    } => {
                        let set = self.phrase_matches(field.as_deref(), phrase);
                        if *negated {
                            excluded.extend(set);
                            continue;
                        }
                        if set.is_empty() {
                            candidates = Some(set);
                            break;
                        }
                        for &doc_id in &set {
                            *group_scores.entry(doc_id).or_insert(0.0) += 2.0;
                        }
                        candidates = Some(match candidates {
                            Some(prev) => prev.intersection(&set).copied().collect(),
                            None => set,
                        });
                    }
                    QueryClause::NegatedTerm { field, term } => {
                        let key = match field {
                            Some(f) => format!("{f}:{term}"),
                            None => term.clone(),
                        };
                        if let Some(list) = self.postings.get(&key) {
                            excluded.extend(list.iter().map(|&(doc_id, _)| doc_id));
                        }
                    }
                }
            }

            if let Some(matched) = candidates {
                for &doc_id in matched.difference(&excluded) {
                    let s = group_scores.get(&doc_id).copied().unwrap_or(0.0);
                    *scores.entry(doc_id).or_insert(0.0) += s;
                }
            }
        }

        let mut hits: Vec<FtsHit> = scores
            .into_iter()
            .map(|(doc_id, score)| {
                let d = &self.docs[doc_id];
                FtsHit {
                    doc_id,
                    line_number: d.line_number,
                    score,
                    text: d.text.clone(),
                }
            })
            .collect();

        hits.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.line_number.cmp(&b.line_number))
        });
        hits.truncate(limit);
        hits
    }

    fn phrase_matches(&self, field: Option<&str>, phrase: &str) -> HashSet<usize> {
        let lower = search_text(phrase);
        let matches = |&id: &usize| matches_phrase(&self.docs[id].text, field, &lower);

        // Punctuation and whitespace have no posting to narrow the search.
        let Some(word) = words(&lower).next() else {
            return (0..self.docs.len()).filter(matches).collect();
        };
        let key = match field {
            Some(f) => format!("{f}:{word}"),
            None => word.to_owned(),
        };
        self.postings
            .get(&key)
            .into_iter()
            .flatten()
            .map(|&(id, _)| id)
            .filter(matches)
            .collect()
    }
}

struct ParsedQuery {
    groups: Vec<Vec<QueryClause>>,
}

fn parse_query(raw: &str) -> ParsedQuery {
    let mut groups: Vec<Vec<QueryClause>> = vec![Vec::new()];
    let mut chars = raw.trim().chars().peekable();

    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }
        let negated = ch == '-';
        if negated {
            chars.next();
        }
        // Read the optional field prefix before consuming the entire quoted value.
        let mut token = String::new();
        while let Some(&c) = chars.peek() {
            if c.is_whitespace() || (c == '"' && (token.is_empty() || token.ends_with(':'))) {
                break;
            }
            token.push(c);
            chars.next();
        }
        if chars.peek() == Some(&'"') {
            chars.next();
            let mut phrase = String::new();
            while let Some(c) = chars.next() {
                if c == '"' {
                    break;
                }
                if c == '\\'
                    && let Some(escaped) = chars.next_if(|c| matches!(c, '"' | '\\'))
                {
                    phrase.push(escaped);
                } else {
                    phrase.push(c);
                }
            }
            let field = token
                .strip_suffix(':')
                .filter(|s| !s.is_empty())
                .map(str::to_ascii_lowercase);
            if field.is_some() || !phrase.is_empty() {
                groups.last_mut().unwrap().push(QueryClause::Phrase {
                    field,
                    phrase,
                    negated,
                });
            }
            continue;
        }

        if !negated && token == "OR" {
            if !groups.last().unwrap().is_empty() {
                groups.push(Vec::new());
            }
            continue;
        }
        if !negated && token == "AND" {
            continue;
        }

        if let Some(clause) = parse_single_token(&token, negated) {
            groups.last_mut().unwrap().push(clause);
        }
    }

    groups.retain(|g| !g.is_empty());
    ParsedQuery { groups }
}

fn parse_single_token(tok: &str, negated: bool) -> Option<QueryClause> {
    let (field, term) = match tok.split_once(':') {
        Some((name, val)) if !name.is_empty() && !val.trim_matches('"').is_empty() => (
            Some(name.to_ascii_lowercase()),
            search_text(val.trim_matches('"')),
        ),
        _ => (None, words(&search_text(tok)).next()?.to_owned()),
    };
    Some(if negated {
        QueryClause::NegatedTerm { field, term }
    } else {
        QueryClause::Term { field, term }
    })
}

fn search_text(text: &str) -> String {
    let mut lower = text.to_lowercase();
    // A sigma can lowercase differently in isolation and in the full value.
    if lower.contains('ς') {
        lower = lower.replace('ς', "σ");
    }
    // Lowercasing İ produces i + U+0307. Keep both spellings as one
    // letter so the dot cannot split a token or create a word boundary.
    if lower.contains('\u{0307}') {
        lower = lower.replace("i\u{0307}", "İ");
    }
    lower
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c| !is_word_char(c)).filter(|s| !s.is_empty())
}

fn tokenize_plain(text: &str) -> Vec<String> {
    // Split after lowercasing so İ and i followed by a combining dot agree.
    words(&search_text(text)).map(str::to_owned).collect()
}

fn scalar_text(value: Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn contains_phrase(value: &str, phrase: &str) -> bool {
    if phrase.is_empty() {
        return value.is_empty();
    }
    let value = search_text(value);
    let left = phrase.starts_with(is_word_char);
    let right = phrase.ends_with(is_word_char);
    // Retry overlapping occurrences if a match starts or ends inside a word.
    let mut offset = 0;
    while let Some(relative) = value[offset..].find(phrase) {
        let start = offset + relative;
        let end = start + phrase.len();
        if (!left || !value[..start].ends_with(is_word_char))
            && (!right || !value[end..].starts_with(is_word_char))
        {
            return true;
        }
        if left {
            // No valid start lies inside this word. Only skip the first word
            // so overlapping phrases like "go go" in "xgo go go" still match.
            let Some(word_end) = value[start..].find(|c| !is_word_char(c)) else {
                return false;
            };
            offset = start + word_end;
        } else {
            offset = value.ceil_char_boundary(start + 1);
        }
    }
    false
}

fn matches_phrase(text: &str, field: Option<&str>, phrase_lower: &str) -> bool {
    let Some(field) = field else {
        return contains_phrase(text, phrase_lower);
    };
    // Check the full phrase in the same decoded value, never in a sibling field.
    let Ok(Value::Object(map)) = serde_json::from_str(text) else {
        return false;
    };
    map.into_iter().any(|(key, value)| {
        key.eq_ignore_ascii_case(field)
            && scalar_text(value).is_some_and(|s| contains_phrase(&s, phrase_lower))
    })
}

fn extract_index_tokens(text: &str) -> Vec<String> {
    let mut out = tokenize_plain(text);
    // If the line is a JSON object, also emit `field:term` tokens for field-scoped queries.
    if text.trim_start().starts_with('{')
        && let Ok(Value::Object(map)) = serde_json::from_str::<Value>(text)
    {
        for (k, v) in map {
            let field = k.to_ascii_lowercase();
            let Some(val_str) = scalar_text(v) else {
                continue;
            };
            for tok in tokenize_plain(&val_str) {
                out.push(format!("{field}:{tok}"));
            }
        }
    }
    out
}

fn file_stamp(path: &Path) -> Result<FileStamp, String> {
    let meta = fs::metadata(path).map_err(|e| e.to_string())?;
    let size = meta.len();
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let mut buf = [0u8; 4096];
    let n = file.read(&mut buf).map_err(|e| e.to_string())?;
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in &buf[..n] {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    Ok(FileStamp {
        size,
        mtime_nanos,
        head_hash: hash,
    })
}

fn cache_path_for(path: &Path) -> Option<PathBuf> {
    let root = config_dir::config_root()?;
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in canonical.to_string_lossy().as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    Some(root.join("fts").join(format!("{hash:016x}.json")))
}

// Older postings can split dotted I from the rest of its word.
const FTS_CACHE_VERSION: u8 = 4;

fn try_load_cache(path: &Path, stamp: &FileStamp) -> Option<FtsIndex> {
    let cache_path = cache_path_for(path)?;
    let bytes = fs::read(cache_path).ok()?;
    let (version, index): (u8, FtsIndex) = serde_json::from_slice(&bytes).ok()?;
    if version == FTS_CACHE_VERSION && index.stamp.as_ref() == Some(stamp) {
        Some(index)
    } else {
        None
    }
}

fn try_save_cache(path: &Path, index: &FtsIndex) -> Result<(), String> {
    let Some(cache_path) = cache_path_for(path) else {
        return Ok(());
    };
    if let Some(parent) = cache_path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let bytes = serde_json::to_vec(&(FTS_CACHE_VERSION, index)).map_err(|e| e.to_string())?;
    fs::write(cache_path, bytes).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bm25_ranks_relevant_lines_and_supports_phrases_and_fields() {
        let lines = vec![
            (
                1,
                r#"{"host":"prod-1","msg":"connection refused on port 5432"}"#,
            ),
            (2, r#"{"host":"staging","msg":"connection reset by peer"}"#),
            (
                3,
                r#"{"host":"prod-2","msg":"startup complete, connection pool ready"}"#,
            ),
        ];
        let idx = FtsIndex::from_lines(lines);

        let phrase_hits = idx.search(r#""connection refused""#, 10);
        assert_eq!(phrase_hits.len(), 1);
        assert_eq!(phrase_hits[0].line_number, 1);

        let field_hits = idx.search("host:prod connection", 10);
        assert_eq!(field_hits.len(), 2);

        let neg_hits = idx.search("connection -staging", 10);
        assert!(neg_hits.iter().all(|h| h.line_number != 2));
    }

    #[test]
    fn field_phrases_must_match_in_order_in_the_same_json_value() {
        let index = FtsIndex::from_lines([
            (1, r#"{"msg":"connection timeout","detail":"refused"}"#),
            (
                2,
                r#"{"msg":"connection lost","detail":"connection refused"}"#,
            ),
            (3, r#"{"MSG":"TCP connection refused on port 80"}"#),
            (4, r#"{"msg":"refused connection"}"#),
            (5, r#"{"msg":"connection was refused"}"#),
        ]);
        let hits = index.search(r#"msg:"Connection Refused""#, 10);
        assert_eq!(hits.iter().map(|h| h.line_number).collect::<Vec<_>>(), [3]);
    }

    #[test]
    fn punctuation_only_phrases_constrain_matches_and_exclusions() {
        let index = FtsIndex::from_lines([
            (1, r#"{"msg":"ready","detail":"!!!","level":"error"}"#),
            (2, r#"{"msg":"stop!!!","level":"error"}"#),
            (3, r#"{"msg":"!!!","level":"info"}"#),
        ]);
        for (query, expected) in [
            (r#"level:error AND msg:"!!!""#, 2),
            (r#"-msg:"!!!" level:error"#, 1),
            (r#""!!!" level:info"#, 3),
        ] {
            let hits = index.search(query, 10);
            assert_eq!(
                hits.iter().map(|h| h.line_number).collect::<Vec<_>>(),
                [expected],
                "{query}"
            );
        }
        assert!(index.search(r#"level:error msg:"---""#, 10).is_empty());
        assert!(index.search(r#"level:error -"!!!""#, 10).is_empty());
    }

    #[test]
    fn unicode_phrases_match_both_cases_in_fresh_and_cached_indexes() {
        let fresh = FtsIndex::from_lines([
            (1, r#"{"msg":"Ärger heute"}"#),
            (2, r#"{"msg":"ärger heute"}"#),
            (3, r#"{"msg":"ok","detail":"Ärger heute"}"#),
        ]);
        let cached: FtsIndex =
            serde_json::from_slice(&serde_json::to_vec(&fresh).unwrap()).unwrap();
        for index in [&fresh, &cached] {
            for query in [r#"msg:"Ärger heute""#, r#"msg:"ärger heute""#] {
                let hits = index.search(query, 10);
                assert_eq!(
                    hits.iter().map(|h| h.line_number).collect::<Vec<_>>(),
                    [1, 2],
                    "{query}"
                );
            }
            assert_eq!(index.search(r#""Ärger heute""#, 10).len(), 3);
        }
    }

    #[test]
    fn whitespace_and_empty_field_phrases_are_literal_constraints() {
        let index = FtsIndex::from_lines([
            (1, r#"{"level":"error"}"#),
            (2, r#"{"level":"error","msg":""}"#),
            (3, r#"{"level":"error","msg":" "}"#),
            (4, r#"{"level":"error","msg":"all clear"}"#),
        ]);
        for (query, expected) in [
            (r#"level:error AND msg:" ""#, vec![3, 4]),
            (r#"level:error -msg:" ""#, vec![1, 2]),
            (r#"level:error msg:"""#, vec![2]),
        ] {
            let mut lines: Vec<_> = index
                .search(query, 10)
                .iter()
                .map(|h| h.line_number)
                .collect();
            lines.sort_unstable();
            assert_eq!(lines, expected, "{query}");
        }
    }

    #[test]
    fn ascii_phrases_include_unicode_case_variants() {
        let index = FtsIndex::from_lines([
            (1, r#"{"level":"error","msg":"Key missing"}"#),
            (2, r#"{"level":"error","msg":"key missing"}"#),
            (3, r#"{"level":"error","msg":"key available"}"#),
        ]);
        for query in [r#"msg:"key missing""#, r#""key missing""#] {
            let hits = index.search(query, 10);
            assert_eq!(
                hits.iter().map(|h| h.line_number).collect::<Vec<_>>(),
                [1, 2],
                "{query}"
            );
        }
        let hits = index.search(r#"level:error -msg:"key missing""#, 10);
        assert_eq!(hits.iter().map(|h| h.line_number).collect::<Vec<_>>(), [3]);
    }

    #[test]
    fn phrases_reject_partial_words_at_either_end() {
        let index = FtsIndex::from_lines([
            (1, r#"{"msg":"reconnect now"}"#),
            (2, r#"{"msg":"connection refused"}"#),
            (3, r#"{"msg":"disk fuller"}"#),
            (4, r#"{"msg":"disk full!"}"#),
            (5, r#"{"msg":"disk_full"}"#),
        ]);
        for query in [
            r#"msg:"connect""#,
            r#""connect""#,
            r#"msg:"isk full""#,
            r#"msg:"connection refuse""#,
            r#"msg:"full" AND disk_full"#,
        ] {
            assert!(index.search(query, 10).is_empty(), "{query}");
        }
        for query in [r#"msg:"disk full""#, r#""disk full""#] {
            let hits = index.search(query, 10);
            assert_eq!(
                hits.iter().map(|h| h.line_number).collect::<Vec<_>>(),
                [4],
                "{query}"
            );
        }
        let hits = index.search(r#"disk -msg:"disk full""#, 10);
        assert_eq!(hits.iter().map(|h| h.line_number).collect::<Vec<_>>(), [3]);
    }

    #[test]
    fn decomposed_bare_tokens_preserve_the_complete_word() {
        let index = FtsIndex::from_lines([(1, "İstanbul error"), (2, "i error"), (3, "don")]);
        for (query, expected) in [
            ("i\u{0307}stanbul", 1),
            ("(error -i\u{0307}stanbul", 2),
            ("don't", 3),
        ] {
            let hits = index.search(query, 10);
            assert_eq!(
                hits.iter().map(|h| h.line_number).collect::<Vec<_>>(),
                [expected],
                "{query}"
            );
        }
    }

    #[test]
    fn dotted_i_is_a_whole_letter_at_phrase_boundaries() {
        let index = FtsIndex::from_lines([(1, r#"{"msg":"İstanbul"}"#), (2, r#"{"msg":"İ"}"#)]);
        for query in [r#"msg:"İ""#, "msg:İ", "msg:i\u{0307}"] {
            let hits = index.search(query, 10);
            assert_eq!(
                hits.iter().map(|h| h.line_number).collect::<Vec<_>>(),
                [2],
                "{query}"
            );
        }
    }

    #[test]
    fn phrase_skips_long_partial_matches_and_keeps_overlaps() {
        let word = "a".repeat(5000);
        let value = format!("{word}{word} {word}");
        assert!(contains_phrase(&value, &word));
        assert!(!contains_phrase(&format!("{word}{word}"), &word));
        assert!(contains_phrase("xgo go go", "go go"));
    }

    #[test]
    fn dotted_i_matches_before_and_after_lowercase_expansion() {
        let index = FtsIndex::from_lines([
            (1, r#"{"msg":"İstanbul","level":"error"}"#),
            (2, "{\"msg\":\"i\u{0307}stanbul\",\"level\":\"error\"}"),
            (3, r#"{"msg":"i","level":"info"}"#),
        ]);
        for query in [
            r#"msg:"İstanbul""#,
            "msg:\"i\u{0307}stanbul\"",
            r#""İstanbul""#,
            "msg:i\u{0307}stanbul",
        ] {
            assert_eq!(index.search(query, 10).len(), 2, "{query}");
        }
        assert!(
            index
                .search(r#"level:error -msg:"İstanbul""#, 10)
                .is_empty()
        );
        assert_eq!(index.search("msg:İstanbul", 10).len(), 2);
        assert_eq!(index.search("İstanbul", 10).len(), 2);
        assert!(
            index
                .search("level:error -msg:i\u{0307}stanbul", 10)
                .is_empty()
        );
    }

    #[test]
    fn sigma_matches_independently_of_surrounding_letters() {
        let index = FtsIndex::from_lines([
            (1, r#"{"level":"error","msg":"ΟΣ\u0301Α"}"#),
            (2, r#"{"level":"error","msg":"ος"}"#),
        ]);
        assert_eq!(index.search(r#"msg:"ΟΣ""#, 10).len(), 2);
        assert!(index.search(r#"level:error -msg:"ΟΣ""#, 10).is_empty());
    }

    #[test]
    fn field_phrases_keep_operators_and_json_escapes_in_the_value() {
        let index = FtsIndex::from_lines([
            (1, r#"{"msg":"red OR blue","level":"info"}"#),
            (2, r#"{"msg":"blue","level":"info"}"#),
            (3, r#"{"msg":"red OR blue","level":"debug"}"#),
            (4, r#"{"msg":"red\u0020OR blue","level":"info"}"#),
        ]);
        let hits = index.search(r#"msg:"red OR blue" AND level:info"#, 10);
        assert_eq!(
            hits.iter().map(|h| h.line_number).collect::<Vec<_>>(),
            [1, 4]
        );
    }

    #[test]
    fn quoted_field_values_handle_escaped_quotes_and_absent_exclusions() {
        let index = FtsIndex::from_lines([
            (1, r#"{"msg":"said \"try again\"","code":404}"#),
            (2, r#"{"msg":"said try again","code":500}"#),
        ]);
        let hits = index.search(r#"msg:"said \"try again\"" -msg:"missing word""#, 10);
        assert_eq!(hits.iter().map(|h| h.line_number).collect::<Vec<_>>(), [1]);
        assert_eq!(index.search(r#"code:"404""#, 10).len(), 1);
    }

    #[test]
    fn negated_phrases_exclude_only_full_matches_in_their_group() {
        let index = FtsIndex::from_lines([
            (1, r#"{"msg":"disk full","level":"error"}"#),
            (
                2,
                r#"{"msg":"disk busy","level":"error","detail":"disk full"}"#,
            ),
            (3, r#"{"msg":"disk full","level":"notice"}"#),
        ]);
        for query in [
            r#"-msg:"disk full" error OR notice"#,
            r#"error -msg:"disk full" OR notice"#,
        ] {
            let mut lines: Vec<_> = index
                .search(query, 10)
                .iter()
                .map(|h| h.line_number)
                .collect();
            lines.sort_unstable();
            assert_eq!(lines, [2, 3], "{query}");
        }
        assert!(index.search(r#"error -"disk full""#, 10).is_empty());
    }

    #[test]
    fn exclusions_work_in_either_term_order() {
        let idx = FtsIndex::from_lines([(1, "error debug"), (2, "error retry")]);
        for query in ["error -debug", "-debug error"] {
            let hits = idx.search(query, 10);
            let lines: Vec<_> = hits.iter().map(|hit| hit.line_number).collect();
            assert_eq!(lines, [2], "{query}");
        }
    }

    #[test]
    fn exclusions_only_apply_within_their_or_group() {
        let idx = FtsIndex::from_lines([
            (1, "error debug"),
            (2, "error retry"),
            (3, "notice debug"),
            (4, "notice error debug"),
        ]);
        for query in ["-debug error OR notice", "notice OR -debug error"] {
            let hits = idx.search(query, 10);
            let mut lines: Vec<_> = hits.iter().map(|hit| hit.line_number).collect();
            lines.sort_unstable();
            assert_eq!(lines, [2, 3, 4], "{query}");
        }
    }

    #[test]
    fn rebuilds_legacy_ascii_postings_before_phrase_lookup() {
        config_dir::isolate_for_tests();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.ndjson");
        fs::write(&path, r#"{"msg":"Key missing"}"#).unwrap();
        let mut legacy = FtsIndex::open_or_build(&path).unwrap();
        let posting = legacy.postings.remove("msg:key").unwrap();
        legacy.postings.insert("msg:Key".into(), posting);
        fs::write(
            cache_path_for(&path).unwrap(),
            serde_json::to_vec(&legacy).unwrap(),
        )
        .unwrap();

        let rebuilt = FtsIndex::open_or_build(&path).unwrap();
        let cached = try_load_cache(&path, rebuilt.stamp.as_ref().unwrap()).unwrap();
        for index in [rebuilt, cached] {
            assert_eq!(index.search(r#"msg:"key missing""#, 10).len(), 1);
            assert_eq!(index.search("msg:Key", 10).len(), 1);
        }
    }

    #[test]
    fn corrupt_cache_never_fails_open_or_build() {
        config_dir::isolate_for_tests();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sample.log");
        fs::write(&file, "error connection refused\nok ready\n").unwrap();

        let idx = FtsIndex::open_or_build(&file).unwrap();
        assert_eq!(idx.docs.len(), 2);
        let hits = idx.search("refused", 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line_number, 1);

        // Corrupt the cache file and verify open_or_build recovers cleanly.
        if let Some(cache) = cache_path_for(&file) {
            fs::write(cache, b"{corrupt json").unwrap();
        }
        let rebuilt = FtsIndex::open_or_build(&file).unwrap();
        assert_eq!(rebuilt.docs.len(), 2);
    }
}
