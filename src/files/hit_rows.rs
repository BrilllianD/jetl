//! Row model shared by the Find and TODO windows: file headers plus hits,
//! as indexes into the panel's `hits`.

use std::path::PathBuf;

use crate::files::find::Hit;
use crate::ui::widgets::list::ListState;

/// A list row: a file header or one hit (index into `hits`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Row {
    File { first: usize, count: usize },
    Hit(usize),
}

/// Append a hit and its row; a hit in the same file as the previous hit joins
/// that file's header, any other starts a new header.
pub(crate) fn push(hits: &mut Vec<Hit>, rows: &mut Vec<Row>, hit: Hit) {
    let i = hits.len();
    let same_file = hits.last().is_some_and(|h| h.path == hit.path);
    hits.push(hit);
    if same_file {
        if let Some(Row::File { count, .. }) = rows.iter_mut().rev().find(|r| matches!(r, Row::File { .. })) {
            *count += 1;
        }
    } else {
        rows.push(Row::File { first: i, count: 1 });
    }
    rows.push(Row::Hit(i));
}

/// Resize the list to `rows` after a batch.
pub(crate) fn sync_list(list: &mut ListState, rows: usize) {
    let first = list.len == 0;
    list.set_len(rows);
    // Start on the first hit, not its file header.
    if first && rows > 1 {
        list.select(1);
    }
}

/// File paths in row order, one per header.
pub(crate) fn files(hits: &[Hit], rows: &[Row]) -> Vec<PathBuf> {
    rows.iter().filter_map(|r| if let Row::File { first, .. } = r { Some(hits[*first].path.clone()) } else { None }).collect()
}

/// The hit under a row; a file header gives its first hit.
pub(crate) fn hit_at<'a>(hits: &'a [Hit], rows: &[Row], row: usize) -> Option<&'a Hit> {
    match rows.get(row)? {
        Row::Hit(i) => hits.get(*i),
        Row::File { first, .. } => hits.get(*first),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(path: &str, line: usize) -> Hit {
        Hit {
            path: PathBuf::from(path),
            line,
            col: 0,
            len: 1,
            preview: "x".into(),
            preview_col: 0,
            matched: "x".into(),
            excluded: false,
            rename: None,
        }
    }

    fn build(spec: &[(&str, usize)]) -> (Vec<Hit>, Vec<Row>) {
        let (mut hits, mut rows) = (Vec::new(), Vec::new());
        for (p, l) in spec {
            push(&mut hits, &mut rows, hit(p, *l));
        }
        (hits, rows)
    }

    #[test]
    fn push_groups_consecutive_hits_by_file() {
        let (_, rows) = build(&[("a", 0), ("a", 1), ("b", 0)]);
        assert_eq!(rows, [Row::File { first: 0, count: 2 }, Row::Hit(0), Row::Hit(1), Row::File { first: 2, count: 1 }, Row::Hit(2)]);
    }

    #[test]
    fn a_path_seen_again_later_starts_a_new_header() {
        let (hits, rows) = build(&[("a", 0), ("b", 0), ("a", 1)]);
        assert_eq!(rows.iter().filter(|r| matches!(r, Row::File { .. })).count(), 3);
        assert_eq!(files(&hits, &rows), [PathBuf::from("a"), PathBuf::from("b"), PathBuf::from("a")]);
    }

    #[test]
    fn hit_at_maps_a_header_to_its_first_hit() {
        let (hits, rows) = build(&[("a", 0), ("a", 1)]);
        assert_eq!(hit_at(&hits, &rows, 0), Some(&hits[0]));
        assert_eq!(hit_at(&hits, &rows, 2), Some(&hits[1]));
        assert_eq!(hit_at(&hits, &rows, 3), None);
    }

    #[test]
    fn sync_list_selects_the_first_hit_once() {
        let mut list = ListState::default();
        sync_list(&mut list, 3);
        assert_eq!(list.selected, 1);
        list.select(2);
        sync_list(&mut list, 5);
        assert_eq!(list.selected, 2);
        let mut one = ListState::default();
        sync_list(&mut one, 1);
        assert_eq!(one.selected, 0);
    }
}
