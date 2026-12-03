//! Process groups of the children jetl spawns to run tool or user code. A child is started through [`new_session`]
//! (or [`new_session_with`]), so it leads its own group and has no controlling terminal; whatever owns its `Child`
//! also owns a [`GroupGuard`] (or calls [`end_group`]), so dropping, cancelling or timing out the owner ends the
//! whole group (hooks, helpers and their background children), not only the leader.

use std::time::Duration;

/// How long a child gets to exit after SIGTERM before its group is SIGKILLed.
pub const KILL_GRACE: Duration = Duration::from_secs(2);

/// Make `cmd` lead its own session: `kill_on_drop`, and on unix a `setsid` before exec, so the child's pid is also
/// its group id and nothing it runs can open `/dev/tty`.
pub fn new_session(cmd: &mut tokio::process::Command) {
    new_session_with(cmd, || Ok(()));
}

/// [`new_session`], then `extra` runs in the child between `fork` and `exec`, after `setsid`. `extra` must be
/// async-signal-safe: no allocation, no locks, no memory shared with the parent.
pub fn new_session_with<F>(cmd: &mut tokio::process::Command, extra: F)
where
    F: FnMut() -> std::io::Result<()> + Send + Sync + 'static,
{
    cmd.kill_on_drop(true);
    #[cfg(unix)]
    {
        let mut extra = extra;
        // SAFETY: setsid is async-signal-safe and touches no memory of the parent; `extra` is the caller's
        // async-signal-safe closure.
        unsafe {
            cmd.pre_exec(move || {
                libc::setsid();
                extra()
            });
        }
    }
    #[cfg(not(unix))]
    let _ = extra;
}

/// Send SIGKILL to the process group that `pid` leads. A `pid` of 0, or one that does not fit `pid_t`, is no
/// process: nothing is sent. Does nothing off unix.
pub fn kill_group(pid: u32) {
    #[cfg(unix)]
    if let Ok(pid) = libc::pid_t::try_from(pid)
        && pid > 0
    {
        // SAFETY: killpg takes plain integers.
        unsafe {
            libc::killpg(pid, libc::SIGKILL);
        }
    }
}

/// End the process group of a child started by [`new_session`] (`pid` is the group id): SIGTERM first, so git and
/// other tools can drop their lock files (SIGKILL leaves them), then SIGKILL for whatever ignored it.
pub async fn end_group(pid: u32, child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Ok(group) = libc::pid_t::try_from(pid)
        && group > 0
    {
        // SAFETY: killpg takes plain integers.
        unsafe {
            libc::killpg(group, libc::SIGTERM);
        }
    }
    let _ = tokio::time::timeout(KILL_GRACE, child.wait()).await;
    kill_group(pid);
}

/// Kills the child's process group when dropped before [`GroupGuard::disarm`]. Declare it after the `Child`, so on
/// drop the group is killed while the leader is not yet reaped and the group id cannot be reused; disarm only after
/// a completed `wait` of the leader.
#[derive(Debug)]
pub struct GroupGuard(Option<u32>);

impl GroupGuard {
    pub fn new(pid: Option<u32>) -> Self {
        Self(pid)
    }

    pub fn pid(&self) -> Option<u32> {
        self.0
    }

    pub fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for GroupGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            kill_group(pid);
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::process::Stdio;

    #[tokio::test]
    async fn new_session_child_leads_its_group() {
        let mut cmd = tokio::process::Command::new("sleep");
        cmd.arg("5");
        new_session(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        let pid = child.id().unwrap();
        // SAFETY: getpgid takes a plain integer.
        let pgid = unsafe { libc::getpgid(pid as libc::pid_t) };
        let _ = child.kill().await;
        assert_eq!(pgid, pid as libc::pid_t);
    }

    /// `sh` with a background `sleep 30`; returns the child and the sleep's pid.
    async fn spawn_with_background() -> (tokio::process::Child, u32) {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", "sleep 30 & echo $!; wait"]).stdout(Stdio::piped());
        new_session(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).await.unwrap();
        (child, line.trim().parse().unwrap())
    }

    #[tokio::test]
    async fn dropped_guard_ends_background_children() {
        let (child, sleep) = spawn_with_background().await;
        let guard = GroupGuard::new(child.id());
        assert_eq!(guard.pid(), child.id());
        drop(guard);
        assert!(crate::util::process_gone(sleep).await, "sleep {sleep} lives on");
        drop(child);
    }

    #[tokio::test]
    async fn disarmed_guard_leaves_the_group() {
        let (child, sleep) = spawn_with_background().await;
        let pid = child.id().unwrap();
        let mut guard = GroupGuard::new(Some(pid));
        guard.disarm();
        assert_eq!(guard.pid(), None);
        drop(guard);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let alive = std::path::Path::new(&format!("/proc/{sleep}")).exists();
        kill_group(pid);
        assert!(alive, "sleep {sleep} was killed");
        drop(child);
    }

    #[test]
    fn kill_group_ignores_zero_and_out_of_range() {
        kill_group(0);
        kill_group(u32::MAX);
    }
}
