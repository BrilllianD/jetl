//! Per-root daemon wire contract: one Unix socket per project root and binary under the runtime dir,
//! line-delimited JSON frames. The client sends a [`Hello`], the daemon answers with its own,
//! then each [`Ask`] gets one [`crate::query::cli::Reply`]. `mcp` serves the same answers to MCP
//! clients over stdio.

use std::ffi::OsString;
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::workspace::fnv1a64;

pub mod client;
pub mod mcp;
pub mod server;

/// Wire version, checked in the handshake together with the build. Bump it whenever the
/// serialization of `Hello`, `Ask` or `Reply` changes: the build id no longer carries the
/// version, so a client left running across an upgrade talks to the new daemon.
pub const PROTOCOL: u32 = 1;

/// Longest accepted frame line in bytes; a longer one is `InvalidData`.
pub const MAX_FRAME: usize = 64 << 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub hello: u32,
    pub build: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ask {
    pub lines: Vec<String>,
}

/// The build id of the binary this process runs: length and mtime of `/proc/self/exe`, so a
/// binary replaced after exec never makes an old daemon advertise the new build. The path on
/// disk is used only where `/proc/self/exe` cannot be stat'ed.
pub fn build_id() -> String {
    build_id_from(Path::new("/proc/self/exe"), &exe_path())
}

/// Byte length and mtime (ns) of `exe`, `"0 0"` when it cannot be stat'ed: the client's identity
/// of the binary on disk; the daemon's is `build_id`, of the loaded binary. Wire compatibility is
/// `PROTOCOL`.
pub fn build_id_of(exe: &Path) -> String {
    std::fs::metadata(exe).map_or_else(|_| "0 0".to_string(), |m| id_of(&m))
}

/// The identity of the binary the process runs: `loaded` when it can be stat'ed, `fallback` only
/// when it cannot, `"0 0"` when neither can.
fn build_id_from(loaded: &Path, fallback: &Path) -> String {
    std::fs::metadata(loaded).or_else(|_| std::fs::metadata(fallback)).map_or_else(|_| "0 0".to_string(), |m| id_of(&m))
}

fn id_of(meta: &std::fs::Metadata) -> String {
    let nanos = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
    format!("{} {}", meta.len(), nanos)
}

/// `$XDG_RUNTIME_DIR/jetl`; `None` when the variable is unset or empty.
pub fn runtime_dir() -> Option<PathBuf> {
    runtime_dir_from(std::env::var_os("XDG_RUNTIME_DIR"))
}

fn runtime_dir_from(var: Option<OsString>) -> Option<PathBuf> {
    var.filter(|v| !v.is_empty()).map(|v| PathBuf::from(v).join("jetl"))
}

/// The canonical path of the running binary; the raw `current_exe` when it cannot be
/// canonicalized, an empty path when even that fails. A rebuilt binary makes `/proc/self/exe`
/// read `... (deleted)`; that suffix is dropped. Still compute it once per query or process side.
pub fn exe_path() -> PathBuf {
    resolve_exe(std::env::current_exe().unwrap_or_default())
}

fn resolve_exe(raw: PathBuf) -> PathBuf {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    let mut raw = raw;
    if !raw.exists()
        && let Some(s) = raw.as_os_str().as_bytes().strip_suffix(b" (deleted)")
    {
        raw = PathBuf::from(OsString::from_vec(s.to_vec()));
    }
    std::fs::canonicalize(&raw).unwrap_or(raw)
}

/// The socket of the daemon for `root` (canonical) run by the binary `exe`: the name hashes the
/// root, a NUL and the binary path, so two binaries on one root (a dev build and an installed
/// copy) keep separate daemons. A rebuild at the same path is told apart by `build_id`.
pub fn socket_path(runtime_dir: &Path, root: &Path, exe: &Path) -> PathBuf {
    let mut key = root.as_os_str().as_encoded_bytes().to_vec();
    key.push(0);
    key.extend_from_slice(exe.as_os_str().as_encoded_bytes());
    runtime_dir.join(format!("{:016x}.sock", fnv1a64(&key)))
}

/// Creates the runtime dir and sets it to `0o700`, also when it already existed.
pub fn ensure_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

pub fn write_frame<T: Serialize>(w: &mut impl Write, msg: &T) -> io::Result<()> {
    let mut line = serde_json::to_string(msg).map_err(io::Error::other)?;
    line.push('\n');
    w.write_all(line.as_bytes())?;
    w.flush()
}

/// `Ok(None)` on EOF; `InvalidData` on a line that is not a `T` or is longer than [`MAX_FRAME`].
pub fn read_frame<T: DeserializeOwned>(r: &mut impl BufRead) -> io::Result<Option<T>> {
    read_frame_capped(r, MAX_FRAME)
}

