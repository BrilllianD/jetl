//! Language server navigation: go to definition (Ctrl+B, Ctrl+click), find
//! usages (Alt+F7), quick documentation (Alt+Q) and quick definition
//! (Ctrl+Shift+I), all about the active buffer's caret.
//!
//! A request is sent after a sync, so the server has the text it refers
//! to, and carries a [`DocTag`]: its answer is used only while the buffer,
//! its version and the caret are what they were, and only for the newest
//! request of its purpose ([`crate::lsp::Inflight`]; a newer one cancels the
//! older with `$/cancelRequest`). Locations open in the Locations palette
//! with a preview of their line (from the open buffer, else read from disk
//! off the main thread); a single definition is jumped to, and a definition
//! that is where the caret already is lists the usages instead.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use lsp_types::{Position, Uri};
use serde_json::{Value, json};

use super::App;
use super::lsp_edit::ActionsFor;
use crate::actions::PaletteKind;
use crate::config::theme::Theme;
use crate::editor::buffer::BufferId;
use crate::editor::syntax::{self, LanguageDef};
use crate::event::{AppMsg, Level};
use crate::lsp::locations::{self, FallbackUsages, LocationItem, Target, UsagesFor};
use crate::lsp::transport::ResponseError;
use crate::lsp::{DocTag, PendingTag, pos};
use crate::symbols::scip::{self, Occ, SymId};
use crate::ui::focus::PanelId;
use crate::ui::hover::{DocLine, HoverPopup, Kind, code_lines};
use crate::ui::palette::Palette;

pub(super) use crate::lsp::caps::{
    CODE_ACTION, CODE_ACTION_RESOLVE, COMPLETION, DOCUMENT_HIGHLIGHT, DOCUMENT_SYMBOL, EXECUTE_COMMAND, FORMATTING, INLAY_HINT,
    PREPARE_RENAME, RANGE_FORMATTING, RENAME, RESOLVE, SEMANTIC_TOKENS_FULL, SEMANTIC_TOKENS_RANGE,
};
use crate::lsp::caps::{
    Caps, DECLARATION, DEFINITION, HOVER, IMPLEMENTATION, PREPARE_CALL_HIERARCHY, PREPARE_TYPE_HIERARCHY, REFERENCES, SIGNATURE_HELP,
    TYPE_DEFINITION, WILL_RENAME_FILES, WORKSPACE_SYMBOL,
};

/// In-flight slot of Quick Definition: apart from Go to Definition's `DEFINITION`.
pub(super) const QUICK_DEFINITION_SLOT: &str = "quick definition";
/// In-flight slot of the completion docs resolve: apart from an accept's `RESOLVE`.
pub(super) const COMPLETION_DOCS_SLOT: &str = "completion docs";

/// What [`UsagesJob::run`] needs, taken on the main thread (`App::usages_job`): O(1) clones only.
pub(crate) struct UsagesJob {
    name: String,
    root: PathBuf,
    /// The caret's file relative to the root, '/'-separated; None outside the root.
    from_rel: Option<String>,
    /// `SymbolIndex::reader()`.
    index: crate::symbols::index::SymbolIndex,
    /// Dirty buffers with a path under the root, a tags query and at most `MAX_FILE_BYTES`: rel path, language, text.
    dirty: Vec<(String, &'static LanguageDef, ropey::Rope)>,
    /// Every open buffer with a path, for preview lines.
    open: HashMap<PathBuf, ropey::Rope>,
}

impl UsagesJob {
    /// Uses of `name` found by the symbol index, for Find Usages without a
    /// server. Ranked: the current file, files it imports or that import it,
    /// its directory, the rest; within a group by path, line, column.
    /// Definitions are not listed. Dirty open buffers are parsed live (the
    /// index knows the saved text only). No cap; opens nothing; only reads.
    pub(crate) fn run(self) -> Vec<LocationItem> {
        let Self { name, root, from_rel, index, dirty, open } = self;
        let near: HashSet<Arc<str>> = from_rel.as_deref().map(|r| index.near_of(r)).unwrap_or_default();
        let mut live: HashMap<String, Vec<(usize, usize)>> = HashMap::new();
        let mut parser = tree_sitter::Parser::new();
        for (rel, def, rope) in &dirty {
            let refs = crate::symbols::extract_text_all(def, &mut parser, &rope.to_string()).1;
            live.insert(rel.clone(), refs.iter().filter(|r| *r.name == *name).map(|r| (r.line, r.col)).collect());
        }
        let mut hits: Vec<(u8, String, usize, usize)> = Vec::new();
        for (rel, r) in index.refs_named(&name) {
            if !live.contains_key(rel) {
                hits.push((usage_group(rel, from_rel.as_deref(), &near), rel.to_string(), r.line, r.col));
            }
        }
        for (rel, at) in &live {
            let group = usage_group(rel, from_rel.as_deref(), &near);
            hits.extend(at.iter().map(|&(line, col)| (group, rel.clone(), line, col)));
        }
        hits.sort();
        let len = name.chars().count();
        let mut disk = DiskLines::default();
        let mut items = Vec::with_capacity(hits.len());
        for (_, rel, line, col) in hits {
            let abs: PathBuf = root.join(&rel);
            let text = match open.get(&abs).filter(|r| line < r.len_lines()) {
                Some(rope) => Some(rope_line(rope, line)),
                None => disk.line(&abs, line).map(str::to_string),
            };
            items.push(LocationItem::at_name(abs, line, col, len, text.as_deref()));
        }
        items
    }
}

/// Files read from disk once each, split into lines once each (offsets as `lines_inclusive` splits).
#[derive(Default)]
pub(super) struct DiskLines(HashMap<PathBuf, Option<(String, Vec<usize>)>>);

impl DiskLines {
    /// Line `line` of `abs` without its break; None when unreadable or past the last line.
    pub(super) fn line(&mut self, abs: &Path, line: usize) -> Option<&str> {
        let (text, starts) = self
            .0
            .entry(abs.to_path_buf())
            .or_insert_with(|| {
                let text = String::from_utf8_lossy(&std::fs::read(abs).ok()?).into_owned();
                let mut starts = Vec::new();
                let mut at = 0;
                for l in crate::util::text::lines_inclusive(&text) {
                    starts.push(at);
                    at += l.len();
                }
                starts.push(text.len());
                Some((text, starts))
            })
            .as_ref()?;
        let (&from, &to) = (starts.get(line)?, starts.get(line + 1)?);
        Some(crate::git::diff::strip_eol(&text[from..to]))
    }
}

/// One SCIP row: `occ`'s columns converted to chars with the line's `text`; `word_len` marks a
/// multi-line span.
fn scip_row(abs: PathBuf, text: Option<&str>, occ: &Occ, enc: scip::Encoding, word_len: usize) -> LocationItem {
    let line = occ.span.line as usize;
    let (col, len) = match text {
        Some(t) => {
            let col = scip::to_chars(t, occ.span.start, enc);
            let len = if occ.span.single_line() { scip::to_chars(t, occ.span.end, enc).saturating_sub(col) } else { word_len };
            (col, len)
        }
        None => (occ.span.start as usize, word_len),
    };
    LocationItem::at_name(abs, line, col, len, text)
}

/// Everything SCIP Find Usages reads to build its rows; owned, runs in `spawn_blocking`.
struct ScipRowsJob {
    ix: Arc<scip::ScipIndex>,
    root: PathBuf,
    sym: SymId,
    word_len: usize,
    /// Root-relative '/'-separated paths of dirty open buffers (not fresh).
    dirty: HashSet<String>,
    /// Every open buffer with a path, for preview lines.
    open: HashMap<PathBuf, ropey::Rope>,
}

impl ScipRowsJob {
    /// Text of line `line` of `abs` (no line break): the open buffer's, else the file's on disk.
    fn line(&self, abs: &Path, line: usize, disk: &mut DiskLines) -> Option<String> {
        match self.open.get(abs).filter(|r| line < r.len_lines()) {
            Some(r) => Some(rope_line(r, line)),
            None => disk.line(abs, line).map(str::to_string),
        }
    }

    /// The rows of the fresh files, in index order.
    fn run(self) -> Vec<(String, LocationItem)> {
        let mut fresh: HashMap<&str, bool> = HashMap::new();
        let mut disk = DiskLines::default();
        let mut rows = Vec::new();
        for (rel, occ) in self.ix.occurrences_of(self.sym).into_iter().filter(|(_, o)| !o.definition) {
            let ok = *fresh.entry(rel).or_insert_with(|| {
                self.ix.doc(rel).is_some() && scip::file_fresh(&self.root.join(rel), self.dirty.contains(rel), self.ix.mtime())
            });
            if !ok {
                continue;
            }
            let abs = self.root.join(rel);
            let text = self.line(&abs, occ.span.line as usize, &mut disk);
            let enc = self.ix.doc(rel).map_or(scip::Encoding::Utf16, |d| d.encoding);
            rows.push((rel.to_string(), scip_row(abs, text.as_deref(), occ, enc, self.word_len)));
        }
        rows
    }
}

/// Everything SCIP Go to Definition reads to build its declarations; owned, runs in `spawn_blocking`.
struct ScipDefsJob {
    rows: ScipRowsJob,
    word: String,
    /// Reader copy of the symbol index, for the files that are not fresh.
    names: crate::symbols::index::SymbolIndex,
}

impl ScipDefsJob {
    /// The declarations of the symbol: exact rows of fresh files, the symbol index's rows of files that are not
    /// fresh (once per file), deduped by position, first kept.
    fn run(self) -> Vec<LocationItem> {
        let Self { rows, word, names } = self;
        let mut disk = DiskLines::default();
        let mut seen_stale: HashSet<&str> = HashSet::new();
        let mut items: Vec<LocationItem> = Vec::new();
        for (rel, occ) in rows.ix.occurrences_of(rows.sym).into_iter().filter(|(_, o)| o.definition) {
            let abs = rows.root.join(rel);
            if scip::file_fresh(&abs, rows.dirty.contains(rel), rows.ix.mtime()) {
                let text = rows.line(&abs, occ.span.line as usize, &mut disk);
                let enc = rows.ix.doc(rel).map_or(scip::Encoding::Utf16, |d| d.encoding);
                items.push(scip_row(abs, text.as_deref(), occ, enc, rows.word_len));
            } else if seen_stale.insert(rel) {
                for (r, s) in names.defs_named(&word) {
                    if r == rel {
                        let text = rows.line(&abs, s.line, &mut disk);
                        items.push(LocationItem::at_name(abs.clone(), s.line, s.col, rows.word_len, text.as_deref()));
                    }
                }
            }
        }
        let mut keys = HashSet::new();
        items.retain(|i| keys.insert((i.path.clone(), i.line, i.col)));
        items
    }
}

/// Line `line` of `rope` without its line break (`Buffer::line_text`).
fn rope_line(rope: &ropey::Rope, line: usize) -> String {
    let n = crate::editor::selection::line_len_no_eol(rope, line);
    let s = rope.line_to_char(line);
    rope.slice(s..s + n).to_string()
}

/// The in-flight slot of a tag: the method it was sent with, except for
/// Quick Definition and completion docs, which have slots of their own so
/// they do not cancel a Go to Definition or an accept's resolve.
fn slot_of(tag: &PendingTag) -> &'static str {
    match tag {
        PendingTag::Definition(_) => DEFINITION,
        PendingTag::TypeDefinition(_) => TYPE_DEFINITION,
        PendingTag::Implementation(_) => IMPLEMENTATION,
        PendingTag::Declaration(_) => DECLARATION,
        PendingTag::References(_) => REFERENCES,
        PendingTag::Hover(_) => HOVER,
        PendingTag::QuickDefinition(_) => QUICK_DEFINITION_SLOT,
        PendingTag::SignatureHelp(_) => SIGNATURE_HELP,
        PendingTag::Completion(_) => COMPLETION,
        PendingTag::CompletionResolve(_) => RESOLVE,
        PendingTag::CompletionDocs(_) => COMPLETION_DOCS_SLOT,
        PendingTag::PrepareRename(_) => PREPARE_RENAME,
        PendingTag::Rename(_) => RENAME,
        PendingTag::CodeAction(_) | PendingTag::Refactor(_) | PendingTag::OrganizeImports(_) | PendingTag::RefactorKind(..) => CODE_ACTION,
        PendingTag::CodeActionResolve(_) => CODE_ACTION_RESOLVE,
        PendingTag::ExecuteCommand(_) => EXECUTE_COMMAND,
        PendingTag::DocumentSymbols(_) => DOCUMENT_SYMBOL,
        PendingTag::Formatting(_) => FORMATTING,
        PendingTag::Lightbulb(_) | PendingTag::ExtraCodeAction(_) => CODE_ACTION,
        // Never looked up: routed before the inflight check.
        PendingTag::DocumentHighlight(_) => DOCUMENT_HIGHLIGHT,
        PendingTag::InlayHints(_) => INLAY_HINT,
        // Never looked up: routed before the inflight check.
        PendingTag::SemanticTokens(_) => SEMANTIC_TOKENS_FULL,
        PendingTag::Initialize => "initialize",
        PendingTag::Shutdown => "shutdown",
        PendingTag::WillFileOp(_) => "workspace/will*Files",
        PendingTag::RenameFileEdits(_) => WILL_RENAME_FILES,
        PendingTag::WorkspaceSymbols(_) => WORKSPACE_SYMBOL,
        PendingTag::CallHierarchy(_) => PREPARE_CALL_HIERARCHY,
        PendingTag::TypeHierarchy(_) => PREPARE_TYPE_HIERARCHY,
        // Never looked up: routed before `slot_of`.
        PendingTag::HierarchyChildren { .. } => "hierarchy children",
    }
}

/// Whether `method`'s params are about a document (`textDocument` is
/// added); a resolve or a command carries what the server gave instead.
fn about_document(method: &str) -> bool {
    ![RESOLVE, CODE_ACTION_RESOLVE, EXECUTE_COMMAND].contains(&method)
}

/// What to call `method` when the server lacks it.
fn what(method: &str) -> &'static str {
    match method {
        DEFINITION => "go to definition",
        TYPE_DEFINITION => "go to type declaration",
        IMPLEMENTATION => "go to implementation",
        DECLARATION => "go to declaration",
        REFERENCES => "find usages",
        HOVER => "documentation",
        SIGNATURE_HELP => "parameter info",
        WORKSPACE_SYMBOL => "workspace symbols",
        COMPLETION => "code completion",
        RESOLVE => "resolving completions",
        PREPARE_RENAME => "checking renames",
        RENAME => "rename",
        CODE_ACTION => "context actions",
        CODE_ACTION_RESOLVE => "resolving context actions",
        EXECUTE_COMMAND => "commands",
        DOCUMENT_SYMBOL => "file structure",
        FORMATTING => "formatting",
        INLAY_HINT => "inlay hints",
        DOCUMENT_HIGHLIGHT => "document highlight",
        SEMANTIC_TOKENS_FULL | SEMANTIC_TOKENS_RANGE => "semantic highlighting",
        RANGE_FORMATTING => "formatting a selection",
        PREPARE_CALL_HIERARCHY => "call hierarchy",
        PREPARE_TYPE_HIERARCHY => "type hierarchy",
        _ => "this request",
    }
}

