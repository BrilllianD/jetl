//! The `git` command line, for network, branch switching, log/show and
//! worktree operations, clean work-tree content for diffs, and smudged blobs for the editor gutter. Never prompts: no controlling terminal, ssh in batch
//! mode, no editor (and no sequence editor of the user's), no `GPG_TTY` (a gpg passphrase prompt cannot target
//! jetl's terminal), stdin closed; after a timeout, or when the call is dropped, its whole process group (hooks, ssh) is ended. Git's messages are
//! in the C locale (`LC_MESSAGES=C`), so they are the English ones jetl
//! parses; the charset of hooks and helpers stays the user's.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use anyhow::{Result, anyhow};

use crate::util::proc::{GroupGuard, end_group, new_session};

use super::model::{CommitDetails, CommitFile, LogCommit, LogFilter, LogRev};

pub const TIMEOUT: Duration = Duration::from_secs(120);

/// Field separator in `--format` strings.
pub const SEP: char = '\x1f';

#[derive(Debug, Clone)]
pub struct CliOutput {
    pub ok: bool,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

impl CliOutput {
    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    /// stdout followed by stderr, trimmed, for the console.
    pub fn combined(&self) -> String {
        let mut s = self.stdout_text().trim_end().to_string();
        let err = self.stderr.trim_end();
        if !err.is_empty() {
            if !s.is_empty() {
                s.push('\n');
            }
            s.push_str(err);
        }
        s
    }
}

/// Run `git <args>` in `root`. Errors only when git cannot be started or
/// times out; a non-zero exit is reported through `CliOutput::ok`.
pub async fn git(root: &Path, args: &[String]) -> Result<CliOutput> {
    git_with_input(root, args, None).await
}

/// Blocking [`git`] for callers without an async context (spawn_blocking
/// threads, headless `--query`). Runs on its own thread with its own
/// current-thread runtime, so it is safe to call from inside a runtime.
pub fn git_blocking(root: &Path, args: &[String]) -> Result<CliOutput> {
    std::thread::scope(|s| {
        s.spawn(|| {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
            rt.block_on(git(root, args))
        })
        .join()
        .unwrap_or_else(|_| Err(anyhow::anyhow!("git runner panicked")))
    })
}

/// [`git`] with `input` on stdin (a patch for `git apply`).
pub async fn git_with_input(root: &Path, args: &[String], input: Option<Vec<u8>>) -> Result<CliOutput> {
    let ssh = if is_network(args) { ssh_command(root).await } else { None };
    let mut cmd = tokio::process::Command::new("git");
    prepare_command(&mut cmd, root, args, input.is_some());
    if let Some(ssh) = ssh {
        cmd.env("GIT_SSH_COMMAND", ssh);
    }
    run_command(cmd, args, input).await
}

/// Arguments, working directory, environment and stdio of every git child
/// (see the module doc). `piped_stdin` is true when the caller writes input.
pub(crate) fn prepare_command(cmd: &mut tokio::process::Command, root: &Path, args: &[String], piped_stdin: bool) {
    cmd.args(["-c", "core.quotepath=off", "-c", "color.ui=never"])
        .args(args)
        .current_dir(root)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_EDITOR", "true")
        // A sequence editor of the user's beats `-c sequence.editor`, and the
        // interactive rebase needs its own.
        .env_remove("GIT_SEQUENCE_EDITOR")
        // gpg would hand jetl's terminal to the agent's pinentry, which draws over the TUI.
        .env_remove("GPG_TTY")
        .env("GIT_PAGER", "cat")
        .stdin(if piped_stdin { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(test)]
    apply_test_env(cmd.as_std_mut());
    // git's messages are parsed (`CONFLICT`, `has no upstream branch`,
    // `not fully merged`), so they must be the untranslated ones. Only
    // LC_MESSAGES is set: hooks, credential helpers, gpg and ssh keep the
    // user's charset.
    let (set, remove_lc_all) = locale_env(std::env::var_os("LC_ALL").as_deref());
    for (k, v) in set {
        cmd.env(k, v);
    }
    if remove_lc_all {
        cmd.env_remove("LC_ALL");
    }
    // A new session has no controlling terminal, so nothing git or ssh runs
    // can open /dev/tty to prompt over the TUI or wait for an answer.
    new_session(cmd);
}

/// Environment of every git child under `cargo test`: neither the developer's
/// global config nor the system one is read.
#[cfg(test)]
pub(crate) const TEST_GIT_ENV: [(&str, &str); 2] = [("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_CONFIG_NOSYSTEM", "1")];

/// Variables removed from every git child under `cargo test`. A `cargo test`
/// started from a git hook or a worktree inherits them, and git would then act
/// on the parent repository or with the parent's identity.
#[cfg(test)]
pub(crate) const TEST_GIT_ENV_REMOVE: [&str; 17] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_PREFIX",
    "GIT_NAMESPACE",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_AUTHOR_NAME",
    "GIT_AUTHOR_EMAIL",
    "GIT_AUTHOR_DATE",
    "GIT_COMMITTER_NAME",
    "GIT_COMMITTER_EMAIL",
    "GIT_COMMITTER_DATE",
    "GIT_TEMPLATE_DIR",
];

/// Set [`TEST_GIT_ENV`] and remove [`TEST_GIT_ENV_REMOVE`]. Call it before any
/// caller-supplied env, which then overrides it.
#[cfg(test)]
fn apply_test_env(cmd: &mut std::process::Command) {
    cmd.envs(TEST_GIT_ENV);
    for name in TEST_GIT_ENV_REMOVE {
        cmd.env_remove(name);
    }
}

/// A `git` command for tests that spawn git themselves, with [`TEST_GIT_ENV`]
/// set and [`TEST_GIT_ENV_REMOVE`] removed.
#[cfg(test)]
pub(crate) fn test_git() -> std::process::Command {
    let mut cmd = std::process::Command::new("git");
    apply_test_env(&mut cmd);
    cmd
}

#[cfg(test)]
pub(crate) mod testing {
    /// Run git in `dir` under the test environment, asserting success; returns trimmed stdout.
    pub(crate) fn git(dir: &std::path::Path, args: &[&str]) -> String {
        let out = super::test_git().args(args).current_dir(dir).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }
}

/// Spawn a command made by [`prepare_command`], write `input`, wait with the timeout.
pub(crate) async fn run_command(cmd: tokio::process::Command, args: &[String], input: Option<Vec<u8>>) -> Result<CliOutput> {
    run_command_within(cmd, args, input, TIMEOUT).await
}

async fn run_command_within(
    mut cmd: tokio::process::Command,
    args: &[String],
    input: Option<Vec<u8>>,
    limit: Duration,
) -> Result<CliOutput> {
    use tokio::io::AsyncWriteExt;
    let mut child = cmd.spawn().map_err(|e| anyhow!("cannot run git: {e}"))?;
    let pid = child.id();
    let mut group = GroupGuard::new(pid);
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let work = async {
        // Written beside the reads so a large input cannot stall against a full
        // stdout pipe. BrokenPipe means git exited without reading it all: its
        // status and stderr are the answer then. Dropping stdin ends the input.
        let feed = async {
            if let (Some(input), Some(mut stdin)) = (input, stdin) {
                match stdin.write_all(&input).await {
                    Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => return Err(e),
                    _ => {}
                }
            }
            Ok(())
        };
        let (fed, status, out, err) = tokio::join!(feed, child.wait(), read_pipe(stdout), read_pipe(stderr));
        fed?;
        Ok::<_, std::io::Error>(CliOutput { ok: status?.success(), stdout: out?, stderr: String::from_utf8_lossy(&err?).into_owned() })
    };
    // Bound first: matching on the `.await` would keep `work`'s borrow of `child` alive in the arms.
    let result = tokio::time::timeout(limit, work).await;
    match result {
        Ok(out) => {
            group.disarm();
            Ok(out?)
        }
        Err(_) => {
            if let Some(pid) = pid {
                end_group(pid, &mut child).await;
            }
            group.disarm();
            Err(anyhow!("git {} timed out after {} s", args.join(" "), limit.as_secs()))
        }
    }
}

async fn read_pipe<R: tokio::io::AsyncRead + Unpin>(pipe: Option<R>) -> std::io::Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let mut buf = Vec::new();
    if let Some(mut pipe) = pipe {
        pipe.read_to_end(&mut buf).await?;
    }
    Ok(buf)
}

