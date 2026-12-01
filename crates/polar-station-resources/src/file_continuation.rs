//! Reconstruct only the adjoining text around a hit. No path candidates or I/O.
use crate::{DisplayRowBoundary, FileReference, PathFlavor, PathForm, SourcePath, TextRange};
use typed_path::{Utf8UnixPath, Utf8WindowsPath};

pub(crate) struct LogicalText {
    pub text: String,
    pub hit: usize,
    offsets: Vec<usize>,
    pub continued: bool,
    pub first_row: usize,
    pub last_row: usize,
}
impl LogicalText {
    pub fn ranges(&self, range: TextRange) -> Vec<TextRange> {
        let mut result: Vec<TextRange> = Vec::new();
        for &offset in &self.offsets[range.start..range.end] {
            if let Some(last) = result.last_mut().filter(|r| r.end == offset) {
                last.end += 1;
            } else {
                result.push(TextRange {
                    start: offset,
                    end: offset + 1,
                });
            }
        }
        result
    }
}

struct Row<'a> {
    start: usize,
    text: &'a str,
    soft: bool,
}

/// Native soft wraps are authoritative. Hard rows use adjoining reference
/// boundaries; no permutations of first/last rows and no original-message search.
pub(crate) fn reconstruct(
    text: &str,
    hit: usize,
    boundaries: &[DisplayRowBoundary],
    selection: bool,
    flavor: PathFlavor,
) -> Option<(LogicalText, Option<LogicalText>)> {
    let mut start = 0;
    let mut display_rows = boundaries.iter().peekable();
    let rows: Vec<_> = text
        .split_inclusive('\n')
        .map(|part| {
            let end = start + part.len();
            while display_rows.peek().is_some_and(|b| b.end < end) {
                display_rows.next();
            }
            let soft = display_rows
                .peek()
                .is_some_and(|b| b.end == end && b.soft_wrap);
            let row = Row {
                start,
                text: part.trim_end_matches(['\r', '\n']),
                soft,
            };
            start = end;
            row
        })
        .collect();
    let clicked = rows
        .iter()
        .position(|r| r.start <= hit && hit < r.start + r.text.len())?;
    if selection {
        return Some((join_rows(&rows, hit, 0, rows.len() - 1)?, None));
    }
    let joins: Vec<_> = rows
        .windows(2)
        .map(|pair| boundary(&pair[0], &pair[1], flavor))
        .collect();
    let (first, last) = extent(&joins, clicked, None);
    let logical = join_rows(&rows, hit, first, last)?;
    // Inspect the default span and its two boundaries, changing at most one edge.
    let alternate = (first.saturating_sub(1)..=last)
        .filter(|&edge| matches!(joins.get(edge), Some(RowJoin::Either { .. })))
        .min_by_key(|&edge| rows[edge + 1].start.abs_diff(hit))
        .and_then(|edge| {
            let (first, last) = extent(&joins, clicked, Some(edge));
            join_rows(&rows, hit, first, last)
        });
    Some((logical, alternate))
}

fn extent(joins: &[RowJoin], clicked: usize, flipped: Option<usize>) -> (usize, usize) {
    let connects = |edge| match joins[edge] {
        RowJoin::Split => false,
        RowJoin::Join => true,
        RowJoin::Either { join } => join != (flipped == Some(edge)),
    };
    let (mut first, mut last) = (clicked, clicked);
    while first > 0 && connects(first - 1) {
        first -= 1;
    }
    while last < joins.len() && connects(last) {
        last += 1;
    }
    (first, last)
}

