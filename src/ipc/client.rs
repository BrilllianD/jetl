//! Blocking client of the per-root daemon: connect, handshake, one `Ask`, one `Reply`.
//! Any failure is an `Err`; the caller falls back to the headless answer.

use std::io::{self, BufReader};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, anyhow};

use super::{Ask, Hello, PROTOCOL, build_id, read_frame, socket_path, write_frame};
use crate::query::cli::Reply;

/// Read and write timeout until the daemon's `Hello` is read; the write timeout stays after.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// Read timeout for the `Reply`; none when a line is a `gates` request.
const REPLY_TIMEOUT: Duration = Duration::from_secs(600);

pub(crate) enum Session {
    Reply(Reply),
    Mismatch,
}

/// Connect error kinds that mean no daemon listens on the socket path.
pub(crate) fn not_there(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused)
}

/// Asks the daemon of `root` (socket under `runtime_dir`).
pub fn ask(runtime_dir: &Path, root: &Path, lines: &[String]) -> anyhow::Result<Reply> {
    ask_with(runtime_dir, root, lines, &build_id())
}

pub(crate) fn ask_with(runtime_dir: &Path, root: &Path, lines: &[String], build: &str) -> anyhow::Result<Reply> {
    let stream = match UnixStream::connect(socket_path(runtime_dir, root)) {
        Ok(s) => s,
        Err(e) if not_there(&e) => return Err(anyhow!("no daemon")),
        Err(e) => return Err(e).context("connect"),
    };
    match session(stream, build, lines)? {
        Session::Reply(r) => Ok(r),
        Session::Mismatch => Err(anyhow!("daemon build differs")),
    }
}

/// Handshake, then one `Ask` and its `Reply`.
pub(crate) fn session(stream: UnixStream, build: &str, lines: &[String]) -> anyhow::Result<Session> {
    stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut writer = stream;
    let ours = Hello { hello: PROTOCOL, build: build.to_string() };
    write_frame(&mut writer, &ours)?;
    let theirs: Hello = read_frame(&mut reader)?.ok_or_else(|| anyhow!("daemon closed during handshake"))?;
    if theirs != ours {
        return Ok(Session::Mismatch);
    }
    let gates = lines.iter().any(|l| l.split_whitespace().next() == Some("gates"));
    writer.set_read_timeout((!gates).then_some(REPLY_TIMEOUT))?;
    write_frame(&mut writer, &Ask { lines: lines.to_vec() })?;
    let reply = read_frame(&mut reader)?.ok_or_else(|| anyhow!("daemon closed before the reply"))?;
    Ok(Session::Reply(reply))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::server::tests::{opts, start, tmp};
    use crate::query::cli::{Settings, headless};

    fn lines(l: &[&str]) -> Vec<String> {
        l.iter().map(|s| s.to_string()).collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ask_matches_headless() {
        let root = tmp("client-ask");
        let rt = root.join("rt");
        std::fs::write(root.join("a.rs"), "fn alpha() {}\nfn beta() { alpha(); }\n").unwrap();
        let (handle, _) = start(opts(&root, &rt, "b")).await;
        let req = lines(&["grep alpha", "frobnicate x"]);
        let (r2, rt2, req2) = (root.clone(), rt.clone(), req.clone());
        let got = tokio::task::spawn_blocking(move || ask_with(&rt2, &r2, &req2, "b")).await.unwrap().unwrap();
        let want = headless(&root, &req, &Settings { show_hidden: false, show_ignored: false, cache_dir: None });
        assert_eq!(got, want);
        assert_eq!(got.code, 2);
        handle.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn no_daemon_is_err() {
        let root = tmp("client-none");
        assert!(ask_with(&root.join("rt"), &root, &lines(&["grep a"]), "b").is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mismatch_is_err() {
        let root = tmp("client-mis");
        let rt = root.join("rt");
        let (handle, _) = start(opts(&root, &rt, "b")).await;
        let (r2, rt2) = (root.clone(), rt.clone());
        let got = tokio::task::spawn_blocking(move || ask_with(&rt2, &r2, &lines(&["grep a"]), "other")).await.unwrap();
        assert!(got.is_err());
        handle.abort();
        let _ = std::fs::remove_dir_all(&root);
    }
}
