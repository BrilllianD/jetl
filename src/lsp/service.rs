//! The LSP service state: what the app holds per running server and open
//! document: the clients, the documents as each server knows them, the
//! requests in flight and the request state of each feature
//! (`crate::lsp::requests`). The `App` glue is in `app/lsp*.rs`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use lsp_types::{TextDocumentSyncKind, Uri};
use serde_json::{Value, json};

use crate::editor::buffer::{Buffer, BufferId};
use crate::event::Level;
use crate::lsp::caps::Caps;
use crate::lsp::client::{Client, StartSpec, State};
use crate::lsp::diagnostics::DiagnosticStore;
use crate::lsp::registry::DocRef;
use crate::lsp::sync::{self, DocEdit, SyncCaps};
use crate::lsp::{LspConfig, ServerConfig, ServerId};

/// A request in flight: the server, its id there (for `$/cancelRequest`)
/// and its seq.
#[derive(Debug, Clone)]
pub struct Inflight {
    pub server: String,
    pub id: i64,
    pub seq: u64,
}

/// How servers are reached: processes, or in-process fakes in tests.
#[derive(Default)]
pub(crate) enum Connector {
    #[default]
    Process,
    #[cfg(test)]
    #[cfg_attr(not(feature = "lang-rust"), allow(dead_code))]
    Fake(Box<FakeConnect>),
}

/// Connects to an in-process server, given the server's name.
#[cfg(test)]
type FakeConnect = dyn FnMut(&str) -> std::io::Result<crate::lsp::client::Conn> + Send;

#[derive(Default)]
pub struct LspService {
    /// The current root's servers by name; a failed one stays (in
    /// `State::Failed`) so it is not started again until `lsp.restart`.
    pub(crate) clients: HashMap<String, Client>,
    /// Servers whose command could not start; not tried again until
    /// `lsp.restart`.
    pub(crate) missing: HashSet<String>,
    /// The `detachedFiles` each rust-analyzer scratch client was started
    /// with, by client key.
    pub(crate) detached: HashMap<String, Vec<PathBuf>>,
    /// Buffers open on a server.
    pub(crate) docs: HashMap<BufferId, Doc>,
    /// Buffers open on extra servers (`[lsp.servers.<name>] extra`), by buffer and client name.
    pub(crate) extra_docs: HashMap<(BufferId, String), Doc>,
    /// `[lsp]` servers, resolved on first use.
    pub(crate) servers: Option<Arc<Vec<ServerConfig>>>,
    /// The last `ServerId` handed out.
    last_id: ServerId,
    /// Work done progress, oldest first: server, token, what it reports.
    pub(crate) progress: Vec<(ServerId, String, Progress)>,
    /// What the servers published (`textDocument/publishDiagnostics`).
    pub(crate) diagnostics: DiagnosticStore,
    /// The request in flight per purpose (`app/lsp_nav.rs`; the method, or a
    /// `*_SLOT` const): only its answer is used, and a newer request of the
    /// purpose cancels it.
    pub(crate) inflight: HashMap<&'static str, Inflight>,
    /// The last seq handed to a request (`DocTag::seq`).
    pub(crate) last_seq: u64,
    /// `workspace/symbol` requests of the Symbols palette (`app/symbols.rs`).
    pub(crate) ws_symbols: crate::lsp::requests::WsSymbols,
    /// The seq of the newest definition or usages request: the one whose
    /// locations may still open the palette.
    pub(crate) nav_seq: u64,
    /// The id of the newest Hierarchy tree (`hierarchy_next_id`); kept when the
    /// tree goes away, so an older call roots answer never opens one.
    pub(crate) tree_seq: u64,
    /// The seq of the newest Quick Definition request: the one whose popup
    /// may still show. Apart from `nav_seq`, so it leaves a definition alone.
    pub(crate) quick_seq: u64,
    /// Whether the newest signature help request came from Ctrl+P: only
    /// then an empty answer or a failure is told to the user.
    pub(crate) signature_explicit: bool,
    /// Completion requests and the item being accepted
    /// (`app/completion.rs`).
    pub(crate) completion: crate::lsp::requests::CompletionReqs,
    /// Rename, context actions (`app/lsp_edit.rs`).
    pub(crate) edit: crate::lsp::requests::EditReqs,
    /// The lightbulb's request and debounce (`app/lightbulb.rs`).
    pub(crate) lightbulb: crate::lsp::requests::Lightbulb,
    /// The document highlight's request and debounce (`app/doc_highlight.rs`).
    pub(crate) doc_highlight: crate::lsp::requests::DocHighlightReqs,
    /// The inlay hints' request and debounce (`app/inlay.rs`).
    pub(crate) inlay: crate::lsp::requests::InlayReqs,
    /// Whether inlay hints are asked for and drawn: `[lsp] inlay_hints`,
    /// switched for the session by the View menu.
    pub(crate) inlays_shown: bool,
    /// The semantic tokens' request and debounce (`app/semantic.rs`).
    pub(crate) semantic: crate::lsp::requests::SemanticReqs,
    /// Tree file operations waiting for `will*Files` answers (`app/files.rs`).
    pub(crate) file_ops: Vec<crate::lsp::requests::PendingFileOp>,
    /// Offer servers `didChangeWatchedFiles` (the root watcher runs).
    pub(crate) watch_files: bool,
    /// The outside watcher failed for this root: servers are not offered
    /// `didChangeWatchedFiles`, so they watch by themselves.
    pub(crate) outside_failed: bool,
    /// Folders outside the root that servers' watchers need, with whether
    /// they are watched recursively (`app/lsp_watch.rs`).
    pub(crate) outside: Vec<(PathBuf, bool)>,
    pub(crate) outside_watcher: Option<crate::files::watch::Watcher>,
    pub(crate) connector: Connector,
}

