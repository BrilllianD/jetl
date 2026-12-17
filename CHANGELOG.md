# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.20.0] - 2026-12-17

### Added

- A Markdown tab has three modes: Source, Split (source and rendered preview side by side in one tab) and Preview. Alt+Shift+V (`markdown.preview`) turns Source or Preview into Split and Split back into Source; Alt+Shift+O (`markdown.toggle_view`) switches between source and preview; View > Markdown Source / Preview does the same. The separate preview tab is gone (yman 689).
- In Split, the two panes keep their top lines in step through the render's line map, whichever pane scrolls; a press or wheel goes to the pane under the pointer (yman 689).
- Links in a Markdown preview follow on a plain click: an anchor jumps to its heading, a file link opens relative to the source file, an http, https or mailto link opens in the platform opener (`xdg-open` / `open`, one argument, no shell); other targets show a toast. A mailto link that names an attachment in any form is refused (yman 689, 700).
- `editor.markdown_open` (`"source"`, `"split"` or `"preview"`) picks the mode a newly opened Markdown file shows in (yman 689).
- The Git tool window's sub-panels resize: drag a separator on the Log tab; the Commit, Stash and Shelf tabs use the stored widths, and the session saves and restores them (yman 687).

### Changed

- With breadcrumbs or sticky scroll on, a large edit (Replace All in a big file) no longer reads the file's scopes twice; the first frame after it is shorter (yman 678).
- Re-rooting the Project tree on a large directory (20k entries) reads the new root off the event loop, so the UI no longer stalls (yman 581).
- GitHub CI (`.github/workflows/ci.yml`) runs only when started by hand; Bitbucket Pipelines still runs on every push. The release workflow is unchanged.

### Fixed

- One right-click on another item while a context menu is open closes it and opens the menu under the pointer, instead of only closing the old one (yman 686).
- A link watcher no longer keeps redundant old watchers, and releases a kept one when its target's tab closes (yman 683).
- The `jetl --query` daemon's build id comes from the loaded binary, not the file on disk, so a client is not misled after an upgrade in place (yman 682).
- The release workflow keeps no persisted git token, checks that the tag points at the built commit, and its scripts ignore `CDPATH` (yman 681).

## [0.19.0] - 2026-12-16

### Added

- Pushing a `v*` tag to the GitHub mirror builds the Linux x86_64 release tarball and publishes it with its `.sha256` on the GitHub releases page, with the version's changelog section as release notes (yman 113).

### Changed

- After an edit that changes thousands of places in a large file (Replace All, Convert Line Endings), the syntax parse is spread over the next few frames, each within the parse budget, instead of one long stall; syntax colours catch up as it finishes, and the frame that finishes it still updates front matter and embedded code blocks at once (yman 656).
- While the Switcher is open, the tool strip and the toolbar show no hover tooltip and a pending run configuration menu does not open, as with every other overlay (yman 661).

### Fixed

- A tab linked to a file outside the project keeps noticing outside changes when jetl restarts watching and the file's folder can no longer be watched (yman 670).
- A `jetl --query` client whose binary was replaced on disk while it ran now finds and starts the daemon of the new binary instead of falling back to the in-process answer (yman 657).
- A `jetl --query` or `jetl --mcp` client left running across an upgrade now uses the daemon of the new binary instead of answering in-process, as long as the daemon wire format did not change (yman 674).
- The `gates` verdict cache key no longer runs a repository's `core.fsmonitor` hook, which could hide a change or run code from a nested repository (yman 658).
- The `gates` verdict cache key follows every submodule recorded in the index, so an edit in a submodule hidden by `ignore = all` one level down, or a submodule checked out or deinitialised at its recorded commit, no longer answers a stale `pass (cached)` (yman 658).
- The `gates` verdict cache no longer caches a tree where a submodule that is not checked out still holds files, which `git status` does not list (yman 673).
- A tab reloaded after an outside change records the file time taken before the read, so a second write that lands during the reload is picked up by the next change instead of leaving the tab stale (yman 664).
- A clean tab reloaded after a git operation now also loads a file created while it was being read, and a tab opened on a missing file reloads when the file appears (yman 671).
- A tab linked to a file outside the project now notices a change made while jetl was starting to watch that file, and a target whose folder could not be watched is retried when the open tabs change instead of counting as watched (yman 659).
- Go to Definition without a language server no longer jumps to an older SCIP answer after it opened Go to Symbol (yman 660).
- An older call hierarchy request from the symbol index no longer opens its tree after a newer Hierarchy tree was built (yman 660).
- Find in files no longer reports a structural pattern as not parsing in one language when it parsed in another; with no matches it shows the general hint instead (yman 626).
- The Project tree shows why it is empty when the project folder itself cannot be read (yman 628).
- Re-opening a folder in the Project tree reads it again, so a folder that became unreadable shows the error instead of its old entries (yman 629).
- The keyboard Menu key opens the context menu of the project tree, the Git window, Local History and Tasks, like Shift+F10; inside tmux and in terminals without the kitty keyboard protocol the key does not reach jetl, so Shift+F10 stays the way there (yman 665).

## [0.18.0] - 2026-12-09

### Added

- Image files open in a read-only image tab drawn with half-block cells, with the image size in its header. PNG, JPEG and GIF are recognised by their content, not by the file extension, so a text file named `.png` still opens as text. The tab reloads when the file changes on disk, and edit actions and breakpoints are refused in it. Images whose header declares a decoded size over 256 MiB are refused (yman 652).
- `[files] preview_on_select` (default off) opens the file under the Project tree's selection in a preview tab without moving focus. The preview tab has an italic title and becomes a normal tab when it is edited, pinned or opened explicitly. Previews skip special files and files over 8 MiB (yman 649).
- The Git menu starts with Initialize Git Repository, which runs `git init` in a project without a repository (yman 650).

### Changed

- Without a git repository, Git actions are disabled in the menu bar, the command palette and the context menus, and their key bindings do nothing (yman 651).
- SCIP Go to Definition and the call hierarchy roots read files off the event loop, so a large index no longer stalls the editor. An answer for a moved caret or an older request is dropped (yman 584).
- One `jetl --serve` daemon runs per project root and binary path, so a development build and an installed jetl no longer replace each other's daemon; a rebuild at the same path still replaces it (yman 606).
- The `gates` verdict cache keys nested repositories and submodules by their own content, so a change inside one no longer reuses a stale passing verdict (yman 607).
- Starting the Terminal shell and the Tasks and TODO scans moved out of rendering into a hook that runs after the frame is drawn (yman 619).

### Fixed

- A tab whose file is a symlink to a target outside the project reloads when the target changes (yman 614).
- `jetl --query diff` shows a renamed path that git prints C-quoted (spaces, non-ASCII) unquoted (yman 608).
- The daemon re-reads `[files]` on its first request also when `config.toml` does not exist (yman 654).
- Tests no longer fail under CPU load on fixed sleeps, and a build without any language feature compiles without warnings (yman 610, 612, 655).

## [0.17.0] - 2026-12-08

### Changed

- Each language's highlight query is compiled the first time it is needed instead of all at once when the language table is first touched, so a headless `jetl --query` with a grep hit or an outline takes about 12 ms instead of about 430 ms, and jetl starts faster (yman 580).

### Fixed

- A running `jetl --serve` daemon re-reads `[files]` from `config.toml` when the file changes (checked before each request, and always on the first one), so its answers match a headless `--query` after a config edit without a restart; `cache_dir` still needs a restart (yman 605).

## [0.16.0] - 2026-12-04

### Added

- `jetl --query` answers outline, body, defs, refs and grep requests headless for coding agents (docs/AGENT_QUERY.md) (yman 567).
- `jetl --serve [ROOT]` runs a per-project daemon that keeps a live symbol index and answers `--query` requests over a socket under `$XDG_RUNTIME_DIR/jetl`; `--query` starts one when none runs and waits up to 3 s for it, and falls back to the headless answer, with identical output, when the daemon fails or `JETL_NO_DAEMON=1` is set. The daemon exits after 30 idle minutes and on SIGTERM, SIGINT or SIGHUP (yman 589, 590, 591, 593, 594).
- `jetl --mcp` serves the query requests to coding agents over MCP on stdin and stdout, as a `query` tool and a `gates` tool (docs/AGENT_QUERY.md) (yman 595, 598).
- `jetl --query gates` runs the repo's gate chain from `.jetl/gates.toml` (`[[gate]]` tables with `name` and `run`) in order, stops at the first failure and prints a verdict with the last 80 lines of each failed gate's output. The daemon runs one chain at a time, answers a repeat on an unchanged tree from a cache of passing verdicts, and kills a running gate's process group when it exits (yman 597, 598, 600, 604).
- `jetl --query status` prints a compact git status (a branch row and changed files, at most 200 rows), and `jetl --query diff [PATH]` prints the changes against HEAD grouped by the definition they touch (yman 568, 601, 602, 603).

### Changed

- The symbol index cache is written at most once a minute while jetl runs, and always on quit and when switching projects; before, every index run that changed a file rewrote the whole cache file (yman 567).
- Help > Keymap Reference shows the effective key bindings, user overrides included, in a read-only tab instead of opening the project's `docs/KEYMAP.md` (yman 525).
- The project tree reads folders on a background walk for expand, collapse, reload, the hidden and ignored toggles, session restore and Select in Project, and the file watcher drops ignored folders such as `target/` before sorting events, so a large folder or a `cargo build` in the project no longer stalls the editor (yman 520, 521).
- Convert Line Endings and Replace All in a large file with semantic highlighting or inlay hints update them in one pass per edit instead of once per change, and clean tabs are read off the event loop after a git operation (yman 521).
- At most 4 git processes prepare the gutter's diff bases at a time in a repository with `text=auto`, `eol`, `core.autocrlf` or filter attributes; before, every open tab started one at once (yman 566).
- `jetl.log` is capped at 10 MiB: a larger log moves to `jetl.log.1`, which keeps one previous file (yman 525).

### Fixed

- A power loss while quitting no longer loses the hot-exit dump: the new dump is published before the old one is moved away, and a cut-off write is offered at the next start (yman 565).
- A completion snippet over 64 KiB is inserted as plain text, so a hostile language server cannot freeze the editor with one (yman 555).
- Send HTTP Request at Caret passes curl `-g` and `--proto =http,https`: only `http` and `https` URLs are sent, and `[]` and `{}` in a URL are no longer expanded by curl (yman 557).
- A paste while a menu or the menu bar is open no longer types into the editor behind it (yman 520).
- SCIP Find Usages over a large index builds its rows off the event loop, so the editor no longer stalls while preview lines are read; SCIP Go to Definition reads each file once and is faster (yman 521).
- A kept tab whose file is not valid UTF-8 now takes the branch's text after a branch swap, shown with replacement characters (yman 520).
- A clean tab whose file holds a NUL byte in its first 8192 bytes is no longer reloaded after a git operation or a branch swap, even when the file is valid UTF-8; before, the text was replaced (yman 520, 521).
- Unbinding the last chord under a prefix (`Ctrl+K ...`) frees the prefix key, and a keymap entry under an unknown context such as `[edtior]` is reported instead of ignored silently (yman 519).
- The release tarball and the Arch package now ship the licenses of the bundled third-party highlight queries (yman 523).
- `config.toml` unknown keys, unknown sections and out-of-range integer settings are named in the startup and reload messages, and integer settings are clamped to their catalog bounds (yman 519).
- A git command that times out or is dropped ends its whole process group, so hooks, ssh and credential helpers no longer outlive it, and a Run task that finishes or is dropped ends its background children (yman 522).
- Quitting waits at most 2 s for background jobs, and a failed start restores the terminal instead of leaving it raw (yman 522).
- Local History from two jetl instances on one project no longer loses entries: an append waits up to 1 s for the other instance's prune (yman 522).
- Inlay hints and semantic highlighting ask a server that keeps answering "not ready" at most three more times, with a growing pause, instead of forever; Quick Definition no longer cancels a running Go to Definition (yman 522, 524).
- Branch, stash, worktree and last-commit-message loads drop an answer older than the one already shown, and a failed git or yman change that finishes after switching projects still reports its error (yman 524).
- Unknown keys under `[format]`, `debug` tables placed in the wrong file (`config.toml` or `.jetl/run.toml`) and language names that are not language ids are warned about; a failing session save warns once per run of failures instead of only being logged (yman 525).
- Tool window sizes are no longer shrunk for good by one small frame; the signature popup scrolls to the active signature; the multi-line text field (New Task body) scrolls sideways to the caret; a symlink to a folder lists as a folder and expands (yman 520).
- A clean tab whose file appeared on disk after the tab was opened is reloaded after a git operation (yman 521).
- Tabs restored from the session or on a branch switch keep the file time taken before their read, so a write that lands during the restore is reloaded instead of hidden (yman 552).
- A tab opened through a symlink reloads, or asks before saving, when the link's target inside the project changes on disk (yman 553).
- Context menus and the menu bar on a one-row terminal or in a very narrow area no longer draw outside their area (yman 554).
- Editor: a paste turns a lone CR into the file's line ending; Replace All that stops at the match limit says so; a pipe command whose output has a different number of lines than the selection warns (yman 527).
- Text fields and dialogs: the caret, Backspace and Delete step over whole grapheme clusters (a letter with its accents, an emoji); text is cut between clusters; double Shift works right after a timed-out chord; a dialog or completion popup larger than the screen no longer wraps its size; a toast on a screen of 3 rows or fewer no longer crashes jetl (yman 527).
- Diff viewer: the line-number columns stay inside a narrow pane, and horizontal scrolling stops at the widest line (yman 527).
- Project tree: a folder that cannot be read shows `(cannot read: <reason>)`; a renamed expanded folder stays expanded; copying a path that is not valid UTF-8 is refused instead of copying a damaged one (yman 527).
- Language servers: a request that times out is cancelled on the server with `$/cancelRequest`; server output is logged in chunks of at most 16 KiB; Quick Definition refuses a huge file; the lightbulb is asked again once the server is ready; a file rename waiting on the server is dropped when the file is edited meanwhile; a completion's extra edit that overlaps another edit is left out (yman 527).
- Debugger: an adapter that does not connect says why (`did not connect within ...` or `could not accept its connection: ...`); adapter error messages fill in their variables; ignored `cppdbg` keys are warned about; a relative launch `cwd` is taken from the project root; breakpoint lines drop control characters of file names; inline values are cut at the text limit; showing the same stop again no longer repeats its toast; debugging a Rust test lists the test binary's tests with the build task's environment (yman 527).
- Git: an interactive rebase cleans up the files jetl wrote for it, while a stopped rebase keeps its messages; removing a locked worktree names the lock; a changed file that cannot be read shows an error instead of a deletion (yman 527).
- Run window and HTTP requests: TAP test names with `>` but no file stay whole, JavaScript test titles are unescaped, every terminal escape sequence is dropped from output and long lines are cut on character boundaries; Send HTTP Request at Caret keeps body lines starting with `>` or `<>` when more body follows, and names the full path of a broken `http-client.env.json` (yman 527).
- Find and files: a structural search that finds nothing says why the pattern failed; a failed Save As removes the folders it created; New from template no longer adds the template's extension to a name ending in `/`; formatter output over 16 MiB is refused with a message; atomic writes also flush the folder, so a power loss right after a save keeps the new file (yman 527).
- Elsewhere: renaming a saved layout renames every entry of that name, and saving over an entry this version cannot read is refused; an out-of-range task priority no longer rejects the whole yman task list; the Focus Editor action shows its Esc shortcut; the Structure view no longer overflows its indent on deeply nested symbols; Recent Locations and Compare drop older replies without losing another tab's (yman 527).

## [0.15.0] - 2026-11-24

### Changed