fn join_rows(rows: &[Row<'_>], hit: usize, first: usize, last: usize) -> Option<LogicalText> {
    let mut joined = String::new();
    let mut offsets = Vec::new();
    for index in first..=last {
        let row = &rows[index];
        let mut part = row.text;
        // Only display-edge whitespace is removed. Preserve row-internal spaces,
        // and all spaces on a known soft wrap.
        if index > first && !rows[index - 1].soft {
            part = part.trim_start_matches([' ', '\t']);
        }
        if index < last && !row.soft {
            part = part.trim_end_matches([' ', '\t']);
        }
        let begin = part.as_ptr() as usize - row.text.as_ptr() as usize;
        joined.push_str(part);
        offsets.extend((0..part.len()).map(|i| row.start + begin + i));
    }
    let mapped_hit = offsets.iter().position(|&p| p == hit)?;
    Some(LogicalText {
        text: joined,
        hit: mapped_hit,
        offsets,
        continued: first != last,
        first_row: first + 1,
        last_row: last + 1,
    })
}

enum RowJoin {
    Split,
    Join,
    Either { join: bool },
}

fn boundary(previous: &Row<'_>, next: &Row<'_>, flavor: PathFlavor) -> RowJoin {
    use RowJoin::{Either, Join, Split};
    if previous.soft {
        return Join;
    }
    let left = previous.text.trim_end();
    let right = next.text.trim();
    if left.trim().is_empty() || right.is_empty() || independent_row(right) || prompt(left.trim()) {
        return Split;
    }
    let left_reference = left
        .char_indices()
        .next_back()
        .and_then(|(last, _)| crate::file_matcher::reference_at(left, last, flavor));
    let wrapped = left.starts_with(['\'', '"', '`', '[']);
    if left_reference
        .as_ref()
        .is_some_and(|found| wrapped && found.range.start == 0)
        || (left_reference.is_none() && left.ends_with([')', ']', '"', '\'', '`']))
    {
        return Split;
    }
    if let Some(right_start) = rooted_start(right, flavor) {
        if wrapped && left_reference.is_some() {
            return Join;
        }
        if matches!(right_start, RootedStart::Explicit)
            || left_reference
                .as_ref()
                .is_some_and(|found| ends_with_file_name(&found.reference, flavor))
        {
            return Split;
        }
        if left_reference.is_some() {
            return Either { join: true };
        }
        if crate::file_matcher::bare_component(left.trim_start()) {
            return Either {
                join: matches!(right_start, RootedStart::SlashComponent),
            };
        }
        return Split;
    }
    // Ordinary multiword prose is a paragraph boundary. A filename can have
    // spaces, so a path-shaped trailing word remains part of the same chain.
    let last_word = right.split_whitespace().next_back().unwrap_or(right);
    if right.split_whitespace().count() > 1
        && !last_word.contains(['/', '\\', '.'])
        && !completes_parenthesized_reference(left, right, flavor)
    {
        return Split;
    }
    Join
}

fn ends_with_file_name(reference: &FileReference, flavor: PathFlavor) -> bool {
    let path = reference.path.as_str();
    if path.ends_with('/') || (flavor == PathFlavor::Windows && path.ends_with('\\')) {
        return false;
    }
    let name = match flavor {
        PathFlavor::Posix => Utf8UnixPath::new(path).file_name(),
        PathFlavor::Windows => Utf8WindowsPath::new(path).file_name(),
    };
    reference.location.is_some()
        || name.is_some_and(|name| crate::file_matcher::file_shaped(name, flavor))
}

enum RootedStart {
    Explicit,
    SlashComponent,
    SlashPath,
}

fn rooted_start(row: &str, flavor: PathFlavor) -> Option<RootedStart> {
    let found = crate::file_matcher::reference_at(row, 0, flavor)?;
    // A closing wrapper can belong to a reference started on an earlier row.
    if row[found.range.end..].starts_with([')', ']', '\'', '"', '`']) {
        return None;
    }
    let path = SourcePath {
        flavor,
        text: found.reference.path,
    };
    if path.form() != PathForm::Absolute {
        return None;
    }
    if flavor != PathFlavor::Posix || !row.starts_with('/') {
        return Some(RootedStart::Explicit);
    }
    if Utf8UnixPath::new(&path.text).components().count() <= 2 && !path.text.ends_with('/') {
        Some(RootedStart::SlashComponent)
    } else {
        Some(RootedStart::SlashPath)
    }
}

fn completes_parenthesized_reference(left: &str, right: &str, flavor: PathFlavor) -> bool {
    let mut depth = 0;
    let opening = left.char_indices().rev().find_map(|(index, c)| match c {
        ')' => {
            depth += 1;
            None
        }
        '(' if depth == 0 => Some(index),
        '(' => {
            depth -= 1;
            None
        }
        _ => None,
    });
    let Some(opening) = opening else { return false };
    let prefix = &left[opening + 1..];
    if prefix.is_empty() {
        return false;
    }
    depth = 0;
    let closing = right.char_indices().find_map(|(index, c)| match c {
        '(' => {
            depth += 1;
            None
        }
        ')' if depth == 0 => Some(index),
        ')' => {
            depth -= 1;
            None
        }
        _ => None,
    });
    let Some(closing) = closing.filter(|index| *index > 0) else {
        return false;
    };
    let joined = format!("{prefix}{}", &right[..closing]);
    crate::file_matcher::reference_at(&joined, 0, flavor)
        .is_some_and(|found| found.range.end == joined.len())
}
fn independent_row(text: &str) -> bool {
    if prompt(text)
        || text.starts_with(['•', '│', '>'])
        || text.starts_with("# ")
        || text.starts_with("- ")
        || text.starts_with("* ")
        || text.starts_with("$ ")
    {
        return true;
    }
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0 && (text[digits..].starts_with(". ") || text[digits..].starts_with(") "))
}

fn prompt(text: &str) -> bool {
    matches!(text, "$" | "#" | "%" | ">")
}
