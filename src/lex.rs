//! The few RON tokens that have to be skipped whole to read a document
//! without parsing it: comments, strings, chars and raw strings, lexed the way
//! `ron` lexes them. The secrets are found in a document with them, and the
//! language server masks what its grammar mis-lexes and finds the cursor's
//! context with them, so the two can't disagree about where a comment ends.

/// The index just past the comment, string or char literal starting at
/// `bytes[i]`, if one starts there; past `bytes.len()` when it runs to the end
/// of `bytes` without being closed, a line comment included.
///
/// Raw strings are not recognised here: see [`raw_string_end`].
pub(crate) fn skip_comment_or_quoted(bytes: &[u8], i: usize) -> Option<usize> {
    comment_end(bytes, i).or_else(|| quoted_end(bytes, i))
}

/// The index just past the comment starting at `bytes[i]`, if one does; past
/// `bytes.len()` when it is never closed.
pub(crate) fn comment_end(bytes: &[u8], i: usize) -> Option<usize> {
    let unterminated = bytes.len() + 1;
    match bytes.get(i..)? {
        [b'/', b'/', ..] => Some(memchr(b'\n', bytes, i).map_or(unterminated, |nl| nl + 1)),
        [b'/', b'*', ..] => {
            // RON's block comments nest.
            let mut depth = 1;
            let mut j = i + 2;
            while j < bytes.len() {
                if bytes[j..].starts_with(b"/*") {
                    depth += 1;
                    j += 2;
                } else if bytes[j..].starts_with(b"*/") {
                    depth -= 1;
                    j += 2;
                    if depth == 0 {
                        return Some(j);
                    }
                } else {
                    j += 1;
                }
            }
            Some(unterminated)
        }
        _ => None,
    }
}

/// The index just past the string or char literal starting at `bytes[i]`, if
/// one does; past `bytes.len()` when it is never closed.
pub(crate) fn quoted_end(bytes: &[u8], i: usize) -> Option<usize> {
    let quote = *bytes.get(i).filter(|b| matches!(b, b'"' | b'\''))?;
    let mut j = i + 1;
    while j < bytes.len() && bytes[j] != quote {
        j += if bytes[j] == b'\\' { 2 } else { 1 };
    }
    Some(if j < bytes.len() {
        j + 1
    } else {
        bytes.len() + 1
    })
}

/// The index just past the raw string whose `#`s and opening quote start at
/// `bytes[i]`, right after its `r` (or `br`), if one does and is closed.
pub(crate) fn raw_string_end(bytes: &[u8], i: usize) -> Option<usize> {
    let hashes = bytes.get(i..)?.iter().take_while(|&&b| b == b'#').count();
    if bytes.get(i + hashes) != Some(&b'"') {
        return None;
    }
    let mut j = i + hashes + 1;
    while let Some(quote) = memchr(b'"', bytes, j) {
        let end = quote + 1 + hashes;
        if bytes
            .get(quote + 1..end)
            .is_some_and(|closing| closing.iter().all(|&b| b == b'#'))
        {
            return Some(end);
        }
        j = quote + 1;
    }
    None
}

/// The index of the first `needle` in `bytes` at or after `from`.
pub(crate) fn memchr(needle: u8, bytes: &[u8], from: usize) -> Option<usize> {
    bytes
        .get(from..)?
        .iter()
        .position(|&b| b == needle)
        .map(|at| from + at)
}