- A debug block's `launch.env` is merged key by key over the configuration's `env` (and, under gdb, jetl's environment) instead of replacing it, so `env = { A = "1" }` no longer drops `PATH` and `HOME` from the program's environment; the block's value wins for a key both set (yman 516).

### Fixed

- A context action chosen after the file was edited, or after the caret moved, while its list was open is no longer applied; a hint asks for the actions again (yman 515).
- A language server's workspace edit whose file step fails no longer leaves the open files edited; open files change only after every file step succeeded (yman 515).
- Accepting a completion whose text has Windows line breaks puts the caret right after the inserted text; before, it landed one character further for each line break (yman 515).
- Files whose path holds `[`, `]`, `|` or `^` (such as Next.js routes like `app/[slug]/page.tsx`) are opened on the language server; before, they got no completion, diagnostics or navigation (yman 515).
- The documentation panel of the completion popup no longer shows a description from the previous list after the list is asked for again at the same place (Ctrl+Space); before, an item could take an older item's documentation and auto-import (yman 515).
- A breakpoint's verified, pending or failed state no longer lands on another breakpoint when lines were inserted or deleted above it while the debugger was answering; the answer is dropped and the moved breakpoints are sent again (yman 516).
- Toggling an exception filter in View Breakpoints reaches every running session of the debug tree, not only the selected one, and a child session that declares no filters no longer erases the saved filter choices (yman 516).
- When the recent projects file can be neither read nor moved aside, jetl no longer writes over it; the Error notice says recent projects will not be saved until jetl restarts (yman 550).
- When the commit message history or the session file can be neither read nor moved aside, jetl no longer writes over it; the Error notice says it will not be saved until jetl restarts (yman 550).
- A hot-exit dump is flushed to disk before it replaces the previous one, so a power loss right after quitting no longer leaves empty or partial tab texts (yman 551).
- Delete Line on the last line of a file that ends with a line break keeps that final break (yman 559).
- Rerun Failed's refusal of a string run configuration now reads "uses shell syntax (pipes, lists, quotes or comments)", so a quoted pytest string or a trailing comment is no longer called a pipeline or command list (yman 556).
- Move Line, Sort Lines and Reverse Lines no longer merge a line ending in a lone CR with an empty line after it (yman 560).
- Word motion, double-click, word delete and the highlighted occurrences keep combining marks with the letter before them, so é written as e plus U+0301 is one word (yman 561).
- Left over a very long run of flag emoji no longer splits a flag in two (yman 561).
- Push with upstream (the "Branch has no upstream" dialogs) now runs through the same request path as every other git operation; what it runs is unchanged (yman 562).
- A commit whose hook rewrites files now reloads the clean tabs of those files without a file watcher, and Local History keeps their content from before the commit (yman 563).
- The git gutter of a file checked out through a filter (`eol=crlf`, `core.autocrlf=true`, `ident`, a smudge driver) marks only the edited lines; before, the base was the stored blob and every line of a CRLF file showed as changed (yman 564).

## [0.14.0] - 2026-11-24

### Changed

- Commit and Amend run `git commit`, so commit hooks run and `commit.gpgSign` signs the commit; a failing hook or signature stops the commit, its output in the Git console. Signing needs a graphical pinentry or a passphrase cached in gpg-agent; a hook still running after 120 s is stopped with everything it started and the commit fails; a missing `user.name` shows git's error (yman 513).

### Fixed

- Git commands jetl runs no longer pass `GPG_TTY` on, so a gpg passphrase prompt cannot draw over jetl's screen; a graphical pinentry or a cached passphrase still works (yman 513).
- A git command past the 120 s limit now ends everything it started (hooks, ssh), not only git, and git removes its `.git/index.lock` first, so the next git action is not refused (yman 513).
- Stage, Stage All and staging a resolved conflict run `git add`, so a `.gitattributes` filter driver's `clean` command applies to the staged content; before, it was skipped (yman 513).
- The diff of an unstaged file shows it as git stores it, after the `.gitattributes` line-ending and filter rules, so a CRLF checkout of an `eol=crlf` file shows only the edited lines and staging or discarding one change of it touches that change alone; before, every line showed as changed (yman 513).
- Answering the New Branch dialog is refused when a merge, rebase or other operation started while the dialog was open, as opening it already is; before, the branch was switched to in the middle of the operation (yman 513).
- Interactively Rebase from Here works when the opened folder is a subdirectory of the repository; before, it failed with "could not find repository" (yman 513).
- Rerun Failed refuses a string command that holds `#`, like a pipeline or a command list; before, a `#` comment in a pytest command dropped the failed test names and the whole suite ran again (yman 556).
- An unwrapped line made of letters with several combining marks is drawn to the right edge of the editor; before, its drawing stopped short once the visible part held more characters than the width plus 256 (yman 511).
- Left and Right (and Shift+Left/Right) move the caret over a whole character cluster such as a letter with combining accents or an emoji sequence, so the caret no longer stops inside one (yman 511).
- Sort Lines and Reverse Lines keep each line's own line break in a file with mixed line endings; before, every reordered line took the file's main line ending (yman 511).
- Move Line Up and Down keep each line's own line break in a file with mixed line endings, and the caret stays on the moved line; before, every moved line took the file's main line ending and the caret could land on the wrong line or at the end of the file (yman 511).
- Delete Line with a selection that ends at the start of a line deletes only the lines before it; before, it deleted that line too (yman 511).
- When the stash shown in the Git window's Stash tab is gone after a refresh (popped or dropped elsewhere), its file diff closes and focus returns to the stash list; before, the old stash's diff stayed open under the header of the stash that took its place, so Pop or Drop acted on a stash other than the one shown (yman 514).
- A Git Log reload asked for while the next page was loading (after a commit, reset, checkout or fetch) is sent once that page lands, and the page is not appended to the old list; before, the reload was lost and the list mixed the old history with the new page (yman 514).
- Send HTTP Request passes header lines to curl on stdin instead of the command line, so header values such as tokens no longer show in the process list or the debug log; a header containing a line break or another control character (a tab is fine) is refused instead of being sent (yman 518).
- Send HTTP Request passes the URL to curl after `--url`, so a URL that begins with `-` (for example after `{{var}}` substitution) is no longer read as a curl option (yman 518).
- Esc in the per-file recovery review (Review…) no longer deletes the crash dumps: the files not yet answered are offered again at the next start, the ones already restored or skipped are not; before, Esc acted as Skip for the rest and every dump was deleted (yman 508).
- A file open on both branches takes the incoming branch's bookmarks (lines, numbers, letters and groups) when the branch changes, with the incoming text loaded first; before, the tab kept the outgoing branch's bookmarks. A tab with unsaved edits keeps its own (yman 495).
- The connect wait of a `client-addr` adapter and of the `listen` and child-session dials is 8 s, leaving `initialize` (10 s from the start) 2 s to answer, so an adapter that binds late gets the connect toast (`did not accept a connection ... within 8s`) and not `initialize timed out` (yman 498).
- Saving a file through a symbolic link (an editor save, a language server's edit of a closed file and jetl's own state files) writes the file the link points to, created when the link is dangling, and leaves the link in place; before, the save replaced the link with a regular file and the target kept its old text (yman 504).
- Local history's prune no longer deletes snapshots it cannot account for: an index file with a torn line keeps the snapshots of its other lines, and an index folder or file that cannot be read stops the prune before it deletes anything (yman 506).
- Deleting a folder in the Project tree snapshots its git-ignored files too (`.env`, local configs), after the files the tree shows; files inside ignored folders such as `target/` or `node_modules/` come last and take at most 8 times `max_file_kb` in total, so they cannot crowd out the rest (yman 506).
- An unreadable session file (invalid JSON or UTF-8, a read error) is moved aside as `<name>.bad-<unix seconds>` with a warning and the project starts with an empty session; before, the next periodic save wrote the empty session over it. Session saves go through the atomic write with a unique temp file, so a second jetl instance on the same project no longer has its half-written temp file reused (yman 507).
- Shelving a file renamed in the work tree but not staged stores the renamed file's content, and unshelving brings it back; before, the shelf held only the removal of the old name and the renamed file was deleted from disk (yman 505).
- A session whose layout names a tool window this build does not know (saved by a newer jetl) loads without that window; before, the whole session failed to load and was set aside (yman 507).
- Sessions carry a format `version`. A session saved by a newer jetl is left in place and never saved over: the project starts with an empty session and a warning, and the newer build finds its session intact. Session files without a version (every build so far) load as before (yman 507).
- An unreadable recent projects file (invalid JSON or UTF-8, a read error such as permission denied) is moved aside as `<name>.bad-<unix seconds>` with a warning, and the list starts again from the current project; before, the startup recording wrote over it; saves use a unique temp file, so two jetl instances no longer tear the file (yman 507).
- An unreadable commit message history (invalid JSON or UTF-8, a read error) is moved aside as `<name>.bad-<unix seconds>` with a warning on the next commit, which starts a new history; before, the commit wrote over it (yman 507).
- A tab with no unsaved edits no longer passes for in sync with a file that changed again while jetl was reading it: a reload whose read is older than the file reads it again, and a newly opened tab keeps the time of its own read (or of its open when the read gave none), so the newer text is reloaded or a save asks first instead of overwriting it (yman 509).
- Saving a file that was opened with invalid UTF-8 (shown with replacement characters) asks first, Save as UTF-8 or Cancel, and writes nothing until confirmed; before, Ctrl+S, Save All and saving on close or quit replaced its invalid bytes without asking. Save All asks about the first such file and leaves the others unsaved with a warning; autosave still skips these files (yman 509).
- A Find in Files regex that matches the `\n` of a Windows line end (`\r\n`) returns its hits; before, the search worker panicked and the Find window stayed on Searching… (yman 510).
- Regex `^` and `$` in the find bar and in Find in Files match at the start and end of every line (`\n`, `\r\n` or a lone `\r`), and `.` no longer matches a `\r`; before, `^` and `$` matched only at the start and end of the whole file (yman 512).
- Replace and Replace All on a read-only tab (Find results, a preview, a patch or diff) say `Replace needs a writable editor` and change nothing; before, Replace All reported `Replaced N occurrences` although no text changed (yman 512).
- A context menu left open while the terminal shrinks below its anchor is drawn inside the smaller window; before, jetl panicked (`index outside of buffer`) on the next frame, and a menu anchored past the right edge was drawn off-screen (yman 510).
- A snippet with many unclosed placeholders (`${1:` repeated, from a language server's completion or a snippet file) no longer freezes jetl: each unclosed placeholder is rejected once, and a `${` nested 64 deep is inserted as plain text (yman 510).
- A non-ASCII test name in TAP output (vitest's `tap-flat`) no longer crashes the Run window's test parser (yman 510).
- Rerun Failed on a run configuration whose string command is a pipeline or a command list (`cargo test 2>&1 | tee log`, `cd web && cargo test`) says it needs a single command and runs nothing; before, the failed test names went to the last command, such as `tee` (yman 517).
- Rerun Failed on a pytest string command with an environment prefix (`PYTHONPATH=src pytest`) runs it through the shell with the failed node ids; before, it ran `PYTHONPATH=src` as the program and failed to start (yman 517).
- Pasting into the Terminal tool window while the program has bracketed paste on removes escape characters (ESC and the 8-bit CSI) from the pasted text, so text that rebuilds the end marker, such as `\x1b[20\x1b[201~1~`, can no longer end the paste early and run the rest as typed commands; before, only whole end markers were removed (yman 518).

## [0.13.0] - 2026-11-18

### Added

- `[debug.adapters.<name>] transport = "listen"`: jetl starts `command`, reads its stdout and stderr for the first line holding `listening` and dials the address at its end (`host:port`, `[v6]:port`, `unix:/path` or `/path`; also the forms of dlv, js-debug and lldb-dap), retrying for up to 10 s; the new `address` key dials a given address instead. Failures show `printed no address to connect to` or `did not accept a connection at <address>`; `address` with another transport, a malformed `address` and `listen` on gdb are refused (yman 437).
- Child debug sessions: jetl declares `supportsStartDebuggingRequest` and accepts an adapter's `startDebugging`, dialling the child at the root's `listen` address (js-debug's way: the child reuses the parent's port) or at the request's `connect` host and port (debugpy's way). js-debug's form is checked live (a forked child, docs/TESTING.md); debugpy's `connect` form was run against debugpy 1.8.22 with `subProcess = true` (a `subprocess.Popen` child attaches, its breakpoint stops and is selected, Stop ends both and leaves no process), plus the in-process fake adapter. A session that stops becomes the selected one, breakpoint edits reach every session, Stop ends the whole tree deepest first, and a child's end leaves its parent selected (yman 437).
- `Debug: choose the debug session` (`s` in the Debug window) lists the debug session tree (js-debug child processes) and selects one; the Frames tab shows the selected session on a line of its own (yman 437).
- Built-in `js-debug` adapter for javascript, typescript and tsx (`js-debug-adapter 0 127.0.0.1` over `transport = "listen"`, `type = "pwa-node"`), installed from the v1.140.1 release tarball plus a wrapper script (yman 437).

### Changed

- The debug log (`RUST_LOG=jetl=debug`) names the command line of a debug adapter that jetl starts for a socket transport, such as dlv with its socket path (yman 494).
- Debugging under gdb 18.1 checked: hit counts, log points, exception filters (18.1 adds Ada exceptions without a handler), paged variables and the Disassembly tab (checked with a C program only) work as under 17.2. gdb 18.1 now fails a launch with a missing program or working directory, which jetl shows as an error; the missing-directory Warning no longer says gdb stays in the project root (yman 490, yman 496).
- Rename dialogs (Rename Macro…, Rename Layout…, Rename Bookmark Group…, Rename Branch, the project tree's Rename and Rename symbol) open with the old name selected, so typing replaces it (yman 491).

### Fixed

- The Warning shown when no debug adapter is installed names the commands it looked for and points to `jetl --doctor` instead of quoting install hints, so it is no longer cut off with an ellipsis (js-debug at any size; codelldb, lldb-dap and gdb at 80x24 and 120x40) (yman 501).
- A breakpoint verified by one debug session of a tree no longer turns pending when another session (such as js-debug's child process) answers that it has not placed it; each session's breakpoint ids are its own, and a session tree no longer warns that a breakpoint was not placed, since a process that starts later can still place it (yman 500).
- Shift+F11 (Bookmarks…) works with no tab open; it is now bound in `[global]` (yman 493).
- The bookmark group order keeps a group whose bookmarks are only in another branch's stored editor set, so it is back in its place after a branch switch, also after Alt+Shift+Up/Down and a restart (yman 492).

## [0.12.0] - 2026-11-16

### Added

- Built-in `dlv` debug adapter: Go debugging with delve (`dlv dap --client-addr=unix:${socket}`, language `go`, launch `mode = "debug"`, `outputMode = "remote"`); install with `go install github.com/go-delve/delve/cmd/dlv@v1.27.2` or Arch `delve`; tried with delve 1.27.2 (yman 436).
- `[debug.adapters.<name>] transport = "client-addr"` (default `"stdio"`): jetl listens on a unix socket in a private directory (mode 0700, under `$XDG_RUNTIME_DIR`, else the temp directory), `${socket}` in `command` becomes its path, and the adapter dials it; one connection, 10 s wait, the directory is removed once the adapter connects, at the timeout and at exit. The adapter's stdout and stderr go to the log (yman 436).
- Inline values show one-level C and C++ member expressions (`p.x`, `acc->total`, `this->total`) written above the stop, from a hover `evaluate` (at most 16 per stop; a failing one shows nothing) (yman 487).
- Bookmark groups: Rename Bookmark Group… also renames the default group (stored per project); renaming or deleting a group reaches the bookmarks stored for other branches; Navigate > Delete Bookmark Group… (also in Find Action) moves its bookmarks to the default group after a confirm; in Shift+F11 with two or more named groups, Alt+Shift+Up/Down moves the selected row's group in the order every group picker follows, and the order is stored per project; Bookmarks…, Rename Bookmark Group… and Delete Bookmark Group… stay enabled in the Navigate menu with no tab open (yman 486).
- Edit > Rename Macro… and Delete Macro… (Find Action too, no keys) rename or delete a saved keyboard macro; a rename onto a name already saved is refused, and a delete asks first (yman 485).
- `"plaintext"` in `languages` of an extra language server (`extra = true`) covers files with a path and no language (`.txt`, `.log`), sent as `languageId` `"plaintext"`; `["*", "plaintext"]` covers every file. `["*"]` alone still skips them, and a main server listing `"plaintext"` ignores that entry with a warning. The status bar names the server (yman 484).
- Debugger inline values show the members of a C or C++ method's object used without `this->` (`total = 1`, a struct member as `origin = {…}`), read once per stop with an `evaluate` of `*this` and one `variables` request; a local or argument of the same name keeps its value (yman 487).
- Alt+Enter also asks each extra language server (typos-lsp, harper-ls) that has a diagnostic under the caret, and lists its quick fixes after the main server's, marked `(server)`; a picked row is resolved and run by the server that offered it, and a slow or failing extra server never holds up the list; rows of an extra server that answers after the list opened are added at its end (yman 484).

### Fixed

- Closing the terminal window (SIGHUP) or `kill` (SIGTERM) now keeps unsaved changes the way a quit does: hot exit, or a crash-recovery dump with `hot_exit = false`. A closed terminal no longer gets escape codes written to it on exit (yman 483).
- A comment line that only starts with the word region (no matching endregion) no longer splits its block of line comments into separate folds (yman 482).
- With file watching off (`[files] watch = false`) or unavailable, saving a file now hides its stale coverage colours at once instead of when the terminal next regains focus (yman 488).
- In Search Everywhere and Go to File on a large project, a row you move to while the results are still being filtered is no longer lost when the file or symbol list updates (yman 489).

## [0.11.0] - 2026-11-09

### Added

- Mnemonic bookmarks with letters as well as digits, and bookmark groups: Ctrl+F11 takes a digit button or a letter key (either case) for the caret line, a letter is unique in the session like a digit, Alt+B then the letter jumps to it (also from a tool window, the editor's find bar and the commit message box, and it reopens a closed file), and the gutter shows the letter reversed like a digit. Navigate > Move Bookmark to Group… and Rename Bookmark Group… (Find Action too, no keys) put bookmarks into named groups (`New Group…` adds one; a group lasts while a bookmark is in it); Shift+F11 lists the bookmarks group by group once a named group exists. Letters and groups follow edits, closing and reopening a file, renames and sessions. Sessions only gain fields (`bookmark_letters`, `bookmark_groups`, `closed_bookmark_letters`, `closed_bookmark_groups`); an older build reading such a session keeps every bookmark, the lettered ones as plain bookmarks, and loses the letters and groups only if it saves the file again.
- The second key of a chord (Alt+B then a letter or digit) now reaches the keymap while the Project, Local History, Tasks or Find window has focus, instead of being typed into its filter.
- Search Everywhere opens on a new All tab that shows the best few classes, files, symbols, actions and branches in labelled groups (Enter on a group's header shows its tab), and gains a Classes tab: the class, struct, enum, union, interface, trait and type symbols of the project index and the language servers. Navigate > Class… (`palette.classes`, no default key) opens it on Classes. Search Everywhere used to open on Files: Go to File (Ctrl+N) is unchanged (yman 471).
- `editor.pipe_selection` (Edit > Pipe Through Command…): replace each selection, or the caret line, with the output of a `sh -c` command run in the project root; one undo step; a failure, a timeout (`[format] timeout_ms`) or an edit meanwhile replaces nothing (yman 470).
- Coverage in the gutter: line numbers of lines an lcov report covers are drawn in the new theme style coverage_covered, uncovered ones in coverage_uncovered ([coverage] lcov, default lcov.info in the project root; cargo llvm-cov, pytest-cov, c8). The report is reloaded when it changes; a file edited since, or with unsaved changes, shows none. View > Coverage hides and shows it. jetl does not run the coverage tool (yman 468).
- Find in Files results in an editor tab: Alt+Enter in the Find window (or Edit > Find Results in Tab) opens a read-only tab with the query, its options and the hits by file; Enter or a double click opens a hit, Ctrl+F searches the results, F5 runs the same search again. The tab runs its own search: it ignores the Find window's exclusions and replacement preview. The tab is not kept in the session (yman 467).
- Shelve and unshelve: Alt+Shift+V in the Commit tab saves the selected files (a section header takes the whole section, untracked files included) or, from the diff pane, the selected change or lines, as a patch under the state dir (one folder per project) and reverts them. The new Shelf tab lists the entries with Unshelve (Alt+Shift+U, a plain `git apply` first, then a 3-way merge that leaves conflict markers and the resolver), Show Patch and Delete (asks first); Delete and Alt+A act on the shelf entry in that tab. Staged changes come back unstaged. Changes already staged cannot be shelved by part: unstage them first (yman 466).
- Keyboard macros: Ctrl+Shift+F4 starts and stops recording (● REC in the status bar), Ctrl+Shift+F5 plays the last macro back as one undo step per file, and Edit > Save Macro As… keeps it under a name in the state dir, shared by every project, as a Find Action entry. Keyboard actions, typed text and pastes are recorded; dialogs, popups, find bar text and the mouse are not (yman 465).
- Run > Step Over Instruction (Ctrl+Shift+F7) and Step Into Instruction (Alt+Shift+F7) step the paused program one machine instruction, and the Debug window's new Disassembly tab (Run > Show Disassembly) lists the instructions at the selected frame's pc with the pc marked, following it on every stop. Verified under gdb 17.2 only.
- Extra language servers: a `[lsp.servers.<name>]` table with `extra = true` runs next to the file's main server (document sync, file notifications and diagnostics only, no requests), and `languages = ["*"]` attaches it to every file with a language. docs/CONFIG.md has recipes for spell checking with typos-lsp and harper-ls (yman 463).
- New file from a template: Project tree > New > From Template… (or the context menu, or Find Action) lists the files of ~/.config/jetl/templates/ and .jetl/templates/ (a project one wins by name), asks for a name, and opens the new file with the template expanded: variables like $TM_FILENAME_BASE and tabstops as in live templates, one undo step (yman 462).
- Bracket pair colours: `[editor] bracket_pair_colours = true` colours (), [] and {} by nesting depth in three theme styles (bracket_1 to bracket_3), skipping strings and comments, in every file with a tree-sitter grammar (fenced code in Markdown too); off by default, applies without a restart.
- Preserve case on replace: the AB toggle (Alt+P) on the Replace row of the editor find bar and of Replace in Files keeps each match's case pattern (foo to bar, Foo to Bar, FOO to BAR, snake_case and kebab-case part by part); it is off while a regex replacement uses groups ($1) (yman 460).
- Hot exit: quitting with unsaved changes no longer asks; the changes are kept and come back, still unsaved and not autosaved, the next time the project opens. `[files] hot_exit = false` brings back the Save all / Discard question. The conflict resolver still asks first.
- Custom folding regions: comment lines `// region Name` … `// endregion` (also `#region` / `#endregion` and `// <editor-fold desc="…">` … `// </editor-fold>`, with the language's line comment) fold like code, nest, and show their start line when collapsed.
- Navigate > Next Method and Previous Method (Alt+Down, Alt+Up in the editor) move the caret to the name of the next or previous function, method or constructor, nested ones included, from the language's symbols (as the breadcrumbs); Back returns from a long jump. The Git and Local History windows keep their Alt+Up/Down.
- Custom folding regions: a `// region` / `// endregion` marker line never joins a run of comment lines (so `// endregion` followed by `// region B` folds each region), and with a syntax tree a marker counts only inside a comment, not in a string.
- Breakpoints can be disabled without removing them (Run > Toggle Breakpoint Enabled, or Space in View Breakpoints): a disabled one is drawn dim and not sent to the debugger. Edit Breakpoint gains a hit count: stop from the Nth hit on. Both are saved with the session. Verified under gdb 17.2 only; gdb restarts the count whenever that file's breakpoints are sent again.
- With a language server that offers document highlight (rust-analyzer, clangd), the symbol at the caret is highlighted where the server says it is used, with writes and reads in their own colours (theme keys `occurrence_write`, `occurrence_read`); other files keep the textual highlight.
- Column rulers: `[editor] rulers = [80, 100]` draws a thin vertical line after those columns on every row whose text does not reach them, in the new theme style `ruler`; it follows horizontal scroll and applies without a restart.
- Debugger inline values: while paused, `name = value` for the frame's variables appears after the lines of the current function that use them, in the inline hint style, whether or not the debug window is shown. `[debug] inline_values = false` turns it off (Live) and stops the extra scopes requests. Values clear on resume, stop and edit.
- Increment and decrement the number at the caret (Ctrl+Alt+A, Ctrl+Alt+X in the editor): the number the caret is in, or the next one on its line, changes by one at every caret in one undo step. A minus sign counts unless it joins two words or numbers (so a date such as 2026-11-08 stays a date), leading zeros keep the width, and 0x hex keeps its width and letter case; a number too big for 64 bits stays as it is.

### Fixed

- Find Usages and rename without a language server parse unsaved files in the background, so a large unsaved buffer no longer stalls the editor (yman 477).
- At a stop whose top frame has no source, such as a C++ exception breakpoint inside libstdc++, the debugger shows the first frame that has one: the editor jumps there, its row is selected and the Variables tab reads it; the frame list keeps every frame. Verified under gdb 17.2 only.
- Workspace edits from a language server (a rename, a code action, an edit the server asks for) that create, rename or delete files now send `workspace/didCreateFiles`, `didRenameFiles` or `didDeleteFiles` to the servers that ask for them, as Project tree operations already did (yman 478).
- Debug Test at Caret no longer launches a lone test executable that does not hold the test (a #[path] module, a module declared elsewhere); it lists that executable's tests first and refuses as it does with several.

## [0.10.0] - 2026-11-08

### Added

- Debug reads .vscode/launch.json: its configurations show in the run picker tagged launch.json, read-only; cppdbg (MIMode gdb) and gdb entries debug under gdb, an attach with ${command:pickProcess} opens Attach to Process, other types are listed as unsupported. Verified under gdb 17.2 only.
- Run > Attach to Process… lists the running processes (filter by pid, command or user) and attaches gdb to the chosen one; Stop detaches and the process keeps running. A refused attach explains kernel.yama.ptrace_scope. .jetl/run.toml debug tables take request = "attach". Verified under gdb 17.2 only.
- Run > Debug Test at Caret (Ctrl+Shift+F9, Find Action too) debugs the Rust test around the caret, or the tests of the inline module around it: jetl builds the package's tests with cargo test --no-run, picks the test executable that holds the test (listing the tests of each when there are several), and runs only that test under the debug adapter, with its output in the Debug Console. Rust only; tried under gdb.
- View Breakpoints (Ctrl+Shift+F8) lists the debug adapter's exception breakpoint filters at the top (under gdb: C++ throw, re-throw and catch, and Ada exceptions and assertions); Space toggles one, a live session is told at once, and the choice is kept per project.
- A warning when the debug adapter's own memory passes 1 GiB, as gdb's does while a program floods its output; jetl keeps reading, and stopping the session frees it.

### Fixed

- The Run window no longer grows without limit when jetl's terminal stops reading (a frozen ssh session) while a task prints; past 32 MiB of waiting output it drops lines and says how many bytes.
- The screen no longer redraws for every message from a debug adapter or another background task: those redraws come at most 60 times a second, while keys and mouse still draw at once.
- A panic in a background thread no longer restores the terminal (leaving raw mode and the alternate screen) while jetl keeps running; it is logged in jetl.log and shown as one error toast per thread.
- Renaming a Rust module with rust-analyzer now changes its `mod` declaration and its uses along with the file: jetl asks the server's `workspace/willRenameFiles` edits for a file its rename moves, as rust-analyzer expects (yman 444).
- Rust path calls such as `util::helper()` and `App::new()` are now found without a language server: the textual rename (Shift+F6) starts them included, and Find Usages and the Call Hierarchy list them.
- Rust calls inside macro arguments (`println!("{}", c.area())`) and trait method declarations without a body (`fn area(&self);`) are now found without a language server: the textual rename starts them included, Find Usages and the Call Hierarchy list the calls, and the Structure window shows the declarations. The symbol cache is rebuilt once after the update.
- Rename (Shift+F6) from a SCIP index that links implementations to what they implement: when the file holding the renamed symbol's own definition changed since the index was built, the rename is now made as text, as it is for a symbol with no relations, instead of an exact rename anchored on a related definition.

## [0.9.0] - 2026-11-07

### Added

- Toolbar Debug button (◉, after Run): starts the selected configuration under its debug adapter, as Shift+F9 does, and is highlighted while a session is live. `[ui] toolbar_items` chooses and orders the toolbar's widgets (`project`, `branch`, `vcs`, `run`, `debug`, `search`, `settings`; Settings > Appearance > Toolbar items); the menu button and the run widget always show, and an unknown name is skipped with a warning.
- `Ctrl+Shift+F8` (Find Action: View Breakpoints) lists every breakpoint of open and closed files with its condition or log message and what the debug adapter said of it; Enter jumps to it, Shift+Delete removes it (a live session is told at once), Alt+Shift+F8 edits its condition or log message.
- Alt+F9 (Run to Cursor, also in Find Action) runs the paused program to the caret's line and stops there, through a temporary breakpoint that shows no mark and is removed at the next stop. Breakpoints on the way still stop it, and their conditions and log messages are kept. A line the debug adapter moves is a toast; a line it cannot place is a toast and the program stays paused.
- `Alt+Shift+F8` edits a breakpoint's condition or log message (the line needs a breakpoint, `Ctrl+F8`). Both are sent to the debug adapter, with their own gutter marks (`◉` conditional, `■` log point, hollow while pending or failed), and are saved with the session. A log point does not stop: under gdb each hit is one Console line, `{expr}` replaced by its value. A condition the adapter refuses shows as a failed breakpoint with the adapter's message. Under gdb that holds only for a condition set while the program is loaded: a bad condition set before the start is accepted without a word, and a condition on a log point is ignored (every hit is logged).
- Debug watches and Evaluate: Alt+F8 while paused opens a dialog for an expression, evaluated in the selected frame and shown in the Console and a toast, or, with "Add to watches" (Alt+C), kept as a watch. Watches are the first rows of the Variables tab, evaluated again at every stop (an expression with side effects runs again each time), opened and closed like variables; one that fails shows `could not evaluate` on its row. Delete removes the selected watch. Watches are saved with the project's session, in order, and are back after a restart of jetl.
- Select a run configuration without running it: Alt+Shift+F9 (`run.select`, also from Find Action) opens the configuration list, and Enter makes the row the selected one for Shift+F10 and Shift+F9. Nothing starts. Alt+Shift+F10 still runs what it picks.
- Debug (Shift+F9, Run > Debug) starts the selected run configuration, else the first with a `[debug.<name>]` table, under a debug adapter; Ctrl+F2 or Run > Stop Debugging stops it, with the program. Ctrl+F2 stops a Run task only when no debug session is live (under a dialog or the palette it still stops the Run task). One session at a time: starting another replaces it. Toasts report the start, errors and the exit code; the program stops at breakpoints and the editor shows where (▶ and a line background, Alt+F10 returns to it). While paused F9 resumes, F8 steps over, F7 steps into and Shift+F8 steps out (in Git and Local History F7 stays their next change); Run > Pause pauses.
- Debug build step: a `build = ["make", "demo"]` list in a debug block runs before the adapter, its output in the Debug Console, and `${artifact}` in `launch` is the executable a Cargo build (`--message-format=json`) made, with a dialog when it made several. A detected `cargo build`, `cargo run` or `cargo test` task is debugged with no block at all. Stop, Ctrl+F2, a new start, a project switch and quitting kill the build; a failed build gives the title `build failed` and a toast and starts nothing. `build` runs commands when you press Debug, as Run does.
- Debug adapter settings: `[debug.adapters.<name>]` in config.toml changes the built-in adapters (codelldb, lldb-dap, gdb, debugpy) or adds one, and `[debug.<name>]` in `.jetl/run.toml` (or `[run.debug.<name>]` in config.toml) says how a run configuration is debugged. `jetl --doctor` and Settings > Dependencies list which adapters are found. A `.jetl/run.toml` can carry debugger commands in `launch`, so pressing Debug in a project can run what that file says, as pressing Run can.
- Debug tool window (Alt+F5, View > Debug; a strip button above Hierarchy's): a toolbar of Resume, Pause, Step Over, Step Into, Step Out and Stop (greyed unless the session's state allows them) above the Console, the program's output with errors from `stderr` in the error colour and `file:line` locations underlined (a click, Enter or a double click opens them). The title shows the session's state (`running`, `paused (breakpoint)`, `stopping`, `ended`); with the window hidden, or under another maximized window, a pause is still a `Paused (reason)` toast; otherwise the title says it. The window appears on the first start of a session and then stays where you put it. While it is focused and the program is paused, F9, F8, F7 and Shift+F8 step as in the editor. Lines the adapter reports about breakpoints (`Breakpoint a.c:5 moved to line 7`, or why one failed) are written to the Console once, when the adapter reports them. Output is split and matched off the UI thread, so a program printing 100 000 lines a second does not freeze the editor; the Console keeps the last 10 000 lines, and the tail of a program's last unterminated line is kept after it ends, when the adapter sends it (gdb is line-based and sends none).
- Debug window tabs, Frames, Variables and Console (a click, Alt+Right or Alt+Left): while paused, Frames lists the thread's stack, up to 20 frames. Choosing a frame shows it in the editor with its own line background, keeping focus in the window (Enter or a double click moves focus to the editor), and a frame with no file says "no source". The thread row, or T, chooses another thread, and the stepping keys then act on it.
- Debug window Variables tab: while paused, the selected frame's scopes, with Arguments and Locals open. Right, Left, Enter or the marker expand and collapse, and children are read only then. Registers stay closed. An array above 1000 elements shows its first 1000, read as one page under any adapter. Under gdb that holds at any size; under other adapters one above 100 000 elements is not read, since a very large answer can end the session. A load-more row under the children reads the next 1000 (Enter, Right or a click), and a failed page can be asked again. What you open stays open across stops and comes back when you return to the function, with the selection, read again by name one level at a time. A very large pretty-printed container, a child past the first page, a shadowed local and an expensive scope stay closed until opened by hand, so a step stays quick.
- Breakpoints in the editor: Ctrl+F8 or a click on the gutter cell right after the line number toggles one (●) on the line. They follow edits, come back when a closed file reopens and after a restart, per branch for open tabs as bookmarks are. A debug session gets them when it starts and whenever they change: ○ while the adapter has not placed one or refuses it, ● once it has. Theme keys `breakpoint` and `breakpoint_unverified`.
- Refactoring keys, as in JetBrains: Extract Method (Ctrl+Alt+M), Extract Variable (Ctrl+Alt+V), Extract Constant (Ctrl+Alt+C), Inline (Ctrl+Alt+N), Change Signature (Ctrl+F6), Move (F6) and Safe Delete (Alt+Delete), also in the Edit menu and Find Action. Each asks the language server for its code actions at the caret or selection, runs the one that fits, lists several, and says `No such refactoring here` when it offers none; jetl implements none of them. Ctrl+Alt+M arrives as Alt+Enter without the kitty protocol, so use Edit > Extract Method or F1 there.
- Rename (Shift+F6) without a language server uses the SCIP index (`[index] scip`) when it knows the symbol at the caret (not one that shares an exact span with another symbol, such as a shorthand field `S { x }`, nor a member of a trait or of an `impl Trait for` block when the index states no relationships, as rust-analyzer's does not: those are renamed as text; an index that links implementations to what they implement renames them together): the exact occurrences are listed in Find for review, and files the index does not cover or that changed since it was built show text matches instead, excluded.
- Rename dialog (Shift+F6 with a language server): the check "Search in comments and strings" (Alt+C) adds whole-word matches of the old name in comments and strings to the preview; they are guesses, so they start excluded and are marked `text`, and Replace All writes only the ones you include.
- Rename (Shift+F6) with a language server shows its answer in the Find window before anything is written: one result per text edit, grouped by file; Alt+Delete leaves a result or a whole file out, Replace All (Alt+A) lists the file operations (create, rename, delete) and applies the included edits and all operations as one workspace edit (undo and Local History as before). A file changed since the preview refuses the whole rename. `[lsp] rename_preview = false` (Settings > Language Servers) applies the rename at once as before.
- SCIP indexes: set `[index] scip` to an `index.scip` (for example from `rust-analyzer scip .`) and Go to Definition and Find Usages use its exact results without a language server, in files not changed since the index was built.
- `[index] scip_command` and Run > Build SCIP Index run the indexer in the Run window and load the index again when it succeeds; without a language server the call hierarchy follows the SCIP index's exact references in files it covers.
- Structural search in Find in files: Alt+T (or the AST button) treats the query as an ast-grep code pattern, so `$A.unwrap()` finds every `.unwrap()` call and `foo($$$ARGS)` every call of `foo`, in each file whose language has a grammar in the build; match case, whole word, regex and replace do not apply while it is on. Behind the default cargo feature `structural`.
- Named tool window layouts: View | Save Current Layout as New… stores where the tool windows are (docks, sizes, strip order, Pinned, Unpinned and Undocked modes) under a name; Switch Layout… (also from Find Action) applies one; Save Changes in Current Layout, Rename Layout… and Delete Layout… manage them. Layouts are shared by every project, in `layouts.json` in the state directory.
- Rename (Shift+F6) works without a language server: it opens Find in files on the name (case sensitive, whole word) with the new name as replacement and a preview of every change; results the symbol index does not know as a use or definition of the name start excluded, and nothing changes until Replace All.
- Call Hierarchy (Ctrl+Alt+H) works without a language server: callers and callees come from the symbol index (calls matched by name, the caller's file and its imports first), and the window title says "(approximate)".
- Hierarchy: Navigate > File Dependencies shows the files the active file imports in the Hierarchy window (Tab: the files that import it), from the symbol index, expandable level by level and exportable as Mermaid or DOT.
- Undocked tool windows: View Mode > Undock in a strip button's right-click menu (or View | Undock or Dock Tool Window, `tool_window.toggle_undocked`) makes a window slide over the editor at its side instead of shrinking it. It hides on Esc or when another tool window takes focus, and only one is shown at a time. The strip menu's Pin/Unpin row is now the View Mode submenu (Dock Pinned, Dock Unpinned, Undock).
- Tool windows dock in six places: Left Top, Left Bottom, Bottom Left, Bottom Right, Right Top and Right Bottom. Two windows on one side share it, split by a draggable splitter. Use the strip button's right-click menu (Move to), View | Move Tool Window to …, the actions `tool_window.move_left_bottom`, `move_bottom_right` and `move_right_bottom`, or drag a button under its strip's top group. The strip shows each group, with a separator between a side's two groups, and Bottom Right windows at the foot of the right strip.
- Structure window, breadcrumbs, Go to Symbol and the symbol index (Find Usages without a language server) now cover C#, Kotlin, Ruby, PHP and Swift.
- Hierarchy: Export Hierarchy as Mermaid and as DOT (Navigate menu, Find Action) write the loaded call or type hierarchy to a new scratch file (`.md` with a mermaid block, or `.dot`); nodes not expanded yet end with `…`.
- Find Usages (Alt+F7) works without a language server: it lists the uses of the name at the caret found by the symbol index, the current file first, then files it imports or that import it, then its directory, marked "(unverified)" in the Locations title.
- Toolbar: a row at the top of the window (`[ui] toolbar`, on by default, also in Settings > Appearance) holds the main menu button, which leaves the tool strip; hidden in zen mode and in terminals under 12 rows.
- Toolbar: View | Toolbar, the action `app.toggle_toolbar` and the toolbar's right-click menu (Hide Toolbar) show or hide it; the choice is saved in `config.toml` as `[ui] toolbar`.
- Toolbar: the run widget on the right shows the selected run configuration (click to pick one) and ▶ to run it; while a task runs it shows a spinner with the task's name, ↻ Rerun and ■ Stop.
- Toolbar and Run window: a click on the run configuration selector opens a dropdown under it listing the configurations (picking one selects it without running), then Edit Configurations…, Rerun Failed Tests and Stop; Alt+Shift+F10 (`run.pick`) still opens the Run palette, which picks and runs.
- Toolbar: a branch widget (` ⎇ main ▾ `, with the operation in progress such as `Rebasing 2/3`) opens the branches popup; while it shows, the status bar leaves out the branch.
- Toolbar: Update Project (↓), Commit (✓) and Push (↑) buttons after the branch widget run `git.pull`, `git.commit_box` (opens the Commit tab and focuses the message; nothing is committed by the click) and `git.push`; they show in a git repository from 100 columns and drop after Settings and Search when the row gets narrow.
- Toolbar: a Project widget (the project's directory name, with the main project's name when it is a linked worktree) opens Recent Projects; Search Everywhere and Settings buttons sit at the right end. A narrow window drops Settings, then Search, then shortens the Project widget to ▾.
- Tool strip: drag a button to reorder it, or onto the other strip (or the other group) to move its window there; the drop target is highlighted (theme key `strip_drop`). The button's right-click menu has Move Button Up and Move Button Down. The order is saved in the session.
- Restore Default Layout (Shift+F12, `tool_window.restore_default_layout`; View menu and the tool strip button's right-click menu): every tool window goes back to its default side, the strip buttons to their default order, and a maximized window is restored; shown windows stay shown and panel sizes are kept.
- Tool windows can be unpinned (strip button right-click Unpin, View | Pin or Unpin Tool Window, `tool_window.toggle_pinned`): an unpinned window hides when focus moves to the editor or another window and on Esc; palettes, dialogs and menus over it keep it. The mode is saved in the session; Restore Default Layout pins every window.
- Replace in files previews each change in the Find window (the matched text and its replacement side by side on every result row) and Alt+Delete (`find.toggle_exclude`) excludes or includes the selected result, or all results of a file from its header; Replace All changes only the included results at their exact positions and leaves a file that changed since the search untouched, with an error.
- Input dialogs (Rename, Save As, New Worktree and the others with one text field): Ctrl+A selects the whole text; typing, pasting, Backspace or Delete then replaces it, and Left, Right, Home, End or a click in the field drops the selection.

### Changed

- tokio's `net` feature is enabled for the debug adapter's unix socket transport (adds `socket2`); no behaviour change yet (yman 436).
- Git Log: branch and tag names moved from before the commit subject to a right-aligned column, before the author and date. A remote branch whose local branch of the same name is at the same commit reads `origin & main`, the current branch is marked `* `, and `origin/HEAD` is no longer listed. In a narrow list the author and date give way first; the details pane still shows them for the selected commit.
- `tool_window.move_left`, `move_bottom` and `move_right` move to Left Top, Bottom Left and Right Top. Dropping a strip button on the empty part of a strip now puts it at the end of the nearest group (the upper half of the gap splits the side) instead of in the place of the nearest button.
- Faster start on large projects: the symbol index (Go to Symbol, Find Usages without a server, import edges) is cached per project under the cache directory and only files whose size or modification time changed are parsed again.
- Tool strip buttons toggle their window on mouse release instead of press.
- Tool strip: when the two-row buttons do not fit (24-row terminals), every button is one row with only its icon, so all 13 tool windows have a button at 80x24; on a shorter strip its last row is a `⋯` More button whose menu lists the windows left without a button.
- Git Log: Checkout Revision (Alt+Shift+C) now takes the branch at the commit. It switches to a local branch there, creates a tracking branch when only a remote one is there, and lists several in a short menu. HEAD detaches only when no branch can take it: none is there, or a remote branch's local name is at another commit, which a toast says.

### Fixed

- The approximate call hierarchy without a language server no longer pauses the UI on large projects while callers and callees are worked out: they are computed in the background and a node shows `…` until they arrive. On `~/.cargo/registry/src` (4989 files) the main thread spent up to 144 ms reading the files of 6513 callers (and 40 ms building the name map for callees); now asking and applying the answer take under 3 ms there, and the work takes 77 ms (callees) to 195 ms (those callers) off the main thread. Opening Call Hierarchy right after an index run still builds the name map on the main thread (38 ms on that tree).
- File Dependencies, Find Usages and the approximate call hierarchy without a language server no longer stop the UI after an index run while import edges are worked out (5000 Java files: 192 ms, now under 1 ms). The edges are built in the background: until they are ready File Dependencies shows `…` and fills in by itself, and Find Usages ranks with the edges it had.
- Debug Console: a program that prints faster than the Console can read, or a terminal that stops reading, no longer grows jetl without limit (3 GB in 30 s under gdb with 16 KiB lines; now about 310 MB). Output over a 32 MiB queue is dropped, and the Console says how many bytes (`N bytes of output dropped: ...`). The file-location cache of the Console and the Run window is capped at 1 MiB. gdb's own memory under a printing program is not affected. Tried under gdb only.
- Debug under gdb: killing jetl while gdb itself is stopped no longer leaves gdb and the program behind. Tried under gdb only.
- Debug: a panic in the debug session's driver now ends the session, with a toast naming jetl.log, instead of leaving it looking active with Ctrl+F2 going nowhere.
- Debug: a step or continue the adapter refuses no longer leaves the session looking as if it runs. If the program is still stopped the arrow, the frames and the step keys come back, with the adapter's error in a toast. Tried under gdb only.
- Debug: a file read for a stop or a chosen frame can no longer move the view after the program has moved on, or after a newer choice, and no longer takes the place of a Go To the user has in flight. Holding Down across unopened files in Frames ends on the last one and leaves no tabs for the ones passed.
- Debug under gdb: a program that did not start now says so ("The program did not start: check launch.program and launch.cwd"), and a working directory that does not exist gets its own warning, since gdb would run the program from the project root instead. Tried under gdb only.
- Debug under gdb: the Console no longer shows "No source file named" and "pending" on each start for a breakpoint that then works.
- Debug Console: a breakpoint the adapter moves in a later event now says so (Breakpoint a.c:3 moved to line 4), and one still not placed at the first stop or at the program's end says "not placed: no code loaded for this line". Tried under gdb only.
- Toasts keep off the editor's gutter when room allows (breakpoints and the execution arrow stay readable at 80 columns beside one editor; with two split editors the second gutter can stay covered, since a narrower toast would not read), and they leave the lower half of the screen free.
- A toast's time now starts when it is first drawn, so a toast held back by Settings or another overlay no longer expires unseen.
- Drawing: text after an emoji with a variation selector (such as gdb's ❌️) no longer lands one column to the right, which left a stray letter or a missing border until the next full redraw.
- A language server command's edit without a document version no longer lands in a buffer you typed in while the command ran (it is refused, nothing changes); code actions with both `data` and a command are resolved before the command runs (TypeScript's Delete all unused did nothing); no error toast after a TypeScript extraction.
- Tool strip: dropping a button on the separator between a side's two groups no longer moves it out of its group; it stays in the dragged window's group, and the drop colour shows the target first.
- Tool strip: on a terminal only a few rows high a strip now shows the More button (⋯) instead of no way to reach its tool windows.
- Symbol index cache: a binary or oversized source file no longer rewrites the cache on every start, and updating a tree-sitter grammar now discards the old cache instead of keeping symbols extracted by the previous version.
- Concurrent saves of the same file could corrupt it: every atomic write now uses its own temp file.
- Git Log: a context menu opened from the keyboard (Shift+F10) on a commit, a file or a branch now opens directly under the selected row, or directly above it when it does not fit below, instead of one row lower or on top of the row.
- Status bar: a quiet log entry (such as a manual save) no longer blanks a still-current error or warning message; the slot keeps the newest non-quiet message until its timeout.
- Status bar: the current branch stays visible while the main menu bar covers the toolbar's branch widget.
- Scratch files: when writing a new scratch file's text fails (Export Hierarchy), the empty file no longer stays behind in Scratch Files holding its number.
- File Dependencies: a Java wildcard import lists the package's files from every source root, so a package split across `src/main/java` and `src/test/java` shows both sides, and a file alone in its package in one root still finds the other side.
- Import edges: the first File Dependencies or file ranking after indexing a large Java project no longer spends seconds on imports of external packages.
- Approximate call hierarchy: listing the callees of a long function in a large project no longer pauses the editor on repeat lookups; the first use after a change still rebuilds the import edges.
- The terminal cursor no longer shows on top of an Undocked tool window when the editor caret lies under it.
- The terminal cursor no longer shows on top of an Undocked tool window when the focused find bar's input lies under it.
- Tool window layouts: the success toast and the current layout now wait for the write to succeed, so a failed save, rename or delete only shows its error and leaves the current layout as it was; rename and delete now confirm with a toast.
- SCIP indexes: an `index.scip` above 256 MiB is refused with one warning instead of loading it; it would take about 7 times its size in memory. After a load the freed parse memory is returned to the system: jetl's own 34 MiB index stays at 2.1 times its size instead of 3.6.
- Find window: the status (the match count, `N excluded`, `+ N file operations`, a search error) has its own row under the inputs and reads whole at 80x24 and 120x40, where it was hidden or clipped. The results list is one row shorter.

## [0.8.0] - 2026-11-03

### Added

- Git window: Ctrl+D (`git.show_diff`) on a file in the Commit, Log or Stash tab opens its diff side by side in a full-size editor tab (header toggles for layout and collapse, F7 / Shift+F7 between changes, Alt+N / Alt+P between files); the Log file menu has Open Diff in Editor Tab. In the Log list Ctrl+D shows the selected commits' files in one such tab, file by file.
- Git Log: the selected commit's files are a folder tree with one root (Left/Right close and open folders) and a context menu on every node: Show Diff, Open Diff in Editor Tab, Open in Editor, Copy Path, Show History, Expand/Collapse All, and the commit's Cherry-Pick, Revert, Checkout and Copy Revision Number.
- Git Log: with several commits selected the details list the union of their files as one tree, and a file's diff is its combined change across the selection (from the oldest selected commit's parent to the newest; a non-contiguous selection is marked in the header).

### Changed

- Git Log Show Diff (Ctrl+D) opens the selected commits' files side by side in one editor tab (Alt+N / Alt+P between files); the unified patch moved to Show Diff as Patch (`git.log_show_patch`, tab `Patch <sha8>`). Compare with Clipboard / File open a side-by-side diff tab instead of a patch (no longer saveable as a file). Diff tab titles name their source: `(staged)`, `(new)`, `(<sha8>)`, `(<base>..<top>)`.
- A conflicted file opened from the project tree or the Commit tab's Changes opens the three-pane conflict resolver; selecting it in Changes shows a hint instead of a diff of its conflict markers.
- Closing the last editor tab moves focus to the project tree and shows the Project tool window, so the arrow keys move the tree selection at once. Closing a tab while others stay open keeps focus in the editor, and closing the conflict resolver does not move focus.
- Saving a file shows no toast and no status bar message; the save is only listed in the Event Log (Alt+Shift+L).
- `editor.autosave` defaults to `"focus"`: modified files are saved when the terminal loses focus. Set `autosave = "off"` to save only with Ctrl+S.

## [0.7.0] - 2026-11-01

### Added

- Overwrite mode in the editor: Insert toggles it, and typed characters replace the character under the caret instead of being inserted (at a line end and over a selection they are inserted as usual). It is off on every start. While it is on, the status bar shows OVR and the caret is a block in terminals that support caret shapes; your own caret shape comes back when overwrite is off, when the editor loses focus and when jetl exits.
- Settings › Keymap's Add Key and Edit Key dialogs record the key as you press it (Ctrl+V is recorded, while Tab and Shift+Tab move between the dialog's parts and are typed in the text field like Esc); a Second stroke toggle records a two-key chord such as Ctrl+K Ctrl+C. Keys the terminal cannot deliver can still be typed in the text field below, as before.

### Fixed

- Files under `/etc/nginx/` whose extension belongs to another language, such as `.lua`, `.json` or `.sh`, are highlighted as that language instead of nginx; extensionless files, `.conf` files and files such as `mime.types` stay nginx.
- Changing a key on Settings › Keymap rewrites that entry of `keymap.toml` where it stands, keeping its comments, instead of removing it and appending the new key at the end of the table.

## [0.6.0] - 2026-10-29

### Added

- Settings › Keymap lists every key binding as a tree of contexts, actions and keys, with a search over action names, ids and keys; the Vim keymap mode setting moved to Settings › Keymap › Mode.
- Settings › Keymap edits key bindings: Enter or Insert on an action adds a key, Enter on a key changes it and Delete removes it; a key already bound in that context asks before it is replaced. Changes are marked and written to `keymap.toml` on OK or Apply, keeping your other entries and comments; Cancel discards them. `keymap.toml` also accepts keys spelled as shown (`Ctrl+Shift+F`).
- Settings › Keymap marks conflicting keys: `^` on a key that overrides another action bound to the same key in an enclosing context (such as Global), `!` on a key that starts a longer key of the same context and on that longer key, which can never fire. The selected key names the other binding, and staged edits show their conflicts before OK.
- The Git Log context menu's `Branch '<name>'` rows open a submenu with every operation for that branch (checkout, new branch, compare, merge, rebase, push, rename, delete); it opens on Right, Enter or mouse hover and closes on Left or Esc. Operations git refuses during a merge or rebase are shown disabled.
- File-type icons before file names in the Project tree, on editor tabs, in Go to File, Recent Files and Search Everywhere file rows, in the Find, Problems, TODO and Locations file headers and in the Git Commit and Log file lists, coloured per file kind from the theme's syntax colours. The new `ui.file_icons` setting (Settings > Appearance > File icons) picks Nerd Font glyphs ("nerd", the default, needs a Nerd Font), one ASCII character per file kind ("ascii") or none ("none"), and applies at once.
- The Terminal window always shows its tab row, also with a single tab, with New and Close buttons on the right; a middle click on a tab label closes that tab.
- Syntax highlighting for Makefiles (`Makefile`, `GNUmakefile`, `*.mk`) and INI-style config files (`.ini`, `.cfg`, `.conf`, `.gitconfig`, `.editorconfig`, systemd units and more); `.env` and `.env.*` files highlight as shell, and more file names use the JSON, TOML, YAML, XML and shell grammars. An exact file name now always wins over another language's extension.
- Syntax highlighting for CMake (`CMakeLists.txt`, `*.cmake`), diff and patch files, Java `.properties`, pip requirements files (`requirements*.txt`), nginx configs (`nginx.conf` and everything under `/etc/nginx/`) and Git commit messages (`COMMIT_EDITMSG`).
- Syntax highlighting for SQL (`*.sql`), Ruby (`*.rb`, `Gemfile`, `Rakefile`, `Vagrantfile` and `#!/usr/bin/env ruby` scripts), Kotlin (`*.kt`, `*.kts`), Swift (`*.swift`) and Zig (`*.zig`, `*.zon`).
- Syntax highlighting for HCL and Terraform (`*.tf`, `*.tfvars`, `*.hcl`), Nix, Protocol Buffers (`*.proto`) and GraphQL (`*.graphql`, `*.graphqls`, `*.gql`).
- The Git Log shows a branch tree on its left (HEAD, Local and Remote by remote, with collapsible groups). Clicking a branch, or Space on it, lists that branch's history; Enter, Shift+F10 or a right click opens its operations menu. Left and Right move between the tree and the commit list. The tree hides when the Git window is narrower than 100 columns.

### Changed

- A new Terminal tab takes the lowest number no open tab uses, so after closing Local (2) the next new tab is Local (2) again; it is still added at the end of the tab row.
- The current branch moved to the right end of the status bar; a click on it still opens the branches popup.
- The status bar shows the active file's path relative to the project, such as src › app › mod.rs, in place of the project name; a long path is cut from the start.

### Fixed

- A click in the fold column of a Markdown preview tab no longer folds the rendered text.
- Semantic highlighting and inlay hints now appear as soon as a language server turns them on after startup, without an edit or a tab switch first.
- Send HTTP Request no longer reads ~/.curlrc, so a proxy or other options set there do not change the request; a stray }} before a {{ on the request line no longer joins the rest of the line into one word; and when the request body file cannot be created, jetl no longer deletes a file of the same name it did not create.
- Refresh in the Git window (F5 or the Refresh button) and the app-wide Refresh now reload a shown Log, so commits made outside jetl, for example from a shell, appear without switching tabs.

## [0.5.0] - 2026-10-27

### Added

- HTTP requests from .http files: Ctrl+Alt+R (Run > Send HTTP Request at Caret) sends the request at the caret with curl and shows the status line, headers and body in the Run window under the request's name; requests are separated by ###, named by # @name, and {{variables}} come from the dev environment of http-client.env.json. Rerun sends it again; without curl in PATH you get a note.
- Interactive rebase from the Git window's Log tab: select a commit and press Alt+Shift+I (or right-click, Interactively Rebase from Here…) to edit the todo of that commit and the later ones in a dialog: reorder with Alt+Up/Down, pick, reword, squash, fixup or drop with p, r, s, f, d, and edit a reworded message in place; Enter runs `git rebase -i` with that todo. Squash keeps git's combined message. A dirty tree, an operation in progress, a commit off the current branch or merges in the range are refused with a warning; conflicts stop the rebase as usual (Continue, Skip, Abort).
- Semantic highlighting: with a language server that sends semantic tokens (rust-analyzer), parameters, mutable variables (underlined), type parameters, modules, macros and other kinds are coloured by the server on top of tree-sitter, and the colours stay in place while typing until the next answer. The built-in themes gain `variable.parameter`, `variable.mutable`, `type.parameter` and `module` `[syntax]` entries; `[lsp] semantic_tokens = false` (Settings > Language Servers) turns it off.
- Markdown preview (Alt+Shift+V in a Markdown file, View > Markdown Preview): a read-only tab renders the file's headings, lists and task boxes, quotes, emphasis, inline code, links, highlighted code blocks, tables and rules, and follows your edits as you type while keeping its scroll; images show as [image: alt]. Previews are not saved in sessions.
- Line staging in the Git window's Commit tab: in the diff, Alt+Up/Down puts a line cursor on the changed rows and Alt+Shift+Up/Down grows the selection (a double click on a changed row sets it); Space then stages only the selected lines, or unstages them in a staged file's diff, and Ctrl+Alt+Z discards them from the working tree after a confirmation. Esc leaves line mode; in the commit message box Alt+Up/Down still recall earlier messages.
- Call Hierarchy (Ctrl+Alt+H, Navigate > Call Hierarchy) and Type Hierarchy (Ctrl+Alt+Shift+H with the kitty protocol, Navigate > Type Hierarchy) show the callers or subtypes of the symbol at the caret in a Hierarchy tool window, as a tree whose rows load their children when expanded (Right); Tab switches to callees or supertypes, Enter opens the selected function or type, F5 asks the language server again. The window is not saved in sessions.
- Terminal tabs: Ctrl+Shift+T (Alt+Shift+T without the kitty keyboard protocol) in the Terminal window, or View > New Terminal Tab, starts another shell in a new tab; Ctrl+F4 ends the active tab's shell and closes it (closing the last one hides the window). Alt+Right / Alt+Left or a click on the tab row switch tabs, so the shell no longer receives Alt+Left/Right; map them to "none" in the `[terminal]` table of keymap.toml to give them back.
- A TODO tool window (View > TODO) lists the lines of the project's files that hold the word TODO or FIXME (case-sensitive), grouped by file, with the count in its title; Enter or a click opens the line, F5 scans again. The scan skips hidden and ignored files as Find in Files does and runs when the window is first shown.
- Compare with Clipboard and Compare with File… (View menu, also in Find Action): the unified diff of the active file, or of its selection, against the clipboard or another project file opens in a read-only diff tab (F7 steps through the changes); identical contents give a hint instead.
- Quick Definition (Ctrl+Shift+I, or Alt+Shift+I in terminals without the kitty protocol; View > Quick Definition): the definition of the symbol at the caret, its file and line and its code, in a popup without leaving the file; Esc closes it.
- Refactor This (Alt+Shift+T, Ctrl+Alt+Shift+T with the kitty protocol, Edit > Refactor This…) lists the language server's refactorings at the caret or selection; Optimize Imports (Ctrl+Alt+O, Edit > Optimize Imports) runs the server's organize imports action for the file, or lets you choose when it offers several.
- Sticky scroll (`[editor] sticky_scroll = true`, or Settings > Editor > General): the header lines of the definitions you scrolled into (impl, function, class, heading) stay pinned at the top of each editor pane; click one to go to it; theme style `sticky_scroll`.
- Recent Locations (Ctrl+Shift+E, Navigate > Recent Locations…): the places the caret recently was, from the back/forward history, newest first, with each line's code; type to filter, Enter jumps (a closed file reopens there).
- Inline blame (`[editor] inline_blame = true`, also in Settings > Editor > General): the caret line shows its author, relative date and commit summary after the text, in the focused pane, for lines unchanged since HEAD.
- Breadcrumbs (`[editor] breadcrumbs = true`, or Settings > Editor > General): a row at the bottom of each editor pane shows the definitions around the caret, such as `impl Point › fn new`, for languages with a structure (tags) query, with short kind labels (`fn`, `impl`, `class`, ...) and bare Markdown headings; a click on a crumb jumps to that definition; theme style `breadcrumbs`.
- New Task dialog (Alt+Insert in the Tasks window, File > New Task…, or the Tasks context menu): title, tags with completion from `yman tags`, priority, assignee, related ids and a multi-line body; runs `yman add` and selects the new task.
- The Tasks window title shows the tracker against its remote (↑ to push, ↓ to pull, in sync, local only, or an unresolved sync merge), and Ctrl+Alt+Y (or Sync Tasks in its context menu) runs yman sync; a local-only tracker is not synced, and a conflicted merge says how to finish it.
- The Tasks window changes the selected task: status with an optional note (Alt+M), priority (Alt+P), assignee (Alt+Shift+A), tags (Alt+Shift+T) and comments (Alt+N), also from its context menu; yman's errors and notes show as notifications.
- A Tasks tool window (View > Tasks) lists the project's yman tasks: open ones by default (Alt+C shows closed), filter by typing, by tag (Alt+T) or assignee (Alt+A); the selected task's body, related tasks (Alt+J or a click jumps), attachments and discussion show beside the list. Filters and the selection are saved per project.
- Tool windows can sit on the left, the bottom or a new right side: right-click a tool strip button, or View > Move Tool Window to Left / Bottom / Right (also in the action palette). A second strip on the right edge appears while a window is on the right; the choice is saved per project.
- Alt+Right / Alt+Left switch the tabs inside the focused Git window (Commit, Log, Stash, Console, wrapping) and flip the Run window's Output and Tests views (View > Next / Previous Tool Window Tab). In these windows they no longer switch editor tabs; the commit message box keeps them for the caret.
- Tool windows: Alt+Shift+M (Ctrl+Shift+' with the kitty protocol, View > Maximize Tool Window, or a double-click on the window's top border) makes the focused tool window fill the area right of the strip; focusing anything else restores the layout. F12 jumps to the last active tool window (View > Jump to Last Tool Window), showing it if hidden. Alt+5 toggles the Event Log and Alt+8 Local History, and the tool strip shows their numbers. With the editor focused, Ctrl+Shift+Up/Down resize the bottom tool window.
- Alt+W then an arrow focuses the tab group on that side of the focused one (View > Focus Left Group and the others); Alt+W M moves the tab to the opposite group, Alt+W U / Shift+U unsplit and unsplit all, Alt+W O / A / P close other, all and unpinned tabs. The find bar and the Find window keep Alt+W for Whole Words.
- Switcher popup (Ctrl+Tab, Ctrl+Shift+Tab, Navigate > Switcher…): recent tabs and the tool windows in two columns; Tab or the arrows move the selection, releasing Ctrl, Enter or a click opens it, Esc cancels. Releasing Ctrl needs a terminal with the kitty keyboard protocol, as Ctrl+Tab itself does.
- The open tabs, splits and active tab follow the git branch: switching branches (in jetl or with `git switch`, also while jetl is closed) saves the branch's set, closes the clean tabs and opens the other branch's saved ones; dirty tabs stay open, a branch not used before keeps the current tabs, a detached HEAD changes nothing.
- The session (open tabs, carets, layout) is saved every few seconds while jetl runs, so a crash no longer loses the tabs opened since the start.
- Test runner tree: jest runs (npx jest, yarn jest) show the Tests view too, with Rerun Failed and Run Test at Caret; jetl adds --verbose to a jest command given as a list of words.
- Live templates and language server snippets fill in variables: `$TM_FILENAME`, `$TM_LINE_NUMBER`, `$CURRENT_YEAR`, `$CURRENT_DATE`, `$UUID` and the rest of the VS Code set except `$CLIPBOARD`; unknown ones still insert their default.
- Surround With (Ctrl+Alt+T, Edit > Surround With…): wrap the selection, or the caret line, with a live template that uses `$TM_SELECTED_TEXT`; a selection that covers whole lines (it may end at or inside the leading indent of the next line) wraps those lines.
- More built-in live templates for Surround With: `for`, `ifelse` and the other block forms for Rust (`loop`, `unsafe`), Python (`while`, `with`) and TypeScript (`while`), and new built-in JavaScript and Go snippets (Go: `func`, `iferr`, `if`, `ifelse`, `for`, `forr`).
- Snippet variable transforms: `${TM_FILENAME/(.*)\..+$/$1/}` rewrites a variable with a regex and a format (`$1`, `${1:/upcase}`, `${1:+if}`, `${1:?if:else}`; options `g`, `i`, `m`, `s`) as in VS Code.
- Structure window (Alt+7) lists Markdown headings: ATX headings nest by level, setext headings sit at the depth of their enclosing section.
- `jetl --doctor` lists the optional tools jetl uses and whether they were found: language servers, formatters, clipboard tools, compiled grammars, kitty keyboard protocol and true color support, git and yman.
- Settings > Dependencies shows the same check as `jetl --doctor` inside jetl: which language servers, formatters, clipboard tools, grammars and terminal features are available. Enter checks again.

### Changed

- Debug: Trigger a Panic moved from F12 to Ctrl+Alt+Shift+F12; F12 now jumps to the last active tool window.

### Fixed

- The Tasks window opened on a linked git worktree lists the repository's yman tasks: yman runs in the main checkout, where the tracker lives, instead of reporting that the project has no tracker.
- Starting jetl, or switching root, with no tab open and no file on the command line shows the Project window and focuses it instead of leaving focus on an empty editor.
- Rerun Failed on a jest run configuration whose command is one string drops the string's own `-t`/`--testNamePattern` (after the `jest` word), so the rerun has one `-t`; a string with quotes, a backslash, a line break or a shell operator keeps it.
- Markdown: a document that starts with `---` (or `+++`) and has a code fence before the next `---` line is no longer taken as YAML (or TOML) front matter; the fence and the rest are highlighted as Markdown.
- Stage and Continue shows the plain command (`git add a.txt && git rebase --continue`) in the status bar, the Git console and Local History instead of git's pathspec syntax.
- Inlay hints: the caret at a type hint's place is drawn before the hint, so typing there no longer shows the caret on the far side of the hint (parameter name hints keep the caret after them).
- Live templates: Tab no longer expands a snippet prefix inside a string or a comment (Ctrl+Space and Edit > Expand Live Template still do).
- Structure window and symbol search: Markdown headings inside a block quote or a list item (`> # Q`, `- # Item`) are no longer listed as symbols.
- In a linked git worktree, jetl now sees changes to the main repository's refs, `packed-refs` and other worktrees (yman's tracker writes included), so git status and the Tasks window refresh after them.
- Settings > Dependencies no longer says Checking… when a check started before a root switch is dropped; the page says "Not checked. Enter checks." until Enter runs the check again.

## [0.4.0] - 2026-10-17

### Added

- Run > Run Test at Caret (Ctrl+Shift+F10) runs the Rust, Python or JavaScript/TypeScript test around the caret (cargo test, pytest, vitest or jest). Shift+F10 now runs the selected configuration; Ctrl+F5 still reruns the last run.
- Test runner tree: `cargo test`, `pytest` and `vitest` runs show a Tests view in the Run window (suites, modules or classes, tests; passed, failed and ignored counts), failed tests expanded with their output and a link to the assert; Rerun Failed reruns only those.
- Run > Edit Configurations… (also in the Run window's toolbar): a form for the project's run configurations, saved to `.jetl/run.toml` with its comments kept; config.toml and detected ones can be copied into the project.
- The Run window has a toolbar with a configuration picker, Run, Rerun and Stop; Shift+F10 runs the selected configuration (the last one picked, remembered per project), Ctrl+F5 reruns the last run.
- Run configurations: `[[run.configs]]` in config.toml and `[[configs]]` in `.jetl/run.toml` take `args` and `matcher` (`problems`, `none`) besides name, command, cwd and env; edits to either file apply at once.
- Live templates: Tab right after a snippet's prefix expands it (tabstops walked with Tab, as for completion snippets), and matching snippets are listed in the completion popup after the language server's items (Ctrl+Space lists them even without a server). Built-ins for Rust (`fn`, `test`, `impl`, `match`), Python (`def`, `class`, `ifmain`) and TypeScript (`fn`, `log`); your own in `~/.config/jetl/snippets/<language>.toml` and `all.toml`; edits to the snippet files apply at once; `[editor] snippets = false` turns live templates off.
- Inlay hints from the language server (types, parameter names) drawn in the text for the visible lines; soft wrap counts them and a click on one puts the caret at its place. They are asked for again after a request timed out and when the server finishes loading. `[lsp] inlay_hints` turns them off. View > Inlay Hints shows or hides them for the session.
- Indent guides: a thin line at each indent level in the leading whitespace, continued through blank lines inside a block (`editor.indent_guides`, on by default; theme style `indent_guide`).
- Edit > Sort Lines, Reverse Lines, To Upper Case and To Lower Case (also in the actions palette): on the selected lines, or the whole file when nothing is selected; one undo step.
- Markdown code fences are highlighted as their language, and HTML and Vue `<script>` / `<style>` blocks as JavaScript (or TypeScript with `lang="ts"`) and CSS (or SCSS); folding, bracket matching and Extend Selection follow the embedded language.
- Go to Symbol also lists the language servers' workspace symbols (merged with the built-in index) and opens them at the right column.
- A language server's question with buttons (`window/showMessageRequest`) opens a choice dialog; the pick goes back to the server.
- View > Parameter Info (Ctrl+P): the signatures of the call at the caret with the current parameter bold; it opens by itself after `(` or `,` when the language server supports it and follows the caret while open.
- Navigate > Type Declaration (Ctrl+Shift+B, Alt+Shift+B), Implementation(s) (Ctrl+Alt+B) and Declaration through the language server; several results open the Locations palette.
- Git > Push… opens a Push dialog with Tags and Force with lease toggles (a force push is always `--force-with-lease`, never a plain force). The Stash tab has an Untracked toggle that stashes untracked files too.
- Git Log: Reset Current Branch to Here… in the commit menu (Soft, Mixed or Hard; Hard asks first and Local History keeps a copy of the changed files).
- Column selection: Alt+click past a line end puts a caret on that cell (virtual space), and typing there pads the line with spaces. In column selection mode a click past a line end does too. Right and Left step through the space past a line end, and Up/Down keep each caret's column over short lines. Backspace, Ctrl+Backspace, Delete and Ctrl+Delete there move the caret without changing the text.
- Settings window (Ctrl+Alt+S, File > Settings…): a page tree of the `config.toml` keys, each row tagged with when a change applies (new tabs, next shell, restart servers, restart jetl). Edits keep the file's comments and order; Live keys apply on Apply, Ctrl+S or OK.
- Git Log: Ctrl+D (or Show Diff in the commit menu) opens the diff of the selected commit in a read-only editor tab with green and red lines; F7 / Shift+F7 step through the changes. The tab can be saved as a file.
- Patch tabs (Git Log Show Diff) fold by commit, file and hunk: each `==`, `diff --git` and `@@` line has a fold marker, and Collapse All leaves one row per commit.
- Git Log: Shift+Up / Shift+Down select a range of commits, Shift+click extends it and Ctrl+click toggles a row. Show Diff on several commits opens one tab: each run of commits that follow one another by first parent is one diff from its oldest commit's parent to its newest commit, the runs one after another under `==` headers.
- The Git Log commit menu has a `Branch '<name>' ▸` row for each branch at the commit; it opens that branch's operations. The Branches popup (Alt+`) gained Compare with the current branch (the Log of `HEAD..<branch>`) and Push, and Merge asks first.
- The Git window header and the status bar show a merge, rebase (with its step, `Rebasing 2/5`), cherry-pick, revert or bisect in progress; while one runs, the Log commit menu greys out Checkout, New Branch, Cherry-Pick and Revert, and the branches popup hides checkout, merge and rebase.
- Git > Continue Operation, Skip Commit and Abort Operation (also in the Git window header and the Actions palette while a rebase, merge, cherry-pick or revert is in progress). Continue with unresolved files offers Resolve… or Stage and Continue; Abort asks first and keeps a Local History copy.

### Changed

- Ctrl+Alt+B is now Implementation(s), as in JetBrains; Git blame stays in View > Git Blame and the actions palette.
- Committing from the Commit tab is refused during a merge, rebase, cherry-pick or revert; use Continue Operation, which makes the right commit.
- The Git Log lists all branches by default (`[git] log_all = true`); stash commits are left out of it. Set `log_all = false` for HEAD only.

### Fixed

- Git Log no longer lists commits from refs outside branches, remote branches and tags (such as yman's `refs/yman/*`).
- Typing right after turning soft wrap on with a column block no longer pads short lines with spaces.
- Git Log: a Ctrl+click on the last loaded row fetches the next page, like the other ways to move there. Patch tabs no longer show indentation fold markers.
- Dialogs no longer panic on a terminal smaller than the dialog's minimum size.
- A document that a language server closed through a `didOpen` unregistration no longer gets `didSave` until it is opened again.
- Switching the project root while a Revert to Label still waits for closed files to open now names each file that was not reverted instead of dropping it silently.

## [0.3.0] - 2026-10-13

### Added

- Language servers that ask for file change events get them from jetl's file watcher, including folders outside the project
  they register (rust-analyzer then stops running its own watcher). With `[files] watch = false` they keep watching by
  themselves; changing that setting restarts the language servers.
- Language servers that register document syncing after they start (open, change, save, close) get it honoured
  mid-session.
- Language server edits marked as needing confirmation (for example rust-analyzer's edits outside the workspace) ask first,
  listing the marked changes; Cancel changes nothing.
- Creating, renaming and deleting files in the Project tree tells language servers (`workspace/willRenameFiles` and the
  like): rust-analyzer updates `mod` declarations when a module file or folder is renamed.
- Legacy terminal and tmux keys for folding: Alt+Shift+F folds the selection, Alt+{ and Alt+} collapse and expand recursively.
- Legacy terminal and tmux keys: Alt+Y redoes, Alt+Shift+W saves all, Alt+Shift+K pushes, Alt+Shift+Q hides the active
  tool window.
- Tab completes the folder in New Worktree's directory prompt (folders only), like Save As.
- Dragging a selection past the left or right edge scrolls sideways (soft wrap off).
- Column selection has virtual space past line ends: typing, pasting and Tab pad lines shorter than the block with
  spaces up to its column, Backspace there moves the block's column left without touching the short lines, Delete
  joins nothing there, and Enter breaks a short line at its end without padding. The block is highlighted past line
  ends, its carets are drawn on its column, and Shift+Right in column mode goes on past the widest line. Alt+click
  into virtual space and virtual space without a column block are not supported yet.
- The Local History window's diff has a line cursor: Alt+Up/Down moves it over the changed rows, Alt+Shift+Up/Down
  grows the selected lines, a double click on a changed row sets it, and Esc leaves it. Revert Changes (toolbar
  `[Revert N Lines]`, menu "Revert Selected Lines") then puts back only those lines; the selected rows' line
  numbers are reversed. F7, Shift+arrows, Ctrl+A and a single click go back to whole changes.
- The Local History window's file view list shows the seconds (`MM-DD HH:MM:SS`) on rows whose minute equals that
  of the row above or below, so saves within one minute can be told apart.
- The Local History window's diff follows edits of the shown file: while the window is visible and the diff
  compares a snapshot with an open tab, typing in that tab updates the diff within half a second, keeping the
  scroll and the selected change. Quick selection moves no longer pile up diff builds: one runs, the newest waits.
- Revert on a label row of the Local History window's project view asks `Revert N files to label "x"?` and,
  on Revert, puts every file of the label back to its labelled text: one undoable edit per open tab, files
  without a tab opened in the background, a missing file reopened as an empty tab with the text. The edits stay
  unsaved; files that are not UTF-8 or whose text is gone are skipped and named in the toast. Refused while
  the conflict resolver is active.
- Put Label works on a folder or the whole project: select a folder in the Project tree (or use Put Label in
  the Local History window's project view) and every open file under it (unsaved edits included), every
  changed file git lists and every file with history gets the same label, which the project view shows as
  one label row; removing it removes it from every file.
- Local History follows files and folders renamed or moved inside the project by another program (`mv`, a
  file manager, another editor): the history moves to the new path with a "Renamed from" row, and the
  Local History window follows. Moves from or to outside the project are not followed.
- Local History follows files that git renames: after checkout, switch, pull, merge, rebase, cherry-pick,
  revert or stash apply, the history of each renamed file moves to its new path with a "Renamed from" row,
  as for a rename in the Project tree.
- Local History keeps the unsaved edits you discard: answering Don't Save when quitting, closing tabs or
  switching the project root first stores each dirty file's text as "Before discarding unsaved edits",
  whether or not the periodic unsaved snapshots are on.
- The conflict resolver pads the shorter side of a change with blank rows, so the three panes stay aligned
  while scrolling, inside a change of unequal sizes and after accepting both sides.
- After a conflicted file is resolved (Accept Yours/Theirs or Apply in the resolver), Resolve Conflicts
  reopens with the files left, or says that all conflicts are resolved.
- Conflicted symbolic links and submodules can be resolved by taking yours or theirs (a link is
  recreated, a submodule's commit is staged without touching its checkout).
- Tabs drag between split groups: onto another group's tab bar (left half of a tab inserts before it, right
  half after, pinned tabs stay among the pinned ones), or onto its text, where a ghost tab shows and the
  release appends it. The target group takes focus; an emptied group collapses. Not while the merge
  view is open.
- A file's View | Soft Wrap toggle is saved in the session (per view in split groups) and restored on
  restart; files left at their configured default store nothing and keep following the config.
- `editor.soft_wrap_extra_indent` (cells, default 0, applies at once) shifts the continuation rows of a
  soft-wrapped line further right, after the line's own indent; together at most half the width.
- `[lsp] scratches = true` (default off, applies at once) gives scratch files language servers: a
  separate client per server, named `<server> (scratches)` and rooted at the scratches directory
  (rust-analyzer gets the scratch files as `detachedFiles`; a new Rust scratch restarts that
  client). Their problems show in the editor and status bar; the Problems window lists them only
  in its current-file scope, and its project scope counts only the files it lists.
- The Locations list (Find Usages, several declarations) groups its rows by file under file headers
  when the results span several files, shows each line number, and highlights the usage itself in
  the preview. Enter on a header opens that file's first location. Find Usages with a single
  result jumps straight to it.
- Completion shows a documentation panel beside the popup (stacked above or below it when
  there is no room) with the selected item's signature and documentation, fetched from the
  server a moment after the selection settles; Alt+Up/Alt+Down and the mouse wheel scroll it.
  The characters you typed are highlighted in each label, the server's label details are
  shown dimmed after it, and commit characters (such as `(`) accept the selected item and are
  then typed, once the list was asked for with Ctrl+Space or the selection was moved.
- Quick Documentation (Alt+Q) highlights fenced code: a fence's language (```` ```rust ````), or the
  file's language for a bare fence; unknown languages stay plain.
- Completion snippets have tabstops: accepting a function selects its first argument
  placeholder, Tab and Shift+Tab move between the placeholders (several copies of one are
  edited together), and the last Tab goes to the end of the snippet. Esc, or moving the caret
  out of the placeholders, ends it; Tab then indents again.
- Language server edits can now create, rename and delete files (rust-analyzer's module
  rename, "move module to file", code actions that make new files). jetl tells servers it
  supports this. Everything is checked before anything changes: an edit that would overwrite
  or delete a file with unsaved changes, touch a path outside the project or inside `.git`,
  create a file that exists or rename/delete one that does not (unless the server allows it)
  is refused whole. A renamed file's tab follows it, with its unsaved edits and local
  history; tabs of deleted files close; created files are not opened. File operations
  cannot be undone with Undo; Local History keeps a snapshot of deleted and replaced files.
  If a step fails on disk, the steps after it are not made.
- Reformat Code (Ctrl+Alt+L) with a selection formats only the selection when the language
  server supports range formatting (several selections: the span from the first to the
  last); otherwise, and for `[format]` commands and saves, the whole file is formatted.
- Lightbulb: when the caret rests on a line with a problem and the language server has quick
  fixes for it, a `✱` replaces the line's gutter glyph (new `lightbulb` theme style).
  Alt+Enter lists the server's preferred fixes first, so Enter runs the preferred one.
- Diagnostics follow your edits: underlines, gutter marks, F2 and the Problems window move
  with the text you type until the language server reports again, and a report made for an
  older version of the file is moved to where the text is now. A problem whose text you
  delete disappears at once.
- Code the language server marks as unused is drawn faded, deprecated code struck through.
- The Problems window lists each problem's related locations under it (Enter jumps there),
  and Alt+C (or the context menu) shows only the file open in the editor.

### Changed

- Go to File and Go to Symbol narrow the previous matches while a query is being typed, so keystrokes in large
  projects are much cheaper.
- A stash pop or apply that conflicts with the current commit now leaves the conflicts for Resolve Conflicts
  (the entry is kept) instead of refusing; local changes in the way still make it refuse and change nothing.
- Soft wrap: End and vertical moves stop at the end of a wrapped row, with the caret drawn after
  its last character (not on the next row); a click past a row's text does the same. Typing there
  inserts at that offset, and Right moves the caret to the next row's start.
- A collapsed fold counts as one line for Delete Line, Duplicate Line, Select Line, Move Line
  Up/Down, Comment Line and Indent/Unindent: the header and its hidden lines are handled together,
  moving a line past a folded one jumps over the whole fold, and the fold stays collapsed after a
  move or duplicate (the copy too). Select All and Select Line no longer expand the folds they
  cover. The gutter mark for deleted lines is `▔` instead of `▸`, which looked like a fold arrow.

### Fixed

- Tab with spaces goes to the next indent stop by screen column, so a tab before the caret counts as its width.
- A language server that stops wanting a document open no longer gets changes for it; Restart Language Servers no longer
  races a server edit of a tree rename; when the watcher for folders outside the project cannot start, the servers restart
  once and watch by themselves; a confirmation replaced by another dialog is declined at once.
- Dialogs on short terminals keep their input and buttons visible (the message is cut with `…`); indented paths in dialog
  messages keep their indent when wrapped; a forgotten recent project no longer reappears briefly.
- The Local History diff keeps following edits while builds are slow; a label revert names the files that could not be opened.
- Completion keeps its auto-imports when several carets are active and a caret's copy of the edit overlaps another.
- Alt+click past a wrapped row end, where a caret sits at the next row's start, shows the caret on the clicked row.
- Formatting a file with lone CR line breaks replaces only the changed lines.
- Language server edits ask for confirmation only when a change refers to an annotation that needs it: rust-analyzer's
  renames, quick fixes and file renames no longer always open "Confirm Changes" for an annotation nothing uses.
- Recent Projects: reopening the palette right after forgetting a project can no longer list it again.
- Single-line text fields (dialogs, palette, find bars) scroll sideways to keep the cursor visible instead of
  cutting long text; a click in an input dialog's field lands on the char under it.
- Toasts no longer hide under the palette, menus or dialogs: they move below them and can be clicked away while the overlay stays open.
- Dialog messages wider than the screen wrap onto more lines instead of being cut.
- Files with old Mac (lone CR) line breaks: change gutter, blame, merge, find in files, location previews and folds use the same lines as the editor.
- Format on save waits for a language server that is still starting (Save As to a new language, or Ctrl+S right after
  opening).
- After a rename in the Project tree, the change gutter and blame keep comparing with the file's committed version until the rename is committed.
- Undo brings back a collapsed fold that the undone edit removed.
- Accepting a completion with several carets inserts it at every caret that typed the same prefix.
- Double-click, Ctrl+click and Alt+click past the end of a wrapped row act on that row's last word or end.
- Local history: a running jetl prunes the store every hour, not only at startup, so orphan blobs of merged
  snapshots do not pile up past `max_total_mb` in a long session.
- Local history: pruning keeps index lines written by a newer jetl (an unknown kind) and their blobs, instead
  of dropping them when it rewrites an index.
- Conflicts after a merge, rebase, cherry-pick, revert or stash pop open Resolve Conflicts with a localized git too (git's messages are in the C locale), and a failed status refresh after a resolve no longer reports that all conflicts are resolved.
- The conflict resolver keeps its panes aligned when a change adds lines at the very top of the file (the other panes get blank rows before their first line).
- After a conflicting stash pop or apply the resolver names theirs after the stash (`stash On main: wip`) instead of `theirs`.
- Multiple carets: Duplicate Line with two carets on one line keeps both; Clone Caret Above/Below
  and Up/Down keep the visual column across tabs (soft wrap off); any caret motion resets Add Next
  Occurrence (and its whole-word mode); Alt+Shift+drag adds the column block to the existing
  carets; Ctrl+Shift+Left/Right in column mode extend the block by word.
- Split groups: a hover, signature or completion answer requested in one group no longer shows in
  another group showing the same buffer; resizing a view no longer re-scrolls a caret that was
  already off screen; reloading a file changed on disk keeps every caret (parked views too), fold
  and bookmark on its line through a line diff. Alt+Shift+Tab (previous group) is marked as needing
  the kitty keyboard protocol; Alt+Tab cycles groups elsewhere.

## [0.2.0] - 2026-10-09

### Added

- Application main menu, JetBrains-style: F10 opens a menu bar over the top row (File, Edit,
  View, Navigate, Git, Run, Help) with shortcuts next to each item. Left/Right or the underlined
  letter switch menus, the mouse works too, Esc or F10 closes it. Menus taller than the
  terminal scroll. File > Settings… opens `config.toml` (created when missing), Help > Keymap
  Reference opens `docs/KEYMAP.md`, Help > About jetl shows the version.
- Compact tool strip: each tool window button is its Alt-number over an icon, so all of them fit
  on a 24-row terminal, with a menu button on top that opens the main menu. Hovering a button
  shows its name and shortcut. The icons are one-cell symbols by default; `[ui] icons = "emoji"`
  switches the strip and the menu bar to color emoji (needs a color emoji font).
- Themes: `[ui] theme` picks `auto` (default, see below), `omarchy`, the built-in
  `github-dark` (GitHub Dark Default), `darcula` or `light` (IntelliJ Light colors), or a theme
  file (a path ending in `.toml`, relative to the config directory) layered on Darcula.
  `theme.toml` still overrides single colors on top. An unknown name or a broken theme file
  falls back to GitHub Dark with a notification. Style tables accept `reverse`.
- Omarchy theme: on Omarchy, the default `auto` theme takes its colors from the current
  desktop theme's palette (`~/.local/state/omarchy/current/theme/colors.toml`) and follows
  every theme switch live. A `jetl.toml` in the Omarchy theme directory overrides colors per
  theme. Without Omarchy, `auto` is GitHub Dark.
- 256-color fallback: unless `$COLORTERM` is `truecolor` or `24bit`, theme colors are drawn as
  the nearest colors of the 256-color palette. `[ui] colors = "truecolor"` or `"256"` overrides
  the detection, and themes can give exact colors for this case in a `[colors256]` table.
- Language server client: servers start per project when the first file of their language opens
  (built in: rust-analyzer, typescript-language-server, pyright, gopls, clangd,
  lua-language-server, bash-language-server; `[lsp]` in `config.toml` changes or adds them).
  Open files are kept in sync incrementally as you type, saves and closed tabs are reported,
  server messages show as notifications, and the status bar shows the active file's server
  with its indexing progress, or that it is missing or stopped. Help > Restart Language Servers
  (`lsp.restart`) starts them again. Servers are shut down on quit and project switch, with
  everything they started. Diagnostics, navigation and completion build on this next.
- Diagnostics from language servers: a glyph in the gutter (`✖` error, `⚠` warning, `ℹ` info)
  and an underline in the severity's color over the text, the problem at the caret in the status
  bar, and the active file's error and warning counts there (`✖ 1 ⚠ 2`; a click opens the
  Problems window). F2 and Shift+F2 (Navigate > Next/Previous Problem) step through the file's
  problems. The Problems tool window (Alt+6, View > Problems) lists them grouped by file; Enter
  or a double click opens one at its position. `[lsp] max_diagnostics_per_file` caps a file's
  list (default 1000), and the theme styles `diag_error`, `diag_warn`, `diag_info` and
  `diag_hint` color them.
- Language server navigation. Ctrl+B or Ctrl+click goes to the declaration of the symbol at the
  caret (Navigate > Declaration or Usages); with several candidates a list opens, and on the
  declaration itself it lists the usages. Alt+F7 (Navigate > Find Usages) lists the usages with
  a preview of each line; typing filters the list and Enter jumps. Alt+Q (View > Quick
  Documentation) shows the hover documentation in a popup at the caret, scrolled with the arrow
  and page keys and closed by Esc or any other key. Back (Ctrl+Alt+Left) returns from every
  jump. Without a server for the file Ctrl+B opens Go to Symbol on the word at the caret.
- Code completion from language servers. A popup opens under the caret (above it near the
  bottom) as you type an identifier, after the server's trigger characters such as `.` or `::`,
  or on Ctrl+Space (Edit > Code Completion). Each row shows a kind glyph, the label and the
  detail; typing on filters the list fuzzily, Up/Down/PgUp/PgDn select, Enter or Tab (or a click)
  inserts, Esc closes, and leaving the word closes it too. Inserting applies the item's edit and
  its extra edits (such as an import) as one undo step, snippets flattened with the caret at
  their final position; items the server resolves lazily are resolved first, for at most 300 ms.
  `[lsp] completion_auto` (default on) and `completion_min_chars` (default 1) control the
  automatic popup. In the editor Ctrl+Space is now completion; legacy terminals send Ctrl+` as
  the same key, so there the branches popup is Ctrl+` only with the kitty protocol.
- Rename through the language server: Shift+F6 in the editor (Edit > Rename…) asks for the new
  name of the symbol at the caret (the server says what can be renamed, where it supports that)
  and renames it with its usages across the project. Open files change as one undo step each
  and stay unsaved; files that are not open are rewritten on disk. A toast says how many
  occurrences in how many files changed. An edit the server made for an older version of an
  open file, or one that needs creating, renaming or deleting files, changes nothing.
- Context actions: Alt+Enter in the editor (Edit > Show Context Actions) lists the server's quick
  fixes and refactorings for the caret or selection, given the problems there; choosing one makes
  its edit, resolving it first when the server computes edits lazily, and runs its command on the
  server, which may edit files in turn (`workspace/applyEdit`).
- File structure: Ctrl+F12 (Navigate > File Structure…) lists the file's symbols from its
  language server, nested by indentation with a kind glyph; typing filters, Enter jumps. The
  Structure window (Alt+7) stays tree-sitter based.
- Formatting through the language server: without a `[format]` command for the file's language,
  Reformat Code (Ctrl+Alt+L) and format on save use the server when it formats (with the file's
  indentation). A `[format]` command still wins. A save waits for the server at most
  `[lsp] request_timeout_ms`, then writes the file unformatted.
- Split editor panes: Alt+\\ splits the editor right and Alt+- splits it down (View > Split
  Right/Down, or the tab's right-click menu); splits nest. Each pane has its own tabs, and the
  same file can be open in several panes, each with its own caret, selection, scroll and find
  bar; an edit in one pane moves the carets in the others with the text. Undo restores the caret
  of the pane that undoes. Alt+Tab and Alt+Shift+Tab move between panes (View > Next Tab Group;
  the window manager may take Alt+Tab), a click focuses a pane, the wheel scrolls the pane under
  the pointer, and the bar between two panes drags. Opening a file puts it in the focused pane.
  Closing a file's tab in one pane keeps the file open in the others without asking; a pane
  whose last tab closes goes away. Move Tab to Opposite Group moves the tab to the pane beside
  it (splitting first when there is one), Unsplit merges the focused pane into its neighbour and
  Unsplit All merges everything into one. Close Others, Close All but Pinned and Close All act on
  the focused pane. Sessions restore the panes with their tabs, carets and scroll.
- Multiple carets, as in JetBrains. Alt+J selects the word at the caret, then adds the next
  occurrence of the selected text as another caret (whole words when it started from a word,
  wrapping at the end); Alt+Shift+J takes the last one back; Ctrl+Alt+Shift+J (Ctrl+Alt+J in
  terminals without the kitty protocol) selects every occurrence, or every match of the open find
  bar. Alt+click adds a caret, or removes the one clicked. Clone Caret Above/Below are in the
  Edit menu and F1. Typing, Backspace, Delete, word deletion, Enter with smart indent, Tab,
  auto-close pairs, toggle case, block comments, duplicate line and the motions act at every
  caret; indent, unindent, line comments, delete, join and move line act on all caret lines; one
  undo step undoes the edit at every caret and puts every caret back. Copy at several carets
  copies each selection (or caret line); pasting it at as many carets gives each caret its piece,
  and text with one line per caret is split the same way. Esc first drops the other carets, then
  the selection. Extra carets are drawn in reverse video (theme key `secondary_caret`), and the
  status bar shows their count. Language server features and completion work at the primary
  caret (the last one added); completion does not pop up by itself while there are several.
  At most 1000 carets.
- Column (block) selection. Alt+drag (Alt+Shift+drag too) selects a rectangle by screen columns,
  a caret on every line: tabs and wide characters cut by an edge are taken whole, lines too short
  to reach it get a caret at their end, and a block of zero width is a caret per line. Typing,
  paste and deletion then act on every line as with multiple carets, undone in one step.
  Column Selection Mode (Alt+Shift+Insert, Edit menu) makes a plain drag and Shift+arrows,
  Shift+Home and Shift+End select blocks too; the status bar shows `Column` while it is on.
- Code folding. A marker column in the gutter shows `▾` where a region can fold (bodies, blocks,
  classes, bracketed lists, JSON objects and arrays, multi-line comments, runs of line comments
  and of imports, found in the syntax tree; by indentation in files without a grammar) and `▸`
  on a folded line; a click on it folds or unfolds. A folded region shows as its first line with
  a placeholder (`fn main() {…}`, theme key `fold_placeholder`), and the bookmarks, git marks
  and worst diagnostic of the lines it hides; a click on the placeholder unfolds it. Ctrl+-
  folds the region at the caret (again: the one around it), Ctrl+= unfolds, Ctrl+Alt+- and
  Ctrl+Alt+= do it recursively, Ctrl+Shift+- folds everything, Ctrl+. folds the selection; the
  View menu has Expand, Collapse, Expand All, Collapse All and Fold Selection, and Alt+, Alt+.
  Alt+< Alt+> collapse, expand, collapse all and expand all in terminals without the kitty
  protocol. Up/Down, PageUp/PageDown, the wheel and the mouse step over folded lines; a caret
  that lands inside a fold (Right at the header's end, Enter there, undo, find, go to line, F2,
  go to definition) unfolds it. Each split pane folds on its own. Folds follow edits and are
  saved with the session; reloading the file from disk drops them.
- Soft wrap. Lines longer than the editor is wide continue on the next screen rows, broken after
  whitespace (a word longer than a row is cut), continuation rows indented like the line and
  marked `↪` in the gutter. Markdown, plain text, reStructuredText and AsciiDoc files open
  wrapped (`[editor] soft_wrap_files`), everything with `soft_wrap = true`; View > Soft-Wrap
  (`editor.toggle_soft_wrap`, no default key) turns it on or off for the active editor. Up/Down,
  PageUp/PageDown, the wheel, Clone Caret and the mouse go by screen rows and keep the caret's
  place on screen; Home and End stop at the row's ends before the line's. Each split pane wraps
  at its own width; folding works alongside. Column selection is not available while wrapped.
  The toggle is not saved with the session.
- Three-pane conflict resolver. Git > Resolve Conflicts (`git.resolve_conflicts`, also offered
  by itself after a merge, rebase, cherry-pick or revert stops on conflicts) lists the conflicted
  files; pick one, then Merge… or take yours or theirs whole (the only choice for a binary file or
  one a side deleted). Enter or a double click on a `U` file in the Commit tab opens the merge
  too. The editor area becomes yours, the result and theirs side by side (below 90 columns yours
  and theirs share the left pane as two tabs, Alt+Left/Right), scrolling together; the layout
  comes back when it closes. The result starts from the common base with every non-conflicting
  change applied (undo shows the base). Changes are colored, conflicts in `merge_conflict_bg`;
  `»` takes yours, `«` theirs (after the other side: both) and `×` ignores, by click or
  Alt+Shift+Left/Right and Alt+Shift+X at the caret; F7 and Shift+F7 step through what is left,
  Alt+Shift+A applies the remaining non-conflicting changes, and the header has the counter and
  Accept Yours, Accept Theirs (whole file), Apply Non-Conflicting, Apply and Cancel. The result
  is editable; an edit inside a change resolves it. Apply (Ctrl+Enter, Alt+Enter) writes the file,
  stages it and closes; Cancel (Esc) closes without writing, asking first when you changed
  something. Layout commands and opening other files wait until it closes.
- Render snapshot tests: split panes, multiple carets, occurrences, folding, soft wrap and the
  find/replace bar in the editor, the project tree and its context menu, the Git window's Commit,
  Log, Stash and Console tabs, the Find and Problems windows, the main menu bar, confirm, input
  and choice dialogs, the hover and completion popups, toasts, the Find Action and Go to File
  palettes and the conflict resolver are drawn on a test backend and compared as text with `insta`
  (`src/app/snapshots/`). Carets, selections, fold placeholders and chunk colors show as letters
  in a grid under each frame, so a highlight in the wrong cell fails a test.
- Crash recovery: when jetl crashes, the unsaved changes of every modified file are written to
  `$XDG_STATE_HOME/jetl/recovery/` (by default `~/.local/state/jetl/recovery/`), and the next
  time that project opens a dialog offers them: Restore all, Discard, or Review… to restore or
  skip each file. Restored files open unsaved over the text on disk (undo goes back to it); the
  files on disk do not change and autosave leaves them alone until you save. Esc keeps the
  changes for the next time. Dumps of other projects, and of a jetl that is still running, are
  left alone.
- Config hot reload: saving `config.toml`, `keymap.toml`, `theme.toml` or the `ui.theme` file
  applies it while jetl runs. A file that cannot be read or is not valid TOML keeps the current
  settings and shows the error; settings that need a restart of jetl or of the language servers
  are named in the notification. Open tabs keep their soft wrap; the new default applies to files
  opened afterwards.

- Numbered bookmarks, JetBrains-style: Ctrl+F11 asks for a digit for the caret line's bookmark
  (pressing the line's own digit removes it; a digit used elsewhere moves here), Ctrl+0..9 jump
  to the bookmark with that digit, opening its file when it was closed. Without the kitty
  keyboard protocol Alt+B then the digit jumps. The gutter shows the digit instead of ◆, the
  Shift+F11 list shows it too, and sessions keep the digits (older session files load as before).
- Save As (File > Save As…, Alt+Shift+S): asks for a path relative to the project root (`~` and
  absolute paths work too), creates missing folders, asks before overwriting an existing file
  and refuses a file open in another tab. The tab then follows the new file, with its language
  and `.editorconfig` settings. Untitled buffers (crash recovery's `(recovered)` copies) can now
  be saved: Ctrl+S and Save All ask for their path, and quitting, closing tabs or switching
  projects with "Save" asks for each one in turn; Esc at any prompt cancels the quit or close.
  With `[format] on_save`, Save As formats the file for its new path, as Ctrl+S does (the
  language may change: `notes.txt` saved as `notes.rs` gets the Rust formatter). Tab completes
  the typed path like a shell: the common prefix first, the matching files and folders listed
  under the input on a second Tab (folders end in `/`, hidden ones only after a typed `.`).
- Scratch files: File > New Scratch File… (Ctrl+Alt+Shift+Insert, as in JetBrains) asks for a
  language and opens a new `scratch_<n>.<ext>` kept outside every project, in
  `$XDG_STATE_HOME/jetl/scratches/`. File > Scratch Files… lists them, newest first, with their
  language and date; Enter opens one, Shift+Delete deletes it after asking. They save, autosave
  and come back with the session like any file; language servers leave them alone.
- Local history: every save stores a snapshot of the file, and so does everything that is about
  to overwrite or delete one (git operations that rewrite the work tree, reloads from disk,
  Overwrite of an outside change, Save As over a file, Delete in the Project tree). File > Local
  History… (Alt+Shift+H; also in the Project tree's context menu) opens the Local History tool
  window on the file: its snapshots with their date, reason, size and line change on the left,
  the selected one against the current text on the right. The list follows new snapshots as
  they are stored, typing filters it, Revert (Alt+R) puts the snapshot back as one undoable
  edit, and the window follows the file when it is renamed in the Project tree. Snapshots live in
  `$XDG_STATE_HOME/jetl/history/`, shared by every project, and are pruned after 5 days or
  beyond 100 MB (`[local_history]`).
- Local history can snapshot unsaved edits on a timer: set `[local_history]
  snapshot_unsaved_secs` (off by default, at least 10) and every open file with unsaved changes
  is stored as "Unsaved changes" each period, so work between saves survives a killed jetl or a
  closed terminal. They merge with autosaves into one snapshot per 5 minutes, and saving the
  same text turns the latest into "Saved".
- Local history: Revert Change (Ctrl+Alt+Z in the Local History window, its toolbar and menu)
  puts back only the selected changes of the diff, as one undoable edit, and keeps you in the
  window to go on. F7 or a click picks a change; Shift+Down / Shift+Up (or a Shift or Ctrl click)
  grow the selection, Ctrl+A takes every change. Nothing is reverted when the file changed since
  the diff was made: it is compared again instead.
- Local history labels: File > Local History: Put Label… (also in the Project tree's context
  menu) stores the file's current text under a name you choose, shown as "Label: <name>" in its
  Local History list; Put Label… (Alt+L) in the Local History window does the same for the file
  it shows. Labels are kept past `keep_days` and pruned for size only after every other
  snapshot; Delete on a label's row in the window removes it. A label applies to one file, not
  the whole project.
- Local history lists every file of the project (or of a folder) that has snapshots, deleted
  files included: Backspace or `[All Files]` in the Local History window, File > Local History…
  on a folder in the Project tree, or with no file open. Each row shows the file, what its
  newest snapshot was taken for and when; deleted files are crossed out, files renamed in the
  Project tree say where they went, and a label is one row that lists its files. The diff shows
  the selected file's newest snapshot, Revert brings a deleted file back in a tab to save, Enter
  shows the file's own snapshots and Backspace comes back.
- Recent Projects: Shift+Delete forgets the selected project. Its row goes at once and the
  palette stays open; the project itself is not touched, and opening it again lists it again.
  The current project is never listed, so it cannot be forgotten.

### Changed

- The default theme is `auto` (the Omarchy palette, else GitHub Dark) instead of Darcula; set
  `[ui] theme = "darcula"` to keep Darcula.
- Dialogs are wide enough to show their whole title.
- Minimum supported Rust version is now 1.90 (was 1.88). tree-sitter 0.27 already required
  1.90, so 1.88 never built; hover Markdown parsing no longer uses `if let` match guards.
- An invalid `theme.toml` now leaves the chosen theme in place instead of falling back to
  Darcula. Git log graph lanes take their colors from the theme.
- Go to File, Go to Symbol and Search Everywhere filter very large lists (10000 files or
  symbols and up) off the main thread, so typing stays responsive near the 200000-file cap.
  The previous results stay on screen until the new ones arrive, and Enter right after typing
  still opens the best match for the full query. The log warns about the file index cap only
  when a tree has more than 200000 files, not exactly that many.
- Local history keys a file by its real path, so a file and a symlink to it (or a path through
  a symlinked folder, such as a project opened through a symlink) share one history instead of
  two. The Local History window still shows the path you opened. A deleted file stays listed
  under the path it was opened with. Snapshots stored by an earlier build under a symlinked path
  are merged into the file's history when jetl starts.
- Local history stores snapshots compressed (zlib), so about three to four times as much
  source fits in the store; `max_total_mb` counts the compressed size on disk. Snapshots stored
  by an earlier build stay readable and are pruned as before.
- Local history merges consecutive autosaves of a file: an autosave replaces the file's last
  snapshot when that is an autosave whose run began less than 5 minutes ago, so idle autosave
  no longer floods the list. Saves and snapshots taken before git operations, reloads and
  deletes are never merged and end a run.
- Local history snapshots the modified and untracked files of a worktree before Force remove
  in the Worktrees window deletes it ("Before git worktree remove --force"), as it already did
  before git operations that rewrite the open project.
- Local history follows renames made in the Project tree: a renamed file, or every file under a
  renamed folder, keeps its snapshots under the new name, below a "Renamed from …" row. Save As
  starts a new history whose first snapshot names the file it came from. Renames made outside
  jetl, by git or a shell, are not followed yet.

### Removed

- `editor.cjk_ambiguous_wide`, which was reserved and had no effect. Configs that still set it
  load as before (unknown keys are ignored).

### Fixed

- A reformat still running when its file is renamed or moved in the Project tree no longer lands
  on the moved tab; a save waiting for it writes the text as it was.
- The hint shown in an editor without tabs wraps onto centred lines in a narrow pane instead of
  being cut at the right edge.
- A dialog with many buttons is wide enough for all of them.
- With 256 colors (`ui.colors = "256"`, or no true color detected) the Terminal window no longer
  passes RGB colors through: they are drawn as the nearest palette colors, and the shell no
  longer gets `COLORTERM=truecolor` (a change of `ui.colors` applies to the next shell).
- Plain (F11) bookmarks of a file are kept when its tab closes, like numbered ones: they come
  back when the file opens again, are listed in Shift+F11 as "(closed)", and are saved with the
  session.
- With the kitty keyboard protocol, Ctrl+7 in the editor jumps to numbered bookmark 7 instead of
  toggling a line comment. In legacy terminals and tmux, where Ctrl+/ and Ctrl+7 send the same
  key, it is read as Ctrl+/ everywhere, so a `ctrl-7` binding in `keymap.toml` needs the kitty
  protocol.
- When the config files cannot be watched (for example the inotify limit is reached), a warning
  now says that config changes apply at the next start, instead of hot reload silently not
  happening.
- Crash recovery dumps of projects that are never opened again no longer stay forever: dumps
  older than 30 days are removed when jetl starts (the opened project's own dumps are still
  offered).
- When jetl stops on a terminal error (a failed redraw) instead of a panic, unsaved buffers are
  still written as a crash recovery dump and offered when the project opens again.
- When jetl stops on a terminal error, it now also cleans up as a normal quit does: the session
  is saved, a running task and the Terminal shell are stopped with everything they started, and
  language servers are shut down.
- In a narrow Git window the diff header (the file name and what it compares) is cut with `…`
  before the `[Unified]` and `Collapse` toggles instead of running under them. In the Log and
  Stash tabs a long header no longer hides the toggles.
- Renaming or moving an open file in the Project tree (or a directory with open files in it)
  now sets each tab up for its new path, as Save As does: renaming `a.txt` to `a.rs` gives Rust
  highlighting and the Rust language server, and the `.editorconfig` settings and soft wrap of
  the new path apply. What the new path does not change stays as it was: a language, indent or
  soft wrap picked by hand, folds, carets, unsaved edits and undo history.
- Vertical tab, form feed, NEL (U+0085) and the Unicode line and paragraph separators (U+2028,
  U+2029) no longer start a new line in the editor: lines are broken only at `\n`, `\r\n` and
  `\r`, as language servers, git, compilers and find in files count them. Line numbers, git
  gutter and blame marks, diagnostics, go to definition and LSP edits in such files now land on
  the right line, and `didChange` no longer desyncs the server. The characters are shown inline
  as dim escapes (`^K`, `^L`, `\u{85}`, `\u{2028}`, `\u{2029}`), and the file is saved byte for
  byte as before. Positions remembered in a session for such a file may be a few lines off once.
- Language servers that turn on features after they start (dynamic registration) now get
  them used: formatting, rename, context actions, completion (with its trigger characters),
  go to definition, find usages, documentation, file structure and commands registered for
  the file's language or path work, and stop when the server unregisters them. jetl now tells
  servers it accepts such registrations for these features.

## [0.1.0] - 2026-10-03

First release.

### Editor

- Tabbed editor over a rope buffer with undo grouping, smart Home, word motions, duplicate,
  delete, move and join lines, toggle case and delete word forward.
- Tree-sitter syntax highlighting with incremental reparsing for Rust, JavaScript, TypeScript,
  TSX, Python, JSON, TOML, Bash, Markdown, C#, YAML, HTML, CSS, SCSS, XML, Go, C, C++, Java, PHP,
  Lua and Dockerfile, each behind a `lang-*` cargo feature. Language detection by extension,
  file name, shebang and modeline. Files above 2 MiB open without highlighting.
- Bracket matching and jump, auto-closed brackets and quotes, language-aware indent on Enter and
  dedent on closers, indent and unindent of a selection, line and block comment toggle, expand
  and shrink selection by syntax node, and highlighting of the word under the caret.
- Per-buffer indentation from `.editorconfig` or detection; line ending, encoding, indent and
  language segments in the status bar.
- Atomic save with optional trailing whitespace trimming and final newline; autosave on focus
  loss or after an idle pause; format on save through an external formatter per language.
- Back/forward caret navigation and bookmarks.
- Open files reload when changed on disk, and saving over an outside change asks first.
- Find and replace in the file, go to line.
- Pinned tabs, tab reorder and a tab limit that closes the least recently used clean, unpinned
  tab.

### Project tree and navigation

- Project tree with new, rename, delete and copy path, a right-click context menu, speed search,
  and hidden and ignored file toggles.
- Filesystem watcher that refreshes the tree, git state and open files; focus-gain refresh as a
  fallback.
- Palette with Files, Symbols, Actions, Search Everywhere, Recent Files, Branches and Recent
  Projects modes.
- Symbol search and a Structure tool window from tree-sitter tags.
- `jetl PATH:LINE:COL` opens a file at a position, rooted at its git repository.
- Sessions per project root restore tabs, pins, carets, bookmarks, tool window layout and
  expanded tree folders.

### Search

- Find in files and replace in files in the Find tool window, with next and previous result
  navigation.

### Git

- Git tool window with Commit, Log, Stash and Console tabs.
- Stage, unstage and discard files or single changes; rename detection.
- Commit, amend, per-repository commit message history, push (with remote choice for `-u`) and
  pull (fast-forward only, rebase or merge).
- Diff view with intra-line change marks, syntax highlighting, folding of unchanged lines and
  side-by-side or unified layout.
- Gutter marks against HEAD, revert of the change at the caret, next and previous change, and a
  blame column.
- Log with its own graph, filters by branch, text, author and path, file history, and commit
  actions: checkout, new branch, cherry-pick, revert and tags.
- Branches popup to check out, merge, rebase, rename and delete branches.
- Worktrees tool window to create, switch, remove and prune worktrees.
- Network and worktree operations run through the `git` CLI; ssh never prompts over the TUI.

### Terminal and Run

- Terminal tool window: a PTY shell with vt100 emulation and scrollback.
- Run tool window: tasks from `config.toml` or detected from project files, problem matchers with
  click-to-jump, rerun and stop.

### UI and configuration

- JetBrains-style default keymap with fallbacks for terminals without the kitty keyboard
  protocol; `jetl --dump-keymap` prints it.
- `config.toml`, `keymap.toml` and `theme.toml` under `$XDG_CONFIG_HOME/jetl/`; built-in Darcula
  theme with color overrides.
- Mouse support, toasts, confirm, input and choice dialogs, and an Event Log tool window.
- Zen mode, keyboard resize of tool windows, paste from the system clipboard (`wl-paste`,
  `xclip`, `xsel`) and copy over OSC 52.
- A panic hook restores the terminal; logs go to `$XDG_STATE_HOME/jetl/jetl.log`.

### Known limitations

- No LSP support yet (planned for Phase 10).
- No split editor panes, multiple carets, column selection, code folding or word wrap (planned
  for Phase 11).
- No 3-pane conflict resolver; conflicted files show as `U` and are resolved in the editor.

[Unreleased]: https://bitbucket.org/BrilllianD/jetl-ide/branches/compare/HEAD..v0.20.0
[0.20.0]: https://bitbucket.org/BrilllianD/jetl-ide/src/v0.20.0/
[0.19.0]: https://bitbucket.org/BrilllianD/jetl-ide/src/v0.19.0/
[0.18.0]: https://bitbucket.org/BrilllianD/jetl-ide/src/v0.18.0/
[0.17.0]: https://bitbucket.org/BrilllianD/jetl-ide/src/v0.17.0/
[0.16.0]: https://bitbucket.org/BrilllianD/jetl-ide/src/v0.16.0/
[0.15.0]: https://bitbucket.org/BrilllianD/jetl-ide/src/v0.15.0/
[0.14.0]: https://bitbucket.org/BrilllianD/jetl-ide/src/v0.14.0/
[0.13.0]: https://bitbucket.org/BrilllianD/jetl-ide/src/v0.13.0/
[0.12.0]: https://bitbucket.org/BrilllianD/jetl-ide/src/v0.12.0/
[0.11.0]: https://bitbucket.org/BrilllianD/jetl-ide/src/v0.11.0/
[0.10.0]: https://bitbucket.org/BrilllianD/jetl-ide/src/v0.10.0/
[0.9.0]: https://bitbucket.org/BrilllianD/jetl-ide/src/v0.9.0/
[0.8.0]: https://bitbucket.org/BrilllianD/jetl-ide/src/v0.8.0/
[0.7.0]: https://bitbucket.org/BrilllianD/jetl-ide/src/v0.7.0/
[0.6.0]: https://bitbucket.org/BrilllianD/jetl-ide/src/v0.6.0/
[0.5.0]: https://bitbucket.org/BrilllianD/jetl-ide/src/v0.5.0/
[0.4.0]: https://bitbucket.org/BrilllianD/jetl-ide/src/v0.4.0/
[0.3.0]: https://bitbucket.org/BrilllianD/jetl-ide/src/v0.3.0/
[0.2.0]: https://bitbucket.org/BrilllianD/jetl-ide/src/v0.2.0/
[0.1.0]: https://bitbucket.org/BrilllianD/jetl-ide/src/v0.1.0/