/// Whether the server answers `method`, and what to call it otherwise.
fn supports(caps: &Caps<'_>, method: &str) -> Result<(), &'static str> {
    if caps.has(method) { Ok(()) } else { Err(what(method)) }
}

impl App {
    /// A short note for the user: a toast, not kept in the Event Log.
    pub(super) fn lsp_hint(&mut self, text: impl Into<String>) {
        self.toasts.push(Level::Info, &text.into());
        self.dirty_frame = true;
    }

    /// The server and URI of buffer `id`'s document, or why it has none.
    fn lsp_doc_of(&self, id: BufferId) -> Result<(String, Uri), String> {
        if !self.config.lsp.enabled {
            return Err("Language servers are off ([lsp] enabled = false)".into());
        }
        if let Some(doc) = self.lsp.docs.get(&id) {
            return Ok((doc.server.clone(), doc.uri.clone()));
        }
        Err(match self.lsp_status() {
            Some(super::lsp::LspStatus::Busy(s)) => format!("{s}; try again in a moment"),
            Some(super::lsp::LspStatus::Down(s)) => s,
            _ => "No language server for this file".into(),
        })
    }

    /// Send `method` about `pos` in buffer `id` (`extra` adds parameters)
    /// tagged by `tag`, cancelling the one in flight. Returns the seq, or
    /// why it was not sent.
    pub(super) fn lsp_doc_request(
        &mut self,
        id: BufferId,
        pos: Position,
        method: &'static str,
        extra: Value,
        tag: fn(DocTag) -> PendingTag,
    ) -> Result<u64, String> {
        let mut params = json!({"position": pos});
        if let (Some(p), Value::Object(extra)) = (params.as_object_mut(), extra) {
            p.extend(extra);
        }
        self.lsp_tagged_request(id, pos, method, params, tag)
    }

    /// Send `method` with `params` (`textDocument` added when it is an
    /// object) about buffer `id`, tagged with `pos`, cancelling the one in
    /// flight. Returns the seq, or why it was not sent.
    pub(super) fn lsp_tagged_request(
        &mut self,
        id: BufferId,
        pos: Position,
        method: &'static str,
        params: Value,
        tag: impl FnOnce(DocTag) -> PendingTag,
    ) -> Result<u64, String> {
        self.lsp_send(id, pos, method, params, tag, true).map(|s| s.seq)
    }

    /// Whether buffer `id`'s server takes `method` now: its server's name
    /// and the document's URI, or why not (empty: no such buffer). Syncs
    /// first, so a request sent next is about the current text.
    pub(super) fn lsp_check(&mut self, id: BufferId, method: &str) -> Result<(String, Uri), String> {
        self.lsp_sync();
        self.editor.index_of_id(id).ok_or_else(String::new)?;
        let (server, uri) = self.lsp_doc_of(id)?;
        let Some(caps) = self.lsp_caps(id) else {
            return Err(format!("{server} is not running"));
        };
        supports(&caps, method).map_err(|what| format!("{server} does not support {what}"))?;
        Ok((server, uri))
    }

    /// What buffer `id`'s server offers for it: static capabilities and
    /// the registrations that apply to the document. `None`: not open on a
    /// running server.
    pub(super) fn lsp_caps(&self, id: BufferId) -> Option<Caps<'_>> {
        let doc = self.lsp.docs.get(&id)?;
        let client = self.lsp.clients.get(&doc.server)?;
        Some(Caps { fixed: client.capabilities()?, registry: &client.registry, doc: Some(doc.doc_ref()) })
    }

    /// What `server` offers for buffer `id`: as [`App::lsp_caps`], for the main server or an extra one.
    pub(super) fn lsp_caps_on(&self, id: BufferId, server: &str) -> Option<Caps<'_>> {
        let doc = self.lsp.docs.get(&id).filter(|d| d.server == server).or_else(|| self.lsp.extra_docs.get(&(id, server.to_string())))?;
        let client = self.lsp.clients.get(server)?;
        Some(Caps { fixed: client.capabilities()?, registry: &client.registry, doc: Some(doc.doc_ref()) })
    }

    /// [`App::lsp_check`] for `server` (the main one or an extra one) instead of the buffer's main server.
    pub(super) fn lsp_check_on(&mut self, id: BufferId, server: &str, method: &str) -> Result<Uri, String> {
        self.lsp_sync();
        self.editor.index_of_id(id).ok_or_else(String::new)?;
        let doc = self.lsp.docs.get(&id).filter(|d| d.server == server).or_else(|| self.lsp.extra_docs.get(&(id, server.to_string())));
        let Some(uri) = doc.map(|d| d.uri.clone()) else {
            return Err(format!("{server} has no document for this file"));
        };
        let Some(caps) = self.lsp_caps_on(id, server) else {
            return Err(format!("{server} is not running"));
        };
        supports(&caps, method).map_err(|what| format!("{server} does not support {what}"))?;
        Ok(uri)
    }

    /// [`App::lsp_tagged_request`]; `newest` makes it the request of its
    /// method in flight (cancelling the one before), else it is left to
    /// the caller to track (formatting, one per buffer).
    pub(super) fn lsp_send(
        &mut self,
        id: BufferId,
        pos: Position,
        method: &'static str,
        params: Value,
        tag: impl FnOnce(DocTag) -> PendingTag,
        newest: bool,
    ) -> Result<crate::lsp::Inflight, String> {
        let (server, uri) = self.lsp_check(id, method)?;
        self.send_checked(server, uri, id, pos, method, params, tag, newest)
    }

    /// [`App::lsp_send`] to `server`, one of the buffer's extra servers (or its main one).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn lsp_send_on(
        &mut self,
        id: BufferId,
        server: &str,
        pos: Position,
        method: &'static str,
        params: Value,
        tag: impl FnOnce(DocTag) -> PendingTag,
        newest: bool,
    ) -> Result<crate::lsp::Inflight, String> {
        let uri = self.lsp_check_on(id, server, method)?;
        self.send_checked(server.to_string(), uri, id, pos, method, params, tag, newest)
    }

    /// Send `method` to `server` once it was checked to take it for `uri`.
    #[allow(clippy::too_many_arguments)]
    fn send_checked(
        &mut self,
        server: String,
        uri: Uri,
        id: BufferId,
        pos: Position,
        method: &'static str,
        mut params: Value,
        tag: impl FnOnce(DocTag) -> PendingTag,
        newest: bool,
    ) -> Result<crate::lsp::Inflight, String> {
        let version = self.editor.index_of_id(id).map(|i| self.editor.buffers[i].version()).ok_or_else(String::new)?;
        self.lsp.last_seq += 1;
        let seq = self.lsp.last_seq;
        let group = self.editor.focused_group().id;
        let tag = tag(DocTag { buffer: id, version, pos, seq, group });
        let slot = slot_of(&tag);
        if newest
            && let Some(old) = self.lsp.inflight.remove(slot)
            && let Some(c) = self.lsp.clients.get(&old.server)
        {
            c.cancel(old.id);
        }
        if about_document(method)
            && let Some(p) = params.as_object_mut()
        {
            p.insert("textDocument".into(), json!({"uri": uri}));
        }
        let client = self.lsp.clients.get_mut(&server).expect("checked above");
        let rid = client.request(method, params, tag);
        let sent = crate::lsp::Inflight { server, id: rid, seq };
        if newest {
            self.lsp.inflight.insert(slot, sent.clone());
        }
        Ok(sent)
    }

    /// The active buffer's id and caret as an LSP position.
    pub(super) fn caret_position(&self) -> Option<(BufferId, Position)> {
        let b = self.editor.active_buffer()?;
        Some((b.id, pos::position(b.rope(), b.view.sel().head)))
    }

    /// `lsp.goto_definition` (Ctrl+B, Ctrl+click). Without a server for
    /// the file, the SCIP index answers when it is fresh for the file; else
    /// Go to Symbol opens on the word at the caret.
    pub(super) fn lsp_goto_definition(&mut self) {
        let Some((id, pos)) = self.caret_position() else { return };
        match self.lsp_doc_request(id, pos, DEFINITION, json!({}), PendingTag::Definition) {
            Ok(seq) => self.lsp.nav_seq = seq,
            Err(why) => {
                if !self.lsp.docs.contains_key(&id) && self.scip_definition(id) {
                    return;
                }
                let word = self.editor.active_buffer().map(|b| word_at(b, b.view.sel().head)).unwrap_or_default();
                if !self.lsp.docs.contains_key(&id) && !word.is_empty() {
                    // This request is the newest: an older SCIP definition job must not jump after the palette opened.
                    self.lsp.last_seq += 1;
                    self.lsp.nav_seq = self.lsp.last_seq;
                    self.open_symbols_on(&word);
                } else if !why.is_empty() {
                    self.lsp_hint(why);
                }
            }
        }
    }

    /// `lsp.goto_type_definition` (Ctrl+Shift+B), `lsp.goto_implementation`
    /// (Ctrl+Alt+B), `lsp.goto_declaration`: `method` at the caret.
    pub(super) fn lsp_goto(&mut self, method: &'static str, tag: fn(DocTag) -> PendingTag) {
        let Some((id, pos)) = self.caret_position() else { return };
        match self.lsp_doc_request(id, pos, method, json!({}), tag) {
            Ok(seq) => self.lsp.nav_seq = seq,
            Err(why) if !why.is_empty() => self.lsp_hint(why),
            Err(_) => {}
        }
    }

    /// `lsp.find_usages` (Alt+F7); without a server, unverified candidates
    /// from the symbol index.
    pub(super) fn lsp_find_usages(&mut self) {
        let Some((id, pos)) = self.caret_position() else { return };
        self.lsp_request_usages(id, pos);
    }

    fn lsp_request_usages(&mut self, id: BufferId, pos: Position) {
        let extra = json!({"context": {"includeDeclaration": false}});
        match self.lsp_doc_request(id, pos, REFERENCES, extra, PendingTag::References) {
            Ok(seq) => self.lsp.nav_seq = seq,
            Err(why) => {
                if !self.lsp_usages_without_server(id) && !why.is_empty() {
                    self.lsp_hint(why);
                }
            }
        }
    }

    /// Find Usages when no server document serves buffer `id`: the SCIP
    /// index when it knows the caret's symbol, else (if the language has a
    /// tags query and the caret is on a word) unverified candidates from the
    /// symbol index. True when handled.
    fn lsp_usages_without_server(&mut self, id: BufferId) -> bool {
        if self.lsp.docs.contains_key(&id) {
            return false;
        }
        if self.scip_usages(id) {
            return true;
        }
        let Some(b) = self.editor.buffers.iter().find(|b| b.id == id) else { return false };
        let (Some(path), Some(def)) = (b.path.clone(), b.language()) else { return false };
        let word = word_at(b, b.view.sel().head);
        if def.tags.is_none() || word.is_empty() {
            return false;
        }
        if let Some(seq) = self.fallback_spawn(&word, &path, UsagesFor::Plain { word: word.clone() }) {
            self.lsp.nav_seq = seq;
        }
        true
    }

    /// Snapshot for [`UsagesJob`]: only O(1) clones, so the main thread
    /// does not wait for the scan, the parse or the reads.
    pub(super) fn usages_job(&self, name: &str, from: &Path) -> UsagesJob {
        let root = self.workspace.root.clone();
        let rel_of = |p: &Path| p.strip_prefix(&root).ok().map(|r| r.to_string_lossy().replace('\\', "/"));
        let mut dirty = Vec::new();
        let mut open = HashMap::new();
        for b in &self.editor.buffers {
            let Some(path) = &b.path else { continue };
            open.insert(path.clone(), b.rope().clone());
            let (Some(def), Some(rel)) = (b.language(), rel_of(path)) else { continue };
            if b.dirty() && def.tags.is_some() && b.rope().len_bytes() as u64 <= crate::symbols::index::MAX_FILE_BYTES {
                dirty.push((rel, def, b.rope().clone()));
            }
        }
        UsagesJob { name: name.to_string(), from_rel: rel_of(from), root, index: self.symbols.reader(), dirty, open }
    }

    /// Run a [`UsagesJob`] for `name` off the main thread; the answer comes as
    /// `AppMsg::FallbackUsages`, tagged with the active buffer's caret and a
    /// new seq, which is returned (the caller stores it where `purpose` says).
    /// None without an active buffer.
    pub(super) fn fallback_spawn(&mut self, name: &str, from: &Path, purpose: UsagesFor) -> Option<u64> {
        let job = self.usages_job(name, from);
        self.usages_spawn(move || (purpose, job.run()))
    }

    /// Run `job` off the main thread; its `(purpose, items)` come back as `AppMsg::FallbackUsages`, tagged with the
    /// active buffer's caret and a new seq, which is returned (the caller stores it where `purpose` says). None
    /// without an active buffer.
    pub(super) fn usages_spawn(&mut self, job: impl FnOnce() -> (UsagesFor, Vec<LocationItem>) + Send + 'static) -> Option<u64> {
        let (buffer, pos) = self.caret_position()?;
        let version = self.editor.active_buffer()?.version();
        self.lsp.last_seq += 1;
        let seq = self.lsp.last_seq;
        let tag = DocTag { buffer, version, pos, seq, group: self.editor.focused_group().id };
        let (tx, generation) = (self.bus_tx.clone(), self.workspace.generation);
        tokio::task::spawn_blocking(move || {
            let (purpose, items) = job();
            let _ = tx.send(AppMsg::FallbackUsages(Box::new(FallbackUsages { generation, tag, purpose, items })));
        });
        Some(seq)
    }

    /// The caret, the active buffer's version and the focused group are those of `t`.
    pub(super) fn doc_tag_current(&self, t: &DocTag) -> bool {
        self.caret_position() == Some((t.buffer, t.pos))
            && self.editor.active_buffer().is_some_and(|b| b.version() == t.version)
            && self.editor.focused_group().id == t.group
    }

    /// `AppMsg::FallbackUsages`: the flow that started the job goes on, unless
    /// the root, the newest request, the caret or (rename) the Find results
    /// moved on meanwhile.
    pub(super) fn fallback_usages_done(&mut self, f: FallbackUsages) {
        let FallbackUsages { generation, tag, purpose, items } = f;
        if generation != self.workspace.generation {
            return tracing::debug!("dropping fallback usages of a previous root");
        }
        let newest = match &purpose {
            UsagesFor::TextRename { .. } => self.lsp.edit.text_rename_seq,
            UsagesFor::Plain { .. } | UsagesFor::Scip { .. } | UsagesFor::ScipDefinition { .. } | UsagesFor::CallRoots { .. } => {
                self.lsp.nav_seq
            }
        };
        if tag.seq != newest {
            return tracing::debug!("dropping superseded fallback usages");
        }
        if !self.doc_tag_current(&tag) {
            if matches!(purpose, UsagesFor::TextRename { .. }) {
                self.lsp_hint("The file changed; rename again");
            }
            return;
        }
        if let UsagesFor::TextRename { find_seq, .. } = &purpose
            && *find_seq != self.find.current_seq()
        {
            return tracing::debug!("dropping fallback usages: the Find results moved on");
        }
        self.dirty_frame = true;
        match purpose {
            UsagesFor::Plain { word } => self.fallback_usages_show(word, items),
            UsagesFor::Scip { word, from_rel, rows } => self.scip_usages_show(word, from_rel, rows, items),
            UsagesFor::TextRename { old, new, path, caret, .. } => self.text_rename_answer(old, new, path, caret, items),
            UsagesFor::ScipDefinition { word } => self.scip_definition_show(word, items),
            UsagesFor::CallRoots { roots } => self.call_roots_show(tag.seq, roots),
        }
    }

    /// Show the unverified candidates of Find Usages without a server.
    fn fallback_usages_show(&mut self, word: String, mut items: Vec<LocationItem>) {
        match items.len() {
            0 if self.symbols.indexing() => self.lsp_hint("No usages found yet; the project is still being indexed"),
            0 => self.lsp_hint("No usages found"),
            1 => {
                let one = items.remove(0);
                self.editor.push_nav_here();
                self.open_file_at(one.path, one.line, one.col);
                self.lsp_hint("Only one usage (unverified)");
            }
            _ => self.open_locations(format!("Usages of {word} (unverified)"), items, true),
        }
    }

    /// Text of line `line` of `abs` (no line break): the open buffer's, else
    /// the file's on disk, read once per file into `disk`.
    pub(super) fn line_of(&self, abs: &Path, line: usize, disk: &mut DiskLines) -> Option<String> {
        let open = self.editor.index_of(abs).map(|i| &self.editor.buffers[i]).filter(|b| line < b.rope().len_lines());
        if let Some(b) = open {
            return Some(b.line_text(line));
        }
        disk.line(abs, line).map(str::to_string)
    }

    /// The SCIP occurrence under the caret of buffer `id`: its path relative
    /// to the root, symbol, whether it is a definition and its span. None without an
    /// index, when the buffer's file is not fresh or the caret is on no
    /// occurrence. Starts a reload when the index file changed on disk (this
    /// lookup still uses the loaded index).
    pub(super) fn scip_caret(&mut self, id: BufferId) -> Option<(String, SymId, bool, scip::Span)> {
        self.scip_check_reload();
        self.scip.index.as_ref()?;
        let b = self.editor.buffers.iter().find(|b| b.id == id)?;
        let rel = b.path.as_ref()?.strip_prefix(&self.workspace.root).ok()?.to_string_lossy().replace('\\', "/");
        if !self.scip_fresh(&rel) {
            return None;
        }
        let ix = self.scip.index.as_ref()?;
        let doc = ix.doc(&rel)?;
        let (line, col) = crate::editor::selection::pos_to_line_col(b.rope(), b.view.sel().head);
        let unit = scip::to_units(&b.line_text(line), col, doc.encoding);
        let occ = ix.occurrence_at(&rel, line as u32, unit)?;
        let (symbol, definition, span) = (occ.symbol, occ.definition, occ.span);
        Some((rel, symbol, definition, span))
    }

    /// Go to Definition without a server document, from the SCIP index. On a
    /// definition: its usages. Otherwise the declarations are built off the
    /// loop (definitions in files that are not fresh come from the symbol
    /// index) and answer as `AppMsg::FallbackUsages`. True when handled (the
    /// caller falls back to the Go to Symbol palette otherwise).
    fn scip_definition(&mut self, id: BufferId) -> bool {
        let Some((_, sym, definition, _)) = self.scip_caret(id) else { return false };
        if definition {
            return self.lsp_usages_without_server(id);
        }
        let word = self.editor.buffers.iter().find(|b| b.id == id).map(|b| word_at(b, b.view.sel().head)).unwrap_or_default();
        let Some(rows) = self.scip_rows_job(sym, word.chars().count()) else { return false };
        let job = ScipDefsJob { rows, word: word.clone(), names: self.symbols.reader() };
        let Some(seq) = self.usages_spawn(move || (UsagesFor::ScipDefinition { word }, job.run())) else { return false };
        self.lsp.nav_seq = seq;
        true
    }

    /// The answer of [`Self::scip_definition`]: one declaration jumps, several are listed, none opens Go to Symbol.
    fn scip_definition_show(&mut self, word: String, mut items: Vec<LocationItem>) {
        match items.len() {
            0 if word.is_empty() => self.lsp_hint("Cannot find declaration to go to"),
            0 => self.open_symbols_on(&word),
            1 => {
                let one = items.remove(0);
                self.editor.push_nav_here();
                self.open_file_at(one.path, one.line, one.col);
            }
            _ => self.show_locations("Choose Declaration".into(), items),
        }
    }

    /// Go to Symbol with `word` typed in.
    fn open_symbols_on(&mut self, word: &str) {
        self.open_palette(PaletteKind::Symbols);
        if let Some(p) = &mut self.palette {
            p.set_query(word);
        }
    }

    /// Find Usages from the SCIP index: exact occurrences in fresh files plus
    /// the unverified symbol-index candidates of files that are not fresh,
    /// ranked as `UsagesJob::run` does (they come as `AppMsg::FallbackUsages`). True when handled.
    fn scip_usages(&mut self, id: BufferId) -> bool {
        let Some((from_rel, sym, _, _)) = self.scip_caret(id) else { return false };
        let Some(b) = self.editor.buffers.iter().find(|b| b.id == id) else { return false };
        let Some(path) = b.path.clone() else { return false };
        let word = word_at(b, b.view.sel().head);
        let has_tags = b.language().is_some_and(|d| d.tags.is_some());
        let Some(job) = self.scip_rows_job(sym, word.chars().count()) else { return false };
        let fallback = (has_tags && !word.is_empty()).then(|| self.usages_job(&word, &path));
        let Some(seq) = self.usages_spawn(move || {
            let rows = job.run();
            let items = fallback.map_or_else(Vec::new, UsagesJob::run);
            (UsagesFor::Scip { word, from_rel, rows }, items)
        }) else {
            return false;
        };
        self.lsp.nav_seq = seq;
        true
    }

    /// Snapshot for [`ScipRowsJob`] on `sym`: only O(1) clones and the dirty paths. None without an index.
    fn scip_rows_job(&self, sym: SymId, word_len: usize) -> Option<ScipRowsJob> {
        let ix = self.scip.index.clone()?;
        let root = self.workspace.root.clone();
        let mut dirty = HashSet::new();
        let mut open = HashMap::new();
        for b in &self.editor.buffers {
            let Some(p) = &b.path else { continue };
            open.insert(p.clone(), b.rope().clone());
            if b.dirty()
                && let Ok(r) = p.strip_prefix(&root)
            {
                dirty.insert(r.to_string_lossy().replace('\\', "/"));
            }
        }
        Some(ScipRowsJob { ix, root, sym, word_len, dirty, open })
    }

    /// The SCIP rows `rows` (rel path, row) plus the index candidates `extra` of files that are not fresh,
    /// deduped, ranked and shown.
    fn scip_usages_show(&mut self, word: String, from_rel: String, mut rows: Vec<(String, LocationItem)>, extra: Vec<LocationItem>) {
        let root = self.workspace.root.clone();
        let mut fresh: HashMap<String, bool> = HashMap::new();
        for item in extra {
            let Ok(rel) = item.path.strip_prefix(&root) else { continue };
            let rel = rel.to_string_lossy().replace('\\', "/");
            if !*fresh.entry(rel.clone()).or_insert_with(|| self.scip_fresh(&rel)) {
                rows.push((rel, item));
            }
        }
        let near = self.symbols.near_of(&from_rel);
        let mut keys = HashSet::new();
        rows.retain(|(_, i)| keys.insert((i.path.clone(), i.line, i.col)));
        rows.sort_by_cached_key(|(rel, i)| (usage_group(rel, Some(&from_rel), &near), i.path.clone(), i.line, i.col));
        let mut items: Vec<LocationItem> = rows.into_iter().map(|(_, i)| i).collect();
        match items.len() {
            0 => self.lsp_hint("No usages found"),
            1 => {
                let one = items.remove(0);
                self.editor.push_nav_here();
                self.open_file_at(one.path, one.line, one.col);
                self.lsp_hint("Only one usage");
            }
            _ => {
                let title = if word.is_empty() { "Usages (SCIP)".to_string() } else { format!("Usages of {word} (SCIP)") };
                self.open_locations(title, items, true);
            }
        }
    }

    /// `lsp.quick_doc` (Alt+Q).
    pub(super) fn lsp_quick_doc(&mut self) {
        self.hover = None;
        self.completion_close();
        let Some((id, pos)) = self.caret_position() else { return };
        if let Err(why) = self.lsp_doc_request(id, pos, HOVER, json!({}), PendingTag::Hover)
            && !why.is_empty()
        {
            self.lsp_hint(why);
        }
    }

    /// `lsp.quick_definition` (Ctrl+Shift+I, Alt+Shift+I).
    pub(super) fn lsp_quick_definition(&mut self) {
        self.hover = None;
        self.completion_close();
        let Some((id, pos)) = self.caret_position() else { return };
        match self.lsp_doc_request(id, pos, DEFINITION, json!({}), PendingTag::QuickDefinition) {
            Ok(seq) => self.lsp.quick_seq = seq,
            Err(why) if !why.is_empty() => self.lsp_hint(why),
            Err(_) => {}
        }
    }

    /// The answer to one of the requests above: dropped unless it is the
    /// newest of its slot and the buffer, its version and the caret are
    /// as they were when it was sent.
    pub(super) fn lsp_response(&mut self, name: &str, tag: PendingTag, result: Result<Value, ResponseError>) {
        if let PendingTag::WillFileOp(seq) = tag {
            return self.will_file_op_answer(name, seq, result);
        }
        if let PendingTag::RenameFileEdits(seq) = tag {
            return self.rename_file_edits_answer(name, seq, result);
        }
        if let PendingTag::WorkspaceSymbols(seq) = tag {
            return self.workspace_symbols_answer(name, seq, result);
        }
        if let PendingTag::HierarchyChildren { tree, node } = tag {
            return self.hierarchy_children_answer(name, tree, node, result);
        }
        let Some(t) = tag.doc().cloned() else { return };
        if let PendingTag::ExecuteCommand(t) = &tag {
            self.command_answered(t.seq);
        }
        // Formatting is checked against its buffer's format job.
        if let PendingTag::Formatting(t) = tag {
            return self.lsp_format_answer(name, t, result);
        }
        // So is the lightbulb, against its own request.
        if let PendingTag::Lightbulb(t) = tag {
            return self.lightbulb_answer(t, result);
        }
        // And an extra server's context actions, against the merge record.
        if let PendingTag::ExtraCodeAction(t) = tag {
            return self.extra_code_actions_answer(name, t, result);
        }
        // And the document highlight.
        if let PendingTag::DocumentHighlight(t) = tag {
            return self.doc_highlight_answer(t, result);
        }
        // And the inlay hints.
        if let PendingTag::InlayHints(t) = tag {
            return self.inlay_answer(t, result);
        }
        // And the semantic tokens.
        if let PendingTag::SemanticTokens(t) = tag {
            return self.semantic_answer(t, result);
        }
        let slot = slot_of(&tag);
        match self.lsp.inflight.get(slot) {
            Some(f) if f.seq == t.seq => {
                self.lsp.inflight.remove(slot);
            }
            _ => return tracing::debug!("dropping a superseded {slot} answer"),
        }
        // Completion checks its answers itself: they stay good while the
        // word at the caret is typed.
        if let PendingTag::Completion(_) | PendingTag::CompletionResolve(_) | PendingTag::CompletionDocs(_) = tag {
            return self.completion_response(name, tag, result);
        }
        // A command's answer says nothing but whether it failed; what it
        // does comes as `workspace/applyEdit`.
        if let PendingTag::ExecuteCommand(_) = tag {
            if let Err(e) = result
                && ![ResponseError::REQUEST_CANCELLED, ResponseError::CONTENT_MODIFIED].contains(&e.code)
            {
                self.lsp_hint(format!("{name}: {}", e.message));
            }
            return;
        }
        if !self.doc_tag_current(&t) {
            return tracing::debug!("dropping a stale {slot} answer");
        }
        if let (PendingTag::CodeAction(t), Err(_)) = (&tag, &result) {
            self.context_main_failed(t.seq);
        }
        let value = match result {
            Ok(v) => v,
            Err(e) if [ResponseError::REQUEST_CANCELLED, ResponseError::CONTENT_MODIFIED].contains(&e.code) => return,
            Err(e) if e.code == ResponseError::METHOD_NOT_FOUND && matches!(tag, PendingTag::TypeHierarchy(_)) => {
                return self.lsp_hint(format!("{name} has no type hierarchy"));
            }
            Err(e) => return self.lsp_hint(format!("{name}: {}", e.message)),
        };
        self.dirty_frame = true;
        match tag {
            PendingTag::Definition(t) => self.lsp_definition_answer(t, value),
            PendingTag::TypeDefinition(t) => self.lsp_goto_answer(t, value, TYPE_DEFINITION),
            PendingTag::Implementation(t) => self.lsp_goto_answer(t, value, IMPLEMENTATION),
            PendingTag::Declaration(t) => self.lsp_goto_answer(t, value, DECLARATION),
            PendingTag::References(t) => self.lsp_usages_answer(t, value),
            PendingTag::Hover(t) => self.lsp_hover_answer(t, value),
            PendingTag::QuickDefinition(t) => self.lsp_quick_definition_answer(t, value),
            PendingTag::SignatureHelp(t) => self.signature_answer(t, value),
            PendingTag::PrepareRename(t) => self.lsp_prepare_rename_answer(t, value),
            PendingTag::Rename(t) => self.lsp_rename_answer(name, t, value),
            PendingTag::CodeAction(t) => self.lsp_code_actions_answer(name, t, value, ActionsFor::Context),
            PendingTag::Refactor(t) => self.lsp_code_actions_answer(name, t, value, ActionsFor::Refactor),
            PendingTag::OrganizeImports(t) => self.lsp_code_actions_answer(name, t, value, ActionsFor::OrganizeImports),
            PendingTag::RefactorKind(t, r) => self.lsp_code_actions_answer(name, t, value, ActionsFor::Kind(r)),
            PendingTag::CodeActionResolve(t) => self.lsp_code_action_resolved(name, t, value),
            PendingTag::DocumentSymbols(t) => self.lsp_document_symbols_answer(t, value),
            PendingTag::CallHierarchy(_) => self.hierarchy_prepared(name, true, value),
            PendingTag::TypeHierarchy(_) => self.hierarchy_prepared(name, false, value),
            PendingTag::Completion(_)
            | PendingTag::CompletionResolve(_)
            | PendingTag::CompletionDocs(_)
            | PendingTag::ExecuteCommand(_)
            | PendingTag::Formatting(_)
            | PendingTag::Lightbulb(_)
            | PendingTag::ExtraCodeAction(_)
            | PendingTag::DocumentHighlight(_)
            | PendingTag::InlayHints(_)
            | PendingTag::SemanticTokens(_)
            | PendingTag::WillFileOp(_)
            | PendingTag::RenameFileEdits(_)
            | PendingTag::WorkspaceSymbols(_)
            | PendingTag::HierarchyChildren { .. }
            | PendingTag::Initialize
            | PendingTag::Shutdown => {}
        }
    }

    fn lsp_definition_answer(&mut self, t: DocTag, value: Value) {
        let targets = locations::parse(value);
        let here = self.editor.active_buffer().and_then(|b| b.path.clone());
        match targets.as_slice() {
            [] => self.lsp_hint("Cannot find declaration to go to"),
            // Already on the declaration: its usages, as in JetBrains.
            [one] if here.as_ref() == Some(&one.path) && locations::contains(&one.range, t.pos) => self.lsp_request_usages(t.buffer, t.pos),
            [one] => {
                self.editor.push_nav_here();
                self.open_file_at_utf16(one.path.clone(), one.range.start);
            }
            _ => self.show_location_targets("Choose Declaration".into(), t.seq, targets),
        }
    }

    /// The answer to `lsp_goto`: one target is jumped to, several are listed.
    fn lsp_goto_answer(&mut self, t: DocTag, value: Value, method: &'static str) {
        let targets = locations::parse(value);
        match targets.as_slice() {
            [] => self.lsp_hint(match method {
                TYPE_DEFINITION => "Cannot find type declaration",
                IMPLEMENTATION => "No implementations found",
                _ => "Cannot find declaration to go to",
            }),
            [one] => {
                self.editor.push_nav_here();
                self.open_file_at_utf16(one.path.clone(), one.range.start);
            }
            _ => {
                let title = match method {
                    TYPE_DEFINITION => "Choose Type Declaration".to_string(),
                    IMPLEMENTATION => {
                        let word = self.editor.active_buffer().map(|b| word_at(b, b.view.sel().head)).unwrap_or_default();
                        if word.is_empty() { "Implementations".to_string() } else { format!("Implementations of {word}") }
                    }
                    _ => "Choose Declaration".to_string(),
                };
                self.show_location_targets(title, t.seq, targets);
            }
        }
    }

    fn lsp_usages_answer(&mut self, t: DocTag, value: Value) {
        let targets = locations::parse(value);
        if targets.is_empty() {
            return self.lsp_hint("No usages found");
        }
        if let [one] = targets.as_slice() {
            self.editor.push_nav_here();
            self.open_file_at_utf16(one.path.clone(), one.range.start);
            return self.lsp_hint("Only one usage");
        }
        let word = self.editor.active_buffer().map(|b| word_at(b, b.view.sel().head)).unwrap_or_default();
        let title = if word.is_empty() { "Usages".to_string() } else { format!("Usages of {word}") };
        self.show_location_targets(title, t.seq, targets);
    }

    fn lsp_hover_answer(&mut self, t: DocTag, value: Value) {
        let hover = serde_json::from_value::<Option<lsp_types::Hover>>(value).ok().flatten();
        let Some(head) = self.editor.active_buffer().map(|b| b.view.sel().head) else { return };
        let fallback = self.editor.index_of_id(t.buffer).and_then(|i| self.editor.buffers[i].language());
        let hl = crate::ui::hover::Highlight { theme: &self.theme, fallback };
        match hover.and_then(|h| HoverPopup::new(self.editor.focused_group().id, t.buffer, t.version, head, h.contents, hl)) {
            Some(popup) => self.hover = Some(popup),
            None => self.lsp_hint("No documentation found"),
        }
    }

    /// The first target's text (the open buffer's, else the file's) is cut
    /// off the main thread and comes back as `AppMsg::QuickDefinition`.
    fn lsp_quick_definition_answer(&mut self, t: DocTag, value: Value) {
        let Some(target) = locations::parse(value).into_iter().next() else { return self.lsp_hint("No definition found") };
        let line = target.range.start.line as usize;
        let shown = target.path.strip_prefix(&self.workspace.root).unwrap_or(&target.path).display().to_string();
        let heading = format!("{shown}:{}", line + 1);
        let (rope, def) = match self.editor.index_of(&target.path).map(|i| &self.editor.buffers[i]) {
            Some(b) => (Some(b.rope().clone()), b.language()),
            None => (None, None),
        };
        let (tx, generation) = (self.bus_tx.clone(), self.workspace.generation);
        tokio::task::spawn_blocking(move || {
            let (code, lang) = match quick_definition_text(&target.path, rope, &shown) {
                Ok(text) => {
                    let def = def.or_else(|| syntax::detect_text(&target.path, &text));
                    (Ok(definition_snippet(&text, def, line)), def.map(|d| d.name))
                }
                Err(e) => (Err(e), None),
            };
            let _ = tx.send(AppMsg::QuickDefinition { generation, tag: t, heading, code, lang });
        });
    }

    /// `AppMsg::QuickDefinition`: shown unless the root, the newest
    /// quick definition request or the caret, version or group changed.
    pub(super) fn quick_definition_loaded(
        &mut self,
        generation: u64,
        tag: DocTag,
        heading: String,
        code: Result<String, String>,
        lang: Option<&'static str>,
    ) {
        if generation != self.workspace.generation
            // Newest quick definition request only (util::seq::is_newest).
            || !crate::util::seq::is_newest(tag.seq, self.lsp.quick_seq)
            || self.caret_position() != Some((tag.buffer, tag.pos))
            || self.editor.active_buffer().is_none_or(|b| b.version() != tag.version)
            || self.editor.focused_group().id != tag.group
            || self.dialog.is_some()
            || self.palette.is_some()
        {
            return tracing::debug!("dropping a stale quick definition");
        }
        let code = match code {
            Ok(c) => c,
            Err(why) => return self.lsp_hint(why),
        };
        let Some(head) = self.editor.active_buffer().map(|b| b.view.sel().head) else { return };
        let lines = definition_lines(&heading, &code, lang.and_then(syntax::language_for_name), &self.theme);
        self.hover = HoverPopup::from_lines(tag.group, tag.buffer, tag.version, head, lines);
        self.dirty_frame = true;
    }

    /// Rows for `targets` with their line text: open buffers' lines now,
    /// the rest read from disk off the main thread (`AppMsg::Locations`).
    fn show_location_targets(&mut self, title: String, seq: u64, targets: Vec<Target>) {
        let mut items = Vec::new();
        let mut disk = Vec::new();
        for t in targets {
            match self.editor.index_of(&t.path).map(|i| &self.editor.buffers[i]) {
                Some(b) => {
                    let line = t.range.start.line as usize;
                    let text = (line < b.rope().len_lines()).then(|| b.line_text(line));
                    items.push(LocationItem::at(t.path, t.range, text.as_deref()));
                }
                None => disk.push(t),
            }
        }
        if disk.is_empty() {
            return self.show_locations(title, items);
        }
        let (tx, generation) = (self.bus_tx.clone(), self.workspace.generation);
        tokio::task::spawn_blocking(move || {
            items.extend(locations::read_items(disk));
            let _ = tx.send(AppMsg::Locations { generation, seq, title, items });
        });
    }

    /// `AppMsg::Locations`: shown unless the root changed or a newer
    /// definition or usages request was made meanwhile.
    pub(super) fn locations_loaded(&mut self, generation: u64, seq: u64, title: String, items: Vec<LocationItem>) {
        if generation != self.workspace.generation || seq != self.lsp.nav_seq {
            return tracing::debug!("dropping stale locations");
        }
        self.show_locations(title, items);
    }

    /// Open the Locations palette on `items` (sorted by file and position).
    /// A dialog that came up meanwhile keeps the input; nothing opens.
    pub(crate) fn show_locations(&mut self, title: String, mut items: Vec<LocationItem>) {
        items.sort_by(|a, b| (&a.path, a.line, a.col).cmp(&(&b.path, b.line, b.col)));
        self.open_locations(title, items, false);
    }

    /// Open the Locations palette on `items` as given: with `in_order` flat
    /// in that order, else grouped by file. A dialog that came up meanwhile
    /// keeps the input; nothing opens.
    pub(crate) fn open_locations(&mut self, title: String, items: Vec<LocationItem>, in_order: bool) {
        if self.dialog.is_some() {
            return;
        }
        let mut p = Palette::new(PaletteKind::Locations, self.workspace.root.clone());
        p.file_icons = self.config.ui.file_icons;
        if in_order {
            p.set_locations_in_order(title, items);
        } else {
            p.set_locations(title, items);
        }
        self.palette = Some(p);
        self.hover = None;
        self.dispatcher.reset();
        self.dirty_frame = true;
    }

    /// Drop the hover popup once it no longer applies: the editor lost
    /// focus, an overlay opened, or the buffer, its version or the caret
    /// changed.
    pub(crate) fn hover_check(&mut self) {
        let Some(h) = &self.hover else { return };
        let overlay = self.editor_overlay_open();
        let same = self.editor.focused_group().id == h.group
            && self.editor.active_buffer().is_some_and(|b| b.id == h.buffer && b.version() == h.version && b.view.sel().head == h.head);
        if overlay || !same || !self.focus.is(PanelId::Editor) {
            self.hover = None;
            self.dirty_frame = true;
        }
    }

    /// Keys while the hover popup is up: Esc closes it, Up/Down/PgUp/PgDn
    /// scroll it; any other key closes it and is not consumed (it goes on
    /// to the editor). Returns whether the key was consumed.
    pub(super) fn hover_key(&mut self, key: crossterm::event::KeyEvent) -> bool {
        use crossterm::event::{KeyCode, KeyEventKind};
        self.hover_check();
        let Some(h) = &mut self.hover else { return false };
        if key.kind == KeyEventKind::Release || matches!(key.code, KeyCode::Modifier(_)) {
            return false;
        }
        self.dirty_frame = true;
        if key.code == KeyCode::Esc && key.modifiers.is_empty() {
            self.hover = None;
            self.dispatcher.reset();
            return true;
        }
        if h.handle_key(key) {
            self.dispatcher.reset();
            return true;
        }
        self.hover = None;
        false
    }
}

