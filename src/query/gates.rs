//! Reads `.jetl/gates.toml` and runs the gate chain (this module does I/O, unlike `src/query/mod.rs`).

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Instant;

use serde::Deserialize;

use crate::config::theme::error_summary;

pub const GATE_FILE: &str = ".jetl/gates.toml";
pub const TAIL_LINES: usize = 80;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Gate {
    pub name: String,
    pub run: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pass,
    Fail,
    Skip,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub name: String,
    pub status: Status,
    pub secs: Option<f64>,
    pub output: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum GateRun {
    NoFile,
    BadFile(String),
    Ran(Vec<Outcome>),
}

impl GateRun {
    pub fn passed(&self) -> bool {
        match self {
            GateRun::Ran(v) => v.iter().all(|o| o.status == Status::Pass),
            _ => false,
        }
    }
}

#[derive(Deserialize)]
struct GateFile {
    #[serde(default)]
    gate: Vec<Gate>,
}

pub fn load(root: &Path) -> Result<Option<Vec<Gate>>, String> {
    let text = match std::fs::read_to_string(root.join(GATE_FILE)) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let file: GateFile = toml::from_str(&text).map_err(|e| error_summary(&e.to_string()))?;
    Ok(Some(file.gate))
}

pub fn run(root: &Path) -> GateRun {
    match load(root) {
        Ok(None) => GateRun::NoFile,
        Err(msg) => GateRun::BadFile(msg),
        Ok(Some(gates)) => GateRun::Ran(run_gates(root, &gates)),
    }
}

pub fn run_gates(root: &Path, gates: &[Gate]) -> Vec<Outcome> {
    let mut failed = false;
    gates
        .iter()
        .map(|g| {
            if failed {
                return Outcome { name: g.name.clone(), status: Status::Skip, secs: None, output: String::new() };
            }
            let (ok, secs, output) = run_one(root, g);
            failed = !ok;
            let status = if ok { Status::Pass } else { Status::Fail };
            Outcome { name: g.name.clone(), status, secs: Some(secs), output }
        })
        .collect()
}

fn run_one(root: &Path, gate: &Gate) -> (bool, f64, String) {
    let start = Instant::now();
    let go = || -> std::io::Result<(bool, String)> {
        let (mut reader, writer) = std::io::pipe()?;
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(&gate.run).current_dir(root).stdin(Stdio::null()).stdout(writer.try_clone()?).stderr(writer);
        let spawned = cmd.spawn();
        // The command holds the pipe writers; without the drop `read_to_end` never sees EOF.
        drop(cmd);
        let mut child = spawned?;
        let mut buf = Vec::new();
        let read = reader.read_to_end(&mut buf);
        // Closed before `wait`: a child still writing gets SIGPIPE instead of blocking forever.
        drop(reader);
        let status = child.wait();
        read?;
        let status = status?;
        Ok((status.success(), String::from_utf8_lossy(&buf).into_owned()))
    };
    match go() {
        Ok((ok, out)) => (ok, start.elapsed().as_secs_f64(), out),
        Err(e) => (false, start.elapsed().as_secs_f64(), format!("cannot run sh: {e}")),
    }
}

fn word(s: Status) -> &'static str {
    match s {
        Status::Pass => "pass",
        Status::Fail => "fail",
        Status::Skip => "skip",
    }
}

