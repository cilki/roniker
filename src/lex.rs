//! A RON document as a list of tokens, lexed the way `ron` lexes it, for what
//! has to be read out of one without parsing it. The secrets are found in a
//! document with them, and the language server masks what its grammar mis-lexes
//! and finds the cursor's context with them, so none of these can disagree
//! about where a comment or a string ends.

use std::ops::Range;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Token {
    pub kind: TokenKind,
    /// Where it is in the document. It ends past the document's own end when
    /// it is a comment, a string or a char that is never closed, a line comment
    /// without a line break after it included.
    pub span: Range<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TokenKind {
    /// `// ...`, its line break included, or `/* ... */`.
    Comment,
    /// A string or a char, raw (`r#"..."#`) and byte ones (`b"..."`,
    /// `br"..."`, `b'a'`) included. A raw string that is never closed is not
    /// one: its `r` is a name.
    Quoted,
    /// A name, a raw identifier (`r#max-size`) included.
    Name,
    /// A number, with its sign and its type suffix.
    Number,
    /// Any other character, all of them ASCII: a delimiter, a separator.
    Other(u8),
}

/// The tokens of `document`, in order, the whitespace between them left out.
pub(crate) fn tokens(document: &str) -> impl Iterator<Item = Token> + Clone {
    let bytes = document.as_bytes();
    let mut at = 0;
    std::iter::from_fn(move || {
        at += run(bytes, at, |b| b.is_ascii_whitespace());
        let start = at;
        let (kind, end) = token_at(bytes, start)?;
        at = end;
        Some(Token {
            kind,
            span: start..end,
        })
    })
}

/// The kind of the token starting at `bytes[i]` and the index just past it.
fn token_at(bytes: &[u8], i: usize) -> Option<(TokenKind, usize)> {
    let is_name = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || !b.is_ascii();

    Some(match *bytes.get(i)? {
        b'/' => match comment_end(bytes, i) {
            Some(end) => (TokenKind::Comment, end),
            None => (TokenKind::Other(b'/'), i + 1),
        },
        b'"' | b'\'' => (TokenKind::Quoted, quoted_end(bytes, i)),
        b @ (b'0'..=b'9' | b'+' | b'-' | b'.') => match number_end(bytes, i) {
            Some(end) => (TokenKind::Number, end),
            None => (TokenKind::Other(b), i + 1),
        },
        b if is_name(b) => {
            let end = i + run(bytes, i, is_name);
            let quoted = match (&bytes[i..end], bytes.get(end)) {
                (b"b", Some(b'"' | b'\'')) => Some(quoted_end(bytes, end)),
                (b"r" | b"br", _) => raw_string_end(bytes, end),
                _ => None,
            };
            if let Some(end) = quoted {
                return Some((TokenKind::Quoted, end));
            }
            // A raw identifier's name may hold these on top of what a plain
            // one's does. A `#` with no name after it is no part of one.
            let raw_name = match bytes[i..].starts_with(b"r#") && end == i + 1 {
                true => run(bytes, end + 1, |b| is_name(b) || b"+-.".contains(&b)),
                false => 0,
            };
            (TokenKind::Name, end + raw_name + usize::from(raw_name > 0))
        }
        b => (TokenKind::Other(b), i + 1),
    })
}

/// How many bytes from `bytes[i]` on are ones that `belongs` takes.
fn run(bytes: &[u8], i: usize, belongs: impl Fn(u8) -> bool) -> usize {
    let rest = bytes.get(i..).unwrap_or_default();
    rest.iter().take_while(|&&b| belongs(b)).count()
}

/// The index just past the comment starting at `bytes[i]`, if one does; past
/// `bytes.len()` when it is never closed.
fn comment_end(bytes: &[u8], i: usize) -> Option<usize> {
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

/// The index just past the string or char whose opening quote is `bytes[i]`;
/// past `bytes.len()` when it is never closed.
fn quoted_end(bytes: &[u8], i: usize) -> usize {
    let mut j = i + 1;
    while j < bytes.len() && bytes[j] != bytes[i] {
        j += if bytes[j] == b'\\' { 2 } else { 1 };
    }
    j.min(bytes.len()) + 1
}

/// The index just past the raw string whose `#`s and opening quote start at
/// `bytes[i]`, right after its `r` (or `br`), if one does and is closed.
fn raw_string_end(bytes: &[u8], i: usize) -> Option<usize> {
    let hashes = run(bytes, i, |b| b == b'#');
    if bytes.get(i + hashes) != Some(&b'"') {
        return None;
    }
    let mut j = i + hashes + 1;
    while let Some(quote) = memchr(b'"', bytes, j) {
        if run(bytes, quote + 1, |b| b == b'#') >= hashes {
            return Some(quote + 1 + hashes);
        }
        j = quote + 1;
    }
    None
}

/// The index just past the number starting at `bytes[i]`, if one does: a digit,
/// with or without a sign and a point in front, and the letters, digits and
/// points after it, or a signed `inf` or `NaN`.
fn number_end(bytes: &[u8], i: usize) -> Option<usize> {
    let sign = usize::from(matches!(bytes[i], b'+' | b'-'));
    let length = run(bytes, i + sign, |b| {
        b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.')
    });
    let end = i + sign + length;
    // `inf` and `NaN` without a sign are names.
    let is_number = match &bytes[i + sign..end] {
        b"inf" | b"NaN" => sign == 1,
        [b'.', digit, ..] | [digit, ..] => digit.is_ascii_digit(),
        [] => false,
    };
    is_number.then_some(end)
}

/// The index of the first `needle` in `bytes` at or after `from`.
fn memchr(needle: u8, bytes: &[u8], from: usize) -> Option<usize> {
    bytes
        .get(from..)?
        .iter()
        .position(|&b| b == needle)
        .map(|at| from + at)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each token is told from the one after it where `ron` tells them apart,
    /// and one that is never closed runs past the end of the document.
    #[test]
    fn test_tokens() {
        use TokenKind::*;

        for (document, expected) in [
            (
                "Ré(r#a-b: -1.5e3u8)",
                vec![
                    (Name, "Ré"),
                    (Other(b'('), "("),
                    (Name, "r#a-b"),
                    (Other(b':'), ":"),
                    (Number, "-1.5e3u8"),
                    (Other(b')'), ")"),
                ],
            ),
            (
                r###""a\"b" '"' r#"c"d"# b"\"" br"\" b'e' r"f"###,
                vec![
                    (Quoted, r#""a\"b""#),
                    (Quoted, "'\"'"),
                    (Quoted, r###"r#"c"d"#"###),
                    (Quoted, r#"b"\"""#),
                    (Quoted, r#"br"\""#),
                    (Quoted, "b'e'"),
                    // A raw string with no end.
                    (Name, "r"),
                    (Quoted, "\"f"),
                ],
            ),
            (
                "+.5 -inf inf - .a r# /* /* */ / */ // b",
                vec![
                    (Number, "+.5"),
                    (Number, "-inf"),
                    (Name, "inf"),
                    (Other(b'-'), "-"),
                    (Other(b'.'), "."),
                    (Name, "a"),
                    (Name, "r"),
                    (Other(b'#'), "#"),
                    (Comment, "/* /* */ / */"),
                    (Comment, "// b"),
                ],
            ),
        ] {
            let found: Vec<_> = tokens(document)
                .map(|token| {
                    let end = token.span.end.min(document.len());
                    (token.kind, &document[token.span.start..end])
                })
                .collect();
            assert_eq!(found, expected, "{document}");
        }

        for (document, closed) in [
            ("'a", false),
            ("/* a", false),
            ("// a", false),
            ("'a'", true),
        ] {
            let last = tokens(document).last().unwrap();
            assert_eq!(last.span.end <= document.len(), closed, "{document}");
        }
    }
}
