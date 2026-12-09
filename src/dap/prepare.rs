//! A debug start's preparation, run on `spawn_blocking`: reads the project, picks configuration and adapter, resolves the launch; and the launch checks gdb needs.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::config::{
    DebugBlock, DebugConfig, LaunchVars, PICK_PROCESS, Prepared, StartRequest, choose_adapter, default_block, load_debug_blocks,
    needs_artifact, process_env, resolve_build, resolve_launch,
};
use super::{launch_json, one_line, procs};
use crate::run::caret::RustTest;
use crate::run::{Origin, RunTask, load_tasks};
use crate::util::fs::expand_tilde;

/// A Debug Test at Caret start: what `prepare` debugs instead of choosing a configuration. `block` is
/// `test_block(&test)`; tests may swap its build.
pub(crate) struct TestStart {
    pub(crate) task: RunTask,
    pub(crate) block: DebugBlock,
    pub(crate) test: RustTest,
}

pub(crate) struct Job {
    pub(crate) root: PathBuf,
    pub(crate) debug: DebugConfig,
    pub(crate) tasks: Vec<RunTask>,
    pub(crate) blocks: BTreeMap<String, DebugBlock>,
    pub(crate) selected: Option<String>,
    pub(crate) language: Option<String>,
    pub(crate) file: Option<String>,
    pub(crate) test: Option<TestStart>,
}

/// The working directory of a launch: `cwd` from the configuration, taken from `root` when relative.
pub(crate) fn launch_cwd(launch: &Value, root: &Path) -> PathBuf {
    launch["cwd"].as_str().map_or_else(|| root.to_path_buf(), |c| root.join(expand_tilde(c)))
}

/// Reads the project files, picks the configuration and the adapter, and resolves the launch arguments.
pub(crate) fn prepare(job: Job) -> Result<Prepared, String> {
    let (tasks, blocks);
    let (task, block, test) = match job.test {
        // A test start reads no configuration: a broken `.jetl/run.toml` is not its business.
        Some(TestStart { task, block, test }) => (task, block, Some(test)),
        None => {
            let (mut t, tasks_error) = load_tasks(&job.root, &job.tasks);
            let (b, blocks_error) = load_debug_blocks(&job.root, &job.blocks);
            let imported = launch_json::load(&job.root, &|k| std::env::var(k).ok());
            launch_json::append_tasks(&mut t, &imported.entries);
            (tasks, blocks) = (t, b);
            // `load_debug_blocks` is the only reporter of a bad block: Run does not show it.
            if let Some(e) = blocks_error.or(tasks_error) {
                return Err(e);
            }
            // A launch.json entry takes its block from the import alone; the `[debug.*]` tables never apply to it.
            let block_of = |t: &RunTask| -> Result<Option<DebugBlock>, String> {
                if t.origin == Origin::LaunchJson {
                    return launch_json::block_for(&imported, &t.name).transpose();
                }
                Ok(blocks.get(&t.name).cloned().or_else(|| default_block(t)))
            };
            let written = |t: &RunTask| -> Option<DebugBlock> {
                if t.origin == Origin::LaunchJson {
                    return launch_json::block_for(&imported, &t.name).and_then(Result::ok);
                }
                blocks.get(&t.name).cloned()
            };
            let (task, block) = match &job.selected {
                Some(name) => {
                    let task =
                        tasks.iter().find(|t| &t.name == name).ok_or_else(|| format!("Run configuration '{name}' no longer exists"))?;
                    let block = block_of(task)?
                        .ok_or_else(|| format!("Configuration '{name}' has no [debug.\"{name}\"] table in .jetl/run.toml"))?;
                    (task, block)
                }
                // A written block wins over a default, whatever the order of the tasks.
                None => tasks
                    .iter()
                    .find_map(|t| written(t).map(|b| (t, b)))
                    .or_else(|| tasks.iter().find_map(|t| default_block(t).map(|b| (t, b))))
                    .ok_or_else(|| "No debug configuration: add [debug.<name>] to .jetl/run.toml".to_string())?,
            };
            (task.clone(), block, None)
        }
    };
    let task = &task;
    let root = job.root.as_path();
    let adapter =
        choose_adapter(&job.debug, &block, job.language.as_deref(), &|cmd| crate::doctor::resolve(cmd, root, &crate::util::fs::which))?;
    let vars = LaunchVars { workspace_folder: root.to_string_lossy().into_owned(), file: job.file, artifact: None };
    let mut launch = resolve_launch(&adapter, &block, task, &vars, &process_env);
    let build = resolve_build(&block, task, &vars);
    if build.is_none() && needs_artifact(&launch) {
        return Err(format!("Cannot debug '{}': ${{artifact}} needs a build step: add build = [...] to its debug table", task.name));
    }
    check_line_breaks(&task.name, &launch)?;
    let request = block.request;
    let not_started = match request {
        StartRequest::Launch => NOT_STARTED.to_string(),
        StartRequest::Attach => procs::attach_failed_text(launch["pid"].as_i64(), procs::ptrace_scope(Path::new(procs::PTRACE_SCOPE))),
    };
    let pick_process = request == StartRequest::Attach && launch["pid"].as_str() == Some(PICK_PROCESS);
    if pick_process {
        if build.is_some() {
            return Err(format!("Cannot debug '{}': an attach that asks for its process cannot have a build step", task.name));
        }
        if let Some(o) = launch.as_object_mut() {
            o.remove("pid");
        }
    }
    Ok(Prepared { name: task.name.clone(), adapter, launch, build, test, request, not_started, pick_process })
}

