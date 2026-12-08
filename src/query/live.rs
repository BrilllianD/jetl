//! The daemon's [`Source`]: an owned project index that stays warm between requests and is
//! stat-checked against the disk once per request. All index runs are synchronous.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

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
    /// An unknown indexable file was reported: the next `index()` walks the file list again.
    rewalk: bool,
    /// The index was stat-checked in this request.
    checked: bool,
    parsed: HashMap<String, Option<Arc<FileSymbols>>>,
}

/// Cache entries taken from a [`LiveSource`], written to the cache file by [`CacheWrite::save`].
pub struct CacheWrite {
    file: PathBuf,
    root: PathBuf,
    files: Vec<(String, FileSymbols)>,
}

impl CacheWrite {
    pub fn save(self) {
        match crate::symbols::cache::save(&self.file, &self.root, &self.files) {
            Ok(()) => tracing::debug!("symbol cache: wrote {} files", self.files.len()),
            Err(e) => tracing::debug!("symbol cache {}: {e}", self.file.display()),
        }
    }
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
            rewalk: false,
            checked: false,
            parsed: HashMap::new(),
        }
    }

    /// Start of a request: the stat memo is dropped, so the next read checks the disk again.
    pub fn begin_request(&mut self) {
        self.checked = false;
        self.parsed.clear();
    }

    /// Swap the `[files]` flags. The symbol index stays warm; the next `index()` walks again and
    /// drops entries no longer listed.
    pub fn set_files(&mut self, show_hidden: bool, show_ignored: bool) {
        if (show_hidden, show_ignored) == (self.show_hidden, self.show_ignored) {
            return;
        }
        self.show_hidden = show_hidden;
        self.show_ignored = show_ignored;
        self.disk = HeadlessSource::new(self.root.clone(), show_hidden, show_ignored, None);
        if self.files.is_some() {
            self.rewalk = true;
        }
    }

    /// Watcher paths (root-relative, `/`): known files are re-parsed at once, an unknown
    /// indexable file makes the next `index()` walk the file list again. The run is immediate
    /// because `SymbolIndex::invalidate` drops the entry from the index while `snap` still holds
    /// the old one, and `file()` reads `snap` without a stat check when the index lacks the entry.
    pub fn invalidate(&mut self, rels: &[String]) {
        if self.files.is_none() {
            return;
        }
        let (queued, unknown) = self.idx.invalidate(rels);
        if unknown {
            self.rewalk = true;
        }
        if queued {
            self.run_index();
            self.parsed.clear();
        }
    }

    /// The cache entries to write now, if any; save them outside the lock. `None` without a
    /// cache file, leaving the index's dirty flag alone.
    pub fn cache_write(&mut self, now: Instant, force: bool) -> Option<CacheWrite> {
        let file = self.cache.clone()?;
        let files = self.idx.take_cache(now, force)?;
        Some(CacheWrite { file, root: self.root.clone(), files })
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
            if self.files.is_none() || std::mem::take(&mut self.rewalk) {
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
    #[cfg_attr(not(feature = "lang-rust"), allow(unused_imports))]
    use crate::query::section;

    #[cfg_attr(not(feature = "lang-rust"), allow(dead_code))]
    fn tmp(what: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("jetl-live-{what}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(&dir).unwrap()
    }

    #[cfg_attr(not(feature = "lang-rust"), allow(dead_code))]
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
    fn set_files_flips_walk_and_grep() {
        let dir = tmp("setfiles");
        std::fs::write(dir.join("a.rs"), "fn alpha() {}\n").unwrap();
        std::fs::write(dir.join(".h.rs"), "fn hidden_fn() { alpha(); }\n").unwrap();
        let mut s = live(&dir);
        assert!(!section("defs hidden_fn", &mut s).unwrap().contains(".h.rs"));
        assert!(!section("grep alpha", &mut s).unwrap().contains(".h.rs"));
        s.set_files(true, false);
        s.begin_request();
        assert!(section("defs hidden_fn", &mut s).unwrap().contains(".h.rs"));
        assert!(section("grep alpha", &mut s).unwrap().contains(".h.rs"));
        s.set_files(true, false);
        assert!(!s.rewalk);
        s.set_files(false, false);
        s.begin_request();
        assert!(!section("defs hidden_fn", &mut s).unwrap().contains(".h.rs"));
        assert!(!section("grep alpha", &mut s).unwrap().contains(".h.rs"));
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
    fn new_file_seen_after_invalidate() {
        let dir = tmp("newfile");
        std::fs::write(dir.join("a.rs"), "fn alpha() {}\n").unwrap();
        let mut s = live(&dir);
        assert!(!section("defs gamma", &mut s).unwrap().contains("c.rs"));
        std::fs::write(dir.join("c.rs"), "fn gamma() {}\n").unwrap();
        s.begin_request();
        assert!(!section("defs gamma", &mut s).unwrap().contains("c.rs"));
        s.invalidate(&["c.rs".to_string()]);
        s.begin_request();
        assert!(section("defs gamma", &mut s).unwrap().contains("c.rs"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn cache_write_throttles_and_forces() {
        let dir = tmp("cachew");
        std::fs::write(dir.join("a.rs"), "fn alpha() {}\n").unwrap();
        let cache = dir.join("cache.json");
        let mut s = LiveSource::new(dir.clone(), false, false, Some(cache.clone()));
        s.begin_request();
        assert!(section("refs alpha", &mut s).is_ok());
        let t0 = Instant::now();
        s.cache_write(t0, false).expect("first write").save();
        assert!(cache.exists());
        std::fs::write(dir.join("a.rs"), "fn alpha() { let x = 1; }\n").unwrap();
        s.begin_request();
        assert!(section("refs alpha", &mut s).is_ok());
        assert!(s.cache_write(t0 + std::time::Duration::from_secs(1), false).is_none());
        assert!(s.cache_write(t0 + std::time::Duration::from_secs(2), true).is_some());

        let mut none = live(&dir);
        assert!(section("refs alpha", &mut none).is_ok());
        assert!(none.cache_write(t0, true).is_none());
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
