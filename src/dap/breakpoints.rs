//! Breakpoint helpers of a debug session: what the adapter is sent, what its answer means, and their texts.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::one_line;
use super::protocol::{Breakpoint, ExceptionFilter};
use super::session::{SourceBreakpoint, chosen_filters};
use crate::editor::BreakpointEntry;
use crate::editor::buffer::{BpState, BpVerdict, BreakpointMark, BreakpointSpec};
use crate::run::matcher::{Link, RunLine, Severity};
use crate::workspace::SavedFilter;

/// `entries` (lines ascending, one per line) with a plain entry on `line`, in place of one already there.
pub(crate) fn with_run_to(mut entries: Vec<SourceBreakpoint>, line: usize) -> Vec<SourceBreakpoint> {
    entries.retain(|b| b.line != line);
    let at = entries.partition_point(|b| b.line < line);
    entries.insert(at, SourceBreakpoint::at(line));
    entries
}

/// The marks as `setBreakpoints` entries; a disabled spec is left out, and a source left with no entry is too, since an
/// empty list is what `breakpoint_changes` sends to clear it. `gdb_wire` is gdb's two quirks. It adds a line end to every
/// log message: gdb prints one exactly as given, and the Console holds a partial line until a line end, so without one
/// the log lines would run together. And it sends a hit count N >= 1 as N-1: gdb reads `hitCondition` as the number of
/// hits to skip, while jetl's hit count means "stop from the Nth hit on". Any other text goes as typed.
pub(crate) fn wire_breakpoints(
    marks: &BTreeMap<PathBuf, Vec<(usize, BreakpointSpec)>>,
    gdb_wire: bool,
) -> BTreeMap<PathBuf, Vec<SourceBreakpoint>> {
    let hit = |h: &String| match h.trim().parse::<u64>() {
        Ok(n) if gdb_wire && n >= 1 => (n - 1).to_string(),
        _ => h.clone(),
    };
    marks
        .iter()
        .filter_map(|(path, lines)| {
            let entries: Vec<SourceBreakpoint> = lines
                .iter()
                .filter(|(_, spec)| spec.enabled)
                .map(|(line, spec)| SourceBreakpoint {
                    line: *line,
                    condition: spec.condition.clone(),
                    log_message: spec.log_message.clone().map(|m| if gdb_wire { m + "\n" } else { m }),
                    hit_condition: spec.hit_condition.as_ref().map(hit),
                })
                .collect();
            (!entries.is_empty()).then(|| (path.clone(), entries))
        })
        .collect()
}

/// What to send: the sources gone from `now` with an empty list, since `all_breakpoints` has no empty ones and an
/// empty list is what clears; those whose lines or specs changed; those that became open, because a closed file's lines hold
/// no state, so a reopened one has to be told again what the adapter thinks of them.
pub(crate) fn breakpoint_changes(
    sent: &BTreeMap<PathBuf, Vec<SourceBreakpoint>>,
    was_open: &BTreeSet<PathBuf>,
    now: &BTreeMap<PathBuf, Vec<SourceBreakpoint>>,
    open: &BTreeSet<PathBuf>,
) -> BTreeMap<PathBuf, Vec<SourceBreakpoint>> {
    let mut changes: BTreeMap<PathBuf, Vec<SourceBreakpoint>> =
        sent.keys().filter(|p| !now.contains_key(*p)).map(|p| (p.clone(), Vec::new())).collect();
    for (path, lines) in now {
        if sent.get(path) != Some(lines) || (open.contains(path) && !was_open.contains(path)) {
            changes.insert(path.clone(), lines.clone());
        }
    }
    changes
}

/// What one adapter says of a mark on `line`. The key is the user's line and never moves: another line goes into `adapter_line`.
pub(crate) fn apply_breakpoint(line: usize, v: &mut BpVerdict, bp: &Breakpoint) {
    v.state = if bp.reason.as_deref() == Some("failed") {
        BpState::Failed
    } else if bp.verified {
        BpState::Verified
    } else {
        BpState::Pending
    };
    if bp.id.is_some() {
        v.id = bp.id;
    }
    // On the wire lines are 1-based; 0 or absent says nothing about where it is.
    if let Some(l) = bp.line.filter(|l| *l > 0) {
        let adapter = (l - 1) as usize;
        v.adapter_line = (adapter != line).then_some(adapter);
    }
    v.message = bp.message.clone();
}