/// Locale variables for the git child: the ones to set, and whether to remove
/// `LC_ALL` (it overrides `LC_MESSAGES`, so a non-empty one moves to
/// `LC_CTYPE` and the user's charset stays).
fn locale_env(lc_all: Option<&OsStr>) -> (Vec<(&'static str, OsString)>, bool) {
    let mut set = vec![("LC_MESSAGES", OsString::from("C"))];
    match lc_all {
        Some(v) if !v.is_empty() => {
            set.push(("LC_CTYPE", v.to_owned()));
            (set, true)
        }
        _ => (set, false),
    }
}

/// Subcommands that may reach a remote over ssh.
fn is_network(args: &[String]) -> bool {
    args.iter()
        .find(|a| !a.starts_with('-'))
        .is_some_and(|a| matches!(a.as_str(), "fetch" | "pull" | "push" | "ls-remote" | "clone" | "remote" | "submodule"))
}

/// `GIT_SSH_COMMAND` for network commands: the user's ssh command with
/// `-o BatchMode=yes`, so a passphrase or host key question fails at once
/// instead of waiting. Leaves a plain `GIT_SSH` program alone.
async fn ssh_command(root: &Path) -> Option<String> {
    let env = |k| std::env::var(k).ok().filter(|v: &String| !v.trim().is_empty());
    let (env_cmd, env_ssh) = (env("GIT_SSH_COMMAND"), env("GIT_SSH"));
    let config = if env_cmd.is_none() && env_ssh.is_none() {
        let out = ssh_config_probe(root).output().await.ok()?;
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|s| !s.is_empty())
    } else {
        None
    };
    batch_ssh_command(env_cmd.as_deref(), env_ssh.as_deref(), config.as_deref())
}

/// `git config --get core.sshCommand` in `root`.
fn ssh_config_probe(root: &Path) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("git");
    cmd.args(["config", "--get", "core.sshCommand"]).current_dir(root).stdin(Stdio::null());
    #[cfg(test)]
    apply_test_env(cmd.as_std_mut());
    cmd
}

fn batch_ssh_command(env_cmd: Option<&str>, env_ssh: Option<&str>, config: Option<&str>) -> Option<String> {
    let base = match (env_cmd, env_ssh) {
        (Some(c), _) => c,
        (None, Some(_)) => return None,
        (None, None) => config.unwrap_or("ssh"),
    };
    Some(format!("{base} -o BatchMode=yes"))
}

/// [`git`] with `env` set on the child after [`prepare_command`], so it
/// overrides inherited values. For commands that never reach a network.
pub(crate) async fn git_with_env(root: &Path, args: &[String], env: &[(&str, &OsStr)]) -> Result<CliOutput> {
    let mut cmd = tokio::process::Command::new("git");
    prepare_command(&mut cmd, root, args, false);
    cmd.envs(env.iter().copied());
    run_command(cmd, args, None).await
}

/// Like [`git`], but a non-zero exit becomes an error carrying stderr.
pub async fn git_ok(root: &Path, args: &[String]) -> Result<CliOutput> {
    let out = git(root, args).await?;
    exit_ok(out, args)
}

fn exit_ok(out: CliOutput, args: &[String]) -> Result<CliOutput> {
    if out.ok {
        Ok(out)
    } else {
        let msg = out.stderr.trim();
        Err(anyhow!("{}", if msg.is_empty() { format!("git {} failed", args.join(" ")) } else { msg.to_string() }))
    }
}

/// A private temp object directory, removed on drop.
struct ScratchObjects(PathBuf);

impl Drop for ScratchObjects {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static SCRATCH_N: AtomicU64 = AtomicU64::new(0);

/// A new `jetl-clean-<pid>-<n>` directory under `base`, created exclusively
/// (mode 0700 on unix). A directory that already exists is never reused: the
/// next number is tried, at most 8 times.
fn scratch_objects(base: &Path) -> Result<ScratchObjects> {
    for _ in 0..8 {
        let path = base.join(format!("jetl-clean-{}-{}", std::process::id(), SCRATCH_N.fetch_add(1, Ordering::SeqCst)));
        #[cfg(unix)]
        let made = {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().mode(0o700).create(&path)
        };
        #[cfg(not(unix))]
        let made = std::fs::create_dir(&path);
        match made {
            Ok(()) => return Ok(ScratchObjects(path)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(anyhow!("{}: {e}", path.display())),
        }
    }
    Err(anyhow!("cannot make a private temp directory under {}", base.display()))
}

/// One entry of `GIT_ALTERNATE_OBJECT_DIRECTORIES`: the path as is, or
/// C-quoted when it holds `:` (the separator) or starts with `"`.
fn alternate_entry(objects: &Path) -> OsString {
    match objects.to_str() {
        Some(text) if text.contains(':') || text.starts_with('"') => {
            OsString::from(format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\"")))
        }
        _ => objects.as_os_str().to_owned(),
    }
}

/// What a cached clean result depends on: a stat of the file, of every
/// `.gitattributes` from the top down to its directory, and of the common
/// git dir's `info/attributes` and `config`.
#[derive(Clone, PartialEq)]
struct CleanKey {
    top: PathBuf,
    rel: String,
    stats: Vec<Option<FileStat>>,
}

#[derive(Clone, PartialEq)]
struct FileStat {
    len: u64,
    mtime: Option<SystemTime>,
    #[cfg(unix)]
    ctime: (i64, i64),
    #[cfg(unix)]
    ino: u64,
}

/// `follow`: stat the target of a symlink (the work file, which git reads
/// through the link) instead of the link itself.
fn file_stat(path: &Path, follow: bool) -> Option<FileStat> {
    let meta = if follow { std::fs::metadata(path) } else { std::fs::symlink_metadata(path) }.ok()?;
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    Some(FileStat {
        len: meta.len(),
        mtime: meta.modified().ok(),
        #[cfg(unix)]
        ctime: (meta.ctime(), meta.ctime_nsec()),
        #[cfg(unix)]
        ino: meta.ino(),
    })
}

fn clean_key(top: &Path, rel: &str, objects: &Path) -> CleanKey {
    let mut stats = vec![file_stat(&top.join(rel), true)];
    let mut dir = top.to_path_buf();
    stats.push(file_stat(&dir.join(".gitattributes"), false));
    if let Some(parent) = Path::new(rel).parent() {
        for part in parent.components() {
            dir.push(part);
            stats.push(file_stat(&dir.join(".gitattributes"), false));
        }
    }
    if let Some(git_dir) = objects.parent() {
        stats.push(file_stat(&git_dir.join("info/attributes"), false));
        stats.push(file_stat(&git_dir.join("config"), false));
    }
    CleanKey { top: top.to_path_buf(), rel: rel.to_string(), stats }
}

/// The largest result kept by [`clean_file`]'s cache.
const CLEAN_CACHE_MAX: usize = 4 << 20;

/// A file changed less than this long ago is never cached: timestamps are
/// coarse, so a rewrite within one tick with the same size would match.
const CLEAN_SETTLE: Duration = Duration::from_secs(2);

type CleanCache = Mutex<Option<(CleanKey, Vec<u8>)>>;

static CLEAN_CACHE: CleanCache = Mutex::new(None);