/// `didChange`s remembered per document (`Doc::sent`).
const SENT_KEEP: usize = 64;

/// A buffer as its server knows it.
#[derive(Debug)]
pub(crate) struct Doc {
    pub server: String,
    pub(crate) path: PathBuf,
    pub(crate) language: &'static str,
    pub uri: Uri,
    pub version: i32,
    /// What each `didChange` sent, newest last, for mapping a publish made
    /// for an older version: the version and its edits, `None` when the
    /// whole text went (the edits are unknown). At most `SENT_KEEP`.
    sent: std::collections::VecDeque<(i32, Option<Vec<DocEdit>>)>,
    /// `didOpen` sent and not closed since.
    opened: bool,
    /// `didClose` sent after a `didOpen` unregistration: no changes until it is opened again.
    pub(crate) closed: bool,
    /// The change kind of the last sync; from `NONE` to another the next change sends the whole text.
    kind: TextDocumentSyncKind,
    /// Edits of a pass could not be sent (no capabilities then): the next change sends the whole text.
    pub(crate) resync: bool,
}

/// How `client` wants `doc` synced, once it runs.
pub(crate) fn sync_caps(client: &Client, doc: DocRef<'_>) -> Option<SyncCaps> {
    Some(Caps { fixed: client.capabilities()?, registry: &client.registry, doc: Some(doc) }.sync())
}

impl Doc {
    /// The edits sent after `version`, in order; `None` when they are not
    /// all known (older than `sent` reaches, a whole-text change between,
    /// or a version this document never had).
    pub(crate) fn edits_since(&self, version: i32) -> Option<impl Iterator<Item = &DocEdit>> {
        if version > self.version {
            return None;
        }
        let later = self.sent.iter().filter(move |(v, _)| *v > version);
        if version < self.version && self.sent.front().is_none_or(|(v, _)| *v > version + 1) {
            return None;
        }
        if later.clone().any(|(_, e)| e.is_none()) {
            return None;
        }
        Some(later.flat_map(|(_, e)| e.iter().flatten()))
    }

