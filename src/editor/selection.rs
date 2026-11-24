//! Cursor/selection model and movement over a rope. Positions are char
//! indices; `head` is the caret, `anchor` the other end of the selection.

use std::ops::Range;

use ropey::Rope;
use unicode_segmentation::UnicodeSegmentation;

use super::rows::{Row, Rows};
use super::view::{char_to_row_x, col_to_char, row_x_to_char, visual_col};
use crate::actions::Motion;

/// Virtual space: the visual columns past their line's end that the anchor and
/// the head stand on. Each is set only while that end is at its line's end;
/// range logic never reads them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Virt {
    pub anchor: Option<usize>,
    pub head: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Selection {
    pub anchor: usize,
    pub head: usize,
    /// Soft wrap: the head is at the first char of a continuation row and is
    /// drawn at the end of the row above. Meaningless anywhere else.
    pub upstream: bool,
    /// Virtual columns of the anchor and the head (column selection mode).
    pub virt: Virt,
}

impl Selection {
    pub fn point(p: usize) -> Self {
        Self { anchor: p, head: p, upstream: false, virt: Virt::default() }
    }
    pub fn new(anchor: usize, head: usize) -> Self {
        Self { anchor, head, upstream: false, virt: Virt::default() }
    }
    /// A caret at `p` (a line end) standing on virtual column `col`.
    pub fn virtual_point(p: usize, col: usize) -> Self {
        Self { virt: Virt { anchor: Some(col), head: Some(col) }, ..Self::point(p) }
    }
    /// Visual column of the head, virtual space included.
    pub fn head_col(&self, rope: &Rope, tab_width: usize) -> usize {
        let c = visual_col(rope, self.head.min(rope.len_chars()), tab_width);
        self.virt.head.map_or(c, |v| v.max(c))
    }
    /// Visual column of the anchor, virtual space included.
    pub fn anchor_col(&self, rope: &Rope, tab_width: usize) -> usize {
        let c = visual_col(rope, self.anchor.min(rope.len_chars()), tab_width);
        self.virt.anchor.map_or(c, |v| v.max(c))
    }
    pub fn is_virtual(&self) -> bool {
        self.virt != Virt::default()
    }
    pub fn range(&self) -> Range<usize> {
        self.anchor.min(self.head)..self.anchor.max(self.head)
    }
    pub fn is_empty(&self) -> bool {
        self.anchor == self.head
    }
    pub fn collapse(&mut self) {
        self.anchor = self.head;
        self.virt.anchor = self.virt.head;
    }
    pub fn set_head(&mut self, head: usize, extend: bool) {
        self.head = head;
        self.upstream = false;
        self.virt = Virt::default();
        if !extend {
            self.anchor = head;
        }
    }
    pub fn clamp(&mut self, len: usize) {
        self.head = self.head.min(len);
        self.anchor = self.anchor.min(len);
    }
    /// `range` with this selection's direction: the head at its start when
    /// this one points backwards.
    pub fn with_range(&self, r: Range<usize>) -> Self {
        if self.anchor <= self.head { Self::new(r.start, r.end) } else { Self::new(r.end, r.start) }
    }
}

/// At most this many carets; adding more is refused.
pub const MAX_CARETS: usize = 1000;

/// The carets of a view: never empty, sorted by start, never overlapping.
/// The primary one (the last added, as in JetBrains) is the one the view
/// scrolls to and the one language server features act on. Each caret
/// keeps its own desired column for Up/Down.
#[derive(Debug, Clone)]
pub struct Selections {
    ranges: Vec<Selection>,
    primary: usize,
    desired: Vec<Option<usize>>,
}

impl Default for Selections {
    fn default() -> Self {
        Self::single(Selection::default())
    }
}

impl PartialEq for Selections {
    fn eq(&self, other: &Self) -> bool {
        self.ranges == other.ranges && self.primary == other.primary
    }
}

impl Eq for Selections {}

impl From<Selection> for Selections {
    fn from(s: Selection) -> Self {
        Self::single(s)
    }
}