pub fn render(header: &str, run: &GateRun, cached: bool) -> String {
    let mut s = format!("{header}\n");
    match run {
        GateRun::NoFile => s.push_str(&format!("no gate file: {GATE_FILE}\n")),
        GateRun::BadFile(msg) => s.push_str(&format!("{GATE_FILE}: {msg}\n")),
        GateRun::Ran(v) => {
            let verdict = if run.passed() { "pass" } else { "fail" };
            let how = if cached { "cached" } else { "ran" };
            s.push_str(&format!("verdict: {verdict} ({how})\n"));
            for o in v {
                s.push_str(&format!("{} {}", o.name, word(o.status)));
                if let Some(secs) = o.secs {
                    s.push_str(&format!(" {secs:.1}s"));
                }
                s.push('\n');
            }
            for o in v.iter().filter(|o| o.status == Status::Fail) {
                s.push_str(&format!("## {}\n", o.name));
                let lines: Vec<&str> = o.output.trim_end_matches('\n').lines().collect();
                for l in &lines[lines.len().saturating_sub(TAIL_LINES)..] {
                    s.push_str(l);
                    s.push('\n');
                }
            }
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(what: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("jetl-gates-{what}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn write(root: &Path, text: &str) {
        std::fs::create_dir_all(root.join(".jetl")).unwrap();
        std::fs::write(root.join(GATE_FILE), text).unwrap();
    }

    fn gate(name: &str, run: &str) -> Gate {
        Gate { name: name.into(), run: run.into() }
    }

    #[test]
    fn load_missing_file_is_none() {
        let r = root("missing");
        assert_eq!(load(&r), Ok(None));
        assert_eq!(run(&r), GateRun::NoFile);
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn load_bad_toml_is_err() {
        let r = root("bad");
        write(&r, "[[gate]]\nname = ");
        assert!(load(&r).is_err());
        assert!(matches!(run(&r), GateRun::BadFile(_)));
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn load_reads_gates_in_order() {
        let r = root("order");
        write(&r, "[[gate]]\nname = \"a\"\nrun = \"true\"\n\n[[gate]]\nname = \"b\"\nrun = \"false\"\n");
        assert_eq!(load(&r), Ok(Some(vec![gate("a", "true"), gate("b", "false")])));
        let _ = std::fs::remove_dir_all(&r);
        let own = load(Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap().unwrap();
        let names: Vec<&str> = own.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, ["fmt", "clippy", "test", "msrv"]);
    }

    #[test]
    fn chain_stops_at_first_failure() {
        let r = root("chain");
        let out = run_gates(&r, &[gate("a", "true"), gate("b", "false"), gate("c", "touch marker")]);
        let st: Vec<Status> = out.iter().map(|o| o.status).collect();
        assert_eq!(st, [Status::Pass, Status::Fail, Status::Skip]);
        assert!(out[0].secs.is_some() && out[1].secs.is_some() && out[2].secs.is_none());
        assert!(!r.join("marker").exists());
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn gate_runs_in_root_and_combines_output() {
        let r = root("combine");
        std::fs::write(r.join("here"), "").unwrap();
        let out = run_gates(&r, &[gate("g", "echo out; echo err >&2; test -f here")]);
        assert_eq!(out[0].status, Status::Pass);
        assert!(out[0].output.contains("out") && out[0].output.contains("err"));
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn failing_output_keeps_last_80_lines() {
        let r = root("tail");
        let out = run_gates(&r, &[gate("g", "seq 1 100; exit 1")]);
        let text = render("# gates", &GateRun::Ran(out), false);
        assert!(text.contains("## g\n21\n"));
        assert!(text.contains("100\n"));
        assert!(!text.contains("\n20\n"));
        assert!(text.ends_with("100\n"));
        let _ = std::fs::remove_dir_all(&r);
    }

    fn outcome(name: &str, status: Status, secs: Option<f64>, output: &str) -> Outcome {
        Outcome { name: name.into(), status, secs, output: output.into() }
    }

    #[test]
    fn render_exact_text() {
        let run = GateRun::Ran(vec![
            outcome("a", Status::Pass, Some(1.26), ""),
            outcome("b", Status::Fail, Some(0.04), "x\ny\n"),
            outcome("c", Status::Skip, None, ""),
        ]);
        assert_eq!(render("# gates", &run, false), "# gates\nverdict: fail (ran)\na pass 1.3s\nb fail 0.0s\nc skip\n## b\nx\ny\n");
        assert!(render("# gates", &run, true).contains("verdict: fail (cached)\n"));
    }

    #[test]
    fn render_no_file_and_bad_file() {
        assert_eq!(render("# gates", &GateRun::NoFile, false), "# gates\nno gate file: .jetl/gates.toml\n");
        assert_eq!(render("# gates", &GateRun::BadFile("boom".into()), false), "# gates\n.jetl/gates.toml: boom\n");
        let empty = GateRun::Ran(vec![]);
        assert_eq!(render("# gates", &empty, false), "# gates\nverdict: pass (ran)\n");
        assert!(empty.passed());
        assert!(!GateRun::NoFile.passed() && !GateRun::BadFile(String::new()).passed());
    }
}
