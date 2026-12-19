//! Search index: a compact `search-index.json` (slug, title, href, platform…)
//! rebuilt after every catalog refresh, plus ranked fuzzy search over it.
//!
//! Ranking, best first: exact title → title starts with the query → every query
//! word starts a title word → substring → typo-tolerant word matches
//! (Damerau-Levenshtein, 1 edit for 4+ letters, 2 for 8+) → tag matches.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::sources::CatalogEntry;

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct IndexEntry {
    pub id: String,
    pub slug: String,
    pub title: String,
    pub href: Option<String>,
    pub platform: String,
    pub source_id: String,
    pub tags: Vec<String>,
    #[serde(skip)]
    norm: String,
    #[serde(skip)]
    words: Vec<String>,
}

#[derive(Default)]
pub struct SearchIndex {
    entries: Vec<IndexEntry>,
}

pub fn normalize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        let c = match c {
            'á' | 'à' | 'â' | 'ä' | 'ã' | 'å' => 'a',
            'é' | 'è' | 'ê' | 'ë' => 'e',
            'í' | 'ì' | 'î' | 'ï' => 'i',
            'ó' | 'ò' | 'ô' | 'ö' | 'õ' => 'o',
            'ú' | 'ù' | 'û' | 'ü' => 'u',
            'ñ' => 'n',
            'ç' => 'c',
            '&' => ' ',
            c => c,
        };
        for l in c.to_lowercase() {
            if l.is_alphanumeric() {
                out.push(l);
            } else if !out.ends_with(' ') {
                out.push(' ');
            }
        }
    }
    out.trim().to_string()
}

fn words(s: &str) -> Vec<String> {
    s.split(' ').filter(|w| !w.is_empty()).map(String::from).collect()
}

/// Optimal string alignment distance, capped (returns cap+1 when exceeded).
fn edit_distance(a: &str, b: &str, cap: usize) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.len().abs_diff(b.len()) > cap {
        return cap + 1;
    }
    let mut d = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for i in 0..=a.len() {
        d[i][0] = i;
    }
    for j in 0..=b.len() {
        d[0][j] = j;
    }
    for i in 1..=a.len() {
        let mut row_min = usize::MAX;
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut v = (d[i - 1][j] + 1).min(d[i][j - 1] + 1).min(d[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                v = v.min(d[i - 2][j - 2] + 1);
            }
            d[i][j] = v;
            row_min = row_min.min(v);
        }
        if row_min > cap {
            return cap + 1;
        }
    }
    d[a.len()][b.len()]
}

fn allowed_typos(w: &str) -> usize {
    match w.chars().count() {
        0..=3 => 0,
        4..=7 => 1,
        _ => 2,
    }
}

impl SearchIndex {
    pub fn build(catalog: &[CatalogEntry]) -> Self {
        let entries = catalog
            .iter()
            .map(|e| {
                let norm = normalize(&e.title);
                IndexEntry {
                    id: e.id.clone(),
                    slug: e.id.rsplit(':').next().unwrap_or(&e.id).to_string(),
                    title: e.title.clone(),
                    href: e.files.first().map(|f| f.url.clone()).or_else(|| e.magnet.clone()),
                    platform: e.platform.clone(),
                    source_id: e.source_id.clone(),
                    tags: e.tags.iter().map(|t| normalize(t)).collect(),
                    words: words(&norm),
                    norm,
                }
            })
            .collect();
        Self { entries }
    }

