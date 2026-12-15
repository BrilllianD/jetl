//! One language server: the process (own session, killed with its process
//! group), a driver task that owns the connection and the pending requests,
//! and the [`Client`] handle the app keeps.
//!
//! The driver sends `initialize` first and holds everything else back until
//! the answer arrives (then `initialized` and the held messages go out, and
//! the app gets `LspMsg::Started`). Responses to the app's requests come back
//! with the request's [`PendingTag`]; server requests and notifications are
//! forwarded as they are. [`Client::shutdown`] sends `shutdown` and `exit`
//! and waits up to two seconds before killing the group.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use lsp_types::{
    CallHierarchyClientCapabilities, ChangeAnnotationWorkspaceEditClientCapabilities, ClientCapabilities, ClientInfo,
    CodeActionCapabilityResolveSupport, CodeActionClientCapabilities, CodeActionKindLiteralSupport, CodeActionLiteralSupport,
    CompletionClientCapabilities, CompletionItemCapability, CompletionItemCapabilityResolveSupport, CompletionItemKind,
    CompletionItemKindCapability, DiagnosticTag, DidChangeWatchedFilesClientCapabilities, DocumentFormattingClientCapabilities,
    DocumentHighlightClientCapabilities, DocumentRangeFormattingClientCapabilities, DocumentSymbolClientCapabilities,
    ExecuteCommandClientCapabilities, FailureHandlingKind, GeneralClientCapabilities, GotoCapability, HoverClientCapabilities,
    InitializeParams, InitializeResult, InlayHintClientCapabilities, InlayHintWorkspaceClientCapabilities, MarkupKind,
    MessageActionItemCapabilities, ParameterInformationSettings, PositionEncodingKind, PublishDiagnosticsClientCapabilities,
    ReferenceClientCapabilities, RenameClientCapabilities, ResourceOperationKind, SemanticTokenModifier, SemanticTokenType,
    SemanticTokensClientCapabilities, SemanticTokensClientCapabilitiesRequests, SemanticTokensFullOptions,
    SemanticTokensWorkspaceClientCapabilities, ShowMessageRequestClientCapabilities, SignatureHelpClientCapabilities,
    SignatureInformationSettings, TagSupport, TextDocumentClientCapabilities, TextDocumentSyncClientCapabilities, TokenFormat,
    TypeHierarchyClientCapabilities, WindowClientCapabilities, WorkspaceClientCapabilities, WorkspaceEditClientCapabilities,
    WorkspaceFileOperationsClientCapabilities, WorkspaceFolder, WorkspaceSymbolClientCapabilities,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, BufReader};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;

use super::transport::{self, Incoming, Outgoing, RequestId, ResponseError};
use super::{LspMsg, PendingTag, ServerId, sync};
use crate::event::AppMsg;
use crate::util::proc::{kill_group, new_session, new_session_with};

/// How long [`Client::shutdown`] waits for the server to exit.
pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
/// Messages held back while the server initializes; older ones go first.
const MAX_QUEUED: usize = 64;
/// The ids of the driver's own requests (the app's start at 1).
const INITIALIZE_ID: i64 = 0;
const SHUTDOWN_ID: i64 = -1;

/// A connection to a server: its stdout and stdin, and the process.
pub struct Conn {
    pub reader: Box<dyn AsyncRead + Send + Unpin>,
    pub writer: Box<dyn AsyncWrite + Send + Unpin>,
    /// `None` for an in-process server (tests).
    pub child: Option<tokio::process::Child>,
}

/// Start `argv` in `cwd` as a server: a new session (no controlling
/// terminal; [`kill_group`](crate::util::proc::kill_group) stops it with everything it started), stdin and
/// stdout for the protocol, stderr to the log.
pub fn spawn_process(name: &str, argv: &[String], cwd: &Path) -> std::io::Result<Conn> {
    spawn_server(name, argv, cwd, false)
}

/// [`spawn_process`], and on Linux the kernel sends the child SIGKILL when the calling thread ends. Called on the main
/// loop's thread, that is when jetl dies, however it dies, with nothing for jetl to do at that moment. SIGKILL, because
/// it is the only signal that acts on a stopped process. Do not call it from a tokio worker or a blocking thread: the
/// child would die with that thread. Only the child is reached, not what it started.
pub fn spawn_tied_to_thread(name: &str, argv: &[String], cwd: &Path) -> std::io::Result<Conn> {
    spawn_server(name, argv, cwd, true)
}

