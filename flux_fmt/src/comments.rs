//! The comments of the text being formatted, and which are still to print.

use std::cell::{Cell, RefCell};
use std::ops::Range;

use flux_diagnostics::Span;

use crate::SOURCE;

/// Byte range of a `// …` comment (without its newline).
#[derive(Clone, Copy)]
pub(crate) struct Comment {
    pub start: usize,
    pub end: usize,
}

thread_local! {
    /// Every comment of the text being formatted, in order.
    static ALL: RefCell<Vec<Comment>> = const { RefCell::new(Vec::new()) };
    /// Comments inside the item being printed, not placed yet, in order.
    static PENDING: RefCell<Vec<Comment>> = const { RefCell::new(Vec::new()) };
    /// The first comment found where fmt cannot place it.
    static MISPLACED: Cell<Option<Comment>> = const { Cell::new(None) };
}

pub(crate) fn set_all(comments: Vec<Comment>) {
    ALL.with(|a| a.replace(comments));
    MISPLACED.with(|m| m.set(None));
}

/// Starts an item, whose blocks and lists take these comments.
pub(crate) fn set_pending(comments: Vec<Comment>) {
    PENDING.with(|p| p.replace(comments));
}

/// Ends an item: the first of its comments that was not placed, if any.
pub(crate) fn unplaced() -> Option<Comment> {
    let left = PENDING.with(|p| p.take());
    MISPLACED.with(|m| m.take()).or(left.first().copied())
}

/// The length of the raw string (`r"…"`, `r#"…"#`) at the start of `text`.
fn raw_string_len(text: &str) -> Option<usize> {
    let rest = text.strip_prefix('r')?;
    let hashes = rest.len() - rest.trim_start_matches('#').len();
    let body = rest[hashes..].strip_prefix('"')?;
    let close = format!("\"{}", &rest[..hashes]);
    Some(text.len() - body.len() + body.find(&close)? + close.len())
}

/// Finds `//` comments, skipping string literals (with `\` escapes) and raw
/// strings.
pub(crate) fn scan_comments(input: &str) -> Vec<Comment> {
    let bytes = input.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let mut in_string = false;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if in_string => i += 1,
            b'"' => in_string = !in_string,
            b'r' if !in_string
                && !(i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_')) =>
            {
                if let Some(len) = raw_string_len(&input[i..]) {
                    i += len;
                    continue;
                }
            }
            b'/' if !in_string && bytes.get(i + 1) == Some(&b'/') => {
                let end = input[i..].find('\n').map_or(input.len(), |n| i + n);
                out.push(Comment {
                    start: i,
                    end: input[i..end].trim_end().len() + i,
                });
                i = end;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    out
}

/// The spans of the parser run through trailing whitespace and comments up to
/// the next token; the range up to the last real token.
pub(crate) fn trimmed(span: Span) -> Range<usize> {
    SOURCE.with(|source| {
        ALL.with(|all| {
            let (source, all) = (source.borrow(), all.borrow());
            let bytes = source.as_bytes();
            let mut end = span.end;
            while end > span.start {
                let last = end - 1;
                let before = all.partition_point(|c| c.start <= last);
                match before.checked_sub(1).map(|i| all[i]) {
                    Some(c) if last < c.end => end = c.start,
                    _ if bytes[last].is_ascii_whitespace() => end = last,
                    _ => break,
                }
            }
            span.start..end
        })
    })
}

/// Whether a comment starts in `range`.
pub(crate) fn has_comment(range: Range<usize>) -> bool {
    ALL.with(|all| {
        let all = all.borrow();
        let next = all.partition_point(|c| c.start < range.start);
        all.get(next).is_some_and(|c| c.start < range.end)
    })
}

/// Where the source has the first `token` at or after `from`, outside
/// comments.
pub(crate) fn position_after(from: usize, token: &str) -> usize {
    SOURCE.with(|source| {
        ALL.with(|all| {
            let (source, all) = (source.borrow(), all.borrow());
            let mut at = from;
            while let Some(found) = source.get(at..).and_then(|rest| rest.find(token)) {
                let found = at + found;
                let before = all.partition_point(|c| c.start <= found);
                match before.checked_sub(1).map(|i| all[i]) {
                    Some(c) if found < c.end => at = c.end,
                    _ => return found,
                }
            }
            from
        })
    })
}

fn text(comment: Comment) -> String {
    SOURCE.with(|s| s.borrow()[comment.start..comment.end].to_string())
}

/// Removes and returns the pending comments that start before `pos`.
pub(crate) fn take_comments(pos: usize) -> Vec<String> {
    PENDING.with(|p| {
        let mut p = p.borrow_mut();
        let n = p.partition_point(|c| c.start < pos);
        p.drain(..n).map(text).collect()
    })
}

/// Removes and returns a pending comment on the source line of `from`, after
/// it and before `limit`.
pub(crate) fn take_same_line(from: usize, limit: usize) -> Option<String> {
    PENDING.with(|p| {
        let mut p = p.borrow_mut();
        let first = *p.first()?;
        let same_line = first.start >= from
            && first.start < limit
            && SOURCE.with(|s| !s.borrow()[from..first.start].contains('\n'));
        same_line.then(|| text(p.remove(0)))
    })
}

/// Pending comments before `pos` were passed without a place to print them:
/// the input is refused.
pub(crate) fn misplace_before(pos: usize) {
    PENDING.with(|p| {
        let mut p = p.borrow_mut();
        let n = p.partition_point(|c| c.start < pos);
        let first = p.drain(..n).next();
        MISPLACED.with(|m| m.set(m.get().or(first)));
    });
}