/// The bytes git would store for `top/rel` (`rel` relative to the work tree's
/// top): the work file through the clean filters (`text`/`eol`/`ident`
/// attributes, `core.autocrlf`, `filter.<name>.clean` drivers).
///
/// Git has no command that prints cleaned content, so this runs
/// `hash-object -w` and reads the blob back with `cat-file`. The object is
/// written into a fresh private temp dir (`GIT_OBJECT_DIRECTORY`) with the
/// repository's store `objects` as the alternate, so nothing is added to the
/// repository and the temp dir is removed on every way out. Only when the
/// cleaned blob already exists in `objects` does git write there: it
/// refreshes that object's (or pack's) mtime instead of adding a file.
///
/// One file is cached, keyed on stats of the file, the `.gitattributes`
/// chain and the repository's `info/attributes` and `config`; a file changed
/// in the last 2 s or a result over 4 MiB is not cached. Blind spots: the
/// global and system config and `core.attributesFile` are not in the key.
pub async fn clean_file(top: &Path, rel: &str, objects: &Path) -> Result<Vec<u8>> {
    clean_file_in(&std::env::temp_dir(), &CLEAN_CACHE, top, rel, objects).await
}

async fn clean_file_in(base: &Path, cache: &CleanCache, top: &Path, rel: &str, objects: &Path) -> Result<Vec<u8>> {
    let key = clean_key(top, rel, objects);
    {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((k, bytes)) = guard.as_ref()
            && *k == key
        {
            return Ok(bytes.clone());
        }
    }
    let scratch = scratch_objects(base)?;
    let alternate = alternate_entry(objects);
    let env: [(&str, &OsStr); 2] =
        [("GIT_OBJECT_DIRECTORY", scratch.0.as_os_str()), ("GIT_ALTERNATE_OBJECT_DIRECTORIES", alternate.as_os_str())];
    let hash = args(&["-c", "core.safecrlf=false", "hash-object", "-w", "--", rel]);
    let out = exit_ok(git_with_env(top, &hash, &env).await?, &hash)?;
    let id = out.stdout_text().trim().to_string();
    let cat = args(&["cat-file", "blob", &id]);
    let bytes = exit_ok(git_with_env(top, &cat, &env).await?, &cat)?.stdout;
    let settled = key.stats[0]
        .as_ref()
        .and_then(|s| s.mtime)
        .is_some_and(|m| SystemTime::now().duration_since(m).is_ok_and(|age| age > CLEAN_SETTLE));
    if settled && bytes.len() <= CLEAN_CACHE_MAX {
        *cache.lock().unwrap_or_else(|e| e.into_inner()) = Some((key, bytes.clone()));
    }
    Ok(bytes)
}

/// The bytes git would check out for `spec` (`HEAD:<rel>` or `:<rel>`, `rel` relative to the
/// work-tree top): `git cat-file --filters`, so `eol`, `autocrlf`, `ident` and smudge drivers
/// apply. `spec` must start with `HEAD:` or `:` (never `-`, so it cannot be read as an option).
/// `GIT_LFS_SKIP_SMUDGE=1` makes git-lfs give the pointer instead of downloading. Writes no
/// object. Costs one git process, two when the object is missing (`Ok(None)`); a failing
/// required driver is an `Err` with git's stderr. The gutter calls it at most 4 at a time.
pub async fn smudged_blob(top: &Path, spec: &str) -> Result<Option<Vec<u8>>> {
    let a = args(&["cat-file", "--filters", spec]);
    let env: [(&str, &OsStr); 1] = [("GIT_LFS_SKIP_SMUDGE", OsStr::new("1"))];
    let out = git_with_env(top, &a, &env).await?;
    if out.ok {
        return Ok(Some(out.stdout));
    }
    let probe = args(&["cat-file", "-e", spec]);
    if !git_with_env(top, &probe, &env).await?.ok {
        return Ok(None);
    }
    exit_ok(out, &a).map(|o| Some(o.stdout))
}

/// `git stash pop` or `apply` of the stash whose commit is `oid` (looked
/// up in `git stash list` just before, so a list that changed since it was
/// shown cannot hit another entry; a stash push or drop that runs between
/// the lookup and the pop can still shift the index, as stash operations
/// are not serialised). A stash that conflicts with HEAD is applied with conflict
/// stages and markers, like a merge stop (pop keeps the entry then);
/// local changes in the way make git refuse and change nothing. Returns
/// whether git succeeded and the console text: a short line on success,
/// git's output otherwise.
pub async fn stash_apply(root: &Path, oid: &str, pop: bool) -> Result<(bool, String)> {
    let list = git_ok(root, &args(&["stash", "list", "--format=%H"])).await?;
    let text = list.stdout_text();
    let i = text.lines().position(|l| l.trim() == oid).ok_or_else(|| anyhow!("That stash no longer exists; the list changed"))?;
    let verb = if pop { "pop" } else { "apply" };
    let out = git(root, &["stash".into(), verb.into(), format!("stash@{{{i}}}")]).await?;
    if out.ok {
        let done = if pop { "Popped" } else { "Applied" };
        Ok((true, format!("{done} stash@{{{i}}}")))
    } else {
        Ok((false, out.combined()))
    }
}