/// Rank group of a fallback usage in `rel`: 0 the current file `from`, 1 a file
/// `from` imports or that imports it (`near`), 2 `from`'s directory, 3 the rest.
fn usage_group(rel: &str, from: Option<&str>, near: &HashSet<Arc<str>>) -> u8 {
    let Some(from) = from else { return 3 };
    let dir = |p: &str| p.rsplit_once('/').map_or("", |(d, _)| d).to_string();
    if rel == from {
        0
    } else if near.contains(rel) {
        1
    } else if dir(rel) == dir(from) {
        2
    } else {
        3
    }
}

/// The identifier at char `at` of `b` (empty when there is none).
pub(super) fn word_at(b: &crate::editor::buffer::Buffer, at: usize) -> String {
    let r = crate::editor::selection::word_at(b.rope(), at);
    let w = b.rope().slice(r).to_string();
    if w.chars().all(|c| c.is_alphanumeric() || c == '_') { w } else { String::new() }
}

/// The popup's rows: a heading with the target's place, then its code.
pub(super) fn definition_lines(heading: &str, code: &str, def: Option<&'static LanguageDef>, theme: &Theme) -> Vec<DocLine> {
    let mut lines = vec![DocLine { kind: Kind::Heading, text: heading.to_string(), spans: Vec::new() }];
    lines.extend(code_lines(code, def, theme));
    lines
}

/// Largest file on disk the quick definition reads (an open buffer is used as is).
const QUICK_DEFINITION_MAX_READ: u64 = 16 << 20;

/// The blocking body of the quick definition read: the open buffer's text, else
/// the file on disk when it is at most `QUICK_DEFINITION_MAX_READ`.
fn quick_definition_text(path: &Path, rope: Option<ropey::Rope>, shown: &str) -> Result<String, String> {
    if let Some(r) = rope {
        return Ok(r.to_string());
    }
    if std::fs::metadata(path).is_ok_and(|m| m.len() > QUICK_DEFINITION_MAX_READ) {
        return Err(format!("Cannot show {shown}: over 16 MiB"));
    }
    std::fs::read_to_string(path).map_err(|e| format!("Cannot read {shown}: {e}"))
}

/// The lines of `text` from `line` to the end of the definition named there
/// (its tags symbol's last line), else 15 lines; at most 200. A text over
/// `MAX_FILE_BYTES` is not parsed, so it gets the 15 lines.
fn definition_snippet(text: &str, def: Option<&'static LanguageDef>, line: usize) -> String {
    let symbols = match def.filter(|_| text.len() as u64 <= crate::symbols::index::MAX_FILE_BYTES) {
        Some(def) => crate::symbols::extract_text(def, &mut tree_sitter::Parser::new(), text),
        None => Vec::new(),
    };
    let symbol = symbols.iter().find(|s| s.line == line).or_else(|| symbols.iter().find(|s| s.start_line == line));
    let end = symbol.map_or(line + 14, |s| s.end_line).max(line).min(line + 199);
    text.lines().skip(line).take(end - line + 1).collect::<Vec<_>>().join("\n")
}