/// The adapter Attach to Process uses.
const ATTACH_ADAPTER: &str = "gdb";

pub(crate) struct AttachJob {
    pub(crate) root: PathBuf,
    pub(crate) debug: DebugConfig,
    pub(crate) pid: u32,
}

/// Attach to Process's start: gdb, `{"pid": N}`, no configuration read.
pub(crate) fn prepare_attach(job: AttachJob) -> Result<Prepared, String> {
    let pid = job.pid;
    let comm = procs::comm(Path::new(procs::PROC), pid).ok_or_else(|| format!("Process {pid} has exited"))?;
    let block = DebugBlock { adapter: Some(ATTACH_ADAPTER.into()), request: StartRequest::Attach, ..DebugBlock::default() };
    let root = job.root.as_path();
    let adapter = choose_adapter(&job.debug, &block, None, &|cmd| crate::doctor::resolve(cmd, root, &crate::util::fs::which))?;
    Ok(Prepared {
        name: format!("process {pid} ({})", one_line(&comm)),
        adapter,
        launch: json!({"pid": pid}),
        build: None,
        test: None,
        request: StartRequest::Attach,
        not_started: procs::attach_failed_text(Some(i64::from(pid)), procs::ptrace_scope(Path::new(procs::PTRACE_SCOPE))),
        pick_process: false,
    })
}

/// What a session under gdb 17.2 says when `launch` left no program: it answers `launch` with success and only logs the
/// failure of `cd`, `file` and `run`. gdb 18.1 fails the `launch` instead, so this text is 17.2's; no version check is
/// made, by design (yman 496).
const NOT_STARTED: &str = "The program did not start: check launch.program and launch.cwd";

/// Whether gdb's `cd <cwd>` fails, after which it stays in the root it was spawned in and an absolute `program` runs
/// there with no sign at all. gdb expands a leading `~` itself, so that is left to it.
pub(crate) fn gdb_cd_fails(cwd: &str, root: &Path) -> bool {
    !cwd.starts_with('~') && !root.join(cwd).is_dir()
}

/// gdb runs `cd <cwd>` and `file <program>`, and `gdb.execute` runs each line of a string as a command.
pub(crate) fn check_line_breaks(name: &str, launch: &Value) -> Result<(), String> {
    for (key, what) in [("cwd", "its working directory"), ("program", "its program"), ("target", "its target")] {
        if launch[key].as_str().is_some_and(|v| v.contains(['\n', '\r'])) {
            return Err(format!("Cannot debug '{name}': line break in {what}"));
        }
    }
    Ok(())
}