pub fn args(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

/// `git push` with the options of the Push dialog: the branch first
/// (with `--force-with-lease` when asked; never a plain force), then all
/// tags (`git push --tags` alone pushes only tags).
pub fn push_steps(force_lease: bool, tags: bool) -> Vec<Vec<String>> {
    let mut first = args(&["push"]);
    if force_lease {
        first.push("--force-with-lease".into());
    }
    let mut steps = vec![first];
    if tags {
        steps.push(args(&["push", "--tags"]));
    }
    steps
}

/// `git stash push --include-untracked`, with `-m <message>` when the trimmed message is not empty.
pub fn stash_push_args(message: &str) -> Vec<String> {
    let mut v = args(&["stash", "push", "--include-untracked"]);
    let m = message.trim();
    if !m.is_empty() {
        v.push("-m".into());
        v.push(m.into());
    }
    v
}

/// `git commit` (or `--amend`) of the index with the message on stdin: `-F -`
/// means no editor, `--cleanup=verbatim` stores the bytes as given, and
/// `--allow-empty` lets an amend reword a commit whose tree is unchanged.
pub fn commit_args(amend: bool) -> Vec<String> {
    let mut v = args(&["commit"]);
    if amend {
        v.push("--amend".into());
        v.push("--allow-empty".into());
    }
    v.extend(args(&["--cleanup=verbatim", "-F", "-"]));
    v
}

/// Commit (or amend) the index with `text` on stdin through `git commit`:
/// hooks run, signing follows the config, no editor or terminal, 120 s, the
/// whole process group ended on a timeout. Returns `(ok, output)`: the short
/// id of the new HEAD, or git's combined output when it failed.
pub async fn commit(root: &Path, text: String, amend: bool) -> (bool, String) {
    match git_with_input(root, &commit_args(amend), Some(text.into_bytes())).await {
        Err(e) => (false, format!("{e:#}")),
        Ok(out) if !out.ok => (false, out.combined()),
        Ok(_) => match git_ok(root, &args(&["rev-parse", "--verify", "HEAD"])).await {
            Ok(head) => (true, head.stdout_text().trim().chars().take(8).collect()),
            Err(e) => (false, format!("{e:#}")),
        },
    }
}

/// `git apply` of a patch on stdin: to the index (`cached`) or the work
/// tree, forwards or reversed.
pub fn apply_args(cached: bool, reverse: bool) -> Vec<String> {
    let mut v = args(&["apply", "--whitespace=nowarn"]);
    if cached {
        v.push("--cached".into());
    }
    if reverse {
        v.push("--reverse".into());
    }
    v.push("-".into());
    v
}

/// `git add -A` of paths given top-relative: `:(top,literal)` pathspecs work from a
/// subdirectory root and take `*`, `:` and a leading `-` literally. A deletion is recorded.
pub fn add_args(rels: &[String]) -> Vec<String> {
    let mut v = args(&["add", "-A", "--"]);
    v.extend(rels.iter().map(|rel| format!(":(top,literal){rel}")));
    v
}

/// `git add -A` of the whole work tree.
pub fn add_all_args() -> Vec<String> {
    args(&["add", "-A"])
}

/// Whether a patch on stdin takes out of the work tree cleanly (changes nothing).
pub fn apply_check_reverse_args() -> Vec<String> {
    args(&["apply", "--check", "--reverse", "--whitespace=nowarn", "-"])
}

/// The `a/` and `b/` path prefixes the shelf reads back, whatever the user's
/// `diff.mnemonicPrefix` or `diff.noprefix` say.
fn prefix_args() -> Vec<String> {
    args(&["--src-prefix=a/", "--dst-prefix=b/"])
}

/// `git diff` of `paths` against HEAD as a patch `git apply` can replay
/// (full blob ids, binary files, renames detected).
pub fn shelf_diff_args(paths: &[String]) -> Vec<String> {
    let mut v = args(&["diff", "-M", "--full-index", "--binary", "--no-color", "--no-ext-diff", "--no-textconv", "--submodule=short"]);
    v.extend(prefix_args());
    v.extend(args(&["HEAD", "--"]));
    v.extend(paths.iter().map(|p| format!(":(literal){p}")));
    v
}

/// The patch that adds the untracked file `rel` (exit status 1 means "differs").
pub fn untracked_diff_args(rel: &str) -> Vec<String> {
    let mut v =
        args(&["diff", "--no-index", "--full-index", "--binary", "--no-color", "--no-ext-diff", "--no-textconv", "--submodule=short"]);
    v.extend(prefix_args());
    v.extend(args(&["--", "/dev/null"]));
    v.push(rel.to_string());
    v
}

/// `git apply` of a shelf patch from stdin: plain, or `--3way` (which stages
/// what it merges), optionally only the files matching the glob `include`.
pub fn unshelve_args(three_way: bool, include: Option<&str>) -> Vec<String> {
    let mut v = args(&["apply", "--whitespace=nowarn"]);
    if three_way {
        v.push("--3way".into());
    }
    if let Some(glob) = include {
        v.push(format!("--include={glob}"));
    }
    v.push("-".into());
    v
}

/// Arguments for one page of the log. The graph is drawn from the parents
/// (`git::graph`); `--parents` rewrites them past commits a path filter
/// leaves out, and `--date-order` lists no parent before its children.
/// A branch filter of `All` (or the default with `all`) walks branches,
/// remote branches, tags and HEAD, not `--all`: that would add `refs/stash`
/// and other refs such as yman's `refs/yman/*`. `--ignore-missing` lets an
/// unborn HEAD (fresh `git init`, `checkout --orphan`) drop out instead of
/// failing the whole log with `bad revision 'HEAD'`.
pub fn log_args(skip: usize, count: usize, all: bool, filter: &LogFilter) -> Vec<String> {
    let mut v = args(&["log", "--parents", "--date-order", "--no-color"]);
    v.push(format!("-n{count}"));
    if skip > 0 {
        v.push(format!("--skip={skip}"));
    }
    if !filter.text.is_empty() || !filter.author.is_empty() {
        // Plain substrings, any case.
        v.extend(args(&["--regexp-ignore-case", "--fixed-strings"]));
    }
    if !filter.text.is_empty() {
        v.push(format!("--grep={}", filter.text));
    }
    if !filter.author.is_empty() {
        v.push(format!("--author={}", filter.author));
    }
    v.push("--format=%H%x1f%P%x1f%h%x1f%an%x1f%ar%x1f%D%x1f%s".into());
    const REFS: [&str; 5] = ["--ignore-missing", "--branches", "--remotes", "--tags", "HEAD"];
    match &filter.rev {
        LogRev::Rev(rev) => v.push(rev.clone()),
        LogRev::All => v.extend(args(&REFS)),
        LogRev::Default if all => v.extend(args(&REFS)),
        LogRev::Default | LogRev::Head => {}
    }
    v.push("--".into());
    if !filter.path.is_empty() {
        v.push(filter.path.clone());
    }
    v
}

/// Parse `git log` output made with [`log_args`]: one commit per line,
/// fields separated by `\x1f`.
pub fn parse_log(text: &str) -> Vec<LogCommit> {
    text.lines()
        .filter(|l| l.contains(SEP))
        .map(|line| {
            let mut f = line.splitn(7, SEP);
            let mut next = || f.next().unwrap_or("").to_string();
            let sha = next();
            let parents = next().split_whitespace().map(str::to_string).collect();
            LogCommit { sha, parents, short: next(), author: next(), date: next(), refs: next(), subject: next() }
        })
        .collect()
}

/// Parse `git diff-tree --name-status` lines (`M\tpath`, `R100\told\tnew`).
pub fn parse_name_status(text: &str) -> Vec<CommitFile> {
    text.lines()
        .filter_map(|l| {
            let mut parts = l.split('\t');
            let status = parts.next()?.chars().next()?;
            let path = parts.next_back()?.to_string();
            let old = parts.next().filter(|_| matches!(status, 'R' | 'C')).map(str::to_string);
            Some(CommitFile { status, path, old })
        })
        .collect()
}

/// Message and changed files of one commit (merges against their first
/// parent, matching the `sha^` side of the file diff).
pub async fn commit_details(root: &Path, sha: &str) -> Result<CommitDetails> {
    let body = git_ok(root, &args(&["show", "-s", "--format=%B", sha])).await?.stdout_text();
    let files =
        git_ok(root, &args(&["diff-tree", "--no-commit-id", "--name-status", "-r", "-M", "--root", "--diff-merges=first-parent", sha]))
            .await?
            .stdout_text();
    Ok(CommitDetails { sha: sha.to_string(), body: body.trim_end().to_string(), files: parse_name_status(&files) })
}

/// `git show <rev>:<path>`, or nothing when the path is absent there.
pub async fn show_file(root: &Path, rev: &str, rel: &str) -> Result<Vec<u8>> {
    let out = git(root, &[String::from("show"), format!("{rev}:{rel}")]).await?;
    Ok(if out.ok { out.stdout } else { Vec::new() })
}

/// The id of the empty tree.
async fn empty_tree(root: &Path) -> Result<String> {
    let out = git_with_input(root, &args(&["hash-object", "-t", "tree", "--stdin"]), Some(Vec::new())).await?;
    if !out.ok {
        return Err(anyhow!("{}", out.stderr.trim()));
    }
    Ok(out.stdout_text().trim().to_string())
}

/// The union of the files `spans` change (see `model::union_files`), each
/// with the key of its combined diff.
pub async fn spans_files(root: &Path, spans: &[super::model::DiffSpan]) -> Result<Vec<(CommitFile, super::model::DiffKey)>> {
    let mut empty: Option<String> = None;
    let mut per_span = Vec::new();
    for span in spans {
        let base = match &span.base {
            Some(b) => b.clone(),
            None => match &empty {
                Some(e) => e.clone(),
                None => {
                    let e = empty_tree(root).await?;
                    empty = Some(e.clone());
                    e
                }
            },
        };
        let out = git_ok(root, &args(&["diff", "--no-color", "--no-ext-diff", "--name-status", "-M", &base, &span.top, "--"])).await?;
        per_span.push(parse_name_status(&out.stdout_text()));
    }
    Ok(super::model::union_files(spans, &per_span))
}

/// The combined diff text of `spans`: per span its header, then `git diff`
/// of base..top (the empty tree for a root commit), spans separated by an
/// empty line.
pub async fn commits_diff(root: &Path, spans: &[super::model::DiffSpan]) -> Result<String> {
    let mut empty: Option<String> = None;
    let mut parts = Vec::new();
    for span in spans {
        let base = match &span.base {
            Some(b) => b.clone(),
            None => match &empty {
                Some(e) => e.clone(),
                None => {
                    let e = empty_tree(root).await?;
                    empty = Some(e.clone());
                    e
                }
            },
        };
        let out = git_ok(root, &args(&["diff", "--no-color", "--no-ext-diff", "--no-textconv", "-M", &base, &span.top, "--"])).await?;
        let diff = out.stdout_text();
        let body = if diff.is_empty() { "(no changes)\n".to_string() } else { diff };
        parts.push(format!("{}\n{body}", span.header));
    }
    Ok(parts.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn git_blocking_runs_inside_a_runtime() {
        let out = git_blocking(&std::env::temp_dir(), &args(&["--version"])).unwrap();
        assert!(out.ok);
        assert!(out.stdout_text().starts_with("git version"), "{}", out.stdout_text());
    }

    #[test]
    fn add_argument_lists() {
        assert_eq!(add_args(&["-x.txt".into(), "a b".into()]), args(&["add", "-A", "--", ":(top,literal)-x.txt", ":(top,literal)a b"]));
        assert_eq!(add_all_args(), args(&["add", "-A"]));
    }

    #[test]
    fn shelf_argument_lists() {
        let diff = shelf_diff_args(&["a b.txt".into(), "c.txt".into()]);
        assert_eq!(
            diff,
            args(&[
                "diff",
                "-M",
                "--full-index",
                "--binary",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--submodule=short",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "HEAD",
                "--",
                ":(literal)a b.txt",
                ":(literal)c.txt"
            ])
        );
        let untracked = untracked_diff_args("n.txt");
        assert_eq!(untracked.iter().rev().take(3).rev().cloned().collect::<Vec<_>>(), args(&["--", "/dev/null", "n.txt"]));
        assert!(untracked.starts_with(&args(&["diff", "--no-index", "--full-index", "--binary"])));
        assert_eq!(unshelve_args(false, None), args(&["apply", "--whitespace=nowarn", "-"]));
        assert_eq!(unshelve_args(true, Some("a\\*.txt")), args(&["apply", "--whitespace=nowarn", "--3way", "--include=a\\*.txt", "-"]));
    }

    #[test]
    fn push_steps_lease_only() {
        assert_eq!(push_steps(false, false), vec![args(&["push"])]);
        assert_eq!(push_steps(true, false), vec![args(&["push", "--force-with-lease"])]);
        assert_eq!(push_steps(true, true), vec![args(&["push", "--force-with-lease"]), args(&["push", "--tags"])]);
        for lease in [false, true] {
            for tags in [false, true] {
                for a in push_steps(lease, tags).iter().flatten() {
                    assert!(a != "--force" && a != "-f" && !a.starts_with('+'), "{a}");
                }
            }
        }
    }

    #[test]
    fn stash_push_args_with_and_without_message() {
        assert_eq!(stash_push_args("  "), args(&["stash", "push", "--include-untracked"]));
        assert_eq!(stash_push_args(" wip "), args(&["stash", "push", "--include-untracked", "-m", "wip"]));
    }

    #[test]
    fn commit_args_never_put_the_message_in_argv() {
        assert_eq!(commit_args(false), args(&["commit", "--cleanup=verbatim", "-F", "-"]));
        assert_eq!(commit_args(true), args(&["commit", "--amend", "--allow-empty", "--cleanup=verbatim", "-F", "-"]));
    }

    #[tokio::test]
    async fn sequence_editor_is_never_inherited() {
        let mut cmd = tokio::process::Command::from(test_git());
        cmd.env("GIT_SEQUENCE_EDITOR", "false");
        let a = args(&["-c", "alias.se=!printf '%s' \"${GIT_SEQUENCE_EDITOR-unset}\"", "se"]);
        prepare_command(&mut cmd, &std::env::temp_dir(), &a, false);
        assert!(cmd.as_std().get_envs().any(|(k, v)| k == "GIT_SEQUENCE_EDITOR" && v.is_none()));
        let out = run_command(cmd, &a, None).await.unwrap();
        assert!(out.ok, "{}", out.stderr);
        assert_eq!(out.stdout_text(), "unset");
    }

    #[tokio::test]
    async fn gpg_tty_is_never_inherited() {
        let mut cmd = tokio::process::Command::from(test_git());
        cmd.env("GPG_TTY", "/dev/pts/99");
        cmd.env("DISPLAY", ":7");
        let a = args(&["-c", "alias.tty=!printf '%s %s' \"${GPG_TTY-unset}\" \"${DISPLAY-unset}\"", "tty"]);
        prepare_command(&mut cmd, &std::env::temp_dir(), &a, false);
        assert!(cmd.as_std().get_envs().any(|(k, v)| k == "GPG_TTY" && v.is_none()));
        let out = run_command(cmd, &a, None).await.unwrap();
        assert!(out.ok, "{}", out.stderr);
        assert_eq!(out.stdout_text(), "unset :7");
    }

    #[cfg(target_os = "linux")]
    fn read_pid(path: &Path) -> u32 {
        std::fs::read_to_string(path).unwrap().trim().parse().unwrap()
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn timeout_ends_the_whole_process_group() {
        let dir = std::env::temp_dir().join(format!("jetl-cli-pg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.display();
        let script = format!("!echo $$ > '{d}/sh'; sleep 30 & echo $! > '{d}/sleep'; wait");
        let a = args(&["-c", &format!("alias.hang={script}"), "hang"]);
        let mut cmd = tokio::process::Command::from(test_git());
        prepare_command(&mut cmd, &dir, &a, false);
        let err = run_command_within(cmd, &a, None, Duration::from_secs(3)).await.unwrap_err();
        assert!(err.to_string().contains("timed out after 3 s"), "{err}");
        let (sh, sleep) = (read_pid(&dir.join("sh")), read_pid(&dir.join("sleep")));
        assert!(crate::util::process_gone(sh).await, "sh {sh} lives on");
        assert!(crate::util::process_gone(sleep).await, "sleep {sleep} lives on");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn dropped_call_ends_the_whole_process_group() {
        let dir = std::env::temp_dir().join(format!("jetl-cli-pg-drop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.display();
        let script = format!("!echo $$ > '{d}/sh'; sleep 30 & echo $! > '{d}/sleep'; wait");
        let a = args(&["-c", &format!("alias.hang={script}"), "hang"]);
        let mut cmd = tokio::process::Command::from(test_git());
        prepare_command(&mut cmd, &dir, &a, false);
        // Boxed, not `tokio::pin!`: dropping a pinned reference would not drop the future.
        let mut fut = Box::pin(run_command_within(cmd, &a, None, Duration::from_secs(60)));
        let started = std::time::Instant::now();
        loop {
            tokio::select! {
                _ = &mut fut => panic!("the call completed"),
                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
            if std::fs::read_to_string(dir.join("sleep")).is_ok_and(|s| !s.trim().is_empty()) {
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(10), "the hook never started");
        }
        let (sh, sleep) = (read_pid(&dir.join("sh")), read_pid(&dir.join("sleep")));
        drop(fut);
        assert!(crate::util::process_gone(sh).await, "sh {sh} lives on");
        assert!(crate::util::process_gone(sleep).await, "sleep {sleep} lives on");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn exit_before_reading_input_keeps_git_status_and_stderr() {
        let dir = std::env::temp_dir();
        let a = args(&["-c", "alias.quit=!echo quitting >&2; exit 3", "quit"]);
        let mut cmd = tokio::process::Command::from(test_git());
        prepare_command(&mut cmd, &dir, &a, true);
        let out = run_command_within(cmd, &a, Some(vec![b'x'; 1 << 20]), Duration::from_secs(10)).await.unwrap();
        assert!(!out.ok);
        assert!(out.stderr.contains("quitting"), "{}", out.stderr);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn commit_timeout_leaves_no_index_lock() {
        use std::os::unix::fs::PermissionsExt;
        let r = crate::git::repo::tests::TempRepo::new("cli-timeout-lock");
        let dir = r.dir.clone();
        r.write("a.txt", "a\n");
        let git = |a: &[&str]| {
            let out = test_git().arg("-C").arg(&dir).args(a).output().unwrap();
            (out.status.success(), String::from_utf8_lossy(&out.stderr).into_owned())
        };
        assert!(git(&["add", "a.txt"]).0);
        let hooks = dir.join(".git/test-hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let d = dir.display();
        let body = format!("#!/bin/sh\necho $$ > '{d}/hook-pid'; sleep 30 & echo $! > '{d}/sleep-pid'; wait\n");
        std::fs::write(hooks.join("pre-commit"), body).unwrap();
        std::fs::set_permissions(hooks.join("pre-commit"), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(git(&["config", "core.hooksPath", &hooks.display().to_string()]).0);
        let a = args(&["commit", "-q", "-m", "timeout", "--", "a.txt"]);
        let mut cmd = tokio::process::Command::from(test_git());
        prepare_command(&mut cmd, &dir, &a, false);
        assert!(run_command_within(cmd, &a, None, Duration::from_secs(3)).await.is_err());
        assert!(!dir.join(".git/index.lock").exists(), "index.lock left behind");
        let (hook, sleep) = (read_pid(&dir.join("hook-pid")), read_pid(&dir.join("sleep-pid")));
        assert!(crate::util::process_gone(hook).await, "hook {hook} lives on");
        assert!(crate::util::process_gone(sleep).await, "sleep {sleep} lives on");
        assert!(!git(&["rev-parse", "--verify", "HEAD"]).0, "a commit was made");
        assert!(git(&["config", "core.hooksPath", &dir.join(".git/no-hooks").display().to_string()]).0);
        let (ok, err) = git(&["commit", "-q", "-m", "after"]);
        assert!(ok, "{err}");
    }

    #[test]
    fn prepare_command_hides_global_and_system_config() {
        let mut cmd = tokio::process::Command::new("git");
        prepare_command(&mut cmd, &std::env::temp_dir(), &args(&["status"]), false);
        let envs: Vec<_> = cmd.as_std().get_envs().collect();
        assert!(envs.contains(&(OsStr::new("GIT_CONFIG_GLOBAL"), Some(OsStr::new("/dev/null")))), "{envs:?}");
        assert!(envs.contains(&(OsStr::new("GIT_CONFIG_NOSYSTEM"), Some(OsStr::new("1")))), "{envs:?}");
    }

    #[test]
    fn ssh_probe_hides_global_and_system_config() {
        let cmd = ssh_config_probe(&std::env::temp_dir());
        let envs: Vec<_> = cmd.as_std().get_envs().collect();
        assert!(envs.contains(&(OsStr::new("GIT_CONFIG_GLOBAL"), Some(OsStr::new("/dev/null")))), "{envs:?}");
        assert!(envs.contains(&(OsStr::new("GIT_CONFIG_NOSYSTEM"), Some(OsStr::new("1")))), "{envs:?}");
    }

    #[test]
    fn test_git_hides_global_and_system_config() {
        let cmd = test_git();
        let envs: Vec<_> = cmd.get_envs().collect();
        assert!(envs.contains(&(OsStr::new("GIT_CONFIG_GLOBAL"), Some(OsStr::new("/dev/null")))), "{envs:?}");
        assert!(envs.contains(&(OsStr::new("GIT_CONFIG_NOSYSTEM"), Some(OsStr::new("1")))), "{envs:?}");
    }

    #[test]
    fn test_git_removes_the_parent_repo_and_identity_env() {
        let cmd = test_git();
        let envs: Vec<_> = cmd.get_envs().collect();
        for name in TEST_GIT_ENV_REMOVE {
            assert!(envs.contains(&(OsStr::new(name), None)), "{name}: {envs:?}");
        }
    }

    #[test]
    fn prepare_command_removes_the_parent_repo_and_identity_env() {
        let mut cmd = tokio::process::Command::new("git");
        prepare_command(&mut cmd, &std::env::temp_dir(), &args(&["status"]), false);
        let envs: Vec<_> = cmd.as_std().get_envs().collect();
        for name in TEST_GIT_ENV_REMOVE {
            assert!(envs.contains(&(OsStr::new(name), None)), "{name}: {envs:?}");
        }
        cmd.env("GIT_INDEX_FILE", "/x");
        let envs: Vec<_> = cmd.as_std().get_envs().collect();
        assert!(envs.contains(&(OsStr::new("GIT_INDEX_FILE"), Some(OsStr::new("/x")))), "{envs:?}");
    }

    #[tokio::test]
    async fn git_runs_in_the_c_locale() {
        let out = git(&std::env::temp_dir(), &args(&["-c", "alias.lc=!printf '%s|%s' \"$LC_ALL\" \"$LC_MESSAGES\"", "lc"])).await.unwrap();
        assert!(out.ok);
        assert_eq!(out.stdout_text(), "|C");
    }

    #[test]
    fn locale_env_sets_messages_and_moves_lc_all_to_ctype() {
        let c = || ("LC_MESSAGES", OsString::from("C"));
        assert_eq!(locale_env(None), (vec![c()], false));
        assert_eq!(locale_env(Some(OsStr::new(""))), (vec![c()], false));
        assert_eq!(locale_env(Some(OsStr::new("ru_RU.UTF-8"))), (vec![c(), ("LC_CTYPE", OsString::from("ru_RU.UTF-8"))], true));
    }

    #[test]
    fn ssh_runs_in_batch_mode_on_top_of_the_users_command() {
        assert_eq!(batch_ssh_command(None, None, None).as_deref(), Some("ssh -o BatchMode=yes"));
        assert_eq!(batch_ssh_command(None, None, Some("ssh -i ~/.ssh/work")).as_deref(), Some("ssh -i ~/.ssh/work -o BatchMode=yes"));
        assert_eq!(batch_ssh_command(Some("ssh -p 2222"), None, Some("ignored")).as_deref(), Some("ssh -p 2222 -o BatchMode=yes"));
        assert_eq!(batch_ssh_command(None, Some("/usr/bin/plink"), None), None);
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(is_network(&a(&["push", "-u", "origin", "main"])));
        assert!(is_network(&a(&["fetch", "--prune"])));
        assert!(!is_network(&a(&["switch", "-c", "x"])));
        assert!(!is_network(&a(&["log", "--format=%H"])));
    }

    #[test]
    fn parses_commits_with_parents() {
        let text = "aaaa1111\x1fcccc3333 bbbb2222\x1faaaa\x1fAnn\x1f2 hours ago\x1fHEAD -> main, origin/main\x1fMerge branch 'x'\n\
                    bbbb2222\x1fcccc3333\x1fbbbb\x1fBob\x1f3 days ago\x1f\x1fsubject with \t tab\n\
                    cccc3333\x1f\x1fcccc\x1fAnn\x1f1 year ago\x1ftag: v1\x1froot\n";
        let c = parse_log(text);
        assert_eq!(c.len(), 3);
        assert_eq!(
            (c[0].sha.as_str(), c[0].short.as_str(), c[0].author.as_str(), c[0].date.as_str()),
            ("aaaa1111", "aaaa", "Ann", "2 hours ago")
        );
        assert_eq!(c[0].parents, ["cccc3333", "bbbb2222"]);
        assert_eq!(c[0].refs, "HEAD -> main, origin/main");
        assert_eq!(c[0].subject, "Merge branch 'x'");
        assert_eq!(c[1].refs, "");
        assert_eq!(c[1].subject, "subject with \t tab");
        assert!(c[2].parents.is_empty());
        assert_eq!(c[2].refs, "tag: v1");
    }

    #[test]
    fn parses_name_status() {
        let v = parse_name_status("M\tsrc/a.rs\nA\tnew file.txt\nR100\told\tnew\n");
        let f = |status, path: &str, old: Option<&str>| CommitFile { status, path: path.into(), old: old.map(Into::into) };
        assert_eq!(v, vec![f('M', "src/a.rs", None), f('A', "new file.txt", None), f('R', "new", Some("old"))]);
    }

    #[test]
    fn log_args_page() {
        let has_all =
            |a: &[String]| ["--ignore-missing", "--branches", "--remotes", "--tags", "HEAD"].iter().all(|w| a.contains(&w.to_string()));
        let a = log_args(500, 500, false, &LogFilter::default());
        assert!(a.contains(&"--skip=500".to_string()));
        assert!(a.contains(&"-n500".to_string()));
        assert!(!has_all(&a));
        assert_eq!(a.last().map(String::as_str), Some("--"));
        let f = LogFilter { rev: LogRev::Rev("dev".into()), text: "fix".into(), author: "ann".into(), path: "src/a.rs".into() };
        let a = log_args(0, 10, true, &f);
        assert!(!has_all(&a) && !a.contains(&"--branches".to_string()), "a branch replaces the ref set");
        for want in ["--grep=fix", "--author=ann", "--fixed-strings", "dev"] {
            assert!(a.contains(&want.to_string()), "{want} in {a:?}");
        }
        assert_eq!(&a[a.len() - 2..], ["--", "src/a.rs"]);
        assert!(has_all(&log_args(0, 10, true, &LogFilter::default())));
        let all = LogFilter { rev: LogRev::All, ..Default::default() };
        assert!(has_all(&log_args(0, 10, false, &all)));
        let head = LogFilter { rev: LogRev::Head, ..Default::default() };
        assert!(!has_all(&log_args(0, 10, true, &head)));
        assert!(!a.contains(&"--all".to_string()));
    }

    #[tokio::test]
    async fn log_all_leaves_out_stashes() {
        let dir = std::env::temp_dir().join(format!("jetl-log-all-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run = |a: &[&str]| {
            let out = test_git().arg("-C").arg(&dir).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(a).output().unwrap();
            assert!(out.status.success(), "git {a:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        run(&["init", "-q"]);
        crate::git::repo::tests::isolate(&dir);
        for n in ["one", "two"] {
            std::fs::write(dir.join("f.txt"), n).unwrap();
            run(&["add", "f.txt"]);
            run(&["commit", "-qm", n]);
        }
        std::fs::write(dir.join("f.txt"), "three").unwrap();
        run(&["stash", "-q"]);
        let out = git(&dir, &log_args(0, 100, true, &LogFilter::default())).await.unwrap();
        let log = parse_log(&out.stdout_text());
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(log.len(), 2, "{log:?}");
        assert!(log.iter().all(|c| !c.subject.starts_with("WIP on") && !c.subject.starts_with("index on")), "{log:?}");
    }

    #[tokio::test]
    async fn log_all_leaves_out_other_refs() {
        let dir = std::env::temp_dir().join(format!("jetl-log-refs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run = |a: &[&str]| {
            let out = test_git().arg("-C").arg(&dir).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(a).output().unwrap();
            assert!(out.status.success(), "git {a:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        run(&["init", "-q"]);
        crate::git::repo::tests::isolate(&dir);
        for n in ["one", "two"] {
            std::fs::write(dir.join("f.txt"), n).unwrap();
            run(&["add", "f.txt"]);
            run(&["commit", "-qm", n]);
        }
        let tree = run(&["rev-parse", "HEAD^{tree}"]);
        let oid = run(&["commit-tree", &tree, "-m", "yman"]);
        run(&["update-ref", "refs/yman/local", &oid]);
        let oid = run(&["commit-tree", &tree, "-m", "tagged"]);
        run(&["tag", "t", &oid]);
        let out = git(&dir, &log_args(0, 100, true, &LogFilter::default())).await.unwrap();
        let log = parse_log(&out.stdout_text());
        let _ = std::fs::remove_dir_all(&dir);
        let subjects: Vec<&str> = log.iter().map(|c| c.subject.as_str()).collect();
        for want in ["one", "two", "tagged"] {
            assert!(subjects.contains(&want), "{want} in {subjects:?}");
        }
        assert!(!subjects.contains(&"yman"), "{subjects:?}");
    }

    #[tokio::test]
    async fn log_all_survives_an_unborn_head() {
        let dir = std::env::temp_dir().join(format!("jetl-log-unborn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run = |a: &[&str]| {
            let out = test_git().arg("-C").arg(&dir).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(a).output().unwrap();
            assert!(out.status.success(), "git {a:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        run(&["init", "-q"]);
        crate::git::repo::tests::isolate(&dir);
        std::fs::write(dir.join("f.txt"), "one").unwrap();
        run(&["add", "f.txt"]);
        run(&["commit", "-qm", "one"]);
        run(&["checkout", "-q", "--orphan", "other"]);
        let out = git(&dir, &log_args(0, 100, true, &LogFilter::default())).await.unwrap();
        let log = parse_log(&out.stdout_text());
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(log.len(), 1, "{log:?}");
        assert_eq!(log[0].subject, "one");
    }

    #[tokio::test]
    async fn commits_diff_combines_a_chain_and_diffs_a_root_commit() {
        use super::super::model::DiffSpan;
        let dir = std::env::temp_dir().join(format!("jetl-commits-diff-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run = |a: &[&str]| {
            let out = test_git().arg("-C").arg(&dir).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(a).output().unwrap();
            assert!(out.status.success(), "git {a:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        run(&["init", "-q"]);
        crate::git::repo::tests::isolate(&dir);
        let mut shas = Vec::new();
        for n in ["a\n", "b\n"] {
            std::fs::write(dir.join("a.txt"), n).unwrap();
            run(&["add", "a.txt"]);
            run(&["commit", "-qm", "c"]);
            shas.push(run(&["rev-parse", "HEAD"]));
        }
        let span =
            |base: Option<&str>, top: &str, header: &str| DiffSpan { base: base.map(String::from), top: top.into(), header: header.into() };
        let chain = commits_diff(&dir, &[span(None, &shas[1], "== chain")]).await.unwrap();
        let root = commits_diff(&dir, &[span(None, &shas[0], "== root")]).await.unwrap();
        let step = commits_diff(&dir, &[span(Some(&shas[0]), &shas[1], "== step")]).await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(root.starts_with("== root\n") && root.contains("+a"), "{root}");
        assert!(step.contains("+b") && step.contains("-a"), "{step}");
        assert!(chain.contains("+b") && !chain.contains("-a"), "{chain}");
    }

    #[tokio::test]
    async fn spans_files_unions_spans_into_range_keys() {
        use super::super::model::{DiffKey, DiffSpan};
        let dir = std::env::temp_dir().join(format!("jetl-spans-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("dir")).unwrap();
        let run = |a: &[&str]| {
            let out = test_git().arg("-C").arg(&dir).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(a).output().unwrap();
            assert!(out.status.success(), "git {a:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        run(&["init", "-q"]);
        crate::git::repo::tests::isolate(&dir);
        let mut shas = Vec::new();
        for (file, text) in [("a.txt", "a\n"), ("a.txt", "b\n"), ("c.txt", "c\n")] {
            std::fs::write(dir.join(file), text).unwrap();
            if shas.is_empty() {
                std::fs::write(dir.join("dir/b.txt"), "x\n").unwrap();
                run(&["add", "dir/b.txt"]);
            }
            run(&["add", file]);
            run(&["commit", "-qm", "c"]);
            shas.push(run(&["rev-parse", "HEAD"]));
        }
        let span = |base: Option<&str>, top: &str| DiffSpan { base: base.map(String::from), top: top.into(), header: String::new() };
        let gap = spans_files(&dir, &[span(Some(&shas[1]), &shas[2]), span(None, &shas[0])]).await.unwrap();
        let chain = spans_files(&dir, &[span(None, &shas[2])]).await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let paths = |v: &[(CommitFile, DiffKey)]| v.iter().map(|(f, _)| (f.path.clone(), f.status)).collect::<Vec<_>>();
        let want = vec![("a.txt".to_string(), 'A'), ("c.txt".to_string(), 'A'), ("dir/b.txt".to_string(), 'A')];
        assert_eq!(paths(&gap), want);
        assert_eq!(gap[0].1, DiffKey::Range { base: None, top: shas[0].clone(), rel: "a.txt".into(), old: None });
        assert_eq!(paths(&chain), want);
    }

    fn loose_objects(objects: &Path) -> usize {
        std::fs::read_dir(objects)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().len() == 2)
            .map(|e| std::fs::read_dir(e.path()).unwrap().count())
            .sum()
    }

    fn set_local(repo: &crate::git::repo::tests::TempRepo, key: &str, value: &str) {
        let mut cfg = git2::Config::open(&repo.dir.join(".git/config")).unwrap();
        cfg.set_str(key, value).unwrap();
    }

    /// A fresh base dir for scratch dirs, removed on drop.
    struct ScratchBase(PathBuf);

    impl std::ops::Deref for ScratchBase {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for ScratchBase {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn scratch_base(repo: &crate::git::repo::tests::TempRepo) -> ScratchBase {
        let base = repo.dir.with_file_name(format!("{}-base", repo.dir.file_name().unwrap().to_string_lossy()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        ScratchBase(base)
    }

    #[tokio::test]
    async fn clean_file_strips_crlf_and_leaves_no_object() {
        let repo = crate::git::repo::tests::TempRepo::new("clean-crlf");
        repo.write(".gitattributes", "*.txt text=auto eol=crlf\n");
        repo.write("a.txt", "one\r\ntwo\r\n");
        let git = |args: &[&str]| {
            let out = test_git().args(args).current_dir(&repo.dir).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["add", "."]);
        git(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "c"]);
        let objects = repo.dir.join(".git/objects");
        let before = loose_objects(&objects);
        let base = scratch_base(&repo);
        let cache = Mutex::new(None);
        let got = clean_file_in(&base, &cache, &repo.dir, "a.txt", &objects).await.unwrap();
        assert_eq!(got, b"one\ntwo\n");
        assert_eq!(loose_objects(&objects), before);
        assert_eq!(std::fs::read_dir(&*base).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn smudged_blob_converts_eol_and_runs_a_driver() {
        let repo = crate::git::repo::tests::TempRepo::new("smudge");
        repo.write(".gitattributes", "*.txt text eol=crlf\n*.up filter=up\n*.bad filter=bad\n");
        set_local(&repo, "filter.up.smudge", "tr a-z A-Z");
        set_local(&repo, "filter.up.clean", "cat");
        set_local(&repo, "filter.bad.clean", "cat");
        repo.write("a.txt", "one\ntwo\n");
        repo.write("b.md", "plain\r\nx\n");
        repo.write("c.up", "low\n");
        repo.write("d.bad", "x\n");
        let git = |args: &[&str]| {
            let out = test_git().args(args).current_dir(&repo.dir).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["add", "."]);
        git(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "c"]);
        set_local(&repo, "filter.bad.smudge", "false");
        set_local(&repo, "filter.bad.required", "true");
        let top = &repo.dir;
        assert_eq!(smudged_blob(top, "HEAD:a.txt").await.unwrap().as_deref(), Some(&b"one\r\ntwo\r\n"[..]));
        assert_eq!(smudged_blob(top, ":a.txt").await.unwrap().as_deref(), Some(&b"one\r\ntwo\r\n"[..]));
        assert_eq!(smudged_blob(top, "HEAD:b.md").await.unwrap().as_deref(), Some(&b"plain\r\nx\n"[..]));
        assert_eq!(smudged_blob(top, "HEAD:c.up").await.unwrap().as_deref(), Some(&b"LOW\n"[..]));
        assert_eq!(smudged_blob(top, "HEAD:none.txt").await.unwrap(), None);
        assert!(smudged_blob(top, "HEAD:d.bad").await.is_err());
        let _ = std::fs::remove_dir_all(&repo.dir);
    }

    #[tokio::test]
    async fn clean_file_runs_a_driver_and_cleans_up_on_error() {
        let repo = crate::git::repo::tests::TempRepo::new("clean-driver");
        set_local(&repo, "filter.up.clean", "tr a-z A-Z");
        set_local(&repo, "filter.bad.clean", "false");
        set_local(&repo, "filter.bad.required", "true");
        repo.write(".gitattributes", "*.txt filter=up\n*.bin filter=bad\n");
        repo.write("a.txt", "hello\n");
        repo.write("-x.txt", "dash\n");
        repo.write("b.bin", "bin\n");
        let objects = repo.dir.join(".git/objects");
        let base = scratch_base(&repo);
        let cache = Mutex::new(None);
        assert_eq!(clean_file_in(&base, &cache, &repo.dir, "a.txt", &objects).await.unwrap(), b"HELLO\n");
        assert_eq!(clean_file_in(&base, &cache, &repo.dir, "-x.txt", &objects).await.unwrap(), b"DASH\n");
        let err = clean_file_in(&base, &cache, &repo.dir, "b.bin", &objects).await.unwrap_err();
        assert!(err.to_string().contains("clean filter"), "{err}");
        assert_eq!(std::fs::read_dir(&*base).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn clean_file_caches_a_settled_file() {
        let repo = crate::git::repo::tests::TempRepo::new("clean-cache");
        let base = scratch_base(&repo);
        let log = base.with_file_name(format!("{}-log", base.file_name().unwrap().to_string_lossy()));
        let _ = std::fs::remove_file(&log);
        set_local(&repo, "filter.count.clean", &format!("echo x >> {}; cat", log.display()));
        repo.write(".gitattributes", "*.txt filter=count\n");
        repo.write("a.txt", "one\n");
        let lines = || std::fs::read_to_string(&log).unwrap_or_default().lines().count();
        let objects = repo.dir.join(".git/objects");
        let cache = Mutex::new(None);
        let hour_ago = std::time::SystemTime::now() - Duration::from_secs(3600);
        let settle = |rel: &str| {
            std::fs::File::options().write(true).open(repo.dir.join(rel)).unwrap().set_modified(hour_ago).unwrap();
        };
        settle("a.txt");
        settle(".gitattributes");
        assert_eq!(clean_file_in(&base, &cache, &repo.dir, "a.txt", &objects).await.unwrap(), b"one\n");
        assert_eq!(clean_file_in(&base, &cache, &repo.dir, "a.txt", &objects).await.unwrap(), b"one\n");
        assert_eq!(lines(), 1);
        repo.write("a.txt", "two\n");
        assert_eq!(clean_file_in(&base, &cache, &repo.dir, "a.txt", &objects).await.unwrap(), b"two\n");
        assert_eq!(lines(), 2);
        // A file changed just now is never cached.
        clean_file_in(&base, &cache, &repo.dir, "a.txt", &objects).await.unwrap();
        clean_file_in(&base, &cache, &repo.dir, "a.txt", &objects).await.unwrap();
        assert_eq!(lines(), 4);
        let _ = std::fs::remove_file(&log);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn clean_file_follows_a_symlinked_work_file() {
        let repo = crate::git::repo::tests::TempRepo::new("clean-symlink");
        let base = scratch_base(&repo);
        repo.write("target.txt", "one\n");
        std::os::unix::fs::symlink("target.txt", repo.dir.join("a.txt")).unwrap();
        let hour_ago = std::time::SystemTime::now() - Duration::from_secs(3600);
        let settle = |rel: &str| {
            std::fs::File::options().write(true).open(repo.dir.join(rel)).unwrap().set_modified(hour_ago).unwrap();
        };
        let settle_link = || {
            let st = std::process::Command::new("touch").args(["-h", "-d", "1 hour ago", "a.txt"]).current_dir(&repo.dir).status().unwrap();
            assert!(st.success());
        };
        settle("target.txt");
        settle_link();
        let objects = repo.dir.join(".git/objects");
        let cache = Mutex::new(None);
        assert_eq!(clean_file_in(&base, &cache, &repo.dir, "a.txt", &objects).await.unwrap(), b"one\n");
        repo.write("target.txt", "three\n");
        settle("target.txt");
        assert_eq!(clean_file_in(&base, &cache, &repo.dir, "a.txt", &objects).await.unwrap(), b"three\n");
    }

    #[test]
    fn alternate_entry_quotes_a_colon() {
        assert_eq!(alternate_entry(Path::new("a:b/objects")), OsString::from("\"a:b/objects\""));
        assert_eq!(alternate_entry(Path::new("/x/y/objects")), OsString::from("/x/y/objects"));
    }
}