/// The saved list after an adapter declared `declared`: declared order, first of a repeated id, no empty id, the
/// adapter's label, `on` by the rule of `chosen_filters` (a saved choice, else `default`). Saved ids it no longer declares go.
pub(crate) fn merge_filters(saved: &[SavedFilter], declared: &[ExceptionFilter]) -> Vec<SavedFilter> {
    let on = chosen_filters(declared, &filter_choices(saved));
    let mut seen: Vec<&str> = Vec::new();
    let mut out = Vec::new();
    for f in declared {
        if f.filter.is_empty() || seen.contains(&f.filter.as_str()) {
            continue;
        }
        seen.push(&f.filter);
        out.push(SavedFilter { filter: f.filter.clone(), label: f.label.clone(), on: on.contains(&f.filter) });
    }
    out
}

/// A saved list as `SessionSpec::exception_filters` and `Command::SetExceptionFilters` take it.
pub(crate) fn filter_choices(saved: &[SavedFilter]) -> BTreeMap<String, bool> {
    saved.iter().map(|f| (f.filter.clone(), f.on)).collect()
}

/// `name:line` (1-based) of a breakpoint, for its dialogs and toasts.
pub(crate) fn breakpoint_place(path: &Path, line: usize) -> String {
    format!("{}:{}", path.file_name().map_or_else(String::new, |n| one_line(&n.to_string_lossy())), line + 1)
}

pub(crate) fn breakpoint_gone(path: &Path, line: usize) -> String {
    format!("The breakpoint on {} is gone", breakpoint_place(path, line))
}

/// What View Breakpoints says of a breakpoint's verdict: `disabled` for a disabled one, open or closed file; else a
/// closed file has none, an open one the state and the line the adapter put it on. Adapter text goes through `one_line`.
pub(crate) fn breakpoint_verdict(entry: &BreakpointEntry) -> String {
    if !entry.mark.spec.enabled {
        return "disabled".to_string();
    }
    if !entry.open {
        return "file closed".to_string();
    }
    let mark = &entry.mark;
    let state = match (mark.state, &mark.message) {
        (BpState::Idle, _) => String::new(),
        (BpState::Pending, _) => "pending".to_string(),
        (BpState::Verified, _) => "verified".to_string(),
        (BpState::Failed, Some(m)) => format!("failed: {}", one_line(m)),
        (BpState::Failed, None) => "failed".to_string(),
    };
    match mark.adapter_line {
        Some(l) if mark.state != BpState::Failed && state.is_empty() => format!("moved to line {}", l + 1),
        Some(l) if mark.state != BpState::Failed => format!("{state}, moved to line {}", l + 1),
        _ => state,
    }
}

/// The texts of a spec as one row's detail: `if <condition> · hit count <hit> · log <message>`.
pub(crate) fn breakpoint_detail(spec: &BreakpointSpec) -> String {
    let parts: Vec<String> = [("if", &spec.condition), ("hit count", &spec.hit_condition), ("log", &spec.log_message)]
        .into_iter()
        .filter_map(|(word, text)| Some(format!("{word} {}", one_line(text.as_deref()?))))
        .collect();
    parts.join(" · ")
}

/// Whether `output` is gdb's word on a breakpoint of the start, which it says for every one because `launch` loads the
/// program only at `configurationDone`: `No source file named <path>.`, then `Breakpoint <n> (-source <path> -line <l>)
/// pending.`, which uses up that entry of `early`. Anything else is the Console's, so another wording shows as gdb wrote it.
pub(crate) fn early_gdb_line(output: &str, early: &mut BTreeMap<PathBuf, Vec<usize>>) -> bool {
    if early.is_empty() {
        return false;
    }
    let Some(text) = output.strip_suffix('\n') else { return false };
    let named = text.strip_prefix("\u{274c}\u{fe0f} ").unwrap_or(text);
    if let Some(path) = named.strip_prefix("No source file named ").and_then(|r| r.strip_suffix('.')) {
        return early.contains_key(Path::new(path));
    }
    let Some((number, rest)) = text.strip_prefix("Breakpoint ").and_then(|t| t.split_once(" (-source ")) else { return false };
    let Some((path, line)) = rest.strip_suffix(") pending.").and_then(|r| r.rsplit_once(" -line ")) else { return false };
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let Some(line) = line.parse::<usize>().ok().and_then(|l| l.checked_sub(1)) else { return false };
    let Some(lines) = early.get_mut(Path::new(path)) else { return false };
    let Some(at) = lines.iter().position(|l| *l == line) else { return false };
    lines.remove(at);
    if lines.is_empty() {
        early.remove(Path::new(path));
    }
    true
}

