# Agent queries: `jetl --query`

`jetl --query` answers questions about a project's code from a terminal, without starting the IDE (`jetl --mcp` serves the same requests to MCP clients, see [MCP](#mcp)). It is headless and read-only: it opens no TUI and writes no file. Definitions and references come from the same tree-sitter symbol index the TUI uses, warm from the TUI's cache file when one exists, so only files that changed since the last TUI run are parsed. It is meant for coding agents, which can ask for the outline of a file or the body of one function instead of reading whole files.

## Invocation

    jetl --query [--root DIR] REQUEST [REQUEST...]

- Each `REQUEST` is one shell argument holding one request line: `jetl --query 'outline src/a.rs' 'body App::run'`.
- With no `REQUEST` arguments, request lines are read from stdin, one per line; blank lines are skipped.
- `--root DIR` sets the project root. It is recognised only as the first two arguments after `--query`; any later argument is a request line. Without it the root is the git work tree containing the current directory, else the current directory. The root is canonicalised.
- Everything after `--query` belongs to the query, so a request such as `grep -h` is never read as a jetl flag. Arguments before `--query` are ignored.
- Only `files.show_hidden`, `files.show_ignored` and the cache directory are read from the configuration.
- `--query` first asks the project's daemon (`jetl --serve`, one per root and jetl binary, the socket name hashes the root and the binary's canonical path, socket under `$XDG_RUNTIME_DIR/jetl`). With none running it starts one detached and waits up to 3 s for it. The daemon keeps a live index, exits after 30 idle minutes, and writes the same symbol cache file the TUI uses. A daemon of an older build of the same binary is replaced; two binaries on one root, such as a dev build and an installed copy, keep separate daemons.
- `JETL_NO_DAEMON=1` or an unset `XDG_RUNTIME_DIR` answers without a daemon. Any daemon failure falls back silently to the headless answer, and the output is identical either way.
- Output: one section per request on stdout, in request order, separated by one blank line. Each section starts with a `# ` header that repeats the request. Line numbers are 1-based.
- Exit code 0 when every request line ran (an empty answer is an answer). Exit code 2 when a request is a usage error (unknown verb, wrong argument count), when there are no requests, or when `--root` is missing its value or cannot be opened. Each error is one line on stderr starting `jetl --query: `; the sections of the valid requests are still printed.

## Requests

A request line is split on ASCII whitespace; the first token is the verb.

| Line | Meaning |
|---|---|
| `outline PATH` | definitions of one file |
| `outline PATH NAME` | the subtree of the definition NAME in that file |
| `body PATH:LINE` | the innermost definition containing 1-based LINE |
| `body PATH NAME` | the definition NAME in that file |
| `body NAME` | the definition NAME anywhere in the project |
| `defs NAME` | where NAME is defined, project-wide |
| `refs NAME` | where NAME is used, project-wide (`@reference.*` tags, by name) |
| `grep REGEX...` | regex search over the project |
| `grep PATH REGEX...` | regex search under a file or directory |
| `gates` | runs the repo's gate chain (`.jetl/gates.toml`); no arguments; never parsed by the query engine, see `## Gates` |
| `status` | branch and changed files of the work tree; no arguments, see `## Git` |
| `diff` | worktree against HEAD, changed lines grouped by definition, see `## Git` |
| `diff PATH` | the same for one file or directory |

PATH is relative to the root and `/`-separated; an absolute path under the root is accepted. A path with a `..` component, or an absolute path outside the root, is treated as missing.

NAME is `seg` or `seg::seg...` (`.` also separates). The last segment must equal the symbol's name exactly; each earlier segment must equal the name of a symbol in its enclosing chain, in order, not necessarily adjacent. So `SymbolIndex::take_cache` matches the method inside `impl SymbolIndex`.

Disambiguation:

- `body` with one token is `PATH:LINE` when the part before the last `:` names an existing file and the part after is all digits; otherwise it is NAME.
- `grep` with two or more tokens: the first token is PATH when it names an existing file or directory under the root; the remaining tokens joined by one space are the regex. The syntax is the `regex` crate's, case-sensitive.
- Empty and failed answers are one line under the header: `none`, `no such file: PATH`, `not indexable: PATH` (no tags query for the language), `invalid regex: <message>`.

## Examples

Output below is from the release binary on this repository; `...` lines are cuts made in this document.