impl Selections {
    pub fn single(s: Selection) -> Self {
        Self { ranges: vec![s], primary: 0, desired: vec![None] }
    }
    pub fn point(p: usize) -> Self {
        Self::single(Selection::point(p))
    }
    /// `ranges` (at least one) with `primary` indexing into them, normalized.
    pub fn new(ranges: Vec<Selection>, primary: usize) -> Self {
        assert!(!ranges.is_empty(), "a view has at least one caret");
        let desired = vec![None; ranges.len()];
        let mut s = Self { primary: primary.min(ranges.len() - 1), ranges, desired };
        s.normalize();
        s
    }
    pub fn primary(&self) -> Selection {
        self.ranges[self.primary]
    }
    /// The primary selection to change in place; call [`Selections::normalize`]
    /// after moving it while there are others.
    pub fn primary_mut(&mut self) -> &mut Selection {
        &mut self.ranges[self.primary]
    }
    pub fn primary_index(&self) -> usize {
        self.primary
    }
    /// The number of carets; never 0.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.ranges.len()
    }
    pub fn is_multi(&self) -> bool {
        self.ranges.len() > 1
    }
    pub fn iter(&self) -> std::slice::Iter<'_, Selection> {
        self.ranges.iter()
    }
    pub fn as_slice(&self) -> &[Selection] {
        &self.ranges
    }
    /// Each selection with its desired column, for motions; normalize after.
    pub fn iter_mut_desired(&mut self) -> impl Iterator<Item = (&mut Selection, &mut Option<usize>)> {
        self.ranges.iter_mut().zip(self.desired.iter_mut())
    }
    /// The primary caret's desired column.
    pub fn desired(&self) -> Option<usize> {
        self.desired[self.primary]
    }
    /// Caret `i`'s desired column.
    pub fn desired_at(&self, i: usize) -> Option<usize> {
        self.desired.get(i).copied().flatten()
    }
    pub fn set_primary_desired(&mut self, d: Option<usize>) {
        self.desired[self.primary] = d;
    }
    /// Make selection `i` the primary one.
    pub fn set_primary(&mut self, i: usize) {
        if i < self.ranges.len() {
            self.primary = i;
        }
    }
    pub fn heads(&self) -> impl Iterator<Item = usize> + '_ {
        self.ranges.iter().map(|s| s.head)
    }

    /// Add `sel`, merging it with any it overlaps. Refused (false) at
    /// [`MAX_CARETS`].
    pub fn push(&mut self, sel: Selection, make_primary: bool) -> bool {
        if self.ranges.len() >= MAX_CARETS {
            return false;
        }
        self.ranges.push(sel);
        self.desired.push(None);
        if make_primary {
            self.primary = self.ranges.len() - 1;
        }
        self.normalize();
        true
    }

    /// Drop selection `i`; the last one is kept. The primary moves to the
    /// one before when it goes.
    pub fn remove(&mut self, i: usize) {
        if self.ranges.len() <= 1 || i >= self.ranges.len() {
            return;
        }
        self.ranges.remove(i);
        self.desired.remove(i);
        if self.primary > i || (self.primary == i && i > 0) {
            self.primary -= 1;
        }
    }

    /// Keep only the primary selection.
    pub fn collapse_to_primary(&mut self) {
        let (s, d) = (self.ranges[self.primary], self.desired[self.primary]);
        *self = Self { ranges: vec![s], primary: 0, desired: vec![d] };
    }

    /// Sort by start and merge overlapping selections (and touching ones
    /// where one side is a bare caret). A merged selection keeps the
    /// direction of the member holding the primary (else of its first
    /// non-empty member), and the primary follows into it. Two carets at one
    /// place merge into a caret with the primary member's upstream flag and the
    /// primary member's virtual columns (else the first member's that has any).
    pub fn normalize(&mut self) {
        if self.ranges.len() == 1 {
            return;
        }
        let mut order: Vec<usize> = (0..self.ranges.len()).collect();
        order.sort_by_key(|&i| (self.ranges[i].range().start, self.ranges[i].range().end, i != self.primary));
        let mut out: Vec<(Selection, Option<usize>, bool)> = Vec::with_capacity(order.len());
        for i in order {
            let (s, d, p) = (self.ranges[i], self.desired[i], i == self.primary);
            if let Some(last) = out.last_mut() {
                let (a, b) = (last.0.range(), s.range());
                if b.start < a.end || (b.start == a.end && (a.is_empty() || b.is_empty())) {
                    let r = a.start..a.end.max(b.end);
                    // Direction: the primary member's, else the first non-empty one's.
                    let lead = if (p && !s.is_empty()) || last.0.is_empty() { s } else { last.0 };
                    let d = if p { d } else { last.1 };
                    let mut merged = lead.with_range(r.clone());
                    if lead.range() == r {
                        merged.virt = lead.virt;
                    }
                    if merged.is_empty() {
                        merged.upstream = if p {
                            s.upstream
                        } else if last.2 {
                            last.0.upstream
                        } else {
                            last.0.upstream || s.upstream
                        };
                        merged.virt = if p {
                            s.virt
                        } else if last.2 || last.0.is_virtual() {
                            last.0.virt
                        } else {
                            s.virt
                        };
                    }
                    *last = (merged, d, last.2 || p);
                    continue;
                }
            }
            out.push((s, d, p));
        }
        self.primary = out.iter().position(|e| e.2).unwrap_or(0);
        self.ranges = out.iter().map(|e| e.0).collect();
        self.desired = out.iter().map(|e| e.1).collect();
    }

    /// Whether the ranges are sorted and apart, as [`Selections::normalize`]
    /// leaves them.
    pub fn is_normalized(&self) -> bool {
        self.desired.len() == self.ranges.len()
            && self.primary < self.ranges.len()
            && self.ranges.windows(2).all(|w| {
                let (a, b) = (w[0].range(), w[1].range());
                b.start > a.end || (b.start == a.end && !a.is_empty() && !b.is_empty())
            })
    }

    /// Map every anchor and head through `f`, then normalize.
    pub fn map(&mut self, mut f: impl FnMut(usize) -> usize) {
        for s in &mut self.ranges {
            *s = Selection::new(f(s.anchor), f(s.head));
        }
        self.normalize();
    }

    /// Map through `changes` as [`super::buffer::map_through`] does.
    pub fn map_changes(&mut self, changes: &[super::undo::Change], stay_at_insert: bool) {
        self.map(|p| super::buffer::map_through(changes, p, stay_at_insert));
    }

    pub fn clamp(&mut self, len: usize) {
        for s in &mut self.ranges {
            s.clamp(len);
        }
        self.normalize();
    }

    /// Drop every caret's virtual columns.
    pub fn clear_virt(&mut self) {
        for s in &mut self.ranges {
            s.virt = Virt::default();
        }
    }

    /// An edit elsewhere moved the text under a kept caret: its virtual
    /// columns go unless it is still at its line's end.
    pub fn drop_stale_virt(&mut self, rope: &Rope) {
        let at_end = |pos: usize| {
            let pos = pos.min(rope.len_chars());
            let l = rope.char_to_line(pos);
            pos == rope.line_to_char(l) + line_len_no_eol(rope, l)
        };
        for s in &mut self.ranges {
            if s.virt.anchor.is_some() && !at_end(s.anchor) {
                s.virt.anchor = None;
            }
            if s.virt.head.is_some() && !at_end(s.head) {
                s.virt.head = None;
            }
        }
    }

    pub fn reset_desired(&mut self) {
        self.desired.iter_mut().for_each(|d| *d = None);
    }

    /// Whether char `idx` is inside any selection.
    pub fn contains(&self, idx: usize) -> bool {
        let k = self.ranges.partition_point(|s| s.range().end <= idx);
        self.ranges.get(k).is_some_and(|s| s.range().contains(&idx))
    }

    /// The index of the selection holding `pos` (a caret at it, or a range
    /// around or ending at it).
    pub fn index_at(&self, pos: usize) -> Option<usize> {
        self.ranges.iter().position(|s| {
            let r = s.range();
            r.start <= pos && pos <= r.end
        })
    }
}