// Every test here opens a Rust file (a language server needs a language).
#[cfg(all(test, feature = "lang-rust"))]
mod tests {
    use super::*;
    use crate::actions::{Action, EditorAction, LspAction, Motion};
    use crate::app::lsp::tests::{incremental, is_lsp, open_on_server, with_fake_servers};
    use crate::app::tests::{handle_next, test_app};
    use crate::lsp::fake::FakeServer;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

    /// Navigation and hover on top of incremental sync.
    fn caps() -> Value {
        let mut c = incremental();
        c["definitionProvider"] = json!(true);
        c["referencesProvider"] = json!(true);
        c["hoverProvider"] = json!(true);
        c["typeDefinitionProvider"] = json!(true);
        c["implementationProvider"] = json!(true);
        c["declarationProvider"] = json!(true);
        c
    }

    fn range(l0: u32, c0: u32, l1: u32, c1: u32) -> Value {
        json!({"start": {"line": l0, "character": c0}, "end": {"line": l1, "character": c1}})
    }

    fn loc(path: &std::path::Path, r: Value) -> Value {
        json!({"uri": crate::lsp::sync::uri(path).unwrap().as_str(), "range": r})
    }

    fn caret(app: &App) -> (usize, usize) {
        let b = app.editor.active_buffer().unwrap();
        crate::editor::selection::pos_to_line_col(b.rope(), b.view.sel().head)
    }

    fn act(app: &mut App, a: LspAction) {
        app.perform(Action::Lsp(a));
    }

