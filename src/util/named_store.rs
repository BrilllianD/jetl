//! The JSON store of named entries (`layouts.json`, `macros.json`): a file
//! `{"version": n, "<key>": [..]}`. Entries are kept as raw JSON, so one this
//! build cannot read (a newer build's entry, a hand edit) survives every
//! write; a file that is not valid JSON, or whose list key is not a list, is
//! never written. Read-modify-write runs under a per-store, per-process lock
//! whose counter versions the replies.

use std::path::Path;
use std::sync::Mutex;

use crate::util::fs::write_atomic;

/// Version written to a new file.
pub const FORMAT: u64 = 1;

/// An entry with a name, stored under that name.
pub trait Named: serde::Serialize + serde::de::DeserializeOwned {
    fn name(&self) -> &str;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NamedOp<T> {
    /// Replace the first readable entry of that name in place, or append one;
    /// refused when only an unreadable entry has the name.
    Put(T),
    /// Append a new entry; refused when any entry, readable or not, has the name.
    Create(T),
    /// Rename every entry named `from`; refused when any entry already has the
    /// name `to`.
    Rename { from: String, to: String },
    /// Remove every entry of that name; none is not an error.
    Delete(String),
}

pub fn entry_name(v: &serde_json::Value) -> Option<&str> {
    v.get("name")?.as_str()
}

/// The entries this build can read, in file order; of a repeated name the
/// first wins, and empty names are skipped.
pub fn parse<T: Named>(raw: &[serde_json::Value]) -> Vec<T> {
    let mut out: Vec<T> = Vec::new();
    for v in raw {
        let Some(l) = serde_json::from_value::<T>(v.clone()).ok() else { continue };
        if l.name().trim().is_empty() || out.iter().any(|o| o.name() == l.name()) {
            continue;
        }
        out.push(l);
    }
    out
}

pub struct NamedStore {
    /// The list key in the file; also the prefix of its messages.
    key: &'static str,
    /// What one entry is called in messages.
    noun: &'static str,
    /// Serializes read-modify-write of the file between background tasks. The
    /// value counts the file states handed out: each [`NamedStore::update`]
    /// bumps it while holding the guard, so a higher version saw a later state.
    lock: Mutex<u64>,
}

impl NamedStore {
    pub const fn new(key: &'static str, noun: &'static str) -> Self {
        Self { key, noun, lock: Mutex::new(0) }
    }

    pub fn apply_op<T: Named>(&self, raw: &mut Vec<serde_json::Value>, op: &NamedOp<T>) -> Result<(), String> {
        let noun = self.noun;
        match op {
            NamedOp::Put(l) => {
                let v = serde_json::to_value(l).map_err(|e| e.to_string())?;
                let readable = raw.iter().position(|e| entry_name(e) == Some(l.name()) && serde_json::from_value::<T>(e.clone()).is_ok());
                match readable {
                    Some(i) => raw[i] = v,
                    None if raw.iter().any(|e| entry_name(e) == Some(l.name())) => {
                        return Err(format!("A {noun} named '{}' exists but this version cannot read it", l.name()));
                    }
                    None => raw.push(v),
                }
                Ok(())
            }
            NamedOp::Create(l) => {
                if raw.iter().any(|e| entry_name(e) == Some(l.name())) {
                    return Err(format!("A {noun} named '{}' already exists", l.name()));
                }
                raw.push(serde_json::to_value(l).map_err(|e| e.to_string())?);
                Ok(())
            }
            NamedOp::Rename { from, to } => {
                if from == to {
                    return Ok(());
                }
                if raw.iter().any(|e| entry_name(e) == Some(to)) {
                    return Err(format!("A {noun} named '{to}' already exists"));
                }
                if !raw.iter().any(|e| entry_name(e) == Some(from)) {
                    return Err(format!("No {noun} named '{from}'"));
                }
                for entry in raw.iter_mut().filter(|e| entry_name(e) == Some(from)) {
                    if let Some(o) = entry.as_object_mut() {
                        o.insert("name".into(), serde_json::Value::String(to.clone()));
                    }
                }
                Ok(())
            }
            NamedOp::Delete(name) => {
                raw.retain(|v| entry_name(v) != Some(name));
                Ok(())
            }
        }
    }

    fn read(&self, file: &Path) -> Result<(u64, Vec<serde_json::Value>), String> {
        let key = self.key;
        let text = match std::fs::read_to_string(file) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((FORMAT, vec![])),
            Err(e) => return Err(format!("{key} {}: {e}", file.display())),
        };
        let v: serde_json::Value = serde_json::from_str(&text).map_err(|e| format!("{key} {}: not valid JSON ({e})", file.display()))?;
        if !v.is_object() {
            return Err(format!("{key} {}: not valid JSON (not an object)", file.display()));
        }
        let version = v["version"].as_u64().unwrap_or(FORMAT);
        let entries = match v.get(key) {
            None => vec![],
            Some(l) => l.as_array().cloned().ok_or_else(|| format!("{key} {}: not valid JSON ({key} is not a list)", file.display()))?,
        };
        Ok((version, entries))
    }

    /// Read the file, apply `op` (when given) and write it back, under the
    /// lock; returns the version taken under the lock (a higher one saw a
    /// later state), the entries that parse, and an error to show. A file that
    /// cannot be read is listed as empty and not written; a failed op or write
    /// lists the file as it was.
    pub fn update<T: Named>(&self, file: &Path, op: Option<&NamedOp<T>>) -> (u64, Vec<T>, Option<String>) {
        let key = self.key;
        let mut guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        *guard += 1;
        let version = *guard;
        let (file_version, raw) = match self.read(file) {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("{e}");
                return (version, vec![], Some(e));
            }
        };
        let Some(op) = op else { return (version, parse(&raw), None) };
        let mut new_raw = raw.clone();
        if let Err(e) = self.apply_op(&mut new_raw, op) {
            return (version, parse(&raw), Some(e));
        }
        if let Some(dir) = file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let mut doc = serde_json::json!({"version": file_version.max(FORMAT)});
        doc[key] = serde_json::Value::Array(new_raw.clone());
        let text = match serde_json::to_string_pretty(&doc) {
            Ok(t) => t,
            Err(e) => return (version, parse(&raw), Some(format!("Saving {key}: {e}"))),
        };
        match write_atomic(file, &text) {
            Err(e) => (version, parse(&raw), Some(format!("Saving {key}: {e}"))),
            Ok(perm) => {
                if let Some(p) = perm {
                    tracing::debug!("{key}: permissions not copied: {p}");
                }
                (version, parse(&new_raw), None)
            }
        }
    }
}