    /// The document as a registration's document selector sees it.
    pub(crate) fn doc_ref(&self) -> DocRef<'_> {
        DocRef { language_id: sync::language_id(self.language), path: &self.path }
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Progress {
    pub(crate) title: String,
    pub(crate) message: Option<String>,
    pub(crate) percentage: Option<u32>,
}

impl LspService {
    /// Stop every server and wait (at most `SHUTDOWN_TIMEOUT`) for them to
    /// exit (quit).
    pub(crate) async fn shutdown_all(&mut self) {
        let stops: Vec<_> = self.clients.drain().map(|(_, c)| c.shutdown()).collect();
        futures::future::join_all(stops).await;
    }

    /// Stop every server in the background and forget the documents (root
    /// switch, restart).
    pub(crate) fn reset(&mut self) {
        for (_, c) in self.clients.drain() {
            tokio::spawn(c.shutdown());
        }
        self.docs.clear();
        self.extra_docs.clear();
        self.detached.clear();
        self.progress.clear();
        self.diagnostics.clear();
        self.inflight.clear();
        self.ws_symbols = Default::default();
        self.signature_explicit = false;
        self.completion.request = None;
        self.completion.accepting = None;
        self.completion.docs = None;
        // The rename dialog's option is a session choice, not server state.
        let rename_in_text = self.edit.rename_in_text;
        self.edit = Default::default();
        self.edit.rename_in_text = rename_in_text;
        self.lightbulb = Default::default();
        self.doc_highlight = Default::default();
        self.inlay = Default::default();
        self.semantic = Default::default();
        self.file_ops.clear();
        self.outside.clear();
        self.outside_watcher = None;
    }

    /// A service with nothing running and the inlay hints switched `shown`.
    pub(crate) fn with_inlays(shown: bool) -> Self {
        Self { inlays_shown: shown, ..Default::default() }
    }

    /// Whether a spinner is shown (a server starting or busy).
    pub(crate) fn busy(&self) -> bool {
        !self.progress.is_empty() || self.clients.values().any(|c| matches!(c.state, State::Starting))
    }

    pub(crate) fn name_of(&self, server: ServerId) -> Option<String> {
        self.clients.values().find(|c| c.id == server).map(|c| c.name.clone())
    }

    /// Start `server` as client `key` (its name, or its scratch client's)
    /// rooted at `root`. A command that cannot start is remembered as
    /// missing and reported once.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start(
        &mut self,
        server: &ServerConfig,
        cfg: &LspConfig,
        root: &Path,
        generation: u64,
        bus: &tokio::sync::mpsc::UnboundedSender<crate::event::AppMsg>,
        key: String,
        init_options: Option<Value>,
    ) -> Option<(Level, String)> {
        let conn = match &mut self.connector {
            Connector::Process => crate::lsp::client::spawn_process(&key, &server.command, root),
            #[cfg(test)]
            Connector::Fake(connect) => connect(&key),
        };
        let name = &server.name;
        let conn = match conn {
            Ok(conn) => conn,
            Err(e) => {
                self.missing.insert(name.clone());
                return Some(if e.kind() == std::io::ErrorKind::NotFound {
                    let program = &server.command[0];
                    let which = if program == name { String::new() } else { format!(" ({program})") };
                    (
                        Level::Info,
                        format!("Language server {name} not found{which}: install it, or set its command in [lsp.servers.{name}]"),
                    )
                } else {
                    (Level::Warn, format!("Language server {name} could not start: {e}"))
                });
            }
        };
        self.last_id += 1;
        tracing::info!("starting language server {name} ({:?}) in {}", server.command, root.display());
        let spec = StartSpec {
            id: self.last_id,
            name: key.clone(),
            root: root.to_path_buf(),
            generation,
            init_options,
            startup_timeout: std::time::Duration::from_millis(cfg.startup_timeout_ms),
            request_timeout: std::time::Duration::from_millis(cfg.request_timeout_ms),
            watch_files: self.watch_files && !self.outside_failed,
        };
        self.clients.insert(key, Client::start(spec, conn, bus.clone()));
        None
    }