/// Chars a grapheme step may look at around the caret; a longer cluster is split.
/// A backward window cut inside a run of regional indicators is moved back to
/// the run's start, so the flag pairs stay as the grapheme rules count them.
const CLUSTER_WINDOW: usize = 1024;

fn is_regional_indicator(c: char) -> bool {
    ('\u{1F1E6}'..='\u{1F1FF}').contains(&c)
}

/// Start of the grapheme cluster that ends at `pos` (`pos > 0`), within its line.
fn prev_cluster_start(rope: &Rope, pos: usize) -> usize {
    let l = rope.char_to_line(pos - 1);
    let start = rope.line_to_char(l);
    let mut from = start.max(pos.saturating_sub(CLUSTER_WINDOW));
    // A cut inside a run of regional indicators would pair them from the wrong
    // one, so the window goes back to the run's start (the line start at most).
    while from > start && is_regional_indicator(rope.char(from - 1)) && is_regional_indicator(rope.char(from)) {
        from -= 1;
    }
    let text = String::from(rope.slice(from..pos));
    text.graphemes(true).next_back().map_or(pos - 1, |g| pos - g.chars().count())
}

/// End of the grapheme cluster that starts at `pos` (`pos < len_chars`), within its line.
fn next_cluster_end(rope: &Rope, pos: usize) -> usize {
    let l = rope.char_to_line(pos);
    let to = rope.line_to_char(l + 1).min(pos + CLUSTER_WINDOW);
    let text = String::from(rope.slice(pos..to));
    text.graphemes(true).next().map_or(pos + 1, |g| pos + g.chars().count())
}

/// Number of chars in `line` excluding its line break.
pub fn line_len_no_eol(rope: &Rope, line: usize) -> usize {
    if line >= rope.len_lines() {
        return 0;
    }
    let l = rope.line(line);
    let n = l.len_chars();
    if n == 0 {
        return 0;
    }
    let last = l.char(n - 1);
    if last == '\n' {
        if n >= 2 && l.char(n - 2) == '\r' { n - 2 } else { n - 1 }
    } else if last == '\r' {
        n - 1
    } else {
        n
    }
}