/// Whether the build words ask Cargo for its JSON stream: `--message-format=json...` or `--message-format json...`.
pub(crate) fn asks_for_json(argv: &[String]) -> bool {
    argv.iter().any(|w| w.starts_with("--message-format=json"))
        || argv.windows(2).any(|w| w[0] == "--message-format" && w[1].starts_with("json"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dap::config::{AdapterOverride, Prepared};

    #[test]
    fn a_launch_cwd_is_taken_from_the_project_root() {
        let root = Path::new("/r");
        assert_eq!(launch_cwd(&json!({"cwd": "build"}), root), PathBuf::from("/r/build"));
        assert_eq!(launch_cwd(&json!({"cwd": "/abs"}), root), PathBuf::from("/abs"));
        assert_eq!(launch_cwd(&json!({}), root), PathBuf::from("/r"));
    }

    #[tokio::test]
    async fn prepare_gives_a_detected_cargo_config_the_default() {
        use crate::run::{Origin, TaskCommand};
        let dir = std::env::temp_dir().join(format!("jetl-test-prepare-cargo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".jetl")).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        std::fs::write(dir.join("Makefile"), "all:\n").unwrap();
        let mut debug = DebugConfig::default();
        let o = AdapterOverride {
            command: Some(vec!["sh".into()]),
            languages: Some(vec!["rust".into()]),
            launch: None,
            transport: None,
            address: None,
        };
        debug.adapters.insert("fake".into(), o);
        let job = |selected: Option<&str>, blocks: BTreeMap<String, DebugBlock>, tasks: Vec<RunTask>| Job {
            root: dir.clone(),
            debug: debug.clone(),
            tasks,
            blocks,
            selected: selected.map(String::from),
            language: None,
            file: None,
            test: None,
        };
        let argv = |p: &Prepared| p.build.as_ref().map(|b| b.argv.join(" "));
        let none = prepare(job(None, BTreeMap::new(), Vec::new())).unwrap();
        assert_eq!(none.name, "cargo build");
        assert_eq!(argv(&none).as_deref(), Some("cargo build --message-format=json"));
        assert_eq!(none.launch["program"], "${artifact}");
        assert_eq!(none.build.as_ref().unwrap().cwd, dir);
        let test = prepare(job(Some("cargo test"), BTreeMap::new(), Vec::new())).unwrap();
        assert_eq!(argv(&test).as_deref(), Some("cargo test --no-run --message-format=json"));
        let run = prepare(job(Some("cargo run"), BTreeMap::new(), Vec::new())).unwrap();
        assert_eq!(argv(&run).as_deref(), Some("cargo build --message-format=json"));
        // A written block wins, whatever the order of the tasks.
        let written = DebugBlock {
            adapter: Some("fake".into()),
            language: Some("rust".into()),
            build: None,
            launch: json!({"program": "/p/mine"}),
            ..DebugBlock::default()
        };
        let blocks = BTreeMap::from([("cargo run".to_string(), written)]);
        let wins = prepare(job(None, blocks.clone(), Vec::new())).unwrap();
        assert_eq!((wins.name.as_str(), wins.launch["program"].as_str(), argv(&wins)), ("cargo run", Some("/p/mine"), None));
        let selected = prepare(job(Some("cargo run"), blocks, Vec::new())).unwrap();
        assert_eq!(argv(&selected), None);
        // Neither a task that is not Cargo nor a written Cargo task has a default.
        let make = prepare(job(Some("make"), BTreeMap::new(), Vec::new())).unwrap_err();
        assert_eq!(make, "Configuration 'make' has no [debug.\"make\"] table in .jetl/run.toml");
        let task = RunTask {
            name: "cargo build".into(),
            command: TaskCommand::Argv(vec!["cargo".into(), "build".into()]),
            cwd: None,
            env: BTreeMap::new(),
            args: Vec::new(),
            matcher: None,
            origin: Origin::Config,
        };
        let configured = prepare(job(Some("cargo build"), BTreeMap::new(), vec![task])).unwrap_err();
        assert_eq!(configured, "Configuration 'cargo build' has no [debug.\"cargo build\"] table in .jetl/run.toml");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_gone_process_is_not_attached() {
        let job = AttachJob { root: PathBuf::from("/"), debug: DebugConfig::default(), pid: u32::MAX };
        assert_eq!(prepare_attach(job).unwrap_err(), format!("Process {} has exited", u32::MAX));
    }
}