    /// Close buffer `id`'s documents: on its main server and on the extra ones.
    pub(crate) fn close_doc(&mut self, id: BufferId) {
        if let Some(doc) = self.docs.remove(&id) {
            close_on(&self.clients, &doc);
        }
        let keys: Vec<_> = self.extra_docs.keys().filter(|(b, _)| *b == id).cloned().collect();
        for key in keys {
            if let Some(doc) = self.extra_docs.remove(&key) {
                close_on(&self.clients, &doc);
            }
        }
    }

    /// Whether client `client` is an extra server's.
    pub(crate) fn is_extra(&self, client: &str) -> bool {
        let name = crate::lsp::server_name(client);
        self.servers.as_ref().is_some_and(|s| s.iter().any(|s| s.extra && s.name == name))
    }

    /// Whether buffer `id` is open on any server.
    pub(crate) fn has_doc(&self, id: BufferId) -> bool {
        self.docs.contains_key(&id) || self.extra_docs.keys().any(|(b, _)| *b == id)
    }

    /// Stop client `key` and forget its documents (the caller also calls
    /// `App::format_server_gone`).
    pub(crate) fn stop_client(&mut self, key: &str, buffers: &mut [Buffer]) {
        let Some(client) = self.clients.remove(key) else { return };
        let id = client.id;
        tokio::spawn(client.shutdown());
        self.server_gone(key, id, buffers);
        self.detached.remove(key);
    }

    /// Forget the documents and progress of a server that went away.
    pub(crate) fn server_gone(&mut self, name: &str, server: ServerId, buffers: &mut [Buffer]) {
        self.docs.retain(|_, d| d.server != name);
        self.extra_docs.retain(|(_, n), _| n != name);
        self.progress.retain(|p| p.0 != server);
        self.diagnostics.clear_server(name);
        for b in buffers.iter_mut() {
            if !self.has_doc(b.id) {
                untrack(b);
            } else if !self.docs.contains_key(&b.id) {
                drop_server_state(b);
            }
        }
    }
}

/// The server that gets `detachedFiles` for its scratch client.
pub(crate) const RUST_ANALYZER: &str = "rust-analyzer";

/// The scratch files `server` serves: those in `dir` whose language is one
/// of its languages, and the open ones given, sorted and deduplicated. A
/// small directory read on the main thread, once per scratch client start.
pub(crate) fn scratch_files<'a>(dir: &Path, server: &ServerConfig, open: impl Iterator<Item = &'a Path>) -> Vec<PathBuf> {
    let on_disk = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| crate::editor::syntax::detect(p).is_some_and(|def| server.languages.iter().any(|l| l == def.name)));
    let mut files: Vec<PathBuf> = on_disk.chain(open.map(Path::to_path_buf)).collect();
    files.sort();
    files.dedup();
    files
}

/// `initializationOptions` of a scratch client: rust-analyzer's own with
/// `detachedFiles` set to `files`; none for other servers.
pub(crate) fn scratch_init_options(server: &ServerConfig, files: &[PathBuf]) -> Option<Value> {
    if server.name != RUST_ANALYZER {
        return None;
    }
    let mut options = server.init_options.clone().filter(Value::is_object).unwrap_or_else(|| json!({}));
    options["detachedFiles"] = files.iter().map(|p| p.to_string_lossy().into_owned()).collect();
    Some(options)
}

/// Stop recording edits for the language server.
pub(crate) fn untrack(b: &mut Buffer) {
    b.lsp_tracked = false;
    b.lsp_pending.clear();
    b.lsp_full_resync = false;
    drop_server_state(b);
}