/// The Console line for a mark the adapter never placed: no event comes for it, so the first stop or the exit says it.
pub(crate) fn not_placed_line(source: &Path, line: usize) -> Option<RunLine> {
    source.file_name()?;
    let place = breakpoint_place(source, line);
    let link = Link { path: source.to_path_buf(), line, col: 0, span: 11..11 + place.len() };
    Some(RunLine {
        text: format!("Breakpoint {place} not placed: no code loaded for this line"),
        severity: Some(Severity::Warning),
        link: Some(link),
    })
}

/// The Console line for a verdict the user should read: a failed breakpoint, or one the adapter put on another
/// line. A verified breakpoint on its own line, or a pending one, says nothing. The location is the user's line.
pub(crate) fn verdict_line(source: &Path, line: usize, mark: &BreakpointMark) -> Option<RunLine> {
    source.file_name()?;
    let place = breakpoint_place(source, line);
    let (rest, severity, target) = if mark.state == BpState::Failed {
        let rest = match &mark.message {
            Some(m) => format!(" failed: {}", one_line(m)),
            None => " failed".to_string(),
        };
        (rest, Some(Severity::Warning), line)
    } else if mark.state == BpState::Pending {
        return None;
    } else {
        let moved = mark.adapter_line?;
        (format!(" moved to line {}", moved + 1), None, moved)
    };
    let link = Link { path: source.to_path_buf(), line: target, col: 0, span: 11..11 + place.len() };
    Some(RunLine { text: format!("Breakpoint {place}{rest}"), severity, link: Some(link) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_not_placed_line_is_a_warning_linked_to_the_users_line() {
        let path = Path::new("/p/a.log");
        let line = not_placed_line(path, 1).unwrap();
        assert_eq!(line.text, "Breakpoint a.log:2 not placed: no code loaded for this line");
        assert_eq!(line.severity, Some(Severity::Warning));
        let link = line.link.unwrap();
        assert_eq!((link.path.as_path(), link.line, &line.text[link.span]), (path, 1, "a.log:2"));
    }

    #[test]
    fn a_breakpoint_line_for_a_hostile_file_name_has_no_control_characters() {
        let path = Path::new("/p/a\nb\u{1b}[31m.rs");
        let mark = BreakpointMark { state: BpState::Failed, ..Default::default() };
        for line in [not_placed_line(path, 1).unwrap(), verdict_line(path, 1, &mark).unwrap()] {
            assert!(!line.text.contains('\n') && !line.text.contains('\u{1b}'), "{:?}", line.text);
            let link = line.link.unwrap();
            let place = breakpoint_place(path, 1);
            assert_eq!(&line.text[link.span], place);
        }
    }

    #[test]
    fn early_lines_are_only_the_pair_for_a_start_breakpoint() {
        let path = PathBuf::from("/p/a b/c.c");
        let fresh = || BTreeMap::from([(path.clone(), vec![8usize, 0])]);
        let mut map = fresh();
        let mut take = |text: &str, want: bool, after: Option<Vec<usize>>| {
            assert_eq!(early_gdb_line(text, &mut map), want, "{text:?}");
            assert_eq!(map.get(&path).cloned(), after, "{text:?}");
        };
        take("\u{274c}\u{fe0f} No source file named /p/a b/c.c.\n", true, Some(vec![8, 0]));
        take("Breakpoint 1 (-source /p/a b/c.c -line 9) pending.\n", true, Some(vec![0]));
        take("No source file named /p/a b/c.c.\n", true, Some(vec![0]));
        take("Breakpoint 2 (-source /p/a b/c.c -line 1) pending.\n", true, None);
        take("No source file named /p/a b/c.c.\n", false, None);
        for text in [
            "No source file named /p/other.c.\n",
            "Breakpoint 1 (-source /p/a b/c.c -line 2) pending.\n",
            "Breakpoint 1 (-source /p/a b/c.c -line 0) pending.\n",
            "Breakpoint x (-source /p/a b/c.c -line 9) pending.\n",
            "Breakpoint 1 (-source /p/a b/c.c -line 9) pending.",
            "see No source file named /p/a b/c.c.\n",
            "\u{274c}\u{fe0f} No compiled code for line 9 in file \"/p/a b/c.c\".\n",
            "No source file named /p/a b/c.c.\nmore\n",
            "",
        ] {
            let mut map = fresh();
            assert!(!early_gdb_line(text, &mut map), "{text:?}");
            assert_eq!(map, fresh(), "{text:?}");
        }
    }

    #[test]
    fn a_verdict_line_names_the_place_and_links_it() {
        let path = Path::new("/p/a.log");
        let mark = |state, adapter_line, message: Option<&str>| BreakpointMark {
            state,
            id: None,
            adapter_line,
            message: message.map(Into::into),
            ..Default::default()
        };
        let moved = verdict_line(path, 1, &mark(BpState::Verified, Some(3), None)).unwrap();
        assert_eq!((moved.text.as_str(), moved.severity), ("Breakpoint a.log:2 moved to line 4", None));
        let link = moved.link.unwrap();
        assert_eq!((link.path.as_path(), link.line, &moved.text[link.span]), (path, 3, "a.log:2"));
        let failed = verdict_line(path, 1, &mark(BpState::Failed, None, None)).unwrap();
        assert_eq!((failed.text.as_str(), failed.severity), ("Breakpoint a.log:2 failed", Some(Severity::Warning)));
        assert_eq!(failed.link.unwrap().line, 1, "a failed one links the user's line");
        assert!(verdict_line(path, 1, &mark(BpState::Verified, None, None)).is_none());
        assert!(verdict_line(path, 1, &mark(BpState::Pending, None, None)).is_none());
        assert!(verdict_line(path, 1, &mark(BpState::Pending, Some(3), None)).is_none(), "a moved mark no longer placed");
        // An adapter's message is escape codes and lines: the verdict is one clean line.
        let noisy = verdict_line(path, 1, &mark(BpState::Failed, None, Some("\x1b[31mno code\x1b[0m\nat line 2"))).unwrap();
        assert_eq!(noisy.text, "Breakpoint a.log:2 failed: no code at line 2");
    }

    fn hits(t: &str) -> BreakpointSpec {
        BreakpointSpec { hit_condition: Some(t.into()), ..Default::default() }
    }

    fn off() -> BreakpointSpec {
        BreakpointSpec { enabled: false, ..Default::default() }
    }

    #[test]
    fn wire_breakpoints_leaves_a_disabled_mark_out() {
        let (a, b) = (PathBuf::from("/x/a.c"), PathBuf::from("/x/b.c"));
        let marks: BTreeMap<PathBuf, Vec<(usize, BreakpointSpec)>> = [
            (
                a.clone(),
                vec![
                    (1, BreakpointSpec::default()),
                    (3, off()),
                    (5, BreakpointSpec { condition: Some("c".into()), enabled: false, ..Default::default() }),
                ],
            ),
            (b.clone(), vec![(2, off())]),
        ]
        .into_iter()
        .collect();
        for gdb in [false, true] {
            let wired = wire_breakpoints(&marks, gdb);
            assert_eq!(wired[&a], vec![SourceBreakpoint::at(1)], "gdb {gdb}: only the enabled mark");
            assert!(!wired.contains_key(&b), "gdb {gdb}: a file with only disabled marks is absent");
        }
        // A disable reaches the adapter as an empty list for the file that left `now`.
        let sent = wire_breakpoints(&[(b.clone(), vec![(2, BreakpointSpec::default())])].into_iter().collect(), false);
        let now = wire_breakpoints(&marks, false);
        let open: BTreeSet<PathBuf> = [a.clone(), b.clone()].into();
        let changes = breakpoint_changes(&sent, &open, &now, &open);
        assert_eq!(changes[&b], Vec::<SourceBreakpoint>::new());
        assert_eq!(changes[&a], vec![SourceBreakpoint::at(1)]);
    }

    #[test]
    fn wire_breakpoints_turns_a_gdb_hit_count_into_hits_to_skip() {
        let path = PathBuf::from("/x/a.c");
        let marks: BTreeMap<PathBuf, Vec<(usize, BreakpointSpec)>> =
            [(path.clone(), vec![(1, hits("3")), (2, hits("1")), (3, hits("0")), (4, hits("i*2")), (5, hits(" 4 ")), (6, hits(">2"))])]
                .into_iter()
                .collect();
        let sent = |gdb: bool| wire_breakpoints(&marks, gdb)[&path].iter().map(|b| b.hit_condition.clone().unwrap()).collect::<Vec<_>>();
        assert_eq!(sent(true), ["2", "0", "0", "i*2", "3", ">2"]);
        assert_eq!(sent(false), ["3", "1", "0", "i*2", " 4 ", ">2"].map(String::from).to_vec(), "other adapters get the text as typed");
    }

    #[test]
    fn the_gdb_wire_of_a_mark_with_every_text() {
        let path = PathBuf::from("/x/a.c");
        let full =
            BreakpointSpec { condition: Some("c".into()), log_message: Some("m".into()), hit_condition: Some("3".into()), enabled: true };
        let marks: BTreeMap<PathBuf, Vec<(usize, BreakpointSpec)>> = [(path.clone(), vec![(1, full), (2, off())])].into_iter().collect();
        let wired = |hit: &str, log: &str| {
            BTreeMap::from([(
                path.clone(),
                vec![SourceBreakpoint {
                    line: 1,
                    condition: Some("c".into()),
                    hit_condition: Some(hit.into()),
                    log_message: Some(log.into()),
                }],
            )])
        };
        assert_eq!(wire_breakpoints(&marks, true), wired("2", "m\n"));
        assert_eq!(wire_breakpoints(&marks, false), wired("3", "m"));
        let mut early = BTreeMap::from([(path, vec![1usize])]);
        let said = "Breakpoint 7 (-source /x/a.c -line 2) pending.\n";
        assert!(early_gdb_line(said, &mut early));
        assert!(early.is_empty());
        assert!(!early_gdb_line(said, &mut early));
    }

    #[test]
    fn a_row_says_what_is_set_and_that_it_is_disabled() {
        let entry = |spec: BreakpointSpec, open: bool, state: BpState| BreakpointEntry {
            path: PathBuf::from("/x/a.c"),
            line: 3,
            mark: BreakpointMark { state, spec, ..Default::default() },
            open,
        };
        let all = BreakpointSpec {
            condition: Some("i == 3".into()),
            log_message: Some("i={i}\u{1b}[0m".into()),
            hit_condition: Some("3".into()),
            enabled: true,
        };
        assert_eq!(breakpoint_detail(&all), "if i == 3 · hit count 3 · log i={i}");
        assert_eq!(breakpoint_detail(&BreakpointSpec { hit_condition: Some("2".into()), ..Default::default() }), "hit count 2");
        assert_eq!(breakpoint_detail(&BreakpointSpec::default()), "");
        let off = BreakpointSpec { enabled: false, ..all };
        for state in [BpState::Idle, BpState::Pending, BpState::Verified, BpState::Failed] {
            for open in [true, false] {
                assert_eq!(breakpoint_verdict(&entry(off.clone(), open, state)), "disabled", "{state:?} open {open}");
            }
        }
        assert_eq!(breakpoint_verdict(&entry(BreakpointSpec::default(), false, BpState::Idle)), "file closed");
        assert_eq!(breakpoint_verdict(&entry(BreakpointSpec::default(), true, BpState::Verified)), "verified");
    }

    fn sb(line: usize, condition: Option<&str>, log: Option<&str>) -> SourceBreakpoint {
        SourceBreakpoint { line, condition: condition.map(Into::into), log_message: log.map(Into::into), ..Default::default() }
    }

    #[test]
    fn with_run_to_keeps_order_and_one_entry_per_line() {
        let list = || vec![sb(1, Some("c"), None), sb(5, None, None)];
        assert_eq!(with_run_to(list(), 3), vec![sb(1, Some("c"), None), sb(3, None, None), sb(5, None, None)]);
        assert_eq!(with_run_to(list(), 5), vec![sb(1, Some("c"), None), sb(5, None, None)]);
        assert_eq!(with_run_to(Vec::new(), 0), vec![sb(0, None, None)]);
        assert_eq!(with_run_to(vec![sb(2, None, Some("m\n"))], 2), vec![sb(2, None, None)], "a log entry is replaced by a plain one");
        assert_eq!(with_run_to(vec![sb(2, Some("c"), None)], 2), vec![sb(2, None, None)], "so is a conditional one");
        assert_eq!(with_run_to(list(), 9), vec![sb(1, Some("c"), None), sb(5, None, None), sb(9, None, None)]);
    }
}