    fn key(app: &mut App, code: KeyCode) {
        app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn toasts(app: &App) -> Vec<String> {
        app.toasts.items().iter().map(|t| t.text.clone()).collect()
    }

    fn popup(app: &App) -> Vec<String> {
        app.hover.as_ref().unwrap().lines().iter().map(|l| format!("{:?}:{}", l.kind, l.text)).collect()
    }

    /// Put the caret at 0-based `line`, char `col`.
    fn goto(app: &mut App, line: usize, col: usize) {
        app.editor.active_buffer_mut().unwrap().goto_line(line, col);
    }

    async fn answer(app: &mut App, server: &mut FakeServer, method: &str, result: Value) -> Value {
        let req = server.recv(method).await;
        server.respond(req["id"].as_i64().unwrap(), result);
        handle_next(app, is_lsp).await;
        req
    }

    /// `a.rs`: the caret line has a CJK string and an emoji before the call.
    const A: &str = "fn main() {\n    let s = \"日本😀\"; helper(s);\n}\n";
    /// `b.rs`: the definition, after a surrogate pair on its line.
    const B: &str = "// b\n/* 😀 */ pub fn helper(s: &str) {}\n";

    #[tokio::test]
    async fn definition_in_a_closed_file_opens_it_and_back_returns() {
        let (mut app, dir) = test_app("lsp-def");
        let mut servers = with_fake_servers(&mut app, caps());
        let mut server = open_on_server(&mut app, &mut servers, "a.rs", A).await;
        let b = app.workspace.root.join("b.rs");
        std::fs::write(&b, B).unwrap();
        // On `helper`: char 21, UTF-16 unit 22 (the emoji counts two).
        goto(&mut app, 1, 21);
        act(&mut app, LspAction::GotoDefinition);
        // `pub fn helper`: `/* 😀 */ pub fn ` is 16 units, 15 chars.
        let req = answer(&mut app, &mut server, "textDocument/definition", loc(&b, range(1, 16, 1, 22))).await;
        assert_eq!(req["params"]["position"], json!({"line": 1, "character": 22}));
        handle_next(&mut app, |m| matches!(m, AppMsg::FileLoaded { .. })).await;
        assert_eq!(app.editor.active_path(), Some(b.as_path()));
        assert_eq!(caret(&app), (1, 15));
        // Back returns to the call, forward to the definition.
        app.perform(Action::Editor(EditorAction::NavBack));
        assert_eq!((app.editor.active_buffer().unwrap().name.as_str(), caret(&app)), ("a.rs", (1, 21)));
        app.perform(Action::Editor(EditorAction::NavForward));
        assert_eq!((app.editor.active_buffer().unwrap().name.as_str(), caret(&app)), ("b.rs", (1, 15)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn several_definitions_open_the_palette_and_none_says_so() {
        let (mut app, dir) = test_app("lsp-defs");
        let mut servers = with_fake_servers(&mut app, caps());
        let mut server = open_on_server(&mut app, &mut servers, "a.rs", A).await;
        let a = app.workspace.root.join("a.rs");
        let b = app.workspace.root.join("b.rs");
        std::fs::write(&b, B).unwrap();
        goto(&mut app, 1, 21);
        // LocationLinks: one in the open file, one on disk.
        act(&mut app, LspAction::GotoDefinition);
        let links = json!([
            {"targetUri": crate::lsp::sync::uri(&b).unwrap().as_str(), "targetRange": range(1, 0, 1, 30), "targetSelectionRange": range(1, 16, 1, 22)},
            {"targetUri": crate::lsp::sync::uri(&a).unwrap().as_str(), "targetRange": range(0, 0, 2, 1), "targetSelectionRange": range(0, 3, 0, 7)},
        ]);
        answer(&mut app, &mut server, "textDocument/definition", links).await;
        handle_next(&mut app, |m| matches!(m, AppMsg::Locations { .. })).await;
        let p = app.palette.as_mut().expect("the Locations palette");
        assert_eq!(p.kind, PaletteKind::Locations);
        // Grouped by file: headers carry the name and count, not `path:line`.
        let buf = draw(&mut app, 100, 30);
        let rows: Vec<String> = (0..30).map(|y| row(&buf, y)).collect();
        assert!(rows.iter().any(|r| r.contains("b.rs") && r.contains('1') && !r.contains("b.rs:")), "{rows:#?}");
        // Rows are [a.rs, a item, b.rs, b item], the selection on a's item;
        // Down lands on b.rs's header and Enter opens b's first location.
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.palette.is_none());
        handle_next(&mut app, |m| matches!(m, AppMsg::FileLoaded { .. })).await;
        assert_eq!((app.editor.active_path(), caret(&app)), (Some(b.as_path()), (1, 15)));
        app.perform(Action::Editor(EditorAction::NavBack));
        assert_eq!((app.editor.active_path(), caret(&app)), (Some(a.as_path()), (1, 21)));

        // Null: a toast, nothing opens.
        act(&mut app, LspAction::GotoDefinition);
        answer(&mut app, &mut server, "textDocument/definition", Value::Null).await;
        assert!(app.palette.is_none());
        assert!(toasts(&app).contains(&"Cannot find declaration to go to".to_string()));
        // An answer after the caret moved is dropped.
        act(&mut app, LspAction::GotoDefinition);
        app.perform(Action::Editor(EditorAction::Move(Motion::Left, false)));
        answer(&mut app, &mut server, "textDocument/definition", loc(&b, range(1, 16, 1, 22))).await;
        assert_eq!(app.editor.active_path(), Some(a.as_path()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn type_definition_jumps_and_none_says_so() {
        let (mut app, dir) = test_app("lsp-typedef");
        let mut servers = with_fake_servers(&mut app, caps());
        let mut server = open_on_server(&mut app, &mut servers, "a.rs", A).await;
        let b = app.workspace.root.join("b.rs");
        std::fs::write(&b, B).unwrap();
        goto(&mut app, 1, 21);
        app.handle_key(KeyEvent::new(KeyCode::Char('B'), KeyModifiers::CONTROL | KeyModifiers::SHIFT));
        let req = answer(&mut app, &mut server, "textDocument/typeDefinition", loc(&b, range(1, 16, 1, 22))).await;
        assert_eq!(req["params"]["position"], json!({"line": 1, "character": 22}));
        handle_next(&mut app, |m| matches!(m, AppMsg::FileLoaded { .. })).await;
        assert_eq!((app.editor.active_path(), caret(&app)), (Some(b.as_path()), (1, 15)));
        app.perform(Action::Editor(EditorAction::NavBack));
        assert_eq!((app.editor.active_buffer().unwrap().name.as_str(), caret(&app)), ("a.rs", (1, 21)));
        act(&mut app, LspAction::GotoTypeDefinition);
        answer(&mut app, &mut server, "textDocument/typeDefinition", Value::Null).await;
        assert!(toasts(&app).contains(&"Cannot find type declaration".to_string()), "{:?}", toasts(&app));
        // Alt+Shift+B asks the same.
        app.handle_key(KeyEvent::new(KeyCode::Char('B'), KeyModifiers::ALT | KeyModifiers::SHIFT));
        answer(&mut app, &mut server, "textDocument/typeDefinition", Value::Null).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn implementations_list_in_the_palette() {
        let (mut app, dir) = test_app("lsp-impls");
        let mut servers = with_fake_servers(&mut app, caps());
        let mut server = open_on_server(&mut app, &mut servers, "a.rs", A).await;
        let a = app.workspace.root.join("a.rs");
        let b = app.workspace.root.join("b.rs");
        std::fs::write(&b, B).unwrap();
        goto(&mut app, 1, 21);
        app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL | KeyModifiers::ALT));
        answer(&mut app, &mut server, "textDocument/implementation", json!([loc(&a, range(0, 3, 0, 7)), loc(&b, range(1, 16, 1, 22))]))
            .await;
        handle_next(&mut app, |m| matches!(m, AppMsg::Locations { .. })).await;
        assert_eq!(app.palette.as_ref().expect("the Locations palette").kind, PaletteKind::Locations);
        let buf = draw(&mut app, 100, 30);
        let rows: Vec<String> = (0..30).map(|y| row(&buf, y)).collect();
        assert!(rows.iter().any(|r| r.contains("Implementations of helper")), "{rows:#?}");
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        // Empty: a toast.
        act(&mut app, LspAction::GotoImplementation);
        answer(&mut app, &mut server, "textDocument/implementation", json!([])).await;
        assert!(app.palette.is_none());
        assert!(toasts(&app).contains(&"No implementations found".to_string()), "{:?}", toasts(&app));
        // A superseded answer is dropped.
        act(&mut app, LspAction::GotoImplementation);
        let first = server.recv("textDocument/implementation").await["id"].as_i64().unwrap();
        act(&mut app, LspAction::GotoImplementation);
        assert_eq!(server.recv("$/cancelRequest").await["params"]["id"], first);
        let second = server.recv("textDocument/implementation").await["id"].as_i64().unwrap();
        server.respond(first, json!([loc(&b, range(1, 16, 1, 22))]));
        handle_next(&mut app, is_lsp).await;
        assert_eq!(app.editor.active_path(), Some(a.as_path()));
        assert!(app.pending_goto.is_none(), "the superseded answer is not followed");
        server.respond(second, Value::Null);
        handle_next(&mut app, is_lsp).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn declaration_and_missing_capabilities() {
        let (mut app, dir) = test_app("lsp-decl");
        let mut servers = with_fake_servers(&mut app, caps());
        let mut server = open_on_server(&mut app, &mut servers, "a.rs", A).await;
        let b = app.workspace.root.join("b.rs");
        std::fs::write(&b, B).unwrap();
        goto(&mut app, 1, 21);
        act(&mut app, LspAction::GotoDeclaration);
        answer(&mut app, &mut server, "textDocument/declaration", loc(&b, range(1, 16, 1, 22))).await;
        handle_next(&mut app, |m| matches!(m, AppMsg::FileLoaded { .. })).await;
        assert_eq!((app.editor.active_path(), caret(&app)), (Some(b.as_path()), (1, 15)));
        let _ = std::fs::remove_dir_all(&dir);

        let (mut app, dir) = test_app("lsp-no-goto");
        let mut servers = with_fake_servers(&mut app, incremental());
        let _server = open_on_server(&mut app, &mut servers, "a.rs", A).await;
        goto(&mut app, 1, 21);
        for (a, what) in [
            (LspAction::GotoTypeDefinition, "go to type declaration"),
            (LspAction::GotoImplementation, "go to implementation"),
            (LspAction::GotoDeclaration, "go to declaration"),
        ] {
            act(&mut app, a);
            assert!(toasts(&app).contains(&format!("rust-analyzer does not support {what}")), "{what}: {:?}", toasts(&app));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn definition_on_itself_lists_usages_with_previews() {
        let (mut app, dir) = test_app("lsp-usages");
        let mut servers = with_fake_servers(&mut app, caps());
        let mut server = open_on_server(&mut app, &mut servers, "b.rs", B).await;
        let b = app.workspace.root.join("b.rs");
        let a = app.workspace.root.join("a.rs");
        std::fs::write(&a, A).unwrap();
        // On `helper` in its own declaration.
        goto(&mut app, 1, 17);
        act(&mut app, LspAction::GotoDefinition);
        answer(&mut app, &mut server, "textDocument/definition", json!([loc(&b, range(1, 16, 1, 22))])).await;
        let usages = loc(&a, range(1, 22, 1, 28));
        let req = answer(&mut app, &mut server, "textDocument/references", json!([usages, loc(&b, range(1, 16, 1, 22))])).await;
        assert_eq!(req["params"]["position"], json!({"line": 1, "character": 18}));
        assert_eq!(req["params"]["context"], json!({"includeDeclaration": false}));
        // a.rs is read from disk.
        handle_next(&mut app, |m| matches!(m, AppMsg::Locations { .. })).await;
        app.toasts = Default::default();
        let buf = draw(&mut app, 100, 30);
        let rows: Vec<String> = (0..30).map(|y| row(&buf, y)).collect();
        assert!(rows.iter().any(|r| r.contains("Usages of helper")), "{rows:#?}");
        // (Wide chars are followed by a blank cell in the rows.)
        assert!(rows.iter().any(|r| r.contains("a.rs") && !r.contains("a.rs:")), "{rows:#?}");
        assert!(rows.iter().any(|r| r.contains("   2  let s = \"日") && r.contains("\"; helper(s);")), "{rows:#?}");
        assert!(rows.iter().any(|r| r.contains("b.rs") && !r.contains("b.rs:")), "{rows:#?}");
        assert!(rows.iter().any(|r| r.contains("   2  /* 😀") && r.contains("*/ pub fn helper(s: &str) {}")), "{rows:#?}");
        // Accepting the first row jumps to the call's char column.
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        handle_next(&mut app, |m| matches!(m, AppMsg::FileLoaded { .. })).await;
        assert_eq!((app.editor.active_path(), caret(&app)), (Some(a.as_path()), (1, 21)));

        // Alt+F7 directly; an empty answer is a toast.
        app.handle_key(KeyEvent::new(KeyCode::F(7), KeyModifiers::ALT));
        answer(&mut app, &mut server, "textDocument/references", json!([])).await;
        assert!(toasts(&app).contains(&"No usages found".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn one_usage_jumps_straight_to_it() {
        let (mut app, dir) = test_app("lsp-one-usage");
        let mut servers = with_fake_servers(&mut app, caps());
        let mut server = open_on_server(&mut app, &mut servers, "a.rs", A).await;
        let b = app.workspace.root.join("b.rs");
        std::fs::write(&b, B).unwrap();
        goto(&mut app, 1, 21);
        app.handle_key(KeyEvent::new(KeyCode::F(7), KeyModifiers::ALT));
        app.toasts = Default::default();
        answer(&mut app, &mut server, "textDocument/references", json!([loc(&b, range(1, 16, 1, 22))])).await;
        assert!(app.palette.is_none());
        handle_next(&mut app, |m| matches!(m, AppMsg::FileLoaded { .. })).await;
        assert_eq!((app.editor.active_path(), caret(&app)), (Some(b.as_path()), (1, 15)));
        assert!(toasts(&app).contains(&"Only one usage".to_string()), "{:?}", toasts(&app));
        app.perform(Action::Editor(EditorAction::NavBack));
        assert_eq!((app.editor.active_buffer().unwrap().name.as_str(), caret(&app)), ("a.rs", (1, 21)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn draw(app: &mut App, w: u16, h: u16) -> ratatui::buffer::Buffer {
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
        term.draw(|f| crate::ui::render(app, f)).unwrap().buffer.clone()
    }

    fn row(buf: &ratatui::buffer::Buffer, y: u16) -> String {
        (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect()
    }

    fn hover(text: &str) -> Value {
        json!({"contents": {"kind": "markdown", "value": text}})
    }

    #[tokio::test]
    async fn hover_popup_shows_scrolls_and_closes() {
        let (mut app, dir) = test_app("lsp-hover");
        let mut servers = with_fake_servers(&mut app, caps());
        let mut server = open_on_server(&mut app, &mut servers, "a.rs", A).await;
        app.toasts = Default::default();
        goto(&mut app, 1, 21);
        draw(&mut app, 80, 24);
        app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT));
        let doc = "```rust\nfn helper(s: &str)\n```\n---\nDoes **things**.";
        answer(&mut app, &mut server, "textDocument/hover", hover(doc)).await;
        assert!(app.hover.is_some());
        let buf = draw(&mut app, 80, 24);
        let (cx, cy) = app.editor.caret_cell().unwrap();
        // Under the caret line, from the caret column.
        let popup: Vec<String> = (cy + 1..cy + 6).map(|y| row(&buf, y)).collect();
        assert!(popup[0][..].contains('┌'), "{popup:#?}");
        assert!(popup[1].contains("fn helper(s: &str)"), "{popup:#?}");
        assert!(popup[2].contains("────"), "{popup:#?}");
        assert!(popup[3].contains("Does things."), "{popup:#?}");
        // At the caret column, or moved left to fit the screen.
        let x0 = (0..80).find(|&x| buf[(x, cy + 1)].symbol() == "┌").unwrap();
        assert!(x0 == cx || (x0 < cx && buf[(79, cy + 1)].symbol() == "┐"), "{x0} {cx}");
        // Scroll keys stay with the popup; Esc closes it and does nothing else.
        key(&mut app, KeyCode::Down);
        assert!(app.hover.is_some());
        assert_eq!(caret(&app), (1, 21));
        key(&mut app, KeyCode::Esc);
        assert!(app.hover.is_none());
        let buf = draw(&mut app, 80, 24);
        assert!(!row(&buf, cy + 2).contains("fn helper"));
        // Another key closes it and still reaches the editor.
        app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT));
        answer(&mut app, &mut server, "textDocument/hover", hover("doc")).await;
        assert!(app.hover.is_some());
        key(&mut app, KeyCode::Right);
        assert!(app.hover.is_none());
        assert_eq!(caret(&app), (1, 22));

        // Near the bottom of the screen it opens above the caret.
        let tall = (0..30).map(|i| format!("line {i}\n")).collect::<String>();
        app.perform(Action::Editor(EditorAction::Move(Motion::DocEnd, false)));
        app.perform(Action::Editor(EditorAction::InsertText(tall)));
        app.lsp_sync();
        draw(&mut app, 80, 24);
        act(&mut app, LspAction::QuickDoc);
        answer(&mut app, &mut server, "textDocument/hover", hover("one\n\ntwo")).await;
        let buf = draw(&mut app, 80, 24);
        let (_, cy) = app.editor.caret_cell().unwrap();
        assert!(row(&buf, cy - 1).contains('└'), "{}", row(&buf, cy - 1));
        assert!(row(&buf, cy - 2).contains("two"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stale_and_superseded_hovers_are_dropped() {
        let (mut app, dir) = test_app("lsp-hover-stale");
        let mut servers = with_fake_servers(&mut app, caps());
        let mut server = open_on_server(&mut app, &mut servers, "a.rs", A).await;
        goto(&mut app, 1, 21);
        // A second request cancels the first; the first's late answer is
        // dropped, the second's shown.
        act(&mut app, LspAction::QuickDoc);
        let first = server.recv("textDocument/hover").await["id"].as_i64().unwrap();
        act(&mut app, LspAction::QuickDoc);
        let cancel = server.recv("$/cancelRequest").await;
        assert_eq!(cancel["params"]["id"], first);
        let second = server.recv("textDocument/hover").await["id"].as_i64().unwrap();
        server.respond(first, hover("old"));
        handle_next(&mut app, is_lsp).await;
        assert!(app.hover.is_none(), "the cancelled request's answer");
        server.respond(second, hover("new"));
        handle_next(&mut app, is_lsp).await;
        assert_eq!(app.hover.as_ref().unwrap().lines()[0].text, "new");
        // Moving the caret drops the popup.
        app.perform(Action::Editor(EditorAction::Move(Motion::Right, false)));
        app.hover_check();
        assert!(app.hover.is_none());
        // An answer after an edit (another version) is dropped.
        act(&mut app, LspAction::QuickDoc);
        app.perform(Action::Editor(EditorAction::InsertChar('x')));
        app.perform(Action::Editor(EditorAction::Move(Motion::Left, false)));
        answer(&mut app, &mut server, "textDocument/hover", hover("stale")).await;
        assert!(app.hover.is_none());
        // An empty answer is a toast.
        act(&mut app, LspAction::QuickDoc);
        answer(&mut app, &mut server, "textDocument/hover", Value::Null).await;
        assert!(toasts(&app).contains(&"No documentation found".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ctrl_click_goes_to_the_clicked_char() {
        let (mut app, dir) = test_app("lsp-click");
        let mut servers = with_fake_servers(&mut app, caps());
        let mut server = open_on_server(&mut app, &mut servers, "a.rs", A).await;
        app.toasts = Default::default();
        draw(&mut app, 100, 24);
        let ta = app.editor.text_area();
        // `helper` on line 2 is at visual column 22 (the emoji and the CJK
        // chars take two cells each): click its `l`, cell 25.
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: ta.x + 25,
            row: ta.y + 1,
            modifiers: KeyModifiers::CONTROL,
        });
        assert_eq!(caret(&app), (1, 22));
        let req = server.recv("textDocument/definition").await;
        // Char 22 is UTF-16 unit 23.
        assert_eq!(req["params"]["position"], json!({"line": 1, "character": 23}));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn usage_groups_rank_current_edges_directory_rest() {
        let near: HashSet<Arc<str>> = ["src/util.rs", "lib/in.rs"].into_iter().map(Arc::from).collect();
        let g = |rel, from| usage_group(rel, from, &near);
        let from = Some("src/main.rs");
        assert_eq!(g("src/main.rs", from), 0);
        assert_eq!((g("src/util.rs", from), g("lib/in.rs", from)), (1, 1));
        assert_eq!(g("src/same.rs", from), 2);
        assert_eq!(g("lib/far.rs", from), 3);
        assert_eq!(g("top.rs", from), 3);
        assert_eq!(g("top.rs", Some("other.rs")), 2, "top-level directory");
        assert_eq!(g("src/main.rs", None), 3);
    }

    #[tokio::test]
    async fn a_stale_fallback_answer_is_dropped() {
        const MAIN: &str = "mod util;\nfn helper() {}\nfn main() {\n    helper();\n}\n";
        let (mut app, dir) = test_app("usages-stale");
        let (root, g) = (app.workspace.root.clone(), app.workspace.generation);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/util.rs"), "fn f() {\n    helper();\n}\n").unwrap();
        std::fs::write(root.join("src/main.rs"), MAIN).unwrap();
        let files = ["src/main.rs", "src/util.rs"];
        app.handle_msg(AppMsg::FileIndex { generation: g, seq: 1, files: files.iter().map(|s| s.to_string()).collect() });
        let job = app.symbols.start(root.clone());
        let (seq, mut batches) = (job.seq, Vec::new());
        job.run(|b| batches.push(b));
        for batch in batches {
            app.handle_msg(AppMsg::Symbols { generation: g, seq, batch });
        }
        crate::app::tests::load(&mut app, "src/main.rs", MAIN);
        goto(&mut app, 3, 6);
        act(&mut app, LspAction::FindUsages);
        let real = crate::app::tests::take_fallback(&mut app).await;
        assert!(!real.items.is_empty());
        let word = || UsagesFor::Plain { word: "helper".into() };
        let feed = |app: &mut App, generation: u64, tag: DocTag| {
            app.handle_msg(AppMsg::FallbackUsages(Box::new(FallbackUsages {
                generation,
                tag,
                purpose: word(),
                items: real.items.clone(),
            })));
        };
        app.toasts = Default::default();
        // (a) another root.
        feed(&mut app, real.generation + 1, real.tag.clone());
        assert!(app.palette.is_none(), "another root");
        // (b) a newer request.
        feed(&mut app, real.generation, DocTag { seq: real.tag.seq - 1, ..real.tag.clone() });
        assert!(app.palette.is_none(), "an older seq");
        // (c) the caret moved.
        goto(&mut app, 3, 7);
        feed(&mut app, real.generation, real.tag.clone());
        assert!(app.palette.is_none(), "the caret moved");
        assert!(toasts(&app).is_empty(), "{:?}", toasts(&app));
        goto(&mut app, 3, 6);
        // (d) the answer itself.
        feed(&mut app, real.generation, real.tag.clone());
        assert_eq!(app.palette.as_ref().expect("Locations").kind, PaletteKind::Locations);
        let buf = draw(&mut app, 100, 30);
        assert!((0..30).any(|y| row(&buf, y).contains("Usages of helper (unverified)")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_clean_open_buffer_gives_its_own_preview_line() {
        const MAIN: &str = "mod util;\nfn helper() {}\nfn main() {\n    helper();\n}\n";
        const UTIL: &str = "fn f() {\n    helper(); // buffer\n}\n";
        let (mut app, dir) = test_app("usages-clean-preview");
        let (root, g) = (app.workspace.root.clone(), app.workspace.generation);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), MAIN).unwrap();
        std::fs::write(root.join("src/util.rs"), UTIL).unwrap();
        let files = ["src/main.rs", "src/util.rs"];
        app.handle_msg(AppMsg::FileIndex { generation: g, seq: 1, files: files.iter().map(|s| s.to_string()).collect() });
        let job = app.symbols.start(root.clone());
        let (seq, mut batches) = (job.seq, Vec::new());
        job.run(|b| batches.push(b));
        for batch in batches {
            app.handle_msg(AppMsg::Symbols { generation: g, seq, batch });
        }
        let util = crate::app::tests::load(&mut app, "src/util.rs", UTIL);
        crate::app::tests::load(&mut app, "src/main.rs", MAIN);
        assert!(!app.editor.buffers.iter().any(|b| b.dirty()));
        // The file changes on disk; the clean buffer has not reloaded yet.
        std::fs::write(&util, "fn f() {\n    helper(); // disk\n}\n").unwrap();
        goto(&mut app, 3, 6);
        act(&mut app, LspAction::FindUsages);
        let real = crate::app::tests::take_fallback(&mut app).await;
        let text = real.items.iter().find(|i| i.path == util).map(|i| i.text.as_str());
        assert_eq!(text, Some("helper(); // buffer"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn find_usages_without_a_server_ranks_index_candidates() {
        use crate::event::AppMsg;
        const MAIN: &str = "mod util;\nfn helper() {}\nfn main() {\n    helper();\n}\n";
        let (mut app, dir) = test_app("usages-fallback");
        let (root, g) = (app.workspace.root.clone(), app.workspace.generation);
        for d in ["src", "lib"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let call = "fn f() {\n    helper();\n}\n";
        std::fs::write(root.join("src/util.rs"), call).unwrap();
        std::fs::write(root.join("src/same.rs"), call).unwrap();
        std::fs::write(root.join("lib/far.rs"), call).unwrap();
        let files = ["lib/far.rs", "src/main.rs", "src/same.rs", "src/util.rs"];
        std::fs::write(root.join("src/main.rs"), MAIN).unwrap();
        app.handle_msg(AppMsg::FileIndex { generation: g, seq: 1, files: files.iter().map(|s| s.to_string()).collect() });
        let job = app.symbols.start(root.clone());
        let (seq, mut batches) = (job.seq, Vec::new());
        job.run(|b| batches.push(b));
        for batch in batches {
            app.handle_msg(AppMsg::Symbols { generation: g, seq, batch });
        }
        while !app.symbols.edges_ready() {
            let m = tokio::time::timeout(std::time::Duration::from_secs(5), app.bus_rx.recv())
                .await
                .expect("import edges in time")
                .expect("bus open");
            // Only the edges: a startup file index or index run would change the files under the test.
            if matches!(m, AppMsg::ImportEdges { .. }) {
                app.handle_msg(m);
            }
        }
        let main = crate::app::tests::load(&mut app, "src/main.rs", MAIN);
        goto(&mut app, 3, 6);
        act(&mut app, LspAction::FindUsages);
        assert!(app.palette.is_none(), "answered off the main thread");
        handle_next(&mut app, is_fallback).await;
        let at = |f: &str, l| (root.join(f), l);
        let p = app.palette.as_ref().expect("Locations");
        assert_eq!(p.kind, PaletteKind::Locations);
        assert_eq!(p.shown_locations(), [at("src/main.rs", 3), at("src/util.rs", 1), at("src/same.rs", 1), at("lib/far.rs", 1)]);
        let buf = draw(&mut app, 100, 30);
        assert!((0..30).any(|y| row(&buf, y).contains("Usages of helper (unverified)")));
        // Unsaved text is parsed live.
        app.palette = None;
        goto(&mut app, 4, 0);
        app.perform(Action::Editor(EditorAction::InsertText("    helper();\n".into())));
        goto(&mut app, 3, 6);
        act(&mut app, LspAction::FindUsages);
        handle_next(&mut app, is_fallback).await;
        let shown = app.palette.as_ref().unwrap().shown_locations();
        assert_eq!(shown[..2], [(main.clone(), 3), (main, 4)]);
        // No candidates, then one.
        app.palette = None;
        app.toasts = Default::default();
        let two = crate::app::tests::load(&mut app, "src/two.rs", "fn k() {\n    only_here();\n}\n");
        goto(&mut app, 1, 6);
        act(&mut app, LspAction::FindUsages);
        handle_next(&mut app, is_fallback).await;
        assert!(toasts(&app).contains(&"No usages found".to_string()), "{:?}", toasts(&app));
        goto(&mut app, 2, 0);
        app.perform(Action::Editor(EditorAction::InsertText("\n".into())));
        goto(&mut app, 1, 6);
        app.toasts = Default::default();
        act(&mut app, LspAction::FindUsages);
        handle_next(&mut app, is_fallback).await;
        assert!(toasts(&app).contains(&"Only one usage (unverified)".to_string()), "{:?}", toasts(&app));
        // The jump goes to the start of the name; the caret was at col 6.
        assert_eq!((app.editor.active_path(), caret(&app)), (Some(two.as_path()), (1, 4)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    const SCIP_MAIN: &str = "mod util;\nfn main() {\n    let s = \"日本😀\"; util::helper(s);\n    util::helper(s);\n}\n";
    const SCIP_UTIL: &str = "/* 😀 */ pub fn helper(_s: &str) {}\n";

    fn set_mtime(p: &Path, t: std::time::SystemTime) {
        std::fs::File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
    }

    fn run_tags_job(app: &mut App) {
        let (root, g) = (app.workspace.root.clone(), app.workspace.generation);
        let job = app.symbols.start(root);
        let (seq, mut batches) = (job.seq, Vec::new());
        job.run(|b| batches.push(b));
        for batch in batches {
            app.handle_msg(AppMsg::Symbols { generation: g, seq, batch });
        }
        app.symbols.build_edges_now();
    }

    /// A project with `src/main.rs` (open, caret file) and `src/util.rs`, a
    /// loaded SCIP index in between them in age, and the tags index built.
    async fn scip_app(name: &str) -> (App, PathBuf, PathBuf) {
        scip_app_with(name, &[]).await
    }

    /// `scip_app` with more occurrences in `src/main.rs`.
    async fn scip_app_with(name: &str, more: &[(&[i32], &str, bool)]) -> (App, PathBuf, PathBuf) {
        let (mut app, dir) = test_app(name);
        let (root, g) = (app.workspace.root.clone(), app.workspace.generation);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), SCIP_MAIN).unwrap();
        std::fs::write(root.join("src/util.rs"), SCIP_UTIL).unwrap();
        app.handle_msg(AppMsg::FileIndex { generation: g, seq: 1, files: vec!["src/main.rs".into(), "src/util.rs".into()] });
        run_tags_job(&mut app);
        let helper: &[(&[i32], &str, bool)] = &[(&[0, 18, 24], "t util/helper().", true)];
        let mut main: Vec<(&[i32], &str, bool)> = vec![
            (&[1, 3, 7], "t main().", true),
            (&[2, 8, 9], "local 0", true),
            (&[2, 32, 38], "t util/helper().", false),
            (&[2, 39, 40], "local 0", false),
            (&[3, 10, 16], "t util/helper().", false),
            (&[0, 0, 5, 0], "t crate/", true),
        ];
        main.extend_from_slice(more);
        let main = &main[..];
        let index = root.join("index.scip");
        crate::symbols::scip::write_test_index(
            &index,
            "",
            &[("src/main.rs", scip::Encoding::Utf8, main), ("src/util.rs", scip::Encoding::Utf8, helper)],
        );
        let now = std::time::SystemTime::now();
        let ago = |s| now - std::time::Duration::from_secs(s);
        set_mtime(&root.join("src/util.rs"), ago(100));
        set_mtime(&index, ago(50));
        let mut c = app.config.clone();
        c.index.scip = "index.scip".into();
        app.apply_config(c);
        handle_next(&mut app, |m| matches!(m, AppMsg::Scip { .. })).await;
        assert!(app.scip.index.is_some(), "{:?}", toasts(&app));
        crate::app::tests::load(&mut app, "src/main.rs", SCIP_MAIN);
        set_mtime(&root.join("src/main.rs"), ago(100));
        (app, dir, root)
    }

    /// The C2 SCIP input: 500 files of 2000 lines, 4 occurrences of one symbol per file near its end
    /// (2000 in all, `definition = defs`) and `src/main.rs` (open, caret at 0:0) with one more
    /// (`definition = !defs`).
    async fn scip_big_app(name: &str, defs: bool) -> (App, PathBuf, BufferId) {
        const LINE: &str = "    let v = helper(arg);\n";
        let (mut app, dir) = test_app(name);
        let root = app.workspace.root.clone();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let body = LINE.repeat(2000);
        let big: &[(&[i32], &str, bool)] = &[
            (&[1996, 12, 18], "t util/helper().", defs),
            (&[1997, 12, 18], "t util/helper().", defs),
            (&[1998, 12, 18], "t util/helper().", defs),
            (&[1999, 12, 18], "t util/helper().", defs),
        ];
        let main: &[(&[i32], &str, bool)] = &[(&[0, 0, 6], "t util/helper().", !defs)];
        let names: Vec<String> = (0..500).map(|i| format!("src/f{i:03}.rs")).collect();
        for n in &names {
            std::fs::write(root.join(n), &body).unwrap();
        }
        std::fs::write(root.join("src/main.rs"), "helper();\n").unwrap();
        let mut docs: Vec<(&str, scip::Encoding, crate::symbols::scip::TestOccs)> =
            names.iter().map(|n| (n.as_str(), scip::Encoding::Utf8, big)).collect();
        docs.push(("src/main.rs", scip::Encoding::Utf8, main));
        let index = root.join("index.scip");
        crate::symbols::scip::write_test_index(&index, "", &docs);
        let now = std::time::SystemTime::now();
        let ago = |s| now - std::time::Duration::from_secs(s);
        for n in &names {
            set_mtime(&root.join(n), ago(100));
        }
        set_mtime(&index, ago(50));
        let mut c = app.config.clone();
        c.index.scip = "index.scip".into();
        app.apply_config(c);
        handle_next(&mut app, |m| matches!(m, AppMsg::Scip { .. })).await;
        assert!(app.scip.index.is_some(), "{:?}", toasts(&app));
        crate::app::tests::load(&mut app, "src/main.rs", "helper();\n");
        set_mtime(&root.join("src/main.rs"), ago(100));
        let id = app.editor.active_buffer().unwrap().id;
        goto(&mut app, 0, 0);
        (app, dir, id)
    }

    fn median_ms(mut runs: Vec<f64>) -> f64 {
        runs.sort_by(f64::total_cmp);
        runs[runs.len() / 2]
    }

    /// Main-thread cost of the SCIP Go to Definition request over 2000 occurrences in 500 files. Run in release:
    /// `cargo test --release --lib scip_definition_timing -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore]
    async fn scip_definition_timing() {
        let (mut app, dir, id) = scip_big_app("scip-def-timing", true).await;
        let mut runs = Vec::new();
        for _ in 0..5 {
            app.palette = None;
            let t = std::time::Instant::now();
            let handled = app.scip_definition(id);
            runs.push(t.elapsed().as_secs_f64() * 1000.0);
            assert!(handled);
            handle_next(&mut app, is_fallback).await;
            let p = app.palette.as_ref().expect("Locations");
            assert_eq!(p.kind, PaletteKind::Locations);
            assert_eq!(p.shown_locations().len(), 2000);
        }
        eprintln!("scip_definition runs ms {runs:.2?}, median {:.2}", median_ms(runs.clone()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Main-thread cost of SCIP Find Usages over 2000 occurrences in 500 files. Run in release:
    /// `cargo test --release --lib scip_usages_timing -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore]
    async fn scip_usages_timing() {
        let (mut app, dir, id) = scip_big_app("scip-usages-timing", false).await;
        let mut runs = Vec::new();
        for _ in 0..5 {
            app.palette = None;
            let t = std::time::Instant::now();
            let handled = app.scip_usages(id);
            runs.push(t.elapsed().as_secs_f64() * 1000.0);
            assert!(handled);
            handle_next(&mut app, is_fallback).await;
            let p = app.palette.as_ref().expect("Locations");
            assert_eq!(p.kind, PaletteKind::Locations);
            assert_eq!(p.shown_locations().len(), 2000);
        }
        eprintln!("scip_usages runs ms {runs:.2?}, median {:.2}", median_ms(runs.clone()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn scip_usages_stale_answer_is_dropped() {
        let (mut app, dir, _root) = scip_app("scip-usages-stale").await;
        let id = app.editor.active_buffer().unwrap().id;
        // The caret moves before the answer is handled.
        goto(&mut app, 3, 12);
        assert!(app.scip_usages(id));
        let answer = crate::app::tests::take_fallback(&mut app).await;
        goto(&mut app, 3, 13);
        app.handle_msg(AppMsg::FallbackUsages(Box::new(answer)));
        assert!(app.palette.is_none(), "the caret moved");
        // The buffer changes before the answer is handled.
        goto(&mut app, 3, 12);
        assert!(app.scip_usages(id));
        let answer = crate::app::tests::take_fallback(&mut app).await;
        app.editor.active_buffer_mut().unwrap().bump_version_for_test();
        app.handle_msg(AppMsg::FallbackUsages(Box::new(answer)));
        assert!(app.palette.is_none(), "the buffer changed");
        // A fresh request at the new version is answered and shown.
        assert!(app.scip_usages(id));
        handle_next(&mut app, is_fallback).await;
        assert_eq!(app.palette.as_ref().expect("Locations").kind, PaletteKind::Locations);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn scip_definition_and_usages_without_a_server() {
        let (mut app, dir, root) = scip_app("scip-nav").await;
        let at = |f: &str, l| (root.join(f), l);
        goto(&mut app, 3, 12);
        act(&mut app, LspAction::FindUsages);
        handle_next(&mut app, is_fallback).await;
        let p = app.palette.as_ref().expect("Locations");
        assert_eq!(p.kind, PaletteKind::Locations);
        assert_eq!(p.shown_locations(), [at("src/main.rs", 2), at("src/main.rs", 3)]);
        let buf = draw(&mut app, 100, 30);
        assert!((0..30).any(|y| row(&buf, y).contains("Usages of helper (SCIP)")));
        app.palette = None;
        goto(&mut app, 2, 26);
        act(&mut app, LspAction::GotoDefinition);
        handle_next(&mut app, is_fallback).await;
        handle_next(&mut app, |m| matches!(m, AppMsg::FileLoaded { .. })).await;
        assert_eq!(app.editor.active_buffer().unwrap().path, Some(root.join("src/util.rs")));
        assert_eq!(caret(&app), (0, 15));
        // On the declaration: its usages.
        goto(&mut app, 0, 16);
        act(&mut app, LspAction::GotoDefinition);
        handle_next(&mut app, is_fallback).await;
        let p = app.palette.as_ref().expect("Locations");
        assert_eq!(p.shown_locations(), [at("src/main.rs", 2), at("src/main.rs", 3)]);
        let buf = draw(&mut app, 100, 30);
        assert!((0..30).any(|y| row(&buf, y).contains("Usages of helper (SCIP)")));
        // The index file changed on disk: the next lookup reloads it.
        app.palette = None;
        let newer = std::time::SystemTime::now() - std::time::Duration::from_secs(10);
        set_mtime(&root.join("index.scip"), newer);
        act(&mut app, LspAction::FindUsages);
        assert!(app.scip.loading);
        handle_next(&mut app, |m| matches!(m, AppMsg::Scip { .. })).await;
        assert!(!app.scip.loading);
        let loaded = app.scip.index.as_ref().unwrap().mtime();
        assert!(loaded > newer - std::time::Duration::from_secs(1) && loaded < newer + std::time::Duration::from_secs(1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The next two `FallbackUsages` answers, older request first: the two jobs may finish in either order.
    async fn take_two_fallbacks(app: &mut App) -> (FallbackUsages, FallbackUsages) {
        let a = crate::app::tests::take_fallback(app).await;
        let b = crate::app::tests::take_fallback(app).await;
        if a.tag.seq < b.tag.seq { (a, b) } else { (b, a) }
    }

    /// Nothing loads a file while the bus is quiet for 300 ms: a dropped answer opened none. Local History diff
    /// answers are handled as `handle_next` does; other messages are skipped.
    async fn assert_no_file_load(app: &mut App, what: &str) {
        let loaded = tokio::time::timeout(std::time::Duration::from_millis(300), async {
            loop {
                match app.bus_rx.recv().await {
                    Some(AppMsg::FileLoaded { .. }) => break,
                    Some(m @ AppMsg::LocalHistory(crate::history::HistoryMsg::Diff { .. })) => app.handle_msg(m),
                    Some(_) => {}
                    None => panic!("bus closed"),
                }
            }
        })
        .await;
        assert!(loaded.is_err(), "{what} opened a file");
    }

    #[tokio::test]
    async fn scip_definition_stale_answer_is_dropped() {
        let (mut app, dir, root) = scip_app("scip-def-stale").await;
        let feed = |app: &mut App, f: FallbackUsages| app.handle_msg(AppMsg::FallbackUsages(Box::new(f)));
        let main = root.join("src/main.rs");
        goto(&mut app, 2, 26);
        act(&mut app, LspAction::GotoDefinition);
        let f = crate::app::tests::take_fallback(&mut app).await;
        assert!(matches!(f.purpose, UsagesFor::ScipDefinition { .. }), "{:?}", f.purpose);
        assert!(!f.items.is_empty());
        // (a) the caret moved.
        goto(&mut app, 2, 27);
        feed(&mut app, f);
        assert_eq!(app.editor.active_path(), Some(main.as_path()));
        assert!(app.palette.is_none());
        assert_no_file_load(&mut app, "the answer of the moved caret").await;
        // (b) a newer request.
        goto(&mut app, 2, 26);
        act(&mut app, LspAction::GotoDefinition);
        act(&mut app, LspAction::GotoDefinition);
        let (first, second) = take_two_fallbacks(&mut app).await;
        feed(&mut app, first);
        assert_eq!(app.editor.active_path(), Some(main.as_path()));
        assert_no_file_load(&mut app, "the older answer").await;
        feed(&mut app, second);
        handle_next(&mut app, |m| matches!(m, AppMsg::FileLoaded { .. })).await;
        assert_eq!(app.editor.active_path(), Some(root.join("src/util.rs").as_path()));
        assert_eq!(caret(&app), (0, 15));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn scip_definition_answer_after_go_to_symbol_is_dropped() {
        let (mut app, dir, root) = scip_app("scip-def-palette").await;
        let feed = |app: &mut App, f: FallbackUsages| app.handle_msg(AppMsg::FallbackUsages(Box::new(f)));
        let main = root.join("src/main.rs");
        goto(&mut app, 2, 26);
        act(&mut app, LspAction::GotoDefinition);
        let f = crate::app::tests::take_fallback(&mut app).await;
        assert!(matches!(f.purpose, UsagesFor::ScipDefinition { .. }), "{:?}", f.purpose);
        // SCIP no longer answers for this file, so the next request opens Go to Symbol synchronously.
        set_mtime(&main, std::time::SystemTime::now());
        act(&mut app, LspAction::GotoDefinition);
        assert_eq!(app.palette.as_ref().map(|p| p.kind), Some(PaletteKind::Symbols));
        // Red when `lsp_goto_definition` does not advance `nav_seq` before opening Go to Symbol.
        feed(&mut app, f);
        assert_eq!(app.editor.active_path(), Some(main.as_path()));
        assert_no_file_load(&mut app, "the answer before the palette").await;
        let _ = std::fs::remove_dir_all(&dir);
        // A fresh answer still opens.
        let (mut app, dir, root) = scip_app("scip-def-palette-fresh").await;
        goto(&mut app, 2, 26);
        act(&mut app, LspAction::GotoDefinition);
        let f = crate::app::tests::take_fallback(&mut app).await;
        feed(&mut app, f);
        handle_next(&mut app, |m| matches!(m, AppMsg::FileLoaded { .. })).await;
        assert_eq!(app.editor.active_path(), Some(root.join("src/util.rs").as_path()));
        assert_eq!(caret(&app), (0, 15));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stale_call_roots_answer_is_dropped() {
        use crate::lsp::hierarchy::HierarchyTree;
        const MAIN: &str = "mod util;\nfn helper() {}\nfn main() {\n    helper();\n}\n";
        let (mut app, dir) = test_app("call-roots-stale");
        let (root, g) = (app.workspace.root.clone(), app.workspace.generation);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/util.rs"), "fn f() {\n    helper();\n}\n").unwrap();
        std::fs::write(root.join("src/main.rs"), MAIN).unwrap();
        let files = ["src/main.rs", "src/util.rs"];
        app.handle_msg(AppMsg::FileIndex { generation: g, seq: 1, files: files.iter().map(|s| s.to_string()).collect() });
        run_tags_job(&mut app);
        crate::app::tests::load(&mut app, "src/main.rs", MAIN);
        let feed = |app: &mut App, f: FallbackUsages| app.handle_msg(AppMsg::FallbackUsages(Box::new(f)));
        let request = |app: &mut App| app.perform(Action::Lsp(LspAction::CallHierarchy));
        goto(&mut app, 3, 6);
        request(&mut app);
        let f = crate::app::tests::take_fallback(&mut app).await;
        match &f.purpose {
            UsagesFor::CallRoots { roots } => assert!(!roots.is_empty()),
            other => panic!("{other:?}"),
        }
        assert!(app.hierarchy.is_none());
        // (a) the caret moved.
        goto(&mut app, 3, 7);
        feed(&mut app, f);
        assert!(app.hierarchy.is_none(), "the caret moved");
        // (a2) a newer request is pending and no tree is shown: the older answer is dropped, the newer one opens.
        goto(&mut app, 3, 6);
        request(&mut app);
        request(&mut app);
        let (older, newer) = take_two_fallbacks(&mut app).await;
        feed(&mut app, older);
        assert!(app.hierarchy.is_none(), "an older request answered");
        feed(&mut app, newer);
        assert!(app.hierarchy.is_some());
        app.hierarchy = None;
        // (a3) a request that finds no roots makes an older roots job stale.
        request(&mut app);
        let pending = crate::app::tests::take_fallback(&mut app).await;
        goto(&mut app, 0, 1);
        request(&mut app);
        assert!(toasts(&app).iter().any(|t| t == "No call hierarchy here"), "{:?}", toasts(&app));
        goto(&mut app, 3, 6);
        feed(&mut app, pending);
        assert!(app.hierarchy.is_none(), "a newer request found no roots");
        // (b) a newer tree is shown.
        goto(&mut app, 3, 6);
        request(&mut app);
        let f = crate::app::tests::take_fallback(&mut app).await;
        app.hierarchy_files();
        feed(&mut app, f);
        assert_eq!(app.hierarchy.as_ref().expect("File Dependencies").direction, crate::lsp::hierarchy::Direction::Imports);
        // (c) a fresh request.
        request(&mut app);
        let f = crate::app::tests::take_fallback(&mut app).await;
        feed(&mut app, f);
        let t = app.hierarchy.as_ref().expect("call tree");
        assert_eq!(t.direction, crate::lsp::hierarchy::Direction::Callers);
        assert!(!t.nodes.is_empty());
        // (d) a tree with the request's own id is not newer than it.
        request(&mut app);
        let f = crate::app::tests::take_fallback(&mut app).await;
        let item = app.hierarchy.as_ref().unwrap().nodes[0].item.clone();
        app.hierarchy = Some(HierarchyTree::new(f.tag.seq, String::new(), crate::lsp::hierarchy::Direction::Imports, vec![item]));
        feed(&mut app, f);
        assert_eq!(app.hierarchy.as_ref().unwrap().direction, crate::lsp::hierarchy::Direction::Callers);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn call_roots_answer_after_a_closed_newer_tree_is_dropped() {
        const MAIN: &str = "mod util;\nfn helper() {}\nfn main() {\n    helper();\n}\n";
        let (mut app, dir) = test_app("call-roots-closed");
        let (root, g) = (app.workspace.root.clone(), app.workspace.generation);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/util.rs"), "fn f() {\n    helper();\n}\n").unwrap();
        std::fs::write(root.join("src/main.rs"), MAIN).unwrap();
        let files = ["src/main.rs", "src/util.rs"];
        app.handle_msg(AppMsg::FileIndex { generation: g, seq: 1, files: files.iter().map(|s| s.to_string()).collect() });
        run_tags_job(&mut app);
        crate::app::tests::load(&mut app, "src/main.rs", MAIN);
        let feed = |app: &mut App, f: FallbackUsages| app.handle_msg(AppMsg::FallbackUsages(Box::new(f)));
        let request = |app: &mut App| app.perform(Action::Lsp(LspAction::CallHierarchy));
        goto(&mut app, 3, 6);
        app.hierarchy_files();
        assert_eq!(app.hierarchy.as_ref().expect("File Dependencies").direction, crate::lsp::hierarchy::Direction::Imports);
        request(&mut app);
        let f = crate::app::tests::take_fallback(&mut app).await;
        assert!(matches!(f.purpose, UsagesFor::CallRoots { .. }), "{:?}", f.purpose);
        // A newer tree id, then the tree is closed.
        app.hierarchy_refresh();
        // Stands for any dismissal: no action clears the tree today (closing the window hides it), so the guard
        // must not rely on it.
        app.hierarchy = None;
        // Red when `call_roots_show` checks only the tree on screen (no `tree_seq`).
        feed(&mut app, f);
        assert!(app.hierarchy.is_none(), "an older roots answer reopened a tree");
        // A fresh request still opens.
        request(&mut app);
        let f = crate::app::tests::take_fallback(&mut app).await;
        feed(&mut app, f);
        let t = app.hierarchy.as_ref().expect("call tree");
        assert_eq!(t.direction, crate::lsp::hierarchy::Direction::Callers);
        assert!(!t.nodes.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stale_files_fall_back_to_the_tags_index() {
        let (mut app, dir, root) = scip_app("scip-stale").await;
        let util = root.join("src/util.rs");
        std::fs::write(&util, format!("// moved\n{SCIP_UTIL}")).unwrap();
        set_mtime(&util, std::time::SystemTime::now());
        app.symbols.invalidate(&["src/util.rs".to_string()]);
        run_tags_job(&mut app);
        goto(&mut app, 2, 26);
        act(&mut app, LspAction::GotoDefinition);
        handle_next(&mut app, is_fallback).await;
        handle_next(&mut app, |m| matches!(m, AppMsg::FileLoaded { .. })).await;
        assert_eq!(app.editor.active_buffer().unwrap().path, Some(util));
        assert_eq!(caret(&app), (1, 15));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_unsaved_caret_file_does_not_ask_scip() {
        let (mut app, dir, _) = scip_app("scip-dirty").await;
        goto(&mut app, 4, 1);
        app.perform(Action::Editor(EditorAction::InsertText("\n".into())));
        goto(&mut app, 2, 26);
        act(&mut app, LspAction::FindUsages);
        handle_next(&mut app, is_fallback).await;
        // SCIP is not asked: the usages come from the tags index (the two path
        // calls `util::helper(..)`; definitions are not listed), titled unverified.
        let p = app.palette.as_ref().expect("Locations");
        assert_eq!(p.kind, PaletteKind::Locations);
        let mut shown = p.shown_locations();
        shown.sort();
        let at = |f: &str, l| (app.workspace.root.join(f), l);
        assert_eq!(shown, [at("src/main.rs", 2), at("src/main.rs", 3)]);
        let buf = draw(&mut app, 100, 30);
        assert!((0..30).any(|y| row(&buf, y).contains("Usages of helper (unverified)")));
        assert!(!(0..30).any(|y| row(&buf, y).contains("(SCIP)")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_failed_reload_keeps_the_index_and_retries_on_the_next_change() {
        let (mut app, dir, root) = scip_app("scip-reload").await;
        let file = root.join("index.scip");
        let old = app.scip.index.as_ref().unwrap().mtime();
        let secs = |s| std::time::SystemTime::now() - std::time::Duration::from_secs(s);
        std::fs::write(&file, b"half written \xff").unwrap();
        set_mtime(&file, secs(20));
        goto(&mut app, 3, 12);
        act(&mut app, LspAction::FindUsages);
        assert!(app.scip.loading);
        handle_next(&mut app, |m| matches!(m, AppMsg::Scip { .. })).await;
        assert_eq!(app.scip.index.as_ref().map(|ix| ix.mtime()), Some(old), "the old index stays");
        assert!(toasts(&app).iter().any(|t| t.starts_with("SCIP index index.scip:")), "{:?}", toasts(&app));
        // The same failed mtime: no second load.
        app.palette = None;
        act(&mut app, LspAction::FindUsages);
        assert!(!app.scip.loading);
        // The file changes again and is good: the next lookup retries.
        let main: &[(&[i32], &str, bool)] = &[(&[1, 3, 7], "t main().", true)];
        crate::symbols::scip::write_test_index(&file, "", &[("src/main.rs", scip::Encoding::Utf8, main)]);
        let newer = secs(10);
        set_mtime(&file, newer);
        app.palette = None;
        act(&mut app, LspAction::FindUsages);
        assert!(app.scip.loading);
        handle_next(&mut app, |m| matches!(m, AppMsg::Scip { .. })).await;
        assert_eq!(app.scip.index.as_ref().map(|ix| ix.mtime()), Some(newer));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_failed_first_load_retries_when_the_file_changes() {
        let (mut app, dir) = test_app("scip-first");
        let root = app.workspace.root.clone();
        std::fs::write(root.join("index.scip"), b"half written \xff").unwrap();
        let mut c = app.config.clone();
        c.index.scip = "index.scip".into();
        app.apply_config(c);
        handle_next(&mut app, |m| matches!(m, AppMsg::Scip { .. })).await;
        assert!(app.scip.index.is_none());
        app.scip_check_reload();
        assert!(!app.scip.loading, "the failed mtime is not retried");
        let main: &[(&[i32], &str, bool)] = &[(&[1, 3, 7], "t main().", true)];
        crate::symbols::scip::write_test_index(&root.join("index.scip"), "", &[("src/main.rs", scip::Encoding::Utf8, main)]);
        set_mtime(&root.join("index.scip"), std::time::SystemTime::now() - std::time::Duration::from_secs(5));
        app.scip_check_reload();
        assert!(app.scip.loading);
        handle_next(&mut app, |m| matches!(m, AppMsg::Scip { .. })).await;
        assert!(app.scip.index.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_root_switch_drops_the_old_roots_index() {
        let (mut app, dir, _) = scip_app("scip-switch").await;
        let other = dir.join("other-root");
        std::fs::create_dir_all(other.join("src")).unwrap();
        std::fs::write(other.join("src/main.rs"), SCIP_MAIN).unwrap();
        app.do_switch_root(std::fs::canonicalize(&other).unwrap());
        assert!(app.scip.index.is_none(), "before the new root's load lands");
        assert!(!app.scip_fresh("src/main.rs"));
        handle_next(&mut app, |m| matches!(m, AppMsg::Scip { .. })).await;
        assert!(app.scip.index.is_none(), "the new root has no index file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn missing_scip_index_warns() {
        let (mut app, dir) = test_app("scip-missing");
        let mut c = app.config.clone();
        c.index.scip = "nope.scip".into();
        app.apply_config(c);
        handle_next(&mut app, |m| matches!(m, AppMsg::Scip { .. })).await;
        assert!(app.scip.index.is_none());
        assert!(toasts(&app).iter().any(|t| t.starts_with("SCIP index nope.scip:")), "{:?}", toasts(&app));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_oversized_scip_index_warns_and_is_not_retried() {
        let (mut app, dir) = test_app("scip-oversized");
        let big = app.workspace.root.join("big.scip");
        std::fs::File::create(&big).unwrap().set_len(crate::symbols::scip::MAX_SCIP_BYTES + 1).unwrap();
        let mut c = app.config.clone();
        c.index.scip = "big.scip".into();
        app.apply_config(c);
        handle_next(&mut app, |m| matches!(m, AppMsg::Scip { .. })).await;
        assert!(app.scip.index.is_none());
        assert!(toasts(&app).iter().any(|t| t.starts_with("SCIP index big.scip:") && t.contains("above the limit")), "{:?}", toasts(&app));
        let seq = app.scip.seq;
        app.scip_check_reload();
        assert_eq!(app.scip.seq, seq, "the same mtime is not retried");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn without_a_server_there_is_a_hint_or_go_to_symbol() {
        let (mut app, dir) = test_app("lsp-none");
        crate::app::tests::load(&mut app, "notes.txt", "word here\n");
        act(&mut app, LspAction::QuickDoc);
        act(&mut app, LspAction::FindUsages);
        assert!(toasts(&app).iter().any(|t| t.contains("off")), "{:?}", toasts(&app));
        // Ctrl+B falls back to Go to Symbol with the word at the caret.
        app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL));
        let p = app.palette.as_ref().expect("Go to Symbol");
        assert_eq!((p.kind, p.input.text.as_str()), (PaletteKind::Symbols, "word"));
        // A server without the capability says so.
        app.palette = None;
        let mut servers = with_fake_servers(&mut app, incremental());
        let _server = open_on_server(&mut app, &mut servers, "a.rs", A).await;
        act(&mut app, LspAction::QuickDoc);
        assert!(toasts(&app).contains(&"rust-analyzer does not support documentation".to_string()), "{:?}", toasts(&app));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn hover_anchors_in_the_focused_group_and_closes_when_it_changes() {
        let (mut app, dir) = test_app("lsp-hover-split");
        let mut servers = with_fake_servers(&mut app, caps());
        let mut server = open_on_server(&mut app, &mut servers, "a.rs", A).await;
        app.perform(Action::Editor(EditorAction::SplitRight));
        goto(&mut app, 1, 21);
        draw(&mut app, 100, 24);
        act(&mut app, LspAction::QuickDoc);
        answer(&mut app, &mut server, "textDocument/hover", hover("doc")).await;
        app.toasts = Default::default();
        let buf = draw(&mut app, 100, 24);
        let (cx, cy) = app.editor.caret_cell().unwrap();
        assert!(cx > 66, "the caret of the right group");
        let x0 = (0..100).find(|&x| buf[(x, cy + 1)].symbol() == "┌").unwrap();
        assert!(x0 > 66, "{x0}");
        app.perform(Action::Editor(EditorAction::PrevGroup));
        draw(&mut app, 100, 24);
        assert!(app.hover.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn hover_answer_for_another_group_is_dropped() {
        let (mut app, dir) = test_app("lsp-hover-other-group");
        let mut servers = with_fake_servers(&mut app, caps());
        let mut server = open_on_server(&mut app, &mut servers, "a.rs", A).await;
        goto(&mut app, 1, 21);
        draw(&mut app, 100, 24);
        act(&mut app, LspAction::QuickDoc);
        // The split focuses a new group showing the same buffer at the same caret.
        app.perform(Action::Editor(EditorAction::SplitRight));
        draw(&mut app, 100, 24);
        answer(&mut app, &mut server, "textDocument/hover", hover("doc")).await;
        assert!(app.hover.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn quick_definition_does_not_cancel_a_running_definition() {
        let (mut app, dir) = test_app("lsp-quickdef-slot");
        let mut servers = with_fake_servers(&mut app, caps());
        let mut server = open_on_server(&mut app, &mut servers, "a.rs", A).await;
        let a = app.workspace.root.join("a.rs");
        let b = app.workspace.root.join("b.rs");
        std::fs::write(&b, B).unwrap();
        goto(&mut app, 1, 21);
        act(&mut app, LspAction::GotoDefinition);
        let def = server.recv("textDocument/definition").await["id"].as_i64().unwrap();
        act(&mut app, LspAction::QuickDefinition);
        let quick = server.recv("textDocument/definition").await["id"].as_i64().unwrap();
        server.respond(quick, loc(&a, range(0, 3, 0, 7)));
        handle_next(&mut app, is_lsp).await;
        handle_next(&mut app, |m| matches!(m, AppMsg::QuickDefinition { .. })).await;
        assert!(app.hover.is_some(), "the quick definition is shown");
        server.respond(def, json!([loc(&a, range(0, 3, 0, 7)), loc(&b, range(1, 16, 1, 22))]));
        handle_next(&mut app, is_lsp).await;
        handle_next(&mut app, |m| matches!(m, AppMsg::Locations { .. })).await;
        assert_eq!(app.palette.as_ref().expect("the Locations palette").kind, PaletteKind::Locations);
        let client = app.lsp.clients.get("rust-analyzer").unwrap();
        let cancels = server.sent_so_far(client).await.iter().filter(|m| m["method"] == "$/cancelRequest").count();
        assert_eq!(cancels, 0, "no request was cancelled");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn quick_definition_shows_an_open_buffer_target() {
        let (mut app, dir) = test_app("lsp-quickdef");
        let mut servers = with_fake_servers(&mut app, caps());
        let mut server = open_on_server(&mut app, &mut servers, "a.rs", A).await;
        let a = app.workspace.root.join("a.rs");
        app.perform(Action::Editor(EditorAction::Move(Motion::DocEnd, false)));
        app.perform(Action::Editor(EditorAction::InsertText("fn helper(s: &str) {\n    s.len();\n}\n// after\n".into())));
        app.lsp_sync();
        goto(&mut app, 1, 21);
        app.handle_key(KeyEvent::new(KeyCode::Char('I'), KeyModifiers::ALT | KeyModifiers::SHIFT));
        let req = answer(&mut app, &mut server, "textDocument/definition", loc(&a, range(3, 3, 3, 9))).await;
        assert_eq!(req["params"]["position"], json!({"line": 1, "character": 22}));
        handle_next(&mut app, |m| matches!(m, AppMsg::QuickDefinition { .. })).await;
        assert_eq!(popup(&app), ["Heading:a.rs:4", "Code:fn helper(s: &str) {", "Code:    s.len();", "Code:}"]);
        assert!(app.hover.as_ref().unwrap().lines().iter().any(|l| !l.spans.is_empty()));
        assert_eq!(caret(&app), (1, 21));
        assert_eq!(app.editor.buffers.len(), 1);
        key(&mut app, KeyCode::Esc);
        assert!(app.hover.is_none());
        assert_eq!(caret(&app), (1, 21));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn quick_definition_reads_a_closed_file_from_disk() {
        let (mut app, dir) = test_app("lsp-quickdef-disk");
        let mut servers = with_fake_servers(&mut app, caps());
        let mut server = open_on_server(&mut app, &mut servers, "a.rs", A).await;
        let a = app.workspace.root.join("a.rs");
        let b = app.workspace.root.join("b.rs");
        std::fs::write(&b, B).unwrap();
        let notes = app.workspace.root.join("notes.txt");
        std::fs::write(&notes, (0..40).map(|i| format!("line {i}\n")).collect::<String>()).unwrap();
        goto(&mut app, 1, 21);
        act(&mut app, LspAction::QuickDefinition);
        let links = json!([
            {"targetUri": crate::lsp::sync::uri(&b).unwrap().as_str(), "targetRange": range(1, 0, 1, 37), "targetSelectionRange": range(1, 16, 1, 22)},
            {"targetUri": crate::lsp::sync::uri(&a).unwrap().as_str(), "targetRange": range(0, 0, 2, 1), "targetSelectionRange": range(0, 3, 0, 7)},
        ]);
        answer(&mut app, &mut server, "textDocument/definition", links).await;
        handle_next(&mut app, |m| matches!(m, AppMsg::QuickDefinition { .. })).await;
        assert_eq!(popup(&app), ["Heading:b.rs:2", "Code:/* 😀 */ pub fn helper(s: &str) {}"]);
        assert_eq!(app.editor.buffers.len(), 1);
        assert_eq!(app.editor.active_path(), Some(a.as_path()));

        key(&mut app, KeyCode::Esc);
        act(&mut app, LspAction::QuickDefinition);
        answer(&mut app, &mut server, "textDocument/definition", loc(&notes, range(2, 0, 2, 4))).await;
        handle_next(&mut app, |m| matches!(m, AppMsg::QuickDefinition { .. })).await;
        let rows = popup(&app);
        assert_eq!(rows.len(), 16, "{rows:?}");
        assert_eq!((rows[0].as_str(), rows[1].as_str(), rows[15].as_str()), ("Heading:notes.txt:3", "Code:line 2", "Code:line 16"));
        assert!(app.hover.as_ref().unwrap().lines().iter().all(|l| l.spans.is_empty()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn quick_definition_of_an_unreadable_file_says_why() {
        let (mut app, dir) = test_app("lsp-quickdef-unreadable");
        let mut servers = with_fake_servers(&mut app, caps());
        let mut server = open_on_server(&mut app, &mut servers, "a.rs", A).await;
        let gone = app.workspace.root.join("gone.rs");
        let bad = app.workspace.root.join("bad.rs");
        std::fs::write(&bad, b"fn \xff() {}\n").unwrap();
        goto(&mut app, 1, 21);
        for (target, shown) in [(&gone, "gone.rs"), (&bad, "bad.rs")] {
            app.toasts = Default::default();
            act(&mut app, LspAction::QuickDefinition);
            answer(&mut app, &mut server, "textDocument/definition", loc(target, range(0, 0, 0, 1))).await;
            handle_next(&mut app, |m| matches!(m, AppMsg::QuickDefinition { .. })).await;
            let prefix = format!("Cannot read {shown}: ");
            assert!(toasts(&app).iter().any(|t| t.starts_with(&prefix)), "{:?}", toasts(&app));
            assert!(app.hover.is_none());
            assert_eq!(app.editor.buffers.len(), 1);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn quick_definition_without_a_location_says_so_and_stale_ones_are_dropped() {
        let (mut app, dir) = test_app("lsp-quickdef-stale");
        let mut servers = with_fake_servers(&mut app, caps());
        let mut server = open_on_server(&mut app, &mut servers, "a.rs", A).await;
        let b = app.workspace.root.join("b.rs");
        std::fs::write(&b, B).unwrap();
        goto(&mut app, 1, 21);
        for none in [Value::Null, json!([])] {
            app.toasts = Default::default();
            act(&mut app, LspAction::QuickDefinition);
            answer(&mut app, &mut server, "textDocument/definition", none).await;
            assert!(toasts(&app).contains(&"No definition found".to_string()), "{:?}", toasts(&app));
            assert!(app.hover.is_none());
        }
        act(&mut app, LspAction::QuickDefinition);
        answer(&mut app, &mut server, "textDocument/definition", loc(&b, range(1, 16, 1, 22))).await;
        app.perform(Action::Editor(EditorAction::Move(Motion::Left, false)));
        handle_next(&mut app, |m| matches!(m, AppMsg::QuickDefinition { .. })).await;
        assert!(app.hover.is_none());

        let _ = std::fs::remove_dir_all(&dir);

        let (mut app, dir) = test_app("lsp-quickdef-nocap");
        let mut servers = with_fake_servers(&mut app, incremental());
        let _server = open_on_server(&mut app, &mut servers, "a.rs", A).await;
        app.toasts = Default::default();
        act(&mut app, LspAction::QuickDefinition);
        assert!(toasts(&app).contains(&"rust-analyzer does not support go to definition".to_string()), "{:?}", toasts(&app));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn definition_snippet_cuts_at_the_symbol_end_or_15_lines_capped_at_200() {
        let rust = syntax::language_for_name("rust");
        let text = "// c\nfn a() {\n    1;\n}\nfn b() {}\n";
        assert_eq!(definition_snippet(text, rust, 1), "fn a() {\n    1;\n}");
        assert_eq!(definition_snippet(text, None, 0).lines().count(), 5);
        let long = format!("fn big() {{\n{}}}\n", "    1;\n".repeat(300));
        assert_eq!(definition_snippet(&long, rust, 0).lines().count(), 200);
        assert_eq!(definition_snippet("a\nb\nc\nd\ne\n", None, 99), "");
        assert_eq!(definition_snippet(text, rust, 2), "    1;\n}\nfn b() {}");
    }

    #[test]
    fn definition_snippet_skips_the_parse_of_a_big_file() {
        let mut text = format!("fn big() {{\n{}}}\n", "    x;\n".repeat(30));
        text.push_str("//");
        text.push_str(&"c".repeat(300 << 10));
        text.push('\n');
        assert_eq!(definition_snippet(&text, syntax::language_for_name("rust"), 0).lines().count(), 15);
    }

    #[test]
    fn quick_definition_refuses_a_huge_file() {
        let path = std::env::temp_dir().join(format!("jetl-quickdef-huge-{}", std::process::id()));
        std::fs::File::create(&path).unwrap().set_len(17 << 20).unwrap();
        let got = quick_definition_text(&path, None, "huge.rs");
        let _ = std::fs::remove_file(&path);
        assert_eq!(got, Err("Cannot show huge.rs: over 16 MiB".to_string()));
    }

    // ---- exact rename from the SCIP index ----

    use crate::event::Level;
    use crate::ui::dialog::{DialogId, DialogKind, DialogResult};

    fn is_fallback(m: &AppMsg) -> bool {
        matches!(m, AppMsg::FallbackUsages(_))
    }

    fn is_preview(m: &AppMsg) -> bool {
        matches!(m, AppMsg::RenamePreview { .. })
    }

    fn is_applied(m: &AppMsg) -> bool {
        matches!(m, AppMsg::EditsApplied { .. })
    }

    /// Answer the open rename dialog with `name` and wait for the preview message.
    async fn rename(app: &mut App, name: &str) {
        let d = app.dialog.take().expect("the rename dialog");
        app.finish_dialog(d.id, DialogResult::Text(name.into()));
        handle_next(app, is_preview).await;
    }

    /// The included rows as `(file name, line, col)`.
    fn included(app: &App) -> Vec<(String, usize, usize)> {
        let name = |p: &Path| p.file_name().unwrap().to_str().unwrap().to_string();
        app.find.included_by_file().into_iter().flat_map(|(p, hits)| hits.into_iter().map(move |h| (name(&p), h.line, h.col))).collect()
    }

    /// Replace All, then the dialog; returns its text. `button` is the answer.
    fn replace_all(app: &mut App, button: usize) -> String {
        app.perform(Action::Find(crate::actions::FindAction::ReplaceAll));
        let d = app.dialog.take().expect("the rename confirmation");
        let msg = d.message.clone();
        app.finish_dialog(d.id, DialogResult::Button(button));
        msg
    }

    fn buffer_text(app: &App) -> String {
        app.editor.active_buffer().unwrap().text()
    }

    fn warn_toasts(app: &App) -> Vec<String> {
        app.toasts.items().iter().filter(|t| t.level == Level::Warn).map(|t| t.text.clone()).collect()
    }

    #[tokio::test]
    async fn scip_rename_lists_occurrences_and_applies_them() {
        let (mut app, dir, root) = scip_app("scip-rename").await;
        std::fs::write(root.join("notes.txt"), "helper here\n").unwrap();
        goto(&mut app, 3, 12);
        act(&mut app, LspAction::Rename);
        let d = app.dialog.as_ref().expect("asked at once");
        assert!(matches!(d.id, DialogId::TextRename(_)));
        assert_eq!(d.message, "Rename 'helper' to:");
        assert!(matches!(&d.kind, DialogKind::Input { ok, check: None, .. } if ok == "Preview"));
        app.toasts = Default::default();
        rename(&mut app, "assist").await;
        // Nothing is written yet.
        assert_eq!(buffer_text(&app), SCIP_MAIN);
        assert_eq!(std::fs::read_to_string(root.join("src/util.rs")).unwrap(), SCIP_UTIL);
        let want = [("main.rs".to_string(), 2, 25), ("main.rs".to_string(), 3, 10), ("util.rs".to_string(), 0, 15)];
        assert_eq!(included(&app), want);
        assert_eq!(app.find.excluded_count(), 1, "notes.txt, as text");
        let first = app.find.hits().iter().find(|h| h.path.ends_with("main.rs")).unwrap();
        assert_eq!(first.rename.as_ref().unwrap().edit.range.start, lsp_types::Position::new(2, 26), "UTF-16 after the emoji");
        let notes = app.find.hits().iter().find(|h| h.path.ends_with("notes.txt")).unwrap();
        assert!(notes.excluded && notes.rename.as_ref().unwrap().source == crate::files::rename_preview::RenameSource::Textual);
        assert!(toasts(&app).iter().any(|t| t.contains("1 text match starts excluded")), "{:?}", toasts(&app));
        assert!(warn_toasts(&app).is_empty(), "{:?}", warn_toasts(&app));
        let msg = replace_all(&mut app, 0);
        assert!(msg.starts_with("Rename helper to assist: 3 occurrences in 2 files; 1 excluded."), "{msg}");
        handle_next(&mut app, is_applied).await;
        assert_eq!(buffer_text(&app), "mod util;\nfn main() {\n    let s = \"日本😀\"; util::assist(s);\n    util::assist(s);\n}\n");
        assert!(app.editor.active_buffer().unwrap().dirty());
        assert_eq!(std::fs::read_to_string(root.join("src/util.rs")).unwrap(), "/* 😀 */ pub fn assist(_s: &str) {}\n");
        assert_eq!(std::fs::read_to_string(root.join("notes.txt")).unwrap(), "helper here\n");
        app.perform(Action::Editor(EditorAction::Undo));
        assert_eq!(buffer_text(&app), SCIP_MAIN, "one undo step");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_covered_file_changed_after_the_index_gets_text_rows() {
        let (mut app, dir, root) = scip_app("scip-rename-changed").await;
        let (main, util) = (root.join("src/main.rs"), root.join("src/util.rs"));
        crate::app::tests::load(&mut app, "src/util.rs", SCIP_UTIL);
        let now = std::time::SystemTime::now();
        set_mtime(&util, now - std::time::Duration::from_secs(100));
        set_mtime(&main, now);
        goto(&mut app, 0, 16);
        act(&mut app, LspAction::Rename);
        assert_eq!(app.dialog.as_ref().unwrap().message, "Rename 'helper' to:");
        app.toasts = Default::default();
        rename(&mut app, "assist").await;
        assert_eq!(included(&app), [("util.rs".to_string(), 0, 15)]);
        let text: Vec<_> = app.find.hits().iter().filter(|h| h.excluded).map(|h| (h.path.clone(), h.line, h.col)).collect();
        assert_eq!(text, [(main.clone(), 2, 25), (main.clone(), 3, 10)]);
        assert!(warn_toasts(&app).iter().any(|t| t.contains("1 file changed or unreadable")), "{:?}", warn_toasts(&app));
        let msg = replace_all(&mut app, 0);
        assert!(msg.contains("SCIP index not used for 1 file (changed or unreadable): text matches only."), "{msg}");
        // Only an open buffer is edited: no disk step to wait for.
        assert_eq!(buffer_text(&app), "/* 😀 */ pub fn assist(_s: &str) {}\n");
        assert_eq!(std::fs::read_to_string(&main).unwrap(), SCIP_MAIN);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_definition_in_a_changed_file_falls_back_to_text() {
        let (mut app, dir, root) = scip_app("scip-rename-fallback").await;
        set_mtime(&root.join("src/util.rs"), std::time::SystemTime::now());
        goto(&mut app, 3, 12);
        act(&mut app, LspAction::Rename);
        assert_eq!(app.dialog.as_ref().unwrap().message, "Rename 'helper' to:", "the caret's file is fresh");
        app.toasts = Default::default();
        rename(&mut app, "assist").await;
        handle_next(&mut app, is_fallback).await;
        let want = "The SCIP index has no usable definition of helper; renaming as text";
        assert!(toasts(&app).contains(&want.to_string()), "{:?}", toasts(&app));
        assert!(app.find.rename_preview().is_none());
        assert_eq!((app.find.query.text.as_str(), app.find.replace.text.as_str()), ("helper", "assist"));
        crate::app::tests::run_find(&mut app);
        assert!(app.find.hit_count() > 0);
        assert_eq!(buffer_text(&app), SCIP_MAIN);
        assert_eq!(std::fs::read_to_string(root.join("src/util.rs")).unwrap(), SCIP_UTIL);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_fallback_after_the_caret_moved_opens_nothing() {
        let (mut app, dir, root) = scip_app("scip-rename-moved").await;
        set_mtime(&root.join("src/util.rs"), std::time::SystemTime::now());
        goto(&mut app, 3, 12);
        act(&mut app, LspAction::Rename);
        let d = app.dialog.take().unwrap();
        app.finish_dialog(d.id, DialogResult::Text("assist".into()));
        goto(&mut app, 2, 25);
        app.toasts = Default::default();
        handle_next(&mut app, is_preview).await;
        assert!(toasts(&app).contains(&"The file changed; rename again".to_string()), "{:?}", toasts(&app));
        assert!(app.find.query.text.is_empty() && app.find.rename_preview().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    const SCIP_SHAPES: &str = "pub trait Area { fn area(&self) -> f64; }\npub struct C;\nimpl Area for C { fn area(&self) -> f64 { 1.0 } }\nimpl C { pub fn grow(&self) {} }\n";

    /// The full SCIP symbol of `name` in `shapes`, as rust-analyzer spells it.
    fn shapes_sym(name: &str) -> String {
        format!("rust-analyzer cargo demo 0.1.0 shapes/{name}")
    }

    /// A project of one file, `src/shapes.rs` (`SCIP_SHAPES`, open), with a fresh SCIP index of it that carries `syms`.
    async fn scip_shapes_app(name: &str, syms: crate::symbols::scip::TestSyms<'_>) -> (App, PathBuf, PathBuf) {
        let (mut app, dir) = test_app(name);
        let (root, g) = (app.workspace.root.clone(), app.workspace.generation);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/shapes.rs"), SCIP_SHAPES).unwrap();
        app.handle_msg(AppMsg::FileIndex { generation: g, seq: 1, files: vec!["src/shapes.rs".into()] });
        run_tags_job(&mut app);
        let (area_t, area, c_t, impl_area, grow) = (
            shapes_sym("Area#"),
            shapes_sym("Area#area()."),
            shapes_sym("C#"),
            shapes_sym("impl#[C][Area]area()."),
            shapes_sym("impl#[C]grow()."),
        );
        let occs: &[(&[i32], &str, bool)] = &[
            (&[0, 10, 14], &area_t, true),
            (&[0, 20, 24], &area, true),
            (&[1, 11, 12], &c_t, true),
            (&[2, 5, 9], &area_t, false),
            (&[2, 14, 15], &c_t, false),
            (&[2, 21, 25], &impl_area, true),
            (&[3, 5, 6], &c_t, false),
            (&[3, 16, 20], &grow, true),
        ];
        let index = root.join("index.scip");
        crate::symbols::scip::write_test_index_with(&index, "", &[("src/shapes.rs", scip::Encoding::Utf8, occs)], syms);
        let now = std::time::SystemTime::now();
        let ago = |s| now - std::time::Duration::from_secs(s);
        set_mtime(&index, ago(50));
        let mut c = app.config.clone();
        c.index.scip = "index.scip".into();
        app.apply_config(c);
        handle_next(&mut app, |m| matches!(m, AppMsg::Scip { .. })).await;
        assert!(app.scip.index.is_some(), "{:?}", toasts(&app));
        crate::app::tests::load(&mut app, "src/shapes.rs", SCIP_SHAPES);
        set_mtime(&root.join("src/shapes.rs"), ago(100));
        (app, dir, root)
    }

    /// The dialog message of a rename started at (`line`, `col`).
    fn rename_message(app: &mut App, line: usize, col: usize) -> String {
        goto(app, line, col);
        act(app, LspAction::Rename);
        app.dialog.take().unwrap().message
    }

    #[tokio::test]
    async fn trait_members_without_relationships_rename_as_text() {
        use ::scip::types::symbol_information::Kind as K;
        let (area_t, area) = (shapes_sym("Area#"), shapes_sym("Area#area()."));
        let syms: crate::symbols::scip::TestSyms =
            &[("src/shapes.rs", &area_t, K::Trait, &[]), ("src/shapes.rs", &area, K::TraitMethod, &[])];
        let (mut app, dir, _) = scip_shapes_app("scip-rename-trait", syms).await;
        let got: Vec<String> = [(0, 21), (2, 22), (3, 17), (0, 11)].into_iter().map(|(l, c)| rename_message(&mut app, l, c)).collect();
        // The trait method, the impl method (rust-analyzer's `impl#[C][Area]`), an inherent method, the trait type.
        let want = ["Rename 'area' as text to:", "Rename 'area' as text to:", "Rename 'grow' to:", "Rename 'Area' to:"];
        assert_eq!(got, want);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn related_symbols_are_renamed_together() {
        use ::scip::types::symbol_information::Kind as K;
        let (area_t, area, impl_area, grow) =
            (shapes_sym("Area#"), shapes_sym("Area#area()."), shapes_sym("impl#[C][Area]area()."), shapes_sym("impl#[C]grow()."));
        let syms: crate::symbols::scip::TestSyms = &[
            ("src/shapes.rs", &area_t, K::Trait, &[]),
            ("src/shapes.rs", &area, K::TraitMethod, &[]),
            ("src/shapes.rs", &impl_area, K::Method, &[(&area, true, false)]),
        ];
        let (mut app, dir, _) = scip_shapes_app("scip-rename-related", syms).await;
        goto(&mut app, 0, 21);
        act(&mut app, LspAction::Rename);
        assert_eq!(app.dialog.as_ref().unwrap().message, "Rename 'area' to:");
        rename(&mut app, "size").await;
        assert_eq!(included(&app), [("shapes.rs".to_string(), 0, 20), ("shapes.rs".to_string(), 2, 21)]);
        let _ = std::fs::remove_dir_all(&dir);

        // A link to a symbol the index has no definition of (a `std` trait) renames as text.
        let std_grow = "rust-analyzer cargo std 1.0.0 ops/Grow#grow().";
        let syms: crate::symbols::scip::TestSyms = &[("src/shapes.rs", &grow, K::Method, &[(std_grow, true, false)])];
        let (mut app, dir, _) = scip_shapes_app("scip-rename-related-std", syms).await;
        assert_eq!(rename_message(&mut app, 3, 17), "Rename 'grow' as text to:");
        let _ = std::fs::remove_dir_all(&dir);
    }

    const SPLIT_AREA: &str = "pub trait Area { fn area(&self) -> f64; }\n";
    const SPLIT_MAIN: &str = "use area::Area;\nstruct C;\nimpl Area for C { fn area(&self) -> f64 { 1.0 } }\nfn f(s: &dyn Area) -> f64 { s.area() + C.area() }\n";

    /// Two files: `src/area.rs` declares the trait method, `src/main.rs` (open, fresh) implements it and calls it
    /// through `dyn` and on the type; the index links the impl to the trait method; `stale_trait` makes
    /// `src/area.rs` newer than the index.
    async fn scip_split_app(name: &str, stale_trait: bool) -> (App, PathBuf, PathBuf) {
        use ::scip::types::symbol_information::Kind as K;
        let (mut app, dir) = test_app(name);
        let (root, g) = (app.workspace.root.clone(), app.workspace.generation);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/area.rs"), SPLIT_AREA).unwrap();
        std::fs::write(root.join("src/main.rs"), SPLIT_MAIN).unwrap();
        app.handle_msg(AppMsg::FileIndex { generation: g, seq: 1, files: vec!["src/area.rs".into(), "src/main.rs".into()] });
        run_tags_job(&mut app);
        let (area, impl_area) = (shapes_sym("Area#area()."), shapes_sym("impl#[C][Area]area()."));
        let lines: Vec<&str> = SPLIT_MAIN.lines().collect();
        assert_eq!(&SPLIT_AREA[20..24], "area");
        assert_eq!(&lines[2][21..25], "area");
        assert_eq!(&lines[3][30..34], "area");
        assert_eq!(&lines[3][41..45], "area");
        let area_occs: &[(&[i32], &str, bool)] = &[(&[0, 20, 24], &area, true)];
        let main_occs: &[(&[i32], &str, bool)] =
            &[(&[2, 21, 25], &impl_area, true), (&[3, 30, 34], &area, false), (&[3, 41, 45], &impl_area, false)];
        let syms: crate::symbols::scip::TestSyms =
            &[("src/area.rs", &area, K::TraitMethod, &[]), ("src/main.rs", &impl_area, K::Method, &[(&area, true, false)])];
        let index = root.join("index.scip");
        crate::symbols::scip::write_test_index_with(
            &index,
            "",
            &[("src/area.rs", scip::Encoding::Utf8, area_occs), ("src/main.rs", scip::Encoding::Utf8, main_occs)],
            syms,
        );
        let now = std::time::SystemTime::now();
        let ago = |s| now - std::time::Duration::from_secs(s);
        set_mtime(&index, ago(50));
        set_mtime(&root.join("src/main.rs"), ago(100));
        set_mtime(&root.join("src/area.rs"), if stale_trait { now } else { ago(100) });
        let mut c = app.config.clone();
        c.index.scip = "index.scip".into();
        app.apply_config(c);
        handle_next(&mut app, |m| matches!(m, AppMsg::Scip { .. })).await;
        assert!(app.scip.index.is_some(), "{:?}", toasts(&app));
        crate::app::tests::load(&mut app, "src/main.rs", SPLIT_MAIN);
        set_mtime(&root.join("src/main.rs"), ago(100));
        (app, dir, root)
    }

    #[tokio::test]
    async fn a_stale_definition_of_the_caret_symbol_falls_back_to_text() {
        let fallback = "The SCIP index has no usable definition of area; renaming as text";
        // The caret symbol's own definition is in the stale file; the impl's definition is fresh.
        let (mut app, dir, _) = scip_split_app("scip-rename-split-stale", true).await;
        goto(&mut app, 3, 31);
        act(&mut app, LspAction::Rename);
        assert_eq!(app.dialog.as_ref().unwrap().message, "Rename 'area' to:");
        app.toasts = Default::default();
        rename(&mut app, "size").await;
        handle_next(&mut app, is_fallback).await;
        assert!(toasts(&app).contains(&fallback.to_string()), "{:?}", toasts(&app));
        assert!(app.find.rename_preview().is_none());
        assert_eq!((app.find.query.text.as_str(), app.find.replace.text.as_str()), ("area", "size"));
        let _ = std::fs::remove_dir_all(&dir);

        // A related definition in the stale file does not matter when the caret symbol's own is trusted.
        let (mut app, dir, _) = scip_split_app("scip-rename-split-impl", true).await;
        goto(&mut app, 3, 42);
        act(&mut app, LspAction::Rename);
        assert_eq!(app.dialog.as_ref().unwrap().message, "Rename 'area' to:");
        app.toasts = Default::default();
        rename(&mut app, "size").await;
        assert!(!toasts(&app).iter().any(|t| t.contains("renaming as text")), "{:?}", toasts(&app));
        assert!(app.find.rename_preview().is_some());
        let main = "main.rs".to_string();
        assert_eq!(included(&app), [(main.clone(), 2, 21), (main.clone(), 3, 30), (main, 3, 41)]);
        let name = |p: &Path| p.file_name().unwrap().to_str().unwrap().to_string();
        let text: Vec<_> = app.find.hits().iter().filter(|h| h.excluded).map(|h| (name(&h.path), h.line, h.col)).collect();
        assert_eq!(text, [("area.rs".to_string(), 0, 20)], "the stale trait file, as text");
        assert!(warn_toasts(&app).iter().any(|t| t.contains("1 file changed or unreadable")), "{:?}", warn_toasts(&app));
        let _ = std::fs::remove_dir_all(&dir);

        // Nothing stale.
        let (mut app, dir, _) = scip_split_app("scip-rename-split-fresh", false).await;
        goto(&mut app, 3, 31);
        act(&mut app, LspAction::Rename);
        app.toasts = Default::default();
        rename(&mut app, "size").await;
        assert!(!toasts(&app).iter().any(|t| t.contains("renaming as text")), "{:?}", toasts(&app));
        let (area, main) = ("area.rs".to_string(), "main.rs".to_string());
        assert_eq!(included(&app), [(area, 0, 20), (main.clone(), 2, 21), (main.clone(), 3, 30), (main, 3, 41)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn symbols_sharing_a_span_are_renamed_as_text() {
        // `S { s }` at the use of `s` on line 2: the local and the field `S#s.` carry the same span.
        let more: &[(&[i32], &str, bool)] = &[(&[2, 39, 40], "t S#s.", false), (&[1, 0, 2], "t S#s.", true)];
        let (mut app, dir, _) = scip_app_with("scip-rename-shared", more).await;
        // The field, from its definition away from the shared span.
        goto(&mut app, 1, 1);
        act(&mut app, LspAction::Rename);
        assert_eq!(app.dialog.take().unwrap().message, "Rename 'fn' as text to:");
        // The local, from its definition away from the shared span.
        goto(&mut app, 2, 8);
        act(&mut app, LspAction::Rename);
        assert_eq!(app.dialog.take().unwrap().message, "Rename 's' as text to:");
        // A symbol of the same file with no shared span.
        goto(&mut app, 3, 12);
        act(&mut app, LspAction::Rename);
        assert_eq!(app.dialog.take().unwrap().message, "Rename 'helper' to:");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_fallback_without_the_caret_tag_only_says_to_rename_again() {
        let (mut app, dir, root) = scip_app("scip-rename-reset").await;
        set_mtime(&root.join("src/util.rs"), std::time::SystemTime::now());
        goto(&mut app, 3, 12);
        act(&mut app, LspAction::Rename);
        let d = app.dialog.take().unwrap();
        app.finish_dialog(d.id, DialogResult::Text("assist".into()));
        // A restart of the server (`LspService::reset`) clears the tag while the build runs.
        app.lsp.edit.scip_rename = None;
        app.toasts = Default::default();
        handle_next(&mut app, is_preview).await;
        let t = toasts(&app);
        assert!(t.contains(&"The file changed; rename again".to_string()), "{t:?}");
        assert!(!t.iter().any(|x| x.contains("renaming as text")), "{t:?}");
        assert!(app.find.query.text.is_empty() && app.find.rename_preview().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_dirty_caret_buffer_is_a_text_rename() {
        let (mut app, dir, _) = scip_app("scip-rename-dirty").await;
        // Past the caret line, so the occurrence under the caret keeps its indexed position.
        goto(&mut app, 4, 0);
        app.perform(Action::Editor(EditorAction::InsertText("// x\n".into())));
        goto(&mut app, 3, 12);
        act(&mut app, LspAction::Rename);
        assert_eq!(app.dialog.as_ref().unwrap().message, "Rename 'helper' as text to:");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_file_changed_after_the_preview_refuses_the_rename() {
        let (mut app, dir, root) = scip_app("scip-rename-stale").await;
        goto(&mut app, 3, 12);
        act(&mut app, LspAction::Rename);
        rename(&mut app, "assist").await;
        let util = root.join("src/util.rs");
        std::fs::write(&util, format!("{SCIP_UTIL}// longer\n")).unwrap();
        app.toasts = Default::default();
        replace_all(&mut app, 0);
        let err: Vec<_> = app.toasts.items().iter().filter(|t| t.level == Level::Error).map(|t| t.text.clone()).collect();
        assert_eq!(err, ["src/util.rs changed since the preview; rename again"]);
        assert!(app.find.rename_preview().is_some(), "the preview is kept");
        assert_eq!(buffer_text(&app), SCIP_MAIN);
        assert_eq!(std::fs::read_to_string(&util).unwrap(), format!("{SCIP_UTIL}// longer\n"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_buffer_typed_in_after_the_preview_refuses_the_rename() {
        let (mut app, dir, root) = scip_app("scip-rename-typed").await;
        goto(&mut app, 3, 12);
        act(&mut app, LspAction::Rename);
        rename(&mut app, "assist").await;
        goto(&mut app, 0, 0);
        app.perform(Action::Editor(EditorAction::InsertText("// x\n".into())));
        let typed = buffer_text(&app);
        app.toasts = Default::default();
        replace_all(&mut app, 0);
        let err: Vec<_> = app.toasts.items().iter().filter(|t| t.level == Level::Error).map(|t| t.text.clone()).collect();
        assert_eq!(err, ["src/main.rs changed since the preview; rename again"]);
        assert!(app.find.rename_preview().is_some());
        assert_eq!(buffer_text(&app), typed);
        assert_eq!(std::fs::read_to_string(root.join("src/util.rs")).unwrap(), SCIP_UTIL);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_local_symbol_renames_within_its_document() {
        let (mut app, dir, root) = scip_app("scip-rename-local").await;
        std::fs::write(root.join("notes.txt"), " s \n").unwrap();
        goto(&mut app, 2, 8);
        act(&mut app, LspAction::Rename);
        assert_eq!(app.dialog.as_ref().unwrap().message, "Rename 's' to:");
        rename(&mut app, "z").await;
        assert_eq!(included(&app), [("main.rs".to_string(), 2, 8), ("main.rs".to_string(), 2, 32)]);
        assert_eq!(app.find.hit_count(), 2, "no excluded row, no row in another file");
        replace_all(&mut app, 0);
        let want = SCIP_MAIN.replace("let s =", "let z =").replacen("helper(s)", "helper(z)", 1);
        assert_eq!(buffer_text(&app), want);
        assert_eq!(buffer_text(&app).lines().nth(3), Some("    util::helper(s);"));
        assert_eq!(std::fs::read_to_string(root.join("notes.txt")).unwrap(), " s \n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_replace_dialog_opened_during_the_build_is_closed() {
        let (mut app, dir, root) = scip_app("scip-rename-dialog").await;
        goto(&mut app, 3, 12);
        act(&mut app, LspAction::Rename);
        let d = app.dialog.take().unwrap();
        app.finish_dialog(d.id, DialogResult::Text("assist".into()));
        app.dialog = Some(crate::ui::dialog::Dialog::confirm(DialogId::ReplaceInFiles, "Replace", "old question", &["Replace", "Cancel"]));
        handle_next(&mut app, is_preview).await;
        assert!(app.dialog.is_none());
        assert_eq!(buffer_text(&app), SCIP_MAIN);
        assert_eq!(std::fs::read_to_string(root.join("src/util.rs")).unwrap(), SCIP_UTIL);
        let msg = replace_all(&mut app, 1);
        assert!(msg.starts_with("Rename helper to assist: "), "the preview asks for its own confirmation: {msg}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rename_preview_off_still_previews() {
        let (mut app, dir, _) = scip_app("scip-rename-off").await;
        let mut c = app.config.clone();
        c.lsp.rename_preview = false;
        app.apply_config(c);
        goto(&mut app, 3, 12);
        act(&mut app, LspAction::Rename);
        rename(&mut app, "assist").await;
        assert!(app.find.rename_preview().is_some());
        assert_eq!(buffer_text(&app), SCIP_MAIN);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