/// The command shared by the stdio and the logged spawn: own session, `tied` as in [`spawn_tied_to_thread`].
fn server_command(argv: &[String], cwd: &Path, tied: bool) -> std::io::Result<tokio::process::Command> {
    let program = argv.first().filter(|p| !p.is_empty()).ok_or_else(|| std::io::Error::other("empty command"))?;
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(&argv[1..]).current_dir(cwd);
    #[cfg(target_os = "linux")]
    if tied {
        let parent = std::process::id() as libc::pid_t;
        new_session_with(&mut cmd, move || {
            // SAFETY: prctl and getppid are async-signal-safe and touch no memory of the parent. The errors do not allocate.
            unsafe {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // A parent that died before the line above sent nothing, and will not.
                if libc::getppid() != parent {
                    return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                }
            }
            Ok(())
        });
        return Ok(cmd);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = tied;
    new_session(&mut cmd);
    Ok(cmd)
}

/// Called with each output line of an adapter, as logged (lossy, without the line end).
pub type LineTap = Arc<dyn Fn(&str) + Send + Sync>;

/// The longest piece of an output line that is logged and tapped at once.
const MAX_LOG_LINE: usize = 16 * 1024;

/// Log `r` line by line at debug level as `"{name} {stream}: …"`, then hand the line to `tap`.
fn log_lines(name: String, stream: &'static str, r: impl AsyncRead + Send + Unpin + 'static, tap: Option<LineTap>) {
    tokio::spawn(async move { pump_lines(&name, stream, r, tap).await });
}

/// The body of [`log_lines`]. A line over [`MAX_LOG_LINE`] bytes comes in several pieces.
async fn pump_lines(name: &str, stream: &str, r: impl AsyncRead + Unpin, tap: Option<LineTap>) {
    // By bytes: stopping at a line that is not UTF-8 would close the pipe and kill the writer with SIGPIPE.
    let mut r = BufReader::new(r);
    let mut line = Vec::new();
    while (&mut r).take(MAX_LOG_LINE as u64).read_until(b'\n', &mut line).await.is_ok_and(|n| n > 0) {
        let text = String::from_utf8_lossy(&line);
        let shown = text.strip_suffix('\n').map_or(&*text, |t| t.strip_suffix('\r').unwrap_or(t));
        tracing::debug!("{name} {stream}: {shown}");
        if let Some(tap) = &tap {
            tap(shown);
        }
        line.clear();
    }
}

fn spawn_server(name: &str, argv: &[String], cwd: &Path, tied: bool) -> std::io::Result<Conn> {
    let mut cmd = server_command(argv, cwd, tied)?;
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let (Some(stdin), Some(stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take()) else {
        return Err(std::io::Error::other("no pipes to the server"));
    };
    log_lines(name.to_string(), "stderr", stderr, None);
    Ok(Conn { reader: Box::new(stdout), writer: Box::new(stdin), child: Some(child) })
}

/// Start `argv` in `cwd` in its own session for an adapter that talks over a socket: stdin null, stdout and stderr
/// to the log at debug level, after one line with the command line itself. The caller owns the child (`kill_on_drop`).
pub fn spawn_logged(name: &str, argv: &[String], cwd: &Path) -> std::io::Result<tokio::process::Child> {
    spawn_logged_with(name, argv, cwd, None)
}

/// [`spawn_logged`], and every line of stdout and stderr also goes to `tap`.
pub fn spawn_logged_tapped(name: &str, argv: &[String], cwd: &Path, tap: LineTap) -> std::io::Result<tokio::process::Child> {
    spawn_logged_with(name, argv, cwd, Some(tap))
}

fn spawn_logged_with(name: &str, argv: &[String], cwd: &Path, tap: Option<LineTap>) -> std::io::Result<tokio::process::Child> {
    let mut cmd = server_command(argv, cwd, false)?;
    tracing::debug!("{name}: spawning {argv:?}");
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    if let Some(out) = child.stdout.take() {
        log_lines(name.to_string(), "stdout", out, tap.clone());
    }
    if let Some(err) = child.stderr.take() {
        log_lines(name.to_string(), "stderr", err, tap);
    }
    Ok(child)
}

/// What the driver needs to start a server.
#[derive(Debug, Clone)]
pub struct StartSpec {
    pub id: ServerId,
    pub name: String,
    pub root: PathBuf,
    /// Workspace generation, carried by every `LspMsg`.
    pub generation: u64,
    pub init_options: Option<Value>,
    pub startup_timeout: Duration,
    pub request_timeout: Duration,
    /// Whether `initialize` offers `workspace.didChangeWatchedFiles`.
    pub watch_files: bool,
}

/// Where a server is in its life.
#[derive(Debug)]
pub enum State {
    /// Waiting for the answer to `initialize`.
    Starting,
    Running(Box<lsp_types::ServerCapabilities>),
    /// Failed to start, crashed or exited; not restarted until
    /// `lsp.restart`.
    Failed(#[allow(dead_code, reason = "why the server stopped; no view reads it yet")] String),
}

enum Command {
    Send(Outgoing, Option<PendingTag>),
    Shutdown(oneshot::Sender<()>),
}

/// The app's handle on a server. Dropping it kills the server's process
/// group; [`Client::shutdown`] asks it to exit first.
pub struct Client {
    pub id: ServerId,
    pub name: String,
    pub state: State,
    next_id: i64,
    cmds: UnboundedSender<Command>,
    /// The process group, shared with the driver, which clears it once the
    /// group is killed and the server reaped (so a reused id is never
    /// signalled); 0 for an in-process server.
    pid: Arc<AtomicU32>,
    /// The server's dynamic registrations (`client/registerCapability`),
    /// kept by the app on the main thread; gone with the `Client`.
    pub registry: super::registry::Registry,
    /// Whether this server was offered `didChangeWatchedFiles`.
    pub watch_files: bool,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client").field("id", &self.id).field("name", &self.name).field("state", &self.state).finish()
    }
}

impl Client {
    /// Start the driver over `conn`; it reports on `bus`.
    pub fn start(spec: StartSpec, conn: Conn, bus: UnboundedSender<AppMsg>) -> Self {
        let pid = Arc::new(AtomicU32::new(conn.child.as_ref().and_then(|c| c.id()).unwrap_or(0)));
        let (cmds, rx) = mpsc::unbounded_channel();
        let (id, name, watch_files) = (spec.id, spec.name.clone(), spec.watch_files);
        tokio::spawn(drive(spec, conn, rx, bus, Arc::clone(&pid)));
        Self { id, name, state: State::Starting, next_id: 1, cmds, pid, registry: Default::default(), watch_files }
    }

    pub fn capabilities(&self) -> Option<&lsp_types::ServerCapabilities> {
        match &self.state {
            State::Running(caps) => Some(caps),
            _ => None,
        }
    }

    pub fn notify(&self, method: &str, params: Value) {
        let _ = self.cmds.send(Command::Send(Outgoing::notification(method, params), None));
    }

    /// Send a request; its answer comes back as `LspMsg::Response` with
    /// `tag`. Returns the id, for `$/cancelRequest`.
    pub fn request(&mut self, method: &str, params: Value, tag: PendingTag) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        let _ = self.cmds.send(Command::Send(Outgoing::Request { id, method: method.into(), params }, Some(tag)));
        id
    }

    /// Tell the server request `id` is no longer wanted
    /// (`$/cancelRequest`). Its answer (often a `RequestCancelled` error)
    /// still arrives and is dropped by its seq.
    pub fn cancel(&self, id: i64) {
        self.notify("$/cancelRequest", json!({ "id": id }));
    }

    /// Answer a server request.
    pub fn respond(&self, id: RequestId, result: Result<Value, ResponseError>) {
        let _ = self.cmds.send(Command::Send(Outgoing::Response { id, result }, None));
    }

    /// Ask the server to shut down and exit; the future ends when it has,
    /// or after [`SHUTDOWN_TIMEOUT`], and kills the process group either way.
    pub fn shutdown(mut self) -> impl Future<Output = ()> + Send + 'static {
        let (done, wait) = oneshot::channel();
        let _ = self.cmds.send(Command::Shutdown(done));
        // Dropping `self` must not kill the server before it could exit.
        let pid = std::mem::take(&mut self.pid);
        let name = self.name.clone();
        async move {
            if tokio::time::timeout(SHUTDOWN_TIMEOUT, wait).await.is_err() {
                tracing::info!("{name} did not exit in time; killing it");
            }
            kill_group(pid.load(Ordering::SeqCst));
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        kill_group(self.pid.load(Ordering::SeqCst));
    }
}

/// Semantic tokens: `/full` without delta and `/range`, relative data, every
/// standard type and modifier, no overlapping or multi-line tokens.
fn semantic_tokens_capabilities() -> SemanticTokensClientCapabilities {
    let types = [
        SemanticTokenType::NAMESPACE,
        SemanticTokenType::TYPE,
        SemanticTokenType::CLASS,
        SemanticTokenType::ENUM,
        SemanticTokenType::INTERFACE,
        SemanticTokenType::STRUCT,
        SemanticTokenType::TYPE_PARAMETER,
        SemanticTokenType::PARAMETER,
        SemanticTokenType::VARIABLE,
        SemanticTokenType::PROPERTY,
        SemanticTokenType::ENUM_MEMBER,
        SemanticTokenType::EVENT,
        SemanticTokenType::FUNCTION,
        SemanticTokenType::METHOD,
        SemanticTokenType::MACRO,
        SemanticTokenType::KEYWORD,
        SemanticTokenType::MODIFIER,
        SemanticTokenType::COMMENT,
        SemanticTokenType::STRING,
        SemanticTokenType::NUMBER,
        SemanticTokenType::REGEXP,
        SemanticTokenType::OPERATOR,
        SemanticTokenType::DECORATOR,
    ];
    let modifiers = [
        SemanticTokenModifier::DECLARATION,
        SemanticTokenModifier::DEFINITION,
        SemanticTokenModifier::READONLY,
        SemanticTokenModifier::STATIC,
        SemanticTokenModifier::DEPRECATED,
        SemanticTokenModifier::ABSTRACT,
        SemanticTokenModifier::ASYNC,
        SemanticTokenModifier::MODIFICATION,
        SemanticTokenModifier::DOCUMENTATION,
        SemanticTokenModifier::DEFAULT_LIBRARY,
    ];
    SemanticTokensClientCapabilities {
        dynamic_registration: Some(true),
        requests: SemanticTokensClientCapabilitiesRequests {
            range: Some(true),
            full: Some(SemanticTokensFullOptions::Delta { delta: Some(false) }),
        },
        token_types: types.to_vec(),
        token_modifiers: modifiers.to_vec(),
        formats: vec![TokenFormat::RELATIVE],
        overlapping_token_support: Some(false),
        multiline_token_support: Some(false),
        server_cancel_support: None,
        augments_syntax_tokens: None,
    }
}

/// What jetl supports, sent with `initialize`. Positions are UTF-16 only;
/// dynamic registration where `Caps::has` honours it (`lsp::caps`); file
/// operations (`will*Files`, `did*Files`) from the Project tree;
/// `didChangeWatchedFiles` only while jetl's file watcher runs (`watch_files`).
pub fn client_capabilities(watch_files: bool) -> ClientCapabilities {
    ClientCapabilities {
        general: Some(GeneralClientCapabilities { position_encodings: Some(vec![PositionEncodingKind::UTF16]), ..Default::default() }),
        text_document: Some(TextDocumentClientCapabilities {
            synchronization: Some(TextDocumentSyncClientCapabilities {
                dynamic_registration: Some(true),
                did_save: Some(true),
                ..Default::default()
            }),
            publish_diagnostics: Some(PublishDiagnosticsClientCapabilities {
                related_information: Some(true),
                tag_support: Some(TagSupport { value_set: vec![DiagnosticTag::UNNECESSARY, DiagnosticTag::DEPRECATED] }),
                version_support: Some(true),
                ..Default::default()
            }),
            definition: Some(GotoCapability { dynamic_registration: Some(true), link_support: Some(true) }),
            type_definition: Some(GotoCapability { dynamic_registration: Some(true), link_support: Some(true) }),
            implementation: Some(GotoCapability { dynamic_registration: Some(true), link_support: Some(true) }),
            declaration: Some(GotoCapability { dynamic_registration: Some(true), link_support: Some(true) }),
            references: Some(ReferenceClientCapabilities { dynamic_registration: Some(true) }),
            hover: Some(HoverClientCapabilities {
                dynamic_registration: Some(true),
                content_format: Some(vec![MarkupKind::Markdown, MarkupKind::PlainText]),
            }),
            signature_help: Some(SignatureHelpClientCapabilities {
                dynamic_registration: Some(true),
                signature_information: Some(SignatureInformationSettings {
                    documentation_format: Some(vec![MarkupKind::Markdown, MarkupKind::PlainText]),
                    parameter_information: Some(ParameterInformationSettings { label_offset_support: Some(true) }),
                    active_parameter_support: Some(true),
                }),
                context_support: Some(true),
            }),
            completion: Some(completion_capabilities()),
            rename: Some(RenameClientCapabilities {
                dynamic_registration: Some(true),
                prepare_support: Some(true),
                honors_change_annotations: Some(true),
                ..Default::default()
            }),
            code_action: Some(code_action_capabilities()),
            document_symbol: Some(DocumentSymbolClientCapabilities {
                dynamic_registration: Some(true),
                hierarchical_document_symbol_support: Some(true),
                ..Default::default()
            }),
            formatting: Some(DocumentFormattingClientCapabilities { dynamic_registration: Some(true) }),
            range_formatting: Some(DocumentRangeFormattingClientCapabilities { dynamic_registration: Some(true) }),
            inlay_hint: Some(InlayHintClientCapabilities { dynamic_registration: Some(true), resolve_support: None }),
            document_highlight: Some(DocumentHighlightClientCapabilities { dynamic_registration: Some(true) }),
            call_hierarchy: Some(CallHierarchyClientCapabilities { dynamic_registration: Some(true) }),
            type_hierarchy: Some(TypeHierarchyClientCapabilities { dynamic_registration: Some(true) }),
            semantic_tokens: Some(semantic_tokens_capabilities()),
            ..Default::default()
        }),
        window: Some(WindowClientCapabilities {
            work_done_progress: Some(true),
            show_message: Some(ShowMessageRequestClientCapabilities {
                message_action_item: Some(MessageActionItemCapabilities { additional_properties_support: Some(true) }),
            }),
            ..Default::default()
        }),
        workspace: Some(WorkspaceClientCapabilities {
            configuration: Some(true),
            workspace_folders: Some(true),
            apply_edit: Some(true),
            // File operations are checked with the text edits before anything changes;
            // the disk steps then run in order and stop at the first failure (abort).
            workspace_edit: Some(WorkspaceEditClientCapabilities {
                document_changes: Some(true),
                resource_operations: Some(vec![
                    ResourceOperationKind::Create,
                    ResourceOperationKind::Rename,
                    ResourceOperationKind::Delete,
                ]),
                failure_handling: Some(FailureHandlingKind::Abort),
                change_annotation_support: Some(ChangeAnnotationWorkspaceEditClientCapabilities { groups_on_label: Some(false) }),
                ..Default::default()
            }),
            symbol: Some(WorkspaceSymbolClientCapabilities { dynamic_registration: Some(true), ..Default::default() }),
            execute_command: Some(ExecuteCommandClientCapabilities { dynamic_registration: Some(true) }),
            inlay_hint: Some(InlayHintWorkspaceClientCapabilities { refresh_support: Some(true) }),
            semantic_tokens: Some(SemanticTokensWorkspaceClientCapabilities { refresh_support: Some(true) }),
            did_change_watched_files: watch_files.then_some(DidChangeWatchedFilesClientCapabilities {
                dynamic_registration: Some(true),
                relative_pattern_support: Some(true),
            }),
            file_operations: Some(WorkspaceFileOperationsClientCapabilities {
                dynamic_registration: Some(true),
                did_create: Some(true),
                will_create: Some(true),
                did_rename: Some(true),
                will_rename: Some(true),
                did_delete: Some(true),
                will_delete: Some(true),
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Completion: snippets (tabstops walked with Tab; choices and variables
/// flattened), `textEdit` and `additionalTextEdits`, resolved lazily when
/// accepting; every item kind; documentation shown beside the popup,
/// resolved lazily; labelDetails; commit characters.
fn completion_capabilities() -> CompletionClientCapabilities {
    let kinds = (1..=25).filter_map(|k| serde_json::from_value::<CompletionItemKind>(json!(k)).ok()).collect();
    CompletionClientCapabilities {
        dynamic_registration: Some(true),
        completion_item: Some(CompletionItemCapability {
            snippet_support: Some(true),
            documentation_format: Some(vec![MarkupKind::Markdown, MarkupKind::PlainText]),
            deprecated_support: Some(true),
            preselect_support: Some(true),
            insert_replace_support: Some(false),
            label_details_support: Some(true),
            commit_characters_support: Some(true),
            resolve_support: Some(CompletionItemCapabilityResolveSupport {
                properties: ["documentation", "detail", "additionalTextEdits"].map(String::from).to_vec(),
            }),
            ..Default::default()
        }),
        completion_item_kind: Some(CompletionItemKindCapability { value_set: Some(kinds) }),
        context_support: Some(true),
        ..Default::default()
    }
}

/// Code actions as literals with their kinds, resolved lazily for their
/// edit when the server supports it.
fn code_action_capabilities() -> CodeActionClientCapabilities {
    let kinds = [
        "",
        "quickfix",
        "refactor",
        "refactor.extract",
        "refactor.inline",
        "refactor.move",
        "refactor.rewrite",
        "source",
        "source.organizeImports",
    ];
    CodeActionClientCapabilities {
        dynamic_registration: Some(true),
        code_action_literal_support: Some(CodeActionLiteralSupport {
            code_action_kind: CodeActionKindLiteralSupport { value_set: kinds.map(String::from).to_vec() },
        }),
        is_preferred_support: Some(true),
        disabled_support: Some(true),
        data_support: Some(true),
        honors_change_annotations: Some(true),
        resolve_support: Some(CodeActionCapabilityResolveSupport { properties: vec!["edit".into()] }),
    }
}

#[allow(deprecated)] // `root_uri`, for servers that predate workspace folders
fn initialize_params(spec: &StartSpec) -> Value {
    let root = sync::uri(&spec.root);
    let name = spec.root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let params = InitializeParams {
        process_id: Some(std::process::id()),
        root_uri: root.clone(),
        initialization_options: spec.init_options.clone(),
        capabilities: client_capabilities(spec.watch_files),
        workspace_folders: root.map(|uri| vec![WorkspaceFolder { uri, name }]),
        client_info: Some(ClientInfo { name: "jetl".into(), version: Some(env!("CARGO_PKG_VERSION").into()) }),
        ..Default::default()
    };
    serde_json::to_value(params).unwrap_or_default()
}

/// Why the driver stopped.
enum End {
    /// Asked to (shutdown, or the handle was dropped).
    Stopped,
    Failed(String),
    Exited(String),
}

async fn wait_child(child: &mut Option<tokio::process::Child>) -> String {
    match child {
        Some(c) => match c.wait().await {
            Ok(s) => match s.code() {
                Some(code) => format!("exit code {code}"),
                None => "killed by a signal".into(),
            },
            Err(e) => e.to_string(),
        },
        None => std::future::pending().await,
    }
}

async fn drive(spec: StartSpec, conn: Conn, mut cmds: UnboundedReceiver<Command>, bus: UnboundedSender<AppMsg>, pid: Arc<AtomicU32>) {
    let Conn { reader, writer, mut child } = conn;
    let (in_tx, mut incoming) = mpsc::unbounded_channel();
    let (out, out_rx) = mpsc::unbounded_channel();
    transport::spawn_reader(spec.name.clone(), reader, in_tx);
    transport::spawn_writer(spec.name.clone(), writer, out_rx);
    let (generation, server) = (spec.generation, spec.id);
    let send = |msg: LspMsg| {
        let _ = bus.send(AppMsg::Lsp(msg));
    };
    let _ = out.send(Outgoing::Request { id: INITIALIZE_ID, method: "initialize".into(), params: initialize_params(&spec) });
    // The app's requests in flight, with when they were sent.
    let mut pending: HashMap<i64, (PendingTag, Instant)> = HashMap::new();
    let mut running = false;
    let mut held: VecDeque<(Outgoing, Option<PendingTag>)> = VecDeque::new();
    let mut shutdown: Option<oneshot::Sender<()>> = None;
    let mut cmds_open = true;
    let startup = tokio::time::sleep(spec.startup_timeout);
    tokio::pin!(startup);
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let end = loop {
        tokio::select! {
            msg = incoming.recv() => match msg {
                Some(Incoming::Response { id: RequestId::Num(INITIALIZE_ID), result }) => {
                    let init = result.map_err(|e| e.to_string()).and_then(|v| serde_json::from_value::<InitializeResult>(v).map_err(|e| e.to_string()));
                    match init {
                        Ok(init) => {
                            running = true;
                            let _ = out.send(Outgoing::notification("initialized", json!({})));
                            for (msg, tag) in held.drain(..) {
                                if let (Outgoing::Request { id, .. }, Some(tag)) = (&msg, tag) {
                                    pending.insert(*id, (tag, Instant::now()));
                                }
                                let _ = out.send(msg);
                            }
                            send(LspMsg::Started { generation, server, caps: Box::new(init.capabilities) });
                        }
                        Err(e) => break End::Failed(format!("initialize: {e}")),
                    }
                }
                Some(Incoming::Response { id: RequestId::Num(SHUTDOWN_ID), .. }) => {
                    let _ = out.send(Outgoing::notification("exit", Value::Null));
                    // A process is waited for; an in-process server is done.
                    if child.is_none() {
                        break End::Stopped;
                    }
                }
                Some(Incoming::Response { id: RequestId::Num(id), result }) => match pending.remove(&id) {
                    Some((tag, _)) => send(LspMsg::Response { generation, server, tag, result }),
                    None => tracing::debug!("{}: answer to unknown request {id}", spec.name),
                },
                Some(Incoming::Response { id, .. }) => tracing::debug!("{}: answer to unknown request {id:?}", spec.name),
                Some(Incoming::Request { id, method, params }) => send(LspMsg::ServerRequest { generation, server, id, method, params }),
                Some(Incoming::Notification { method, params }) => send(LspMsg::Notification { generation, server, method, params }),
                None if shutdown.is_some() || !cmds_open => break End::Stopped,
                None => break End::Exited(match child.is_some() {
                    true => tokio::time::timeout(Duration::from_secs(1), wait_child(&mut child)).await.unwrap_or_else(|_| "output closed".into()),
                    false => "output closed".into(),
                }),
            },
            cmd = cmds.recv(), if cmds_open => match cmd {
                Some(Command::Send(msg, tag)) if running => {
                    if let (Outgoing::Request { id, .. }, Some(tag)) = (&msg, tag) {
                        pending.insert(*id, (tag, Instant::now()));
                    }
                    let _ = out.send(msg);
                }
                Some(Command::Send(msg, tag)) => {
                    if held.len() >= MAX_QUEUED {
                        let (old, old_tag) = held.pop_front().expect("full");
                        tracing::warn!("{}: dropping {:?} queued before initialization", spec.name, old.method());
                        if let (Outgoing::Request { .. }, Some(tag)) = (&old, old_tag) {
                            let error = ResponseError::new(ResponseError::REQUEST_CANCELLED, "Dropped before the server started: too many queued messages");
                            send(LspMsg::Response { generation, server, tag, result: Err(error) });
                        }
                    }
                    held.push_back((msg, tag));
                }
                Some(Command::Shutdown(done)) => {
                    shutdown = Some(done);
                    cmds_open = false;
                    if !running {
                        break End::Stopped;
                    }
                    let _ = out.send(Outgoing::Request { id: SHUTDOWN_ID, method: "shutdown".into(), params: Value::Null });
                }
                // The handle was dropped: the process group is killed.
                None => break End::Stopped,
            },
            status = wait_child(&mut child) => {
                child = None;
                break if shutdown.is_some() { End::Stopped } else { End::Exited(status) };
            }
            _ = &mut startup, if !running => {
                break End::Failed(format!("no answer to initialize in {} s", spec.startup_timeout.as_secs_f32()));
            }
            _ = tick.tick() => {
                let now = Instant::now();
                let late: Vec<i64> = pending.iter().filter(|(_, (_, at))| now - *at >= spec.request_timeout).map(|(id, _)| *id).collect();
                for id in late {
                    let Some((tag, _)) = pending.remove(&id) else { continue };
                    let error = ResponseError::new(-32803, format!("no answer in {} s", spec.request_timeout.as_secs_f32()));
                    send(LspMsg::Response { generation, server, tag, result: Err(error) });
                    let _ = out.send(Outgoing::notification("$/cancelRequest", json!({"id": id})));
                }
            }
        }
    };
    // The writer sends what is queued (`exit`), then closes stdin.
    drop(out);
    match end {
        End::Stopped => tracing::debug!("{} stopped", spec.name),
        End::Failed(error) => {
            tracing::warn!("{} failed: {error}", spec.name);
            send(LspMsg::Failed { generation, server, error });
        }
        End::Exited(status) => {
            tracing::warn!("{} exited: {status}", spec.name);
            send(LspMsg::Exited { generation, server, status });
        }
    }
    // Whatever the server left running goes with its group.
    kill_group(pid.swap(0, Ordering::SeqCst));
    if let Some(mut c) = child {
        let _ = c.wait().await;
    }
    if let Some(done) = shutdown {
        let _ = done.send(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::fake;
    use crate::lsp::transport::{read_frame, write_frame};
    use tokio::io::{BufReader, DuplexStream};

    #[cfg(unix)]
    #[tokio::test]
    async fn a_server_writing_bad_utf8_to_stderr_lives_on() {
        let script = r"printf '\377\n' >&2; sleep 0.2; printf 'more\n' >&2; echo alive";
        let argv = ["sh", "-c", script].map(String::from);
        let Conn { mut reader, child, .. } = spawn_process("test", &argv, Path::new("/tmp")).unwrap();
        let mut out = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut reader, &mut out).await.unwrap();
        assert_eq!(out, "alive\n");
        drop(child);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_logged_runs_in_its_own_session_without_stdin() {
        let dir = std::env::temp_dir().join(format!("jetl-test-spawn-logged-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("f");
        let script = format!("read x; echo $? > {}", out.display());
        let argv = ["sh", "-c", script.as_str()].map(String::from);
        let mut child = spawn_logged("test", &argv, Path::new("/tmp")).unwrap();
        let pid = child.id().unwrap() as libc::pid_t;
        // SAFETY: getpgid only reads the process table.
        assert_eq!(unsafe { libc::getpgid(pid) }, pid, "its own session leads its own group");
        tokio::time::timeout(Duration::from_secs(5), child.wait()).await.expect("exits in time").unwrap();
        assert_eq!(std::fs::read_to_string(&out).unwrap().trim(), "1", "read hit EOF on a null stdin");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn spawn_process_leads_its_own_group() {
        let mut conn = spawn_process("test", &["sleep".into(), "5".into()], Path::new("/tmp")).unwrap();
        let pid = conn.child.as_ref().unwrap().id().unwrap();
        // SAFETY: getpgid only reads the process table.
        let pgid = unsafe { libc::getpgid(pid as libc::pid_t) };
        kill_group(pid);
        let _ = conn.child.as_mut().unwrap().wait().await;
        assert_eq!(pgid, pid as libc::pid_t);
    }

    /// A `tracing` writer into a shared buffer.
    #[derive(Clone, Default)]
    struct LogBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for LogBuf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl LogBuf {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    /// A subscriber that wants nothing: no callsite registers through it and it reports an `OFF` max level.
    struct Silent;

    impl tracing::Subscriber for Silent {
        fn register_callsite(&self, _: &'static tracing::Metadata<'static>) -> tracing::subscriber::Interest {
            tracing::subscriber::Interest::never()
        }
        fn max_level_hint(&self) -> Option<tracing::level_filters::LevelFilter> {
            Some(tracing::level_filters::LevelFilter::OFF)
        }
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            false
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(0xDEAD)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, _: &tracing::Event<'_>) {}
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// Register a never-dropped dispatcher so tracing-core never decides callsite interest with a single dispatcher
    /// (yman 622). `NoSubscriber` has no `max_level_hint`, so registering it raised `MAX_LEVEL` to TRACE while
    /// `has_just_one` was still true; with an `OFF` hint the level first rises in the same `register_dispatch` that
    /// makes `has_just_one` false (tracing-core 0.1.36). The ordering relies on x86_64 (TSO) memory ordering, and on
    /// `capture_log` being the only code here that creates a dispatcher.
    fn hold_silent_dispatcher() {
        SILENT_GUARD.get_or_init(|| tracing::Dispatch::new(Silent));
    }

    /// The never-dropped guard dispatcher of `hold_silent_dispatcher`.
    static SILENT_GUARD: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();

    /// Set when a capture subscriber registered before `SILENT_GUARD` was held. Sticky and process-wide, so only a test
    /// that is the first `capture_log` of a fresh process may assert it.
    static CAPTURE_BEFORE_GUARD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    /// Records whether the guard dispatcher was held when the capture subscriber registered. `on_register_dispatch`
    /// runs right after tracing-core decides `has_just_one` (tracing-core 0.1.36 `callsite::register_dispatch`). It
    /// implements no `max_level_hint`, `register_callsite` or `enabled`, so the fmt subscriber's `DEBUG` hint stays.
    struct RegisterProbe;

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for RegisterProbe {
        fn on_register_dispatch(&self, _: &tracing::Dispatch) {
            if SILENT_GUARD.get().is_none() {
                CAPTURE_BEFORE_GUARD.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
    }

    /// Capture the debug log of this thread into a buffer until the guard drops.
    fn capture_log() -> (LogBuf, tracing::subscriber::DefaultGuard) {
        hold_silent_dispatcher();
        let buf = LogBuf::default();
        use tracing_subscriber::layer::SubscriberExt;
        let sub = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer({
                let buf = buf.clone();
                move || buf.clone()
            })
            .finish()
            .with(RegisterProbe);
        let guard = tracing::subscriber::set_default(sub);
        (buf, guard)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_logged_sends_stdout_and_stderr_lines_to_the_log() {
        // The current-thread runtime of `#[tokio::test]` runs the reader tasks on this thread, under this default.
        let (buf, _guard) = capture_log();
        let argv = ["sh", "-c", "echo to-out; echo to-err >&2"].map(String::from);
        let mut child = spawn_logged("adapt", &argv, Path::new("/tmp")).unwrap();
        tokio::time::timeout(Duration::from_secs(5), child.wait()).await.expect("exits in time").unwrap();
        let mut log = String::new();
        for _ in 0..250 {
            log = buf.text();
            if log.contains("adapt stdout: to-out") && log.contains("adapt stderr: to-err") {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the log lacks the adapter's lines: {log:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_logged_logs_its_argv() {
        let (buf, _guard) = capture_log();
        let argv = ["sh", "-c", "exit 0"].map(String::from);
        let mut child = spawn_logged("adapt", &argv, Path::new("/tmp")).unwrap();
        tokio::time::timeout(Duration::from_secs(5), child.wait()).await.expect("exits in time").unwrap();
        let log = buf.text();
        assert!(log.contains(r#"adapt: spawning ["sh", "-c", "exit 0"]"#), "the log lacks the argv line: {log:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_logged_tapped_sees_both_streams_and_logs_its_argv() {
        let (buf, _guard) = capture_log();
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let tap: LineTap = {
            let seen = seen.clone();
            Arc::new(move |l| seen.lock().unwrap().push(l.to_string()))
        };
        let argv = ["sh", "-c", "echo out; echo err >&2"].map(String::from);
        let mut child = spawn_logged_tapped("adapt", &argv, Path::new("/tmp"), tap).unwrap();
        tokio::time::timeout(Duration::from_secs(5), child.wait()).await.expect("exits in time").unwrap();
        for _ in 0..250 {
            if seen.lock().unwrap().len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let mut lines = seen.lock().unwrap().clone();
        lines.sort();
        assert_eq!(lines, ["err", "out"]);
        let log = buf.text();
        assert!(log.contains(r#"adapt: spawning ["sh", "-c", "echo out; echo err >&2"]"#), "the log lacks the argv line: {log:?}");
    }

    /// Callsites used only by the fresh-child checks below.
    fn capture_probe() {
        tracing::debug!("capture-log probe");
    }

    fn capture_probe_cross_thread() {
        tracing::debug!("capture-log cross-thread probe");
    }

    /// Run the `#[ignore]` child test `name` alone in a fresh process of this binary and check it passed. The max level
    /// and the callsite cache are process-global and other tests touch them, so the checks need a fresh process. The
    /// child runs only when `JETL_FRESH_CHILD` names it, which only this function sets, so a blanket `--ignored` run
    /// skips it; the stdout marker keeps a lost variable from passing vacuously.
    #[cfg(unix)]
    fn run_fresh_child(name: &str) {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--ignored", "--test-threads=1", "--nocapture"])
            .env("JETL_FRESH_CHILD", name)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "the child failed:\nstdout: {stdout}\nstderr: {stderr}");
        assert!(stdout.contains("test result: ok. 1 passed"), "the child ran no test:\nstdout: {stdout}\nstderr: {stderr}");
        assert!(stdout.contains(&format!("fresh child running: {name}")), "the child skipped:\nstdout: {stdout}\nstderr: {stderr}");
    }

    /// True when `run_fresh_child` started this child (it names the child in `JETL_FRESH_CHILD`); a blanket
    /// `--ignored` run in the shared test process skips it.
    fn started_by_parent(name: &str) -> bool {
        if std::env::var("JETL_FRESH_CHILD").as_deref() == Ok(name) {
            println!("fresh child running: {name}");
            true
        } else {
            eprintln!("{name} runs only from its parent test");
            false
        }
    }

    // Catches a guard dispatcher without an `OFF` `max_level_hint` (the old `NoSubscriber`): it raises the process-wide
    // max level to TRACE while tracing-core may still decide callsite interest with one dispatcher (yman 622).
    #[cfg(unix)]
    #[test]
    fn capture_log_raises_no_level_before_its_subscriber() {
        run_fresh_child("lsp::client::tests::capture_log_level_child");
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "child of capture_log_raises_no_level_before_its_subscriber; skips unless its parent started it"]
    fn capture_log_level_child() {
        if !started_by_parent("lsp::client::tests::capture_log_level_child") {
            return;
        }
        use tracing::level_filters::LevelFilter;
        assert_eq!(LevelFilter::current(), LevelFilter::OFF, "a fresh process starts with no level");
        hold_silent_dispatcher();
        assert_eq!(
            LevelFilter::current(),
            LevelFilter::OFF,
            "the guard dispatcher raised the max level while one dispatcher decides callsite interest"
        );
        std::thread::spawn(capture_probe).join().unwrap();
        let (buf, _g) = capture_log();
        assert_eq!(LevelFilter::current(), LevelFilter::DEBUG);
        capture_probe();
        assert!(buf.text().contains("capture-log probe"), "the probe line is lost: {:?}", buf.text());
    }

    // Catches `capture_log` not holding the guard dispatcher itself: a subscriber-less thread registers a fresh callsite
    // while only the capture subscriber is live, and the main thread's later hit of it must still be logged.
    #[cfg(unix)]
    #[test]
    fn capture_log_keeps_callsites_of_other_threads_enabled() {
        run_fresh_child("lsp::client::tests::capture_log_cross_thread_child");
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "child of capture_log_keeps_callsites_of_other_threads_enabled; skips unless its parent started it"]
    fn capture_log_cross_thread_child() {
        if !started_by_parent("lsp::client::tests::capture_log_cross_thread_child") {
            return;
        }
        let (buf, _g) = capture_log();
        // Catches `hold_silent_dispatcher()` moved after `set_default(sub)` in `capture_log`.
        assert!(
            !CAPTURE_BEFORE_GUARD.load(std::sync::atomic::Ordering::SeqCst),
            "capture_log registered its subscriber before the guard dispatcher"
        );
        std::thread::spawn(capture_probe_cross_thread).join().unwrap();
        capture_probe_cross_thread();
        assert!(buf.text().contains("capture-log cross-thread probe"), "the probe line is lost: {:?}", buf.text());
    }

    const GEN: u64 = 3;
    const SERVER: ServerId = 7;

    fn spec() -> StartSpec {
        StartSpec {
            id: SERVER,
            name: "fake".into(),
            root: PathBuf::from("/tmp/jetl-client-test"),
            generation: GEN,
            init_options: Some(json!({"k": 1})),
            startup_timeout: Duration::from_secs(5),
            request_timeout: Duration::from_secs(60),
            watch_files: false,
        }
    }

    /// The next `LspMsg` on the bus (5 s at most); checks generation and server.
    async fn next_lsp(rx: &mut UnboundedReceiver<AppMsg>) -> LspMsg {
        let msg = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.expect("an LspMsg in time").expect("the bus is open");
        let AppMsg::Lsp(msg) = msg else { panic!("not an LspMsg") };
        let (generation, server) = match &msg {
            LspMsg::Started { generation, server, .. }
            | LspMsg::Failed { generation, server, .. }
            | LspMsg::Exited { generation, server, .. }
            | LspMsg::Notification { generation, server, .. }
            | LspMsg::ServerRequest { generation, server, .. }
            | LspMsg::Response { generation, server, .. } => (*generation, *server),
        };
        assert_eq!((generation, server), (GEN, SERVER), "{msg:?}");
        msg
    }

    /// A server the test drives frame by frame (the fake answers
    /// `initialize` by itself; this one does not).
    struct Manual {
        io: BufReader<DuplexStream>,
    }

    fn manual() -> (Conn, Manual) {
        let (client_end, server_end) = tokio::io::duplex(64 * 1024);
        let (reader, writer) = tokio::io::split(client_end);
        (Conn { reader: Box::new(reader), writer: Box::new(writer), child: None }, Manual { io: BufReader::new(server_end) })
    }

    impl Manual {
        /// The next frame as JSON, `None` at end of stream (5 s at most).
        async fn read(&mut self) -> Option<Value> {
            let frame = tokio::time::timeout(Duration::from_secs(5), read_frame(&mut self.io))
                .await
                .expect("a frame or the end of the stream in time")
                .expect("readable frame");
            frame.map(|body| serde_json::from_slice(&body).expect("client sent JSON"))
        }

        async fn write(&mut self, v: Value) {
            write_frame(self.io.get_mut(), &v).await.expect("writable");
        }

        /// Answer `initialize` (the next frame) with empty capabilities.
        async fn answer_initialize(&mut self) {
            let init = self.read().await.expect("initialize");
            assert_eq!((init["method"].as_str(), &init["id"]), (Some("initialize"), &json!(0)));
            self.write(json!({"jsonrpc": "2.0", "id": 0, "result": {"capabilities": {}}})).await;
        }
    }

    #[test]
    fn code_action_kinds_include_refactor_move() {
        let c = serde_json::to_value(code_action_capabilities()).unwrap();
        let kinds = c["codeActionLiteralSupport"]["codeActionKind"]["valueSet"].as_array().unwrap();
        assert!(kinds.contains(&json!("refactor.move")), "{kinds:?}");
    }

    #[test]
    fn client_capabilities_offer_the_navigation_extras() {
        let c = serde_json::to_value(client_capabilities(false)).unwrap();
        assert_eq!(c["general"]["positionEncodings"], json!(["utf-16"]));
        for kind in ["definition", "typeDefinition", "implementation", "declaration"] {
            let cap = &c["textDocument"][kind];
            assert_eq!(cap["linkSupport"], json!(true), "{kind}");
            assert_eq!(cap["dynamicRegistration"], json!(true), "{kind}");
        }
        let help = &c["textDocument"]["signatureHelp"];
        let info = &help["signatureInformation"];
        assert_eq!(info["parameterInformation"]["labelOffsetSupport"], json!(true));
        assert_eq!(info["activeParameterSupport"], json!(true));
        assert_eq!(info["documentationFormat"], json!(["markdown", "plaintext"]));
        assert_eq!(help["contextSupport"], json!(true));
        for kind in ["callHierarchy", "typeHierarchy"] {
            assert_eq!(c["textDocument"][kind]["dynamicRegistration"], json!(true), "{kind}");
        }
        assert_eq!(c["workspace"]["symbol"]["dynamicRegistration"], json!(true));
        assert_eq!(c["textDocument"]["inlayHint"]["dynamicRegistration"], json!(true));
        assert_eq!(c["workspace"]["inlayHint"]["refreshSupport"], json!(true));
        let sem = &c["textDocument"]["semanticTokens"];
        assert_eq!(sem["requests"], json!({"full": {"delta": false}, "range": true}));
        assert_eq!(sem["dynamicRegistration"], json!(true));
        assert_eq!(sem["formats"], json!(["relative"]));
        assert_eq!((&sem["overlappingTokenSupport"], &sem["multilineTokenSupport"]), (&json!(false), &json!(false)));
        let types = sem["tokenTypes"].as_array().unwrap();
        assert!(types.len() == 23 && types.contains(&json!("parameter")) && types.contains(&json!("decorator")), "{types:?}");
        let mods = sem["tokenModifiers"].as_array().unwrap();
        assert!(mods.len() == 10 && mods.contains(&json!("defaultLibrary")), "{mods:?}");
        assert_eq!(c["workspace"]["semanticTokens"]["refreshSupport"], json!(true));
        assert_eq!(c["window"]["showMessage"]["messageActionItem"]["additionalPropertiesSupport"], json!(true));
        assert!(c["workspace"]["didChangeWatchedFiles"].is_null());
        let watching = serde_json::to_value(client_capabilities(true)).unwrap();
        assert_eq!(watching["workspace"]["didChangeWatchedFiles"]["relativePatternSupport"], json!(true));
    }

    #[tokio::test]
    async fn initialize_carries_root_options_and_client_info_then_initialized() {
        let (conn, mut server) = fake::connect(json!({}));
        let (bus, mut rx) = mpsc::unbounded_channel();
        let _client = Client::start(spec(), conn, bus);
        let init = server.recv("initialize").await;
        assert_eq!(init["id"], 0);
        let p = &init["params"];
        let root = serde_json::to_value(sync::uri(&spec().root)).unwrap();
        assert_eq!(p["processId"], json!(std::process::id()));
        assert_eq!(p["rootUri"], root);
        assert_eq!(p["workspaceFolders"], json!([{"uri": root, "name": "jetl-client-test"}]));
        assert_eq!(p["initializationOptions"], json!({"k": 1}));
        assert_eq!(p["clientInfo"], json!({"name": "jetl", "version": env!("CARGO_PKG_VERSION")}));
        assert_eq!(p["capabilities"], serde_json::to_value(client_capabilities(false)).unwrap());
        let next = server.next().await;
        assert_eq!(next["method"], "initialized");
        assert_eq!(next["params"], json!({}));
        assert!(matches!(next_lsp(&mut rx).await, LspMsg::Started { .. }));
    }

    #[tokio::test]
    async fn messages_wait_for_initialize_and_the_oldest_are_dropped_past_the_limit() {
        let (conn, mut server) = manual();
        let (bus, mut rx) = mpsc::unbounded_channel();
        let mut client = Client::start(spec(), conn, bus);
        let id = client.request("test/held", json!({}), PendingTag::Initialize);
        assert_eq!(id, 1);
        for i in 0..64 {
            client.notify("test/n", json!({"i": i}));
        }
        // The dropped request is answered at once, before the server has started.
        match next_lsp(&mut rx).await {
            LspMsg::Response { tag: PendingTag::Initialize, result: Err(e), .. } => assert_eq!(e.code, ResponseError::REQUEST_CANCELLED),
            other => panic!("expected the dropped request's error, got {other:?}"),
        }
        server.answer_initialize().await;
        assert_eq!(server.read().await.expect("initialized")["method"], "initialized");
        for i in 0..64 {
            let msg = server.read().await.expect("a held notification");
            assert_eq!(msg["method"], "test/n", "frame {i}");
            assert_eq!(msg["params"]["i"], json!(i), "frame {i}");
        }
    }

    #[tokio::test]
    async fn a_held_request_is_answered_with_its_tag() {
        let (conn, mut server) = manual();
        let (bus, mut rx) = mpsc::unbounded_channel();
        let mut client = Client::start(spec(), conn, bus);
        let id = client.request("test/held", json!({}), PendingTag::Initialize);
        server.answer_initialize().await;
        assert_eq!(server.read().await.expect("initialized")["method"], "initialized");
        let req = server.read().await.expect("the held request");
        assert_eq!((req["id"].as_i64(), req["method"].as_str()), (Some(id), Some("test/held")));
        assert_eq!(id, 1);
        server.write(json!({"jsonrpc": "2.0", "id": 1, "result": 42})).await;
        assert!(matches!(next_lsp(&mut rx).await, LspMsg::Started { .. }));
        match next_lsp(&mut rx).await {
            LspMsg::Response { tag: PendingTag::Initialize, result, .. } => assert_eq!(result.unwrap(), json!(42)),
            other => panic!("expected the tagged response, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn requests_count_from_one_and_cancel_sends_cancel_request() {
        let (conn, mut server) = fake::connect(json!({}));
        let (bus, mut rx) = mpsc::unbounded_channel();
        let mut client = Client::start(spec(), conn, bus);
        assert!(matches!(next_lsp(&mut rx).await, LspMsg::Started { .. }));
        let a = client.request("textDocument/hover", json!({}), PendingTag::Initialize);
        let b = client.request("textDocument/hover", json!({}), PendingTag::Initialize);
        assert_eq!((a, b), (1, 2));
        client.cancel(a);
        assert_eq!(server.recv("$/cancelRequest").await["params"], json!({"id": 1}));
        server.respond_error(1, ResponseError::REQUEST_CANCELLED, "cancelled");
        server.respond(2, json!("ok"));
        match next_lsp(&mut rx).await {
            LspMsg::Response { result: Err(e), .. } => assert_eq!(e.code, -32800),
            other => panic!("expected the cancelled error, got {other:?}"),
        }
        match next_lsp(&mut rx).await {
            LspMsg::Response { result: Ok(v), .. } => assert_eq!(v, json!("ok")),
            other => panic!("expected the answer, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn answers_to_unknown_ids_are_dropped_and_server_messages_forwarded() {
        let (conn, mut server) = fake::connect(json!({}));
        let (bus, mut rx) = mpsc::unbounded_channel();
        let client = Client::start(spec(), conn, bus);
        assert!(matches!(next_lsp(&mut rx).await, LspMsg::Started { .. }));
        server.respond(99, json!(1));
        server.notify("window/logMessage", json!({"type": 3, "message": "m"}));
        match next_lsp(&mut rx).await {
            LspMsg::Notification { method, .. } => assert_eq!(method, "window/logMessage"),
            other => panic!("expected the notification, got {other:?}"),
        }
        server.request(5, "workspace/configuration", json!({"items": []}));
        match next_lsp(&mut rx).await {
            LspMsg::ServerRequest { id, method, .. } => {
                assert_eq!(id, RequestId::Num(5));
                assert_eq!(method, "workspace/configuration");
            }
            other => panic!("expected the server request, got {other:?}"),
        }
        client.respond(RequestId::Num(5), Ok(json!([])));
        assert_eq!(server.response(5).await["result"], json!([]));
        client.respond(RequestId::Str("s".into()), Err(ResponseError::new(-32601, "nope")));
        let answer = server.next().await;
        assert_eq!(answer["id"], json!("s"));
        assert_eq!(answer["error"], json!({"code": -32601, "message": "nope"}));
    }

    #[tokio::test]
    async fn chunk_ends_keep_their_whitespace() {
        let bytes = ["x".repeat(MAX_LOG_LINE - 1), " y\n".to_string(), "z \r\n".to_string()].concat();
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let tap: LineTap = {
            let seen = seen.clone();
            Arc::new(move |l| seen.lock().unwrap().push(l.to_string()))
        };
        pump_lines("t", "stderr", bytes.as_bytes(), Some(tap)).await;
        let lines = seen.lock().unwrap().clone();
        assert_eq!(lines, vec!["x".repeat(MAX_LOG_LINE - 1) + " ", "y".to_string(), "z ".to_string()]);
    }

    #[tokio::test]
    async fn long_output_lines_are_cut_into_bounded_chunks() {
        let mut bytes = vec![b'a'; 40000];
        bytes.extend_from_slice(b"\nend\n");
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let tap: LineTap = {
            let seen = seen.clone();
            Arc::new(move |l| seen.lock().unwrap().push(l.to_string()))
        };
        pump_lines("t", "stderr", &bytes[..], Some(tap)).await;
        let lines = seen.lock().unwrap().clone();
        assert!(lines.iter().all(|l| l.len() <= MAX_LOG_LINE), "every line is bounded");
        assert_eq!(lines.last().map(String::as_str), Some("end"));
        assert_eq!(lines[..lines.len() - 1].concat(), "a".repeat(40000));
    }

    #[tokio::test]
    async fn a_request_without_an_answer_times_out() {
        let (conn, mut server) = fake::connect(json!({}));
        let (bus, mut rx) = mpsc::unbounded_channel();
        let mut client = Client::start(StartSpec { request_timeout: Duration::ZERO, ..spec() }, conn, bus);
        assert!(matches!(next_lsp(&mut rx).await, LspMsg::Started { .. }));
        let id = client.request("test/slow", json!({}), PendingTag::Initialize);
        match next_lsp(&mut rx).await {
            LspMsg::Response { result: Err(e), .. } => {
                assert_eq!(e.code, -32803);
                assert_eq!(e.message, "no answer in 0 s");
            }
            other => panic!("expected the timeout error, got {other:?}"),
        }
        assert_eq!(server.recv("$/cancelRequest").await["params"], json!({"id": id}));
    }

    #[tokio::test]
    async fn initialize_errors_and_silence_fail_the_server() {
        let (conn, mut server) = manual();
        let (bus, mut rx) = mpsc::unbounded_channel();
        let _client = Client::start(spec(), conn, bus);
        assert_eq!(server.read().await.expect("initialize")["method"], "initialize");
        server.write(json!({"jsonrpc": "2.0", "id": 0, "error": {"code": -32603, "message": "boom"}})).await;
        match next_lsp(&mut rx).await {
            LspMsg::Failed { error, .. } => assert_eq!(error, "initialize: boom (-32603)"),
            other => panic!("expected Failed, got {other:?}"),
        }

        let (conn, _silent) = manual();
        let (bus, mut rx) = mpsc::unbounded_channel();
        let _client = Client::start(StartSpec { startup_timeout: Duration::from_millis(20), ..spec() }, conn, bus);
        match next_lsp(&mut rx).await {
            LspMsg::Failed { error, .. } => assert_eq!(error, "no answer to initialize in 0.02 s"),
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn closed_output_reports_exited() {
        let (conn, mut server) = manual();
        let (bus, mut rx) = mpsc::unbounded_channel();
        let _client = Client::start(spec(), conn, bus);
        server.answer_initialize().await;
        assert!(matches!(next_lsp(&mut rx).await, LspMsg::Started { .. }));
        drop(server);
        match next_lsp(&mut rx).await {
            LspMsg::Exited { status, .. } => assert_eq!(status, "output closed"),
            other => panic!("expected Exited, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn shutdown_asks_then_exits() {
        let (conn, mut server) = fake::connect(json!({}));
        let (bus, mut rx) = mpsc::unbounded_channel();
        let client = Client::start(spec(), conn, bus);
        assert!(matches!(next_lsp(&mut rx).await, LspMsg::Started { .. }));
        // Ends because the driver stopped, not through the 2 s SHUTDOWN_TIMEOUT.
        tokio::time::timeout(Duration::from_millis(1500), client.shutdown()).await.expect("shutdown ends before its timeout");
        assert_eq!(server.recv("shutdown").await["id"], json!(-1));
        server.recv("exit").await;
    }

    #[tokio::test]
    async fn shutdown_while_starting_sends_nothing_more() {
        let (conn, mut server) = manual();
        let (bus, _rx) = mpsc::unbounded_channel();
        let client = Client::start(spec(), conn, bus);
        client.notify("test/n", json!({}));
        assert_eq!(server.read().await.expect("initialize")["method"], "initialize");
        tokio::time::timeout(Duration::from_millis(1500), client.shutdown()).await.expect("shutdown ends before its timeout");
        assert_eq!(server.read().await, None, "no held notification and no shutdown request");
    }
}
