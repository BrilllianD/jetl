//! How jetl reaches a debug adapter that is not on stdio: `client-addr` and `listen` transports, and where a child session dials.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use super::client::{DialAddr, ListenAddr, accept_conn, dial_conn, listen_local, parse_address, parse_listening};
use super::config::{AdapterConfig, SOCKET_VAR, fill_socket};
use crate::lsp::client::{Conn, LineTap, spawn_logged, spawn_logged_tapped};

/// The adapter of a `client-addr` transport: listens on a private unix socket, starts `adapter.command` with
/// `${socket}` filled in, and returns a `Conn` at once. `on_fail` gets the toast text when nobody connects within
/// `wait` or the accept fails. A failure before the return leaves no directory and no process.
pub(crate) fn connect_client_addr(
    adapter: &AdapterConfig,
    root: &Path,
    wait: Duration,
    on_fail: impl FnOnce(String) + Send + 'static,
) -> std::io::Result<Conn> {
    if !adapter.command.iter().any(|w| w.contains(SOCKET_VAR)) {
        return Err(std::io::Error::other(format!("transport = \"client-addr\" needs {SOCKET_VAR} in the command")));
    }
    let (listener, dir) = listen_local()?;
    let path = dir.socket();
    let command = fill_socket(&adapter.command, &path.to_string_lossy()).expect("the command holds the variable");
    let child = spawn_logged(&adapter.name, &command, root)?;
    let name = adapter.name.clone();
    Ok(accept_conn(listener, dir, Some(child), wait, move |why| on_fail(format!("Debug adapter '{name}' {why}"))))
}

/// The adapter of a `listen` transport: starts `adapter.command`, then dials `adapter.address` or the address the command prints
/// (the first line of stdout or stderr that `parse_listening` accepts), and returns a `Conn` at once. `on_fail` gets the toast text
/// when no address comes or nobody accepts within `wait`. The `ListenAddr` is set once the dial has succeeded.
pub(crate) fn connect_listen(
    adapter: &AdapterConfig,
    root: &Path,
    wait: Duration,
    on_fail: impl FnOnce(String) + Send + 'static,
) -> std::io::Result<(Conn, ListenAddr)> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let child = match &adapter.address {
        Some(text) => {
            let addr = parse_address(text).ok_or_else(|| std::io::Error::other(bad_address(text)))?;
            let child = spawn_logged(&adapter.name, &adapter.command, root)?;
            let _ = tx.send(addr);
            child
        }
        None => {
            // The tap holds the only sender: it drops when both output streams end, which fails the dial at once.
            let sender = std::sync::Mutex::new(Some(tx));
            let tap: LineTap = Arc::new(move |line| {
                if let Some(addr) = parse_listening(line)
                    && let Some(tx) = sender.lock().ok().and_then(|mut s| s.take())
                {
                    let _ = tx.send(addr);
                }
            });
            spawn_logged_tapped(&adapter.name, &adapter.command, root, tap)?
        }
    };
    let resolved = ListenAddr::default();
    let name = adapter.name.clone();
    let conn = dial_conn(rx, Some(child), wait, resolved.clone(), move |t| on_fail(format!("Debug adapter '{name}' {t}")));
    Ok((conn, resolved))
}

pub(crate) fn bad_address(text: &str) -> String {
    format!("address = \"{text}\" is not host:port, [v6]:port, unix:/path or /path")
}

/// Where a child session dials: the request's `connect` `{host, port}` (debugpy) when well formed, else the address the
/// root's `listen` adapter was dialed at (js-debug), else nowhere. A malformed `connect` counts as absent.
pub(crate) fn child_address(configuration: &Value, listen: Option<&ListenAddr>) -> Option<DialAddr> {
    let connect = &configuration["connect"];
    let host = connect["host"].as_str().filter(|h| !h.is_empty());
    let port = connect["port"].as_u64().filter(|p| (1..=65535).contains(p));
    if let (Some(host), Some(port)) = (host, port) {
        return Some(DialAddr::Tcp(if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") }));
    }
    listen.and_then(|l| l.get().cloned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn session_tree_child_address_rule() {
        let listen: ListenAddr = Arc::new(std::sync::OnceLock::from(DialAddr::Tcp("10.0.0.1:1".into())));
        let unresolved: ListenAddr = ListenAddr::default();
        let tcp = |s: &str| Some(DialAddr::Tcp(s.into()));
        let connect = |host: Value, port: Value| json!({"connect": {"host": host, "port": port}});
        assert_eq!(child_address(&connect(json!("127.0.0.1"), json!(5678)), Some(&listen)), tcp("127.0.0.1:5678"));
        assert_eq!(child_address(&connect(json!("::1"), json!(1)), Some(&listen)), tcp("[::1]:1"));
        assert_eq!(child_address(&connect(json!("h"), json!(65535)), None), tcp("h:65535"));
        for bad in [
            connect(json!("127.0.0.1"), json!(0)),
            connect(json!("127.0.0.1"), json!(70000)),
            connect(json!("127.0.0.1"), json!("x")),
            connect(json!(""), json!(5678)),
            connect(json!(7), json!(5678)),
            json!({"connect": "x"}),
            json!({"connect": {"host": "127.0.0.1"}}),
            json!({}),
            Value::Null,
        ] {
            assert_eq!(child_address(&bad, Some(&listen)), tcp("10.0.0.1:1"), "{bad}");
            assert_eq!(child_address(&bad, Some(&unresolved)), None, "{bad}");
            assert_eq!(child_address(&bad, None), None, "{bad}");
        }
    }
}
