//! The daemon's [`Source`]: an owned project index that stays warm between requests and is
//! stat-checked against the disk once per request. All index runs are synchronous.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::cli::{HeadlessSource, QUERY_MAX_FILE_BYTES};
use super::{GrepHit, PathKind, Source};
use crate::symbols::index::{FileSymbols, IndexSnapshot, SymbolIndex, indexable};

pub struct LiveSource {
    /// Disk reads, grep, kind and single-file parsing only; never indexes.
    disk: HeadlessSource,
    root: PathBuf,
    show_hidden: bool,
    show_ignored: bool,
    cache: Option<PathBuf>,
    /// The cache file is read on the first index run only.
    cache_read: bool,
    idx: SymbolIndex,
    snap: IndexSnapshot,
    /// The walked file list; `None` until the first `index()`.
    files: Option<Vec<String>>,
    /// The index was stat-checked in this request.
    checked: bool,
    parsed: HashMap<String, Option<Arc<FileSymbols>>>,
}

impl LiveSource {
    /// `root` must already be canonical; `cache` is `symbols::cache::file(cache_dir, &root)`.
    pub fn new(root: PathBuf, show_hidden: bool, show_ignored: bool, cache: Option<PathBuf>) -> Self {
        Self {
            disk: HeadlessSource::new(root.clone(), show_hidden, show_ignored, None),
            root,
            show_hidden,
            show_ignored,
            cache,
            cache_read: false,
            idx: SymbolIndex::default(),
            snap: IndexSnapshot::default(),
            files: None,
            checked: false,
            parsed: HashMap::new(),
        }
    }

    /// Start of a request: the stat memo is dropped, so the next read checks the disk again.
    pub fn begin_request(&mut self) {
        self.checked = false;
        self.parsed.clear();
    }

    /// One synchronous index run: parses what is queued or changed on disk, then refreshes `snap`.
    fn run_index(&mut self) {
        // Release the snapshot's Arc so `on_batch` does not clone the file map.
        self.snap = IndexSnapshot::default();
        let mut job = self.idx.start(self.root.clone());
        if !self.cache_read {
            self.cache_read = true;
            if let Some(cache) = &self.cache {
                job = job.with_cache(cache.clone());
            }
        }
        let job = job.with_max_file_bytes(QUERY_MAX_FILE_BYTES);
        let seq = job.seq;
        let mut batches = Vec::new();
        job.run(|b| batches.push(b));
        for b in batches {
            self.idx.on_batch(seq, b);
        }
        self.snap = self.idx.snapshot();
    }
}

impl Source for LiveSource {
    fn root(&self) -> &Path {
        self.disk.root()
    }

    fn text(&mut self, rel: &str) -> Option<Arc<str>> {
        self.disk.text(rel)
    }

    fn file(&mut self, rel: &str) -> Option<Arc<FileSymbols>> {
        if !indexable(Path::new(rel)) {
            return None;
        }
        if let Some(hit) = self.parsed.get(rel) {
            return hit.clone();
        }
        if self.files.is_some()
            && let Some(entry) = self.idx.file(rel)
        {
            let same = std::fs::metadata(self.root.join(rel))
                .ok()
                .is_some_and(|m| entry.mtime.is_some() && m.modified().ok() == entry.mtime && m.len() == entry.size);
            if !same {
                self.idx.invalidate(&[rel.to_string()]);
                self.run_index();
            }
        }
        let found = match self.snap.file(rel) {
            Some(entry) => Some(Arc::new(entry.clone())),
            None => self.disk.parse_alone(rel),
        };
        self.parsed.insert(rel.to_string(), found.clone());
        found
    }

    fn index(&mut self) -> &IndexSnapshot {
        if !self.checked {
            self.checked = true;
            if self.files.is_none() {
                self.files = Some(crate::ui::palette::walk_files(&self.root, self.show_hidden, self.show_ignored));
            }
            // Re-arms the rescan: the run lists every candidate with its stamp and re-parses
            // exactly the changed or vanished ones.
            self.idx.set_files(self.files.as_deref().unwrap_or_default());
            self.run_index();
            self.parsed.clear();
        }
        &self.snap
    }

    fn grep(&mut self, scope: Option<&str>, re: &regex::Regex) -> Vec<GrepHit> {
        self.disk.grep(scope, re)
    }

    fn kind(&mut self, rel: &str) -> Option<PathKind> {
        self.disk.kind(rel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::section;

    fn tmp(what: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("jetl-live-{what}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(&dir).unwrap()
    }

    fn live(root: &Path) -> LiveSource {
        let mut s = LiveSource::new(root.to_path_buf(), false, false, None);
        s.begin_request();
        s
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn answers_equal_headless() {
        let dir = tmp("equal");
        std::fs::write(dir.join("a.rs"), "fn alpha() {}\nfn beta() { alpha(); }\n").unwrap();
        std::fs::write(dir.join("b.rs"), "fn gamma() { alpha(); }\n").unwrap();
        for line in ["outline a.rs", "defs beta", "refs alpha", "body alpha", "body a.rs:2", "grep alpha"] {
            let mut l = live(&dir);
            let mut h = HeadlessSource::new(dir.clone(), false, false, None);
            assert_eq!(section(line, &mut l), section(line, &mut h), "{line}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn edit_shows_in_next_request() {
        let dir = tmp("edit");
        std::fs::write(dir.join("a.rs"), "fn alpha() {}\n").unwrap();
        let mut s = live(&dir);
        assert!(section("body alpha", &mut s).unwrap().contains("fn alpha() {}"));
        std::fs::write(dir.join("a.rs"), "fn alpha() { let x = 1; }\n").unwrap();
        s.begin_request();
        assert!(section("body alpha", &mut s).unwrap().contains("let x = 1;"));

        std::fs::write(dir.join("a.rs"), "fn alpha() { let x = 1; }\nfn delta_extra() {}\n").unwrap();
        s.begin_request();
        assert!(section("outline a.rs", &mut s).unwrap().contains("delta_extra"));

        std::fs::write(dir.join("a.rs"), "fn alpha() { let x = 1; }\nfn delta_extra() {}\nfn gamma() {}\n").unwrap();
        s.begin_request();
        assert!(section("defs gamma", &mut s).unwrap().contains("a.rs"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn deleted_file_leaves_refs() {
        let dir = tmp("del");
        std::fs::write(dir.join("a.rs"), "fn alpha() {}\n").unwrap();
        std::fs::write(dir.join("b.rs"), "fn beta() { alpha(); }\n").unwrap();
        let mut s = live(&dir);
        assert!(section("refs alpha", &mut s).unwrap().contains("b.rs"));
        std::fs::remove_file(dir.join("b.rs")).unwrap();
        s.begin_request();
        assert!(!section("refs alpha", &mut s).unwrap().contains("b.rs"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