### outline

    $ jetl --query 'outline src/symbols/index.rs'
    # outline src/symbols/index.rs (940 lines, 77 symbols)
    26       pub const MAX_FILE_BYTES: u64 = 256 * 1024;
    28       pub const MAX_FILES: usize = 5000;
    30       const BATCH_FILES: usize = 64;
    31       const BATCH_EVERY: Duration = Duration::from_millis(200);
    33       const EDGES_LOST_AFTER: Duration = Duration::from_secs(10);
    37-46    pub struct FileSymbols {
    ...
    310-319    pub fn take_cache(&mut self) -> Option<Vec<(String, FileSymbols)>> {
    ...

A row is the line range (one number for a one-line symbol), then the signature, indented two spaces per nesting depth.

### body

    $ jetl --query 'body SymbolIndex::take_cache'
    # body SymbolIndex::take_cache  src/symbols/index.rs:307-319
    307	    /// The entries to write to the cache file, once a run is done and
    308	    /// something changed since the last call; sorted by path, without files
    309	    /// that have no mtime.
    310	    pub fn take_cache(&mut self) -> Option<Vec<(String, FileSymbols)>> {
    311	        if self.running || !self.dirty {
    312	            return None;
    313	        }
    314	        self.dirty = false;
    315	        let mut out: Vec<(String, FileSymbols)> =
    316	            self.data.files.iter().filter(|(_, f)| f.mtime.is_some()).map(|(p, f)| (p.to_string(), (**f).clone())).collect();
    317	        out.sort_by(|a, b| a.0.cmp(&b.0));
    318	        Some(out)
    319	    }

Each text line is `LINE<TAB>TEXT`. The range starts at the doc comment and attribute lines directly above the definition.

### defs

    $ jetl --query 'defs take_cache'
    # defs take_cache (1)
    src/symbols/index.rs:310-319  pub fn take_cache(&mut self) -> Option<Vec<(String, FileSymbols)>> {  (in SymbolIndex)

### refs

    $ jetl --query 'refs take_cache'
    # refs take_cache (13)
    src/app/symbols.rs
      203  save_symbol_cache  let Some(files) = self.symbols.take_cache() else { return };
    ...
    src/symbols/cache.rs
    ...
      444  invalidated_file_that_stops_parsing_marks_the_index_dirty  assert!(idx.take_cache().is_none());

Rows are `LINE  ENCLOSING  TEXT`, grouped by file in path order. ENCLOSING is the innermost enclosing definition, or `-`.

### grep

    $ jetl --query 'grep src/symbols fn take_cache'
    # grep src/symbols fn take_cache (1 hit, 1 file)
    src/symbols/index.rs
      310  take_cache  pub fn take_cache(&mut self) -> Option<Vec<(String, FileSymbols)>> {

### Requests from stdin

    $ printf 'outline src/query/cli.rs\n' | jetl --query
    # outline src/query/cli.rs (385 lines, 31 symbols)
    17       pub const QUERY_MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
    21-29    pub struct HeadlessSource {
    31-45    impl HeadlessSource {
    33-35      pub fn new(root: PathBuf, show_hidden: bool, show_ignored: bool, cache: Option<PathBuf>) -> Self {
    ...

## Caps

A cut answer ends with one line starting `… `, such as `… 212 more lines` or `… 37 more in 12 files`.

| Answer | Cap |
|---|---|
| `body` | 400 lines |
| `outline` | 400 rows |
| `defs` | 50 rows |
| `refs` | 100 rows |
| `grep` | 100 rows |
| `status` | 200 rows |
| `diff` | 200 rows |

An outline over its cap is reduced by depth instead of cut: the deepest level whose rows fit is shown, and the last line is `… depth > D hidden (N symbols); outline PATH NAME shows one subtree`. If depth 0 alone exceeds the cap, the first 400 rows are shown and `… N more`.

`body NAME` with several matches (an `impl` block counts) prints `N definitions, pick one with body PATH:LINE` and the `defs` rows.

## Rules for agents

1. Run `outline` before reading a file over about 200 lines, then ask for the parts you need.
2. Get a function by name with `body` instead of `Read`.
3. Put several requests in one call: `jetl --query 'outline a.rs' 'body A::f' 'refs f'`.

## Gates

`jetl --query gates` runs the repo's gate chain and answers with the verdict. The chain is `.jetl/gates.toml`, a list of `[[gate]]` tables with `name` and `run`. Gates run in file order, each as `sh -c RUN` in the root, stdout and stderr combined. Under the daemon each gate runs in a session and process group of its own, and a daemon that exits kills the running gate's group; the gates after it are not started. With `JETL_NO_DAEMON=1` (or after a daemon fallback) the gates stay in the caller's process group, so Ctrl-C reaches them. The chain stops at the first failure; the gates after it are `skip`. This repo's file:

```toml
# Gate chain for `jetl --query gates` (docs/AGENT_QUERY.md); runs in order, stops at the first failure.
[[gate]]
name = "fmt"
run = "cargo fmt --check"

[[gate]]
name = "clippy"
run = "cargo clippy --all-targets -- -D warnings"

[[gate]]
name = "test"
run = "cargo test"

[[gate]]
name = "msrv"
run = "CARGO_INCREMENTAL=0 cargo +1.90 test"

[[gate]]
name = "lang-rust"
run = "cargo test --no-default-features --features lang-rust"
```

The section is headed `# gates`, then a verdict row (`verdict: pass (ran)`, `verdict: pass (cached)` or `verdict: fail (ran)`), then one row per gate: `NAME pass 1.3s`, `NAME fail 0.0s` (seconds with one decimal) or `NAME skip`. Each failed gate then gets a `## NAME` block with the last 80 lines of its output.

    $ jetl --query gates
    # gates
    verdict: fail (ran)
    fmt pass 0.3s
    clippy fail 4.1s
    test skip
    msrv skip
    lang-rust skip
    ## clippy
    ...

Two one-line answers: `no gate file: .jetl/gates.toml` when the file is missing, and `.jetl/gates.toml: <message>` when it does not parse.

A failing verdict is still exit code 0: read the verdict row, not the code. Exit code 2 stays for usage errors.

The daemon runs one chain at a time. A `gates` request that arrives during a run waits and gets that run's result. `--query` waits for `gates` without a timeout; the chain here takes minutes.

The daemon (not headless `--query`, which is what `JETL_NO_DAEMON=1` or a missing runtime dir gives) remembers passing verdicts in memory, keyed by HEAD, the gate file and the content of every changed, staged and untracked (not ignored) file. A repeat on the same tree answers `verdict: pass (cached)` with the seconds of the original run. A failing verdict is never cached, so a flaky failure is re-run by asking again, and a run whose gates change the tree is not cached either. Untracked files over 8 MiB count by size and mtime, not content. Outside a git work tree nothing is cached, a nested repository or submodule is keyed by its own HEAD, status and changed content (ignored files inside it excluded, same 8 MiB rule), nested at most 4 deep, every submodule recorded in the index is keyed by whether it is checked out and, if so, by its own key, and a directory entry that is not a repository is never cached, nor is a submodule directory that is not checked out but holds files. The key's git commands ignore `core.fsmonitor`, so no fsmonitor hook runs. The daemon keeps at most 8 verdicts and loses them when it exits.

## Git

Two requests answer from `git` run in the root. Neither writes anything (both run with `--no-optional-locks`, so they take no index lock), and a git failure (not a work tree; no HEAD yet, for `diff` only, since `status` answers there with its branch row) is still exit code 0 with one line under the header: `git: <first stderr line>`.

`status` runs `git status --porcelain=v2 --branch`. The first row is `branch NAME ahead N behind M` (`branch NAME` without an upstream, `branch HEAD detached` on a detached HEAD). Then one row per entry, `XY PATH` as in `git status --short`: staged letter, worktree letter, a space for "unchanged" (` M` modified in the worktree, `A ` staged new file), `?? PATH` untracked, `R  OLD -> NEW` renamed. Ignored files are left out. At most 200 entries, then `… K more`.

    $ jetl --query status
    # status
    branch main ahead 1 behind 0
     M src/lib.rs
    ?? notes.md

`diff [PATH]` compares the work tree with HEAD (`git diff HEAD`): staged and unstaged changes together, untracked files left out. Under a root that is a subdirectory of the work tree (`--root DIR`) only that subdirectory is shown, with root-relative paths. It prints one row per changed file: `PATH +A -D` (lines added and removed), `PATH binary` or `PATH deleted`. Under each text file row come rows indented by two spaces, `NAME:LINE +a -d`, one per definition (the innermost one around the line) with the added and removed counts of that definition, or `(top level)` outside any; LINE is the 1-based first line of the definition. A removed line counts for the definition that holds the line just before it, so a deletion right after a closing brace lands on that definition: approximate. At most 200 rows (file and definition rows alike), then `… K more in M files`. No changes: `none`.

    $ jetl --query diff
    # diff
    a.rs +2 -1
      two:5 +1 -1
      (top level) +1 -0

## MCP

`jetl --mcp` serves the same requests to MCP clients over stdio (newline-delimited JSON-RPC 2.0). It is rooted as `--query` roots itself: the git work tree of the current directory, else the current directory. The tool `query` takes `{"requests": [string]}`, one request line per item as in `## Requests` (`status` and `diff` included). The text it returns is byte for byte what `jetl --query` prints on stdout; when a request fails, `isError` is true and the stderr lines are appended. It asks the project's daemon and falls back to headless exactly as `--query` does (`JETL_NO_DAEMON=1` included). Accepted protocol versions: `2025-06-18`, `2025-03-26`, `2024-11-05`.

The tool `gates` takes no input and returns the same text as `jetl --query gates`. The call lasts as long as the chain (minutes here); the server answers nothing else meanwhile and replies in order afterwards. A client with a shorter tool timeout needs it raised. Claude Code needs nothing: `MCP_TOOL_TIMEOUT` (milliseconds) defaults to about 28 hours. Its limit that matters is the idle window, 30 minutes for a stdio server that sends no response and no progress notification (`CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT`).

The repo's `.mcp.json` registers it as `jetl-agent --mcp` with `alwaysLoad`, so `jetl-agent` must be on `PATH` and be a build that knows `--mcp`.

## Limits

- `refs` matches by name, not by meaning: two unrelated symbols with one name give one list.
- `body` text is exact and line-numbered. Strip the `LINE<TAB>` prefix before pasting a line into an `Edit`.
- `grep` counts stop at `files::find::MAX_HITS`; a count for a search with more matches is a lower bound.
- Files over 2 MiB are not in the index, so `defs`, `refs` and project-wide `body NAME` do not see them. `outline` and `body PATH ...` read the file directly and have no size limit.
- Only languages with a tags query are indexable; others answer `not indexable: PATH`.