pub fn pos_to_line_col(rope: &Rope, pos: usize) -> (usize, usize) {
    let pos = pos.min(rope.len_chars());
    let line = rope.char_to_line(pos);
    (line, pos - rope.line_to_char(line))
}

pub fn line_col_to_pos(rope: &Rope, line: usize, col: usize) -> usize {
    let line = line.min(rope.len_lines().saturating_sub(1));
    rope.line_to_char(line) + col.min(line_len_no_eol(rope, line))
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Class {
    Word,
    Space,
    Punct,
}

pub fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn class(c: char) -> Class {
    if is_word_char(c) {
        Class::Word
    } else if c.is_whitespace() {
        Class::Space
    } else {
        Class::Punct
    }
}

/// Whether the char at `i` joins the one before it: neither a word char nor
/// whitespace, the previous char is no line break, and the two form one
/// extended grapheme cluster (a combining mark after its letter).
fn joins_previous(rope: &Rope, i: usize) -> bool {
    if i == 0 || i >= rope.len_chars() {
        return false;
    }
    let (p, c) = (rope.char(i - 1), rope.char(i));
    if is_word_char(c) || c.is_whitespace() || p == '\n' || p == '\r' {
        return false;
    }
    format!("{p}{c}").graphemes(true).nth(1).is_none()
}

/// Class of the char at `i`; a joining char takes the class of the char
/// before it (bounded by `CLUSTER_WINDOW` steps).
fn class_at(rope: &Rope, i: usize) -> Class {
    let mut j = i;
    while i - j < CLUSTER_WINDOW && joins_previous(rope, j) {
        j -= 1;
    }
    class(rope.char(j))
}

/// Whether the char at `i` is of the word class, combining marks counting as
/// the class of their letter.
pub fn is_word_at(rope: &Rope, i: usize) -> bool {
    i < rope.len_chars() && class_at(rope, i) == Class::Word
}

pub fn next_word_boundary(rope: &Rope, pos: usize) -> usize {
    let len = rope.len_chars();
    if pos >= len {
        return len;
    }
    let mut i = pos;
    let c = rope.char(i);
    if c == '\n' {
        return i + 1;
    }
    let k = class_at(rope, i);
    while i < len && rope.char(i) != '\n' && (class(rope.char(i)) == k || joins_previous(rope, i)) {
        i += 1;
    }
    if k != Class::Space {
        while i < len && rope.char(i) != '\n' && (class(rope.char(i)) == Class::Space || joins_previous(rope, i)) {
            i += 1;
        }
    }
    i
}

pub fn prev_word_boundary(rope: &Rope, pos: usize) -> usize {
    if pos == 0 {
        return 0;
    }
    let mut i = pos;
    if rope.char(i - 1) == '\n' {
        return i - 1;
    }
    while i > 0 && class_at(rope, i - 1) == Class::Space && rope.char(i - 1) != '\n' {
        i -= 1;
    }
    if i == 0 {
        return 0;
    }
    if rope.char(i - 1) == '\n' {
        return i;
    }
    let k = class_at(rope, i - 1);
    while i > 0 && class_at(rope, i - 1) == k && rope.char(i - 1) != '\n' {
        i -= 1;
    }
    i
}

/// Word under `pos` for double-click selection. Marks that join a char
/// belong to its word.
pub fn word_at(rope: &Rope, pos: usize) -> Range<usize> {
    let len = rope.len_chars();
    if len == 0 {
        return 0..0;
    }
    let p = pos.min(len - 1);
    let k = class_at(rope, p);
    let mut s = p;
    while s > 0 && class_at(rope, s - 1) == k && rope.char(s - 1) != '\n' {
        s -= 1;
    }
    let mut e = p;
    while e < len && rope.char(e) != '\n' && (class(rope.char(e)) == k || joins_previous(rope, e)) {
        e += 1;
    }
    s..e
}

/// Whole line including its line break.
pub fn line_range(rope: &Rope, line: usize) -> Range<usize> {
    let line = line.min(rope.len_lines().saturating_sub(1));
    let s = rope.line_to_char(line);
    let e = if line + 1 < rope.len_lines() { rope.line_to_char(line + 1) } else { rope.len_chars() };
    s..e
}

/// First non-blank column of a line.
pub fn indent_of(rope: &Rope, line: usize) -> usize {
    let l = rope.line(line);
    l.chars().take_while(|c| *c == ' ' || *c == '\t').count()
}

/// The row a vertical motion (Up, Down, PageUp, PageDown) from `row`
/// lands on, counting visible rows (folded lines are skipped); `None` when
/// there is no row further that way, so the caret goes to the start or
/// end of the text instead.
pub fn vertical_target(rows: &Rows, row: Row, m: Motion, page: usize) -> Option<Row> {
    let page = page.max(1) as isize;
    let row = rows.clamp(row);
    let target = match m {
        Motion::Up => rows.step_row(row, -1),
        Motion::Down => rows.step_row(row, 1),
        Motion::PageUp => rows.step_row(row, -page),
        _ => rows.step_row(row, page),
    };
    let target = rows.text_row(target, matches!(m, Motion::Down | Motion::PageDown));
    (target != row).then_some(target)
}

#[allow(clippy::too_many_arguments)]
pub fn apply_motion(
    rope: &Rope,
    rows: &Rows,
    sel: &mut Selection,
    m: Motion,
    extend: bool,
    desired_col: &mut Option<usize>,
    page: usize,
    tab_width: usize,
) {
    let len = rope.len_chars();
    let head = sel.head.min(len);
    let keep_desired = matches!(m, Motion::Up | Motion::Down | Motion::PageUp | Motion::PageDown);
    let mut upstream = false;
    let new_head = match m {
        Motion::Left => {
            if !extend && !sel.is_empty() {
                sel.range().start
            } else if head > 0 {
                prev_cluster_start(rope, head)
            } else {
                0
            }
        }
        Motion::Right if sel.upstream && sel.is_empty() && !extend => {
            // Off the row end onto the next row's start: same offset.
            sel.upstream = false;
            return;
        }
        Motion::Right => {
            if !extend && !sel.is_empty() {
                sel.range().end
            } else if head < len {
                next_cluster_end(rope, head)
            } else {
                len
            }
        }
        Motion::Up | Motion::Down | Motion::PageUp | Motion::PageDown => {
            let up = matches!(m, Motion::Up | Motion::PageUp);
            match rows.wrap_tab() {
                // Wrapped, the desired column is a row x: the caret keeps
                // its place on screen across rows.
                Some(tab) => {
                    let (row, x) = char_to_row_x(rope, rows, head, sel.upstream, tab);
                    let x = desired_col.unwrap_or(x);
                    *desired_col = Some(x);
                    match vertical_target(rows, row, m, page) {
                        Some(target) => {
                            let (p, u) = row_x_to_char(rope, rows, target, x, tab);
                            upstream = u;
                            p
                        }
                        None if up => 0,
                        None => len,
                    }
                }
                None => {
                    let (line, _) = pos_to_line_col(rope, head);
                    let col = desired_col.unwrap_or_else(|| sel.head_col(rope, tab_width));
                    *desired_col = Some(col);
                    match vertical_target(rows, Row::line(line), m, page) {
                        Some(target) => col_to_char(rope, target.line, col, tab_width),
                        None if up => 0,
                        None => len,
                    }
                }
            }
        }
        Motion::WordLeft => prev_word_boundary(rope, head),
        Motion::WordRight => next_word_boundary(rope, head),
        Motion::LineStart => {
            // Wrapped: the row's start first, then smart Home.
            let row = match rows.wrap_tab() {
                Some(tab) => char_to_row_x(rope, rows, head, sel.upstream, tab).0,
                None => rows.row_of(rope, head),
            };
            let row_start = rows.seg_range(rope, row).start;
            let (line, col) = pos_to_line_col(rope, head);
            let indent = indent_of(rope, line);
            let start = rope.line_to_char(line);
            if row.seg > 0 && head != row_start {
                row_start
            } else if col == indent {
                // JetBrains: Home toggles between first non-blank and column 0.
                start
            } else {
                start + indent
            }
        }
        Motion::LineEnd => {
            let (line, _) = pos_to_line_col(rope, head);
            let end = rope.line_to_char(line) + line_len_no_eol(rope, line);
            // Wrapped: the row's last grapheme first (there is no caret
            // after it on the same row), then the line end.
            match rows.wrap_tab() {
                Some(tab) => {
                    let row = char_to_row_x(rope, rows, head, sel.upstream, tab).0;
                    let (p, up) = row_x_to_char(rope, rows, row, usize::MAX, tab);
                    if (p, up) != (head, sel.upstream) && p < end {
                        upstream = up;
                        p
                    } else {
                        end
                    }
                }
                None => end,
            }
        }
        Motion::DocStart => 0,
        Motion::DocEnd => len,
    };
    if !keep_desired {
        *desired_col = None;
    }
    sel.set_head(new_head, extend);
    sel.upstream = upstream;
}

/// [`apply_motion`] for every caret, each with its own desired column;
/// carets that meet merge.
pub fn apply_motion_all(rope: &Rope, rows: &Rows, sels: &mut Selections, m: Motion, extend: bool, page: usize, tab_width: usize) {
    for (s, d) in sels.iter_mut_desired() {
        apply_motion(rope, rows, s, m, extend, d, page, tab_width);
    }
    sels.normalize();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor::fold::Folds;

    static NO_FOLDS: std::sync::LazyLock<Folds> = std::sync::LazyLock::new(Folds::default);

    fn rows(r: &Rope) -> Rows<'static> {
        Rows::new(&NO_FOLDS, r.len_lines())
    }

    #[test]
    fn merged_carets_keep_the_primary_upstream_flag() {
        let up = Selection { upstream: true, ..Selection::point(10) };
        let s = Selections::new(vec![Selection::point(10), up], 1);
        assert_eq!((s.len(), s.iter().next().unwrap().head, s.iter().next().unwrap().upstream), (1, 10, true));
        let s = Selections::new(vec![Selection::point(10), up], 0);
        assert_eq!((s.len(), s.iter().next().unwrap().upstream), (1, false));
    }

    #[test]
    fn virtual_columns_follow_set_head_collapse_and_new() {
        let r = Rope::from_str("abcde\nxy");
        let mut s = Selection::virtual_point(5, 9);
        assert_eq!(s.head_col(&r, 4), 9);
        assert_eq!(s.anchor_col(&r, 4), 9);
        assert!(s.is_virtual());
        s.set_head(5, true);
        assert!(!s.is_virtual());
        let mut s = Selection { virt: Virt { anchor: Some(3), head: Some(7) }, ..Selection::point(5) };
        s.collapse();
        assert_eq!(s.virt, Virt { anchor: Some(7), head: Some(7) });
        assert!(!Selection::new(1, 2).is_virtual());
        assert!(!s.with_range(1..2).is_virtual());
        let mut ss = Selections::single(Selection::virtual_point(5, 9));
        ss.map(|p| p);
        assert!(!ss.primary().is_virtual());
    }

    #[test]
    fn merged_carets_keep_the_primary_virtual_columns() {
        let v = Selection::virtual_point(2, 6);
        let s = Selections::new(vec![v, Selection::point(2)], 1);
        assert_eq!((s.len(), s.primary().is_virtual()), (1, false));
        let s = Selections::new(vec![v, Selection::point(2)], 0);
        assert_eq!((s.len(), s.primary().virt.head), (1, Some(6)));
        let s = Selections::new(vec![Selection::point(2), v, Selection::point(9)], 2);
        assert_eq!(s.iter().next().unwrap().virt.head, Some(6));
        let r = Selection { virt: Virt { anchor: None, head: Some(8) }, ..Selection::new(0, 4) };
        let s = Selections::new(vec![r, Selection::point(4)], 0);
        assert_eq!((s.len(), s.primary().virt.head), (1, Some(8)));
    }

    #[test]
    fn drop_stale_virt_keeps_line_ends_only() {
        let r = Rope::from_str("ab\ncd");
        let at = |p: usize| {
            let mut s = Selections::single(Selection::virtual_point(p, 5));
            s.drop_stale_virt(&r);
            s.primary().virt.head
        };
        assert_eq!(at(2), Some(5));
        assert_eq!(at(1), None);
        assert_eq!(at(5), Some(5));
    }

    #[test]
    fn line_lengths_ignore_breaks() {
        let r = Rope::from_str("ab\r\ncd\nef");
        assert_eq!(line_len_no_eol(&r, 0), 2);
        assert_eq!(line_len_no_eol(&r, 1), 2);
        assert_eq!(line_len_no_eol(&r, 2), 2);
    }

    #[test]
    fn word_motion() {
        let r = Rope::from_str("foo bar_baz  (qux)\nnext");
        assert_eq!(next_word_boundary(&r, 0), 4);
        assert_eq!(next_word_boundary(&r, 4), 13);
        assert_eq!(next_word_boundary(&r, 13), 14);
        assert_eq!(prev_word_boundary(&r, 13), 4);
        assert_eq!(prev_word_boundary(&r, 4), 0);
        assert_eq!(word_at(&r, 5), 4..11);
    }

    #[test]
    fn word_motion_keeps_combining_marks_with_their_letter() {
        let r = Rope::from_str("e\u{301}x y");
        assert_eq!(next_word_boundary(&r, 0), 4, "past the whole word and its space");
        assert_eq!(prev_word_boundary(&r, 3), 0, "back over the mark to the word start");
        let r = Rope::from_str("cafe\u{301} z");
        assert_eq!(word_at(&r, 2), 0..5);
        assert_eq!(word_at(&r, 4), 0..5, "on the mark");
        assert_eq!(next_word_boundary(&r, 0), 6);
        let r = Rope::from_str("a.\u{301}b");
        assert_eq!(word_at(&r, 2), 1..3, "the mark joins the punctuation before it");
        let r = Rope::from_str(" \u{301}x");
        assert_eq!(next_word_boundary(&r, 0), 2, "the mark joins the space before it");
    }

    fn ranges(s: &Selections) -> Vec<(usize, usize)> {
        s.iter().map(|x| (x.anchor, x.head)).collect()
    }

    #[test]
    fn normalize_sorts_and_merges() {
        // Overlapping ranges merge; touching non-empty ones stay apart.
        let s = Selections::new(vec![Selection::new(8, 10), Selection::new(0, 3), Selection::new(3, 5), Selection::new(9, 12)], 0);
        assert_eq!(ranges(&s), [(0, 3), (3, 5), (8, 12)]);
        assert!(s.is_normalized());
        assert_eq!(s.primary_index(), 2, "the primary follows into the merge");
        // A caret touching a range, and two carets at one place, merge.
        let s = Selections::new(vec![Selection::point(3), Selection::new(0, 3), Selection::point(7), Selection::point(7)], 3);
        assert_eq!(ranges(&s), [(0, 3), (7, 7)]);
        assert_eq!(s.primary(), Selection::point(7));
    }

    #[test]
    fn merged_selection_keeps_the_primary_direction() {
        // The primary points backwards: so does the union.
        let s = Selections::new(vec![Selection::new(0, 4), Selection::new(6, 2)], 1);
        assert_eq!(ranges(&s), [(6, 0)]);
        // Neither is primary: the first non-empty member's direction.
        let s = Selections::new(vec![Selection::point(20), Selection::new(5, 1), Selection::new(2, 6)], 0);
        assert_eq!(ranges(&s), [(6, 1), (20, 20)]);
        assert_eq!(s.primary(), Selection::point(20));
        // A primary caret inside a range takes the range's direction.
        let s = Selections::new(vec![Selection::new(9, 3), Selection::point(5)], 1);
        assert_eq!(ranges(&s), [(9, 3)]);
        assert_eq!(s.primary_index(), 0);
    }

    #[test]
    fn push_remove_and_cap() {
        let mut s = Selections::point(5);
        assert!(s.push(Selection::point(1), true));
        assert_eq!((ranges(&s), s.primary_index()), (vec![(1, 1), (5, 5)], 0));
        s.push(Selection::point(9), false);
        assert_eq!(s.primary(), Selection::point(1));
        s.remove(0);
        assert_eq!((ranges(&s), s.primary_index()), (vec![(5, 5), (9, 9)], 0));
        s.remove(0);
        s.remove(0);
        assert_eq!(ranges(&s), [(9, 9)], "the last caret stays");
        let mut s = Selections::point(0);
        for i in 1..MAX_CARETS + 5 {
            s.push(Selection::point(i * 2), false);
        }
        assert_eq!(s.len(), MAX_CARETS);
        assert!(!s.contains(1) && s.index_at(4) == Some(2));
    }

    #[test]
    fn map_changes_and_contains() {
        use super::super::undo::Change;
        let mut s = Selections::new(vec![Selection::new(2, 4), Selection::point(6), Selection::point(10)], 2);
        // Delete 3..7: the caret at 6 lands at 3, inside the shrunk range.
        s.map_changes(&[Change::delete(3, "abcd")], false);
        assert_eq!(ranges(&s), [(2, 3), (6, 6)]);
        assert_eq!(s.primary(), Selection::point(6));
        assert!(s.contains(2) && !s.contains(3) && !s.contains(6));
        s.clamp(4);
        assert_eq!(ranges(&s), [(2, 3), (4, 4)]);
        s.collapse_to_primary();
        assert_eq!(ranges(&s), [(4, 4)]);
    }

    #[test]
    fn motions_move_every_caret_with_its_own_column() {
        let r = Rope::from_str("abcdef\nab\nabcdef\n");
        let mut s = Selections::new(vec![Selection::point(1), Selection::point(5)], 1);
        apply_motion_all(&r, &rows(&r), &mut s, Motion::Down, false, 10, 4);
        assert_eq!(s.heads().collect::<Vec<_>>(), [8, 9], "both clamp to the short line");
        apply_motion_all(&r, &rows(&r), &mut s, Motion::Down, false, 10, 4);
        assert_eq!(s.heads().collect::<Vec<_>>(), [10 + 1, 10 + 5], "each keeps its column");
        // Carets that meet merge, and the primary survives.
        apply_motion_all(&r, &rows(&r), &mut s, Motion::LineStart, false, 10, 4);
        assert_eq!((s.len(), s.primary()), (1, Selection::point(10)));
        // Extending keeps the anchors.
        let mut s = Selections::new(vec![Selection::point(0), Selection::point(7)], 0);
        apply_motion_all(&r, &rows(&r), &mut s, Motion::LineEnd, true, 10, 4);
        assert_eq!(s.as_slice(), [Selection::new(0, 6), Selection::new(7, 9)]);
    }

    #[test]
    fn up_down_keep_desired_column() {
        let r = Rope::from_str("longer line\nab\nlonger line");
        let mut sel = Selection::point(8);
        let mut d = None;
        apply_motion(&r, &rows(&r), &mut sel, Motion::Down, false, &mut d, 10, 4);
        assert_eq!(sel.head, 12 + 2);
        apply_motion(&r, &rows(&r), &mut sel, Motion::Down, false, &mut d, 10, 4);
        assert_eq!(sel.head, 15 + 8);
    }

    #[test]
    fn up_down_keep_visual_column_across_tabs() {
        // A caret after a tab (visual column 4) lands at column 4 below.
        let r = Rope::from_str("\tab\nabcdefgh\n\t\tx");
        let mut sel = Selection::point(1);
        let mut d = None;
        apply_motion(&r, &rows(&r), &mut sel, Motion::Down, false, &mut d, 10, 4);
        assert_eq!(sel.head, 4 + 4);
        apply_motion(&r, &rows(&r), &mut sel, Motion::Down, false, &mut d, 10, 4);
        assert_eq!(sel.head, 13 + 1, "visual column 4 is after the first tab");
        apply_motion(&r, &rows(&r), &mut sel, Motion::Up, false, &mut d, 10, 4);
        assert_eq!(sel.head, 8);
    }

    fn step(text: &str, at: usize, m: Motion, extend: bool) -> Selection {
        let r = Rope::from_str(text);
        let mut sel = Selection::point(at);
        apply_motion(&r, &rows(&r), &mut sel, m, extend, &mut None, 10, 4);
        sel
    }

    #[test]
    fn left_right_step_over_grapheme_clusters() {
        let t = "e\u{301}x\nz";
        assert_eq!(step(t, 0, Motion::Right, false).head, 2);
        assert_eq!(step(t, 2, Motion::Left, false).head, 0);
        assert_eq!(step(t, 0, Motion::Right, true), Selection::new(0, 2));
        assert_eq!(step(t, 2, Motion::Left, true), Selection::new(2, 0));
        let t = "x\ne\u{301}\u{302}";
        assert_eq!(step(t, 5, Motion::Left, false).head, 2);
        assert_eq!(step(t, 2, Motion::Right, false).head, 5);
    }

    #[test]
    fn left_right_step_over_zwj_emoji_and_flags() {
        let t = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}x";
        assert_eq!(step(t, 0, Motion::Right, false).head, 5);
        assert_eq!(step(t, 5, Motion::Left, false).head, 0);
        let t = "\u{1F1E9}\u{1F1EA}\u{1F1EB}\u{1F1F7}";
        assert_eq!(step(t, 0, Motion::Right, false).head, 2);
        assert_eq!(step(t, 2, Motion::Right, false).head, 4);
        assert_eq!(step(t, 4, Motion::Left, false).head, 2);
        assert_eq!(step(t, 2, Motion::Left, false).head, 0);
    }

    #[test]
    fn left_over_a_long_regional_indicator_run_keeps_flag_pairs() {
        let t = "\u{1F1E6}".repeat(1025) + "\nz";
        assert_eq!(step(&t, 1025, Motion::Left, false).head, 1024);
        assert_eq!(step(&t, 1024, Motion::Left, false).head, 1022);
        assert_eq!(step(&t, 1024, Motion::Right, false).head, 1025);
        let t = "\u{1F1E6}".repeat(1026);
        assert_eq!(step(&t, 1026, Motion::Left, false).head, 1024);
    }

    #[test]
    fn left_right_step_one_char_in_plain_text() {
        let t = "ab\r\ncd\re";
        for (from, to) in [(0, 1), (1, 2), (2, 4), (5, 6), (6, 7), (8, 8), (3, 4)] {
            assert_eq!(step(t, from, Motion::Right, false).head, to, "right from {from}");
        }
        for (from, to) in [(4, 2), (2, 1), (7, 6), (0, 0), (3, 2)] {
            assert_eq!(step(t, from, Motion::Left, false).head, to, "left from {from}");
        }
        let r = Rope::from_str(t);
        let mut sel = Selection::new(0, 2);
        apply_motion(&r, &rows(&r), &mut sel, Motion::Right, false, &mut None, 10, 4);
        assert_eq!(sel, Selection::point(2));
        let mut sel = Selection::new(0, 2);
        apply_motion(&r, &rows(&r), &mut sel, Motion::Left, false, &mut None, 10, 4);
        assert_eq!(sel, Selection::point(0));
    }
}
