//! The Run window's state: the running job and its process group, the last task, the picker's task list. The `impl App` glue is `app/run.rs`.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::run::RunTask;
#[cfg(test)]
use crate::run::process;
use crate::run::process::RunGate;
use crate::util::proc::kill_group;
use crate::util::seq::Applied;

/// The bytes a run got on stdin. They may hold secrets (request headers), so `Debug` prints the length only.
#[derive(Clone, Default)]
pub(crate) struct StdinBytes(pub(crate) Vec<u8>);

impl std::fmt::Debug for StdinBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "StdinBytes({} bytes)", self.0.len())
    }
}

impl From<Vec<u8>> for StdinBytes {
    fn from(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }
}

#[derive(Debug, Default)]
pub struct RunState {
    /// Runs started so far; output of any but the current one is dropped.
    pub(crate) seq: u64,
    pub(crate) job: Option<Job>,
    /// What `run.rerun` starts.
    pub(crate) last: Option<RunTask>,
    /// The bytes `last` got on stdin; Rerun sends them again.
    pub(crate) last_input: Option<StdinBytes>,
    /// Run id of the SCIP build (`run.build_scip_index` or its Rerun); only its clean exit reloads the index.
    pub(crate) scip_run: Option<u64>,
    /// `last` is the SCIP build, so Rerun marks its run.
    pub(crate) last_is_scip: bool,
    /// The picker's tasks from the last load, and the loads' order.
    pub(crate) tasks: Vec<RunTask>,
    pub(crate) tasks_requested: u64,
    pub(crate) tasks_seq: Applied,
    /// The Run window's selected configuration, by name: the last one
    /// picked, kept in the session.
    pub(crate) selected: Option<String>,
    /// A task list has arrived for this root.
    pub(crate) tasks_loaded: bool,
    /// `run.run_selected` waits for the list.
    pub(crate) run_selected_pending: bool,
    /// The dropdown waits for the list: its anchor.
    pub(crate) menu_pending: Option<(u16, u16)>,
    /// The launch.json warnings of the last list; only new ones are toasted.
    pub(crate) launch_warned: Vec<String>,
}

#[derive(Debug)]
pub(crate) struct Job {
    pub(crate) run: u64,
    pub(crate) name: String,
    /// The process group; 0 once its leader was reaped.
    pub(crate) pid: Arc<AtomicU32>,
    pub(crate) task: tokio::task::AbortHandle,
    /// The gauge over the output lines on their way to the panel; `run_output` gives their charge back.
    pub(crate) gate: Arc<RunGate>,
    /// `run.stop` killed it.
    pub(crate) stopped: bool,
}

impl Job {
    pub(crate) fn kill(&self) {
        kill_group(self.pid.load(Ordering::SeqCst));
    }
}

impl RunState {
    pub fn running(&self) -> bool {
        self.job.is_some()
    }

    pub(crate) fn current_id(&self) -> Option<u64> {
        self.job.as_ref().map(|j| j.run)
    }

    /// A loaded task list without the background load, for tests that draw.
    #[cfg(test)]
    pub(crate) fn set_loaded_tasks(&mut self, tasks: Vec<RunTask>) {
        self.tasks = tasks;
        self.tasks_loaded = true;
    }

    /// The running task's name.
    pub fn running_name(&self) -> Option<&str> {
        self.job.as_ref().map(|j| j.name.as_str())
    }

    /// A running job without a process (pid 0, so kill does nothing), for
    /// tests of the running state. Needs a tokio runtime.
    #[cfg(test)]
    pub(crate) fn fake_running(&mut self, name: &str) {
        self.seq += 1;
        let task = tokio::spawn(std::future::pending::<()>()).abort_handle();
        self.job = Some(Job {
            run: self.seq,
            name: name.to_string(),
            pid: Arc::new(AtomicU32::new(0)),
            task,
            gate: Arc::new(RunGate::new(process::MAX_QUEUED)),
            stopped: false,
        });
    }

    /// `run.stop` was pressed on the running job (the exit may not have arrived).
    #[cfg(test)]
    pub(crate) fn stop_requested(&self) -> bool {
        self.job.as_ref().is_some_and(|j| j.stopped)
    }

    /// The running task's process group id, if any.
    #[cfg(test)]
    pub fn pid(&self) -> Option<u32> {
        self.job.as_ref().map(|j| j.pid.load(Ordering::SeqCst)).filter(|p| *p != 0)
    }

    /// Kill the running task's process group and forget it: its remaining
    /// output and exit are dropped (quit, root switch, a new run).
    pub(crate) fn kill(&mut self) {
        if let Some(job) = self.job.take() {
            job.kill();
            job.task.abort();
        }
    }
}

impl Drop for RunState {
    fn drop(&mut self) {
        self.kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::field_reassign_with_default)] // RunState has a Drop impl: struct update syntax cannot move out of it
    fn run_state_debug_never_prints_the_input() {
        let input = b"Authorization: Bearer s3cr3t".to_vec();
        let mut run = RunState::default();
        run.last_input = Some(input.into());
        let shown = format!("{run:?}");
        assert!(!shown.contains("s3cr3t"), "the stored input leaked as text: {shown}");
        assert!(!shown.contains("115, 51, 99"), "the stored input leaked as a byte list: {shown}");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[allow(clippy::field_reassign_with_default)] // RunState has a Drop impl: struct update syntax cannot move out of it
    async fn dropping_the_state_kills_the_whole_group() {
        use std::process::Stdio;
        use tokio::io::AsyncBufReadExt;

        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", "sleep 30 & echo $!; wait"]).stdout(Stdio::piped());
        crate::util::proc::new_session(&mut cmd);
        let mut child = cmd.spawn().expect("spawn sh");
        let leader = child.id().expect("leader pid");
        let mut lines = tokio::io::BufReader::new(child.stdout.take().expect("piped stdout")).lines();
        let line =
            tokio::time::timeout(std::time::Duration::from_secs(10), lines.next_line()).await.expect("sh printed no pid within 10 s");
        let grandchild: u32 = line.expect("read").expect("a pid line").trim().parse().expect("numeric pid");
        // Running, not a zombie: the state field follows the `)` that closes the command name.
        let alive = |pid: u32| {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|stat| stat.rsplit_once(") ").and_then(|(_, rest)| rest.chars().next()))
                .is_some_and(|state| state != 'Z')
        };
        assert!(alive(grandchild) && alive(leader), "the group runs before the state is dropped");

        let mut run = RunState::default();
        run.job = Some(Job {
            run: 1,
            name: "t".into(),
            pid: Arc::new(AtomicU32::new(leader)),
            task: tokio::spawn(std::future::pending::<()>()).abort_handle(),
            gate: Arc::new(RunGate::new(process::MAX_QUEUED)),
            stopped: false,
        });
        drop(run);

        assert!(crate::util::process_gone(grandchild).await, "the grandchild still runs after the state was dropped");
        assert!(crate::util::process_gone(leader).await, "the group leader still runs after the state was dropped");
    }
}