fn read_frame_capped<T: DeserializeOwned>(r: &mut impl BufRead, cap: usize) -> io::Result<Option<T>> {
    let mut line = String::new();
    if (&mut *r).take(cap as u64 + 1).read_line(&mut line)? == 0 {
        return Ok(None);
    }
    if line.len() > cap {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too long"));
    }
    serde_json::from_str(&line).map(Some).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::query::cli::Reply;

    fn tmp(what: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("jetl-ipc-{what}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// Catches: stripping the suffix without the `exists` guard (renames the real `odd (deleted)`),
    /// and returning the unstripped path when canonicalize fails (`gone`).
    #[test]
    fn resolve_exe_drops_deleted_suffix() {
        let dir = tmp("exe");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("jetl"), b"x").unwrap();
        std::fs::write(dir.join("odd (deleted)"), b"x").unwrap();
        assert_eq!(resolve_exe(dir.join("jetl (deleted)")), std::fs::canonicalize(dir.join("jetl")).unwrap());
        let odd = dir.join("odd (deleted)");
        assert_eq!(resolve_exe(odd.clone()), std::fs::canonicalize(&odd).unwrap());
        assert_eq!(resolve_exe(dir.join("gone (deleted)")), dir.join("gone"));
        assert_eq!(resolve_exe(PathBuf::new()), PathBuf::new());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Catches: `build_id_of` stating anything but its argument (for example `exe_path()`, which
    /// makes the missing path end in a non-zero mtime). Callers passing the raw current_exe are
    /// caught by tests/daemon.rs replaced_client_uses_the_new_daemon.
    #[test]
    fn build_id_of_reads_the_given_binary() {
        let dir = tmp("buildid");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("jetl"), b"x").unwrap();
        assert!(!build_id_of(&dir.join("jetl")).ends_with(" 0"));
        assert!(build_id_of(&dir.join("jetl (deleted)")).ends_with(" 0"));
        assert_eq!(build_id_of(&resolve_exe(dir.join("jetl (deleted)"))), build_id_of(&dir.join("jetl")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn runtime_dir_from_handles_unset_and_empty() {
        assert_eq!(runtime_dir_from(None), None);
        assert_eq!(runtime_dir_from(Some(OsString::new())), None);
        assert_eq!(runtime_dir_from(Some("/r".into())), Some(PathBuf::from("/r/jetl")));
    }

    #[test]
    fn socket_path_hashes_root_and_binary() {
        let rt = Path::new("/rt");
        let root = Path::new("/some/root");
        let exe = Path::new("/bin/jetl");
        let sock = socket_path(rt, root, exe);
        assert_eq!(sock, socket_path(rt, root, exe));
        assert_ne!(sock, socket_path(rt, root, Path::new("/bin/jetl-agent")));
        assert_ne!(sock, socket_path(rt, Path::new("/other/root"), exe));
        let want = format!("{:016x}", fnv1a64(b"/some/root\0/bin/jetl"));
        assert_eq!(sock.file_stem().and_then(|s| s.to_str()), Some(want.as_str()));
        assert_eq!(sock.extension().and_then(|e| e.to_str()), Some("sock"));
    }

    #[test]
    fn long_frame_is_invalid_data() {
        let mut r = Cursor::new(b"0123456789\n".to_vec());
        let e = read_frame_capped::<u32>(&mut r, 8).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        let mut r = Cursor::new(b"123\n".to_vec());
        assert_eq!(read_frame_capped::<u32>(&mut r, 8).unwrap(), Some(123));
    }

    #[test]
    fn frames_round_trip_in_order() {
        let hello = Hello { hello: PROTOCOL, build: "b".into() };
        let ask = Ask { lines: vec!["outline a.rs".into()] };
        let reply = Reply { out: "o".into(), err: "e".into(), code: 2 };
        let mut buf = Vec::new();
        write_frame(&mut buf, &hello).unwrap();
        write_frame(&mut buf, &ask).unwrap();
        write_frame(&mut buf, &reply).unwrap();
        let mut r = Cursor::new(buf);
        assert_eq!(read_frame::<Hello>(&mut r).unwrap(), Some(hello));
        assert_eq!(read_frame::<Ask>(&mut r).unwrap(), Some(ask));
        assert_eq!(read_frame::<Reply>(&mut r).unwrap(), Some(reply));
        assert_eq!(read_frame::<Reply>(&mut r).unwrap(), None);
    }

    #[test]
    fn bad_json_is_invalid_data() {
        let mut r = Cursor::new(b"{bad\n".to_vec());
        let e = read_frame::<Ask>(&mut r).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    }

    /// Catches: the client's version in the id (a stale client never matches the new daemon), a
    /// dropped length, mtime in seconds.
    #[test]
    fn build_id_of_is_length_and_mtime() {
        let dir = tmp("buildidfmt");
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("jetl");
        std::fs::write(&f, b"xyz").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&f)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_nanos(1_500_000_001))
            .unwrap();
        assert_eq!(build_id_of(&f), "3 1500000001");
        assert_eq!(build_id_of(&dir.join("missing")), "0 0");
        assert_eq!(build_id(), build_id_of(&exe_path()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Catches: `build_id_from` stat'ing the fallback first or ignoring the loaded path (a replaced
    /// binary's id would be advertised by the old daemon).
    #[test]
    fn build_id_from_prefers_the_loaded_binary() {
        let dir = tmp("buildidfrom");
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b, missing) = (dir.join("a"), dir.join("b"), dir.join("missing"));
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"bbb").unwrap();
        for (f, ns) in [(&a, 1_000_000_001), (&b, 2_000_000_002)] {
            std::fs::File::options()
                .write(true)
                .open(f)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_nanos(ns))
                .unwrap();
        }
        assert_ne!(build_id_of(&a), build_id_of(&b));
        assert_eq!(build_id_from(&a, &b), build_id_of(&a));
        assert_eq!(build_id_from(&missing, &b), build_id_of(&b));
        assert_eq!(build_id_from(&missing, &missing), "0 0");
        #[cfg(target_os = "linux")]
        assert_eq!(build_id(), build_id_of(Path::new("/proc/self/exe")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_dir_sets_0700() {
        let base = tmp("dir");
        let nested = base.join("a").join("b");
        ensure_dir(&nested).unwrap();
        assert_eq!(std::fs::metadata(&nested).unwrap().permissions().mode() & 0o777, 0o700);
        std::fs::set_permissions(&nested, std::fs::Permissions::from_mode(0o755)).unwrap();
        ensure_dir(&nested).unwrap();
        assert_eq!(std::fs::metadata(&nested).unwrap().permissions().mode() & 0o777, 0o700);
        let _ = std::fs::remove_dir_all(&base);
    }
}