    pub fn save(&self, dir: &Path) {
        let _ = std::fs::create_dir_all(dir);
        let _ = std::fs::write(dir.join("search-index.json"), serde_json::to_vec(&self.entries).unwrap_or_default());
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    fn score(&self, e: &IndexEntry, q: &str, qw: &[String]) -> Option<i64> {
        if e.norm == q {
            return Some(10_000);
        }
        if e.norm.starts_with(q) {
            return Some(8_000 - e.norm.len() as i64);
        }
        // every query word is the start of some title word
        if qw.iter().all(|w| e.words.iter().any(|t| t.starts_with(w.as_str()))) {
            let first_bonus = if e.words.first().map(|t| t.starts_with(qw[0].as_str())).unwrap_or(false) { 300 } else { 0 };
            return Some(6_000 + first_bonus - e.norm.len() as i64);
        }
        if e.norm.contains(q) {
            return Some(5_000 - e.norm.len() as i64);
        }
        // fuzzy: each query word matches a title word (prefix or within typo budget)
        let mut total_dist = 0usize;
        let mut matched = 0usize;
        for w in qw {
            let cap = allowed_typos(w);
            let best = e
                .words
                .iter()
                .map(|t| {
                    if t.starts_with(w.as_str()) {
                        0
                    } else {
                        let d_full = edit_distance(w, t, cap);
                        // also compare against the title word's prefix of the same length (typing in progress)
                        let pre: String = t.chars().take(w.chars().count()).collect();
                        d_full.min(edit_distance(w, &pre, cap))
                    }
                })
                .min()
                .unwrap_or(usize::MAX);
            if best <= cap {
                matched += 1;
                total_dist += best;
            } else if e.tags.iter().any(|t| t.contains(w.as_str())) {
                matched += 1;
                total_dist += 2;
            }
        }
        if matched == qw.len() {
            return Some(3_000 - (total_dist as i64) * 400 - e.norm.len() as i64);
        }
        // partial: most words matched (long queries)
        if qw.len() >= 3 && matched + 1 >= qw.len() {
            return Some(1_000 - (total_dist as i64) * 200 - e.norm.len() as i64);
        }
        None
    }

    /// Returns catalog ids, best match first.
    pub fn query(&self, query: &str, platform: Option<&str>, limit: usize) -> Vec<String> {
        let q = normalize(query);
        let plat = platform.filter(|p| !p.is_empty() && *p != "all");
        if q.is_empty() {
            return self.entries.iter().filter(|e| plat.map(|p| e.platform == p).unwrap_or(true)).take(limit).map(|e| e.id.clone()).collect();
        }
        let qw = words(&q);
        let mut hits: Vec<(i64, &IndexEntry)> = self
            .entries
            .iter()
            .filter(|e| plat.map(|p| e.platform == p).unwrap_or(true))
            .filter_map(|e| self.score(e, &q, &qw).map(|s| (s, e)))
            .collect();
        hits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.title.cmp(&b.1.title)));
        hits.into_iter().take(limit).map(|(_, e)| e.id.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cat(titles: &[&str]) -> Vec<CatalogEntry> {
        titles.iter().enumerate().map(|(i, t)| CatalogEntry { id: format!("s:{i}"), title: t.to_string(), platform: "pc".into(), ..Default::default() }).collect()
    }

    #[test]
    fn ranking_and_typos() {
        let c = cat(&["The Witcher 3: Wild Hunt", "Witcher 2", "Cyberpunk 2077", "Pokémon Emerald", "Super Mario World", "Mario Kart 64"]);
        let idx = SearchIndex::build(&c);
        let title = |id: &str| c.iter().find(|e| e.id == id).unwrap().title.clone();
        let r = idx.query("witcher", None, 10);
        assert_eq!(title(&r[0]), "Witcher 2"); // word-start, shorter
        assert_eq!(r.len(), 2);
        assert_eq!(title(&idx.query("wicther 3", None, 10)[0]), "The Witcher 3: Wild Hunt"); // transposition
        assert_eq!(title(&idx.query("pokemon", None, 10)[0]), "Pokémon Emerald"); // accents
        assert_eq!(title(&idx.query("cyberpnk", None, 10)[0]), "Cyberpunk 2077"); // missing letter
        assert_eq!(idx.query("mario", None, 10).len(), 2);
        assert!(idx.query("zzzz", None, 10).is_empty());
        assert_eq!(title(&idx.query("mar", None, 10)[0]), "Mario Kart 64");
    }
}