/// Forget what only the main server put on a buffer.
pub(crate) fn drop_server_state(b: &mut Buffer) {
    b.inlays.clear();
    b.semantic.clear();
}

/// `didClose` of `doc` on its client, when it is open there and the client wants it.
pub(crate) fn close_on(clients: &HashMap<String, Client>, doc: &Doc) {
    if doc.opened
        && let Some(c) = clients.get(&doc.server)
        && sync_caps(c, doc.doc_ref()).is_some_and(|caps| caps.close)
    {
        c.notify("textDocument/didClose", json!({"textDocument": {"uri": doc.uri}}));
    }
}

/// `didOpen` of `buf` on `client` (as client `key`); `None` while the client has no capabilities.
pub(crate) fn open_doc(client: &Client, buf: &Buffer, language: &'static str, path: &Path, key: String) -> Option<Doc> {
    let doc_ref = DocRef { language_id: sync::language_id(language), path };
    let (Some(caps), Some(uri)) = (sync_caps(client, doc_ref), sync::uri(path)) else { return None };
    if caps.open {
        let item = json!({"uri": uri, "languageId": sync::language_id(language), "version": 1, "text": buf.text()});
        client.notify("textDocument/didOpen", json!({"textDocument": item}));
    }
    Some(Doc {
        server: key,
        path: path.to_path_buf(),
        language,
        uri,
        version: 1,
        sent: Default::default(),
        opened: caps.open,
        closed: false,
        kind: caps.change,
        resync: false,
    })
}

/// Bring `doc` up to date with `buf`: `didOpen` when it is due, else `didChange` with the `edits`
/// recorded since the last pass (the whole text when `full`).
pub(crate) fn sync_doc(client: &Client, doc: &mut Doc, buf: &Buffer, edits: &[DocEdit], full: bool) {
    let Some(caps) = sync_caps(client, doc.doc_ref()) else {
        doc.resync |= full || !edits.is_empty();
        return;
    };
    if caps.open && !doc.opened {
        doc.version += 1;
        let item = json!({"uri": doc.uri, "languageId": sync::language_id(doc.language), "version": doc.version, "text": buf.text()});
        client.notify("textDocument/didOpen", json!({"textDocument": item}));
        doc.sent.push_back((doc.version, None));
        if doc.sent.len() > SENT_KEEP {
            doc.sent.pop_front();
        }
        doc.opened = true;
        doc.closed = false;
        doc.kind = caps.change;
        doc.resync = false;
        return;
    }
    if !caps.open && doc.opened {
        if caps.close {
            client.notify("textDocument/didClose", json!({"textDocument": {"uri": doc.uri}}));
        }
        doc.opened = false;
        doc.closed = caps.close;
    }
    if doc.closed {
        doc.kind = caps.change;
        return;
    }
    let switched = doc.kind == TextDocumentSyncKind::NONE && caps.change != TextDocumentSyncKind::NONE;
    let full = full || doc.resync || switched;
    if edits.is_empty() && !full {
        doc.kind = caps.change;
        return;
    }
    doc.version += 1;
    let sent = (!full).then(|| edits.to_vec());
    doc.sent.push_back((doc.version, sent));
    if doc.sent.len() > SENT_KEEP {
        doc.sent.pop_front();
    }
    let changes = match caps.change {
        TextDocumentSyncKind::INCREMENTAL if !full => edits.iter().map(|e| e.change_event()).collect(),
        TextDocumentSyncKind::NONE => Vec::new(),
        _ => vec![lsp_types::TextDocumentContentChangeEvent { range: None, range_length: None, text: buf.text() }],
    };
    if !changes.is_empty() {
        let params = json!({"textDocument": {"uri": doc.uri, "version": doc.version}, "contentChanges": changes});
        client.notify("textDocument/didChange", params);
    }
    doc.kind = caps.change;
    doc.resync = false;
}
