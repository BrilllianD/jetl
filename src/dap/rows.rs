//! What the Debug window shows of adapter data: frame rows, disassembly rows and variable items, cleaned by `one_line`/`var_text`.

use std::path::{Path, PathBuf};

use super::disasm::DisasmRow;
use super::panel::FrameRow;
use super::protocol::{DisassembledInstruction, EvaluateBody, Scope, StackFrame, Variable};
use super::vars::VarItem;
use super::{one_line, var_text};

/// A frame as the panel shows it: names cleaned as a message is, the place from `frame_location`.
pub(crate) fn frame_row(frame: &StackFrame, root: &Path) -> FrameRow {
    let location = frame_location(frame, root);
    let place = location
        .as_ref()
        .map(|(p, line)| format!("{}:{}", one_line(&p.file_name().map(|n| n.to_string_lossy()).unwrap_or_default()), line + 1));
    let pc = frame.instruction_pointer_reference.as_deref().map(one_line).filter(|s| !s.is_empty());
    FrameRow { id: frame.id, name: one_line(&frame.name), place, location, pc }
}

/// The rows of a `disassemble` answer. `place` (`demo.c:10`) is set where the source line changes.
pub(crate) fn disasm_rows(instructions: &[DisassembledInstruction]) -> Vec<DisasmRow> {
    let mut previous: Option<(String, i64)> = None;
    instructions
        .iter()
        .map(|i| {
            let name = i.location.as_ref().and_then(|l| {
                l.name
                    .as_deref()
                    .filter(|n| !n.is_empty())
                    .map(one_line)
                    .or_else(|| l.path.as_deref().and_then(|p| Path::new(p).file_name()).map(|n| one_line(&n.to_string_lossy())))
            });
            let at = match (name, i.line) {
                (Some(name), Some(line)) if line > 0 && !name.is_empty() => Some((name, line)),
                _ => None,
            };
            let place = at.as_ref().filter(|a| previous.as_ref() != Some(a)).map(|(name, line)| format!("{name}:{line}"));
            previous = at;
            DisasmRow {
                address: one_line(&i.address),
                symbol: i.symbol.as_deref().map(one_line).filter(|s| !s.is_empty()),
                instruction: one_line(&i.instruction.replace('\t', " ")),
                place,
            }
        })
        .collect()
}

/// The file and 0-based line a frame is at, when it has a source file: not when `line` is 0, the source is absent
/// or has a `sourceReference` (not a file), or its path is empty. A relative path is joined to the root. The frame
/// id and column are not read, so 0 is no special value.
pub(crate) fn frame_location(frame: &StackFrame, root: &Path) -> Option<(PathBuf, usize)> {
    if frame.line <= 0 {
        return None;
    }
    let source = frame.source.as_ref()?;
    if source.source_reference.is_some_and(|r| r > 0) {
        return None;
    }
    let path = source.path.as_deref().filter(|p| !p.is_empty())?;
    Some((root.join(path), (frame.line - 1) as usize))
}

/// The index of the frame a stop shows: the first one, in the adapter's order, that `frame_location` places in a
/// file; 0 when none does. gdb 17.2 and 18.1 stop a C++ exception catchpoint in libstdc++ (`__cxa_throw`,
/// `__cxa_begin_catch`), which has no source, so the user's own frame below it is the one to show.
pub(crate) fn stop_frame(frames: &[StackFrame], root: &Path) -> usize {
    frames.iter().position(|f| frame_location(f, root).is_some()).unwrap_or(0)
}

pub(crate) fn var_item_of_scope(s: &Scope) -> VarItem {
    VarItem { name: var_text(&s.name), reference: s.variables_reference, expensive: s.expensive, ..VarItem::default() }
}

/// A watch's value. The name stays the expression: `VarTree::set_watch` keeps it.
pub(crate) fn watch_item(b: &EvaluateBody) -> VarItem {
    VarItem {
        value: var_text(&b.result),
        ty: var_text(&b.ty),
        reference: b.variables_reference,
        children: b.indexed_variables.max(0).saturating_add(b.named_variables.max(0)),
        ..VarItem::default()
    }
}

pub(crate) fn var_item(v: &Variable) -> VarItem {
    VarItem {
        name: var_text(&v.name),
        value: var_text(&v.value),
        ty: var_text(&v.ty),
        reference: v.variables_reference,
        children: v.indexed_variables.max(0).saturating_add(v.named_variables.max(0)),
        ..VarItem::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dap::MAX_TEXT;

    #[test]
    fn untrusted_text_is_one_line_clean_and_capped() {
        let dirty = "a\u{1b}[31mb\nc";
        assert_eq!(var_text(dirty), "ab c");
        let item = var_item(&Variable {
            name: dirty.into(),
            value: dirty.into(),
            ty: dirty.into(),
            variables_reference: 4,
            indexed_variables: 9,
            named_variables: 0,
        });
        assert_eq!(
            (item.name.as_str(), item.value.as_str(), item.ty.as_str(), item.reference, item.children),
            ("ab c", "ab c", "ab c", 4, 9)
        );
        let scope = var_item_of_scope(&Scope { name: dirty.into(), variables_reference: 3, ..Scope::default() });
        assert_eq!((scope.name.as_str(), scope.value.as_str(), scope.reference), ("ab c", "", 3));
        let huge = "x".repeat(100_000);
        let cut = var_text(&huge);
        assert_eq!(cut.chars().count(), MAX_TEXT + 1);
        assert!(cut.ends_with('…') && cut.starts_with("xxx"));
        assert_eq!(var_text(&"y".repeat(MAX_TEXT)), "y".repeat(MAX_TEXT), "at the limit nothing is cut");
        assert_eq!(var_text(&"y".repeat(MAX_TEXT + 1)).chars().count(), MAX_TEXT + 1);
        // A cut inside a multi-byte character cannot panic.
        for unit in ["é", "日", "😀"] {
            let cut = var_text(&unit.repeat(3000));
            assert_eq!(cut.chars().count(), MAX_TEXT + 1, "{unit}");
        }
        // The value of a huge variable shown whole would not fit on any row.
        assert!(var_item(&Variable { value: huge, ..Variable::default() }).value.chars().count() <= MAX_TEXT + 1);
    }
}
