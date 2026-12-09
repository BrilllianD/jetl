//! Debug Adapter Protocol client. `protocol` holds the wire types, `session` the pure state machine that
//! decides every ordering rule of a session (no IO, no clock of its own). `client` is the driver that owns
//! the process and the clock and feeds the machine; `fake`, tests only, is an in-process adapter speaking each
//! start order real adapters use. `config` is the adapter table and the debug blocks that choose and launch one. `console`
//! turns the program's `output` events into Console lines on a thread of its own; `panel` is the Debug tool window, `vars` the model of its Variables tab and `disasm` that of its Disassembly tab. `procs` lists the processes Attach to Process offers and words a refused attach. `build` reads the output of a Debug build step and the executables it names. `launch_json` reads `.vscode/launch.json` into run configurations and debug blocks.
//! `breakpoints` builds what the adapter is sent for breakpoints and their texts, `connect` the `client-addr` and `listen`
//! transports, `rows` the frame, disassembly and variable rows, `prepare` the off-thread preparation of a start, and `service` holds the App's
//! debug session state.

pub(crate) mod breakpoints;
pub(crate) mod build;
pub mod client;
pub mod config;
pub(crate) mod connect;
pub(crate) mod console;
pub mod disasm;
#[cfg(test)]
pub mod fake;
pub mod launch_json;
pub mod panel;
pub(crate) mod prepare;
pub(crate) mod procs;
pub mod protocol;
pub(crate) mod rows;
pub mod service;
pub mod session;
pub mod vars;

use std::path::PathBuf;

use serde_json::Value;

use crate::run::process::clean;

use config::StartRequest;
use protocol::{Breakpoint, BreakpointEvent, Capabilities, OutputEvent, ProcessEvent, StoppedEvent};
use session::{DapTag, Phase, SessionId};

/// One report of a session to the App. The App drops it when `generation` or `session` is not the current one.
#[derive(Debug, Clone, PartialEq)]
pub struct DapMsg {
    pub generation: u64,
    pub session: SessionId,
    pub body: DapBody,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DapBody {
    Started {
        capabilities: Box<Capabilities>,
    },
    /// Every transition.
    Phase(Phase),
    Breakpoints {
        source: PathBuf,
        requested: Vec<usize>,
        result: Vec<Breakpoint>,
    },
    BreakpointChanged(BreakpointEvent),
    Stopped {
        epoch: u64,
        event: StoppedEvent,
    },
    Running {
        epoch: u64,
    },
    /// Never `telemetry`.
    Output(OutputEvent),
    Response {
        tag: DapTag,
        result: Result<Value, String>,
    },
    /// A failed launch or configuration step.
    Error(String),
    /// Something the user should know that is not a failure: an attach's Stop press that waits.
    Info(String),
    /// A stop that may have cost the user's process something.
    Warning(String),
    Exited(i64),
    /// The adapter has a program: it can arrive just after an empty threads answer.
    Process(ProcessEvent),
    /// The adapter asks for a child session (`startDebugging`); already answered.
    StartDebugging {
        request: StartRequest,
        configuration: Value,
    },
    /// Always last; empty for a normal end.
    Ended {
        reason: String,
    },
}

/// An adapter's message as one display line: each of its lines cleaned of escape sequences and control
/// characters, the non-empty ones joined by a space.
pub(crate) fn one_line(message: &str) -> String {
    let lines: Vec<String> = message.split(['\n', '\r']).map(|l| clean(l.as_bytes())).filter(|l| !l.is_empty()).collect();
    lines.join(" ")
}

/// Most characters of an adapter's name, type, value or error that are looked at: a value can be megabytes.
pub(crate) const MAX_TEXT: usize = 1024;

/// An adapter's text for a variable row: cut to `MAX_TEXT` characters first so a huge value is not walked, then
/// one clean line; `…` ends a cut one.
pub(crate) fn var_text(raw: &str) -> String {
    let cut = raw.char_indices().nth(MAX_TEXT).map_or(raw, |(i, _)| &raw[..i]);
    let mut text = one_line(cut);
    if cut.len() < raw.len() {
        text.push('…');
    }
    text
}
