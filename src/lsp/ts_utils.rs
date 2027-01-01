/// Tree-sitter utilities for RON LSP
/// This module provides high-level helpers for working with tree-sitter AST nodes
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashSet;

use tower_lsp_server::ls_types::{Position, Range};
use tree_sitter::{Node, Parser, Point, Tree};

use crate::lex::{raw_string_end, skip_comment_or_quoted};
use crate::rust_analyzer::RustAnalyzer;

/// `content` with what the RON grammar mis-lexes rewritten, byte for byte, as
/// something it lexes correctly, for tree-sitter to parse in its place: every
/// raw string (`r"..."`, `r#"..."#`, ...) and byte string (`b"..."`,
/// `br"..."`) as an ordinary quoted string, and every number's type suffix
/// (`5u8`, `1.5f32`) as digit separators, and the parentheses around nothing or
/// around one value (`( )`, `(5)`) as brackets.
///
/// The grammar knows no byte strings. It reads `b"ab"` as the name `b` and a
/// string, an `ERROR` that leaves a document `ron` reads into a
/// `#[serde(with = "serde_bytes")]` field unformattable. Which types a byte
/// string fits is the diagnostics' to judge, from the literal's own text.
///
/// The grammar knows no number suffixes. It reads `5u8` as the integer `5` and
/// an `ERROR` holding `u8`, which breaks the value around it — `Some(30u64)`
/// stops being a `Some` at all — though `ron` reads it fine.
///
/// Nor does it know a float with no digit before its point, `.5`, which `ron`
/// reads as `0.5`. The grammar reads it as an `ERROR` holding the `.` and the
/// integer `5`, so the value was checked as an integer — `port: .5` for a
/// `u16` went unreported — and the document was never formatted. The point
/// and the first digit trade places, `5.`, a float of the same length.
///
/// The RON grammar lexes a raw string as `r`, any `#`s, `"`, as much as it can
/// of the rest of the line, and a last `"`. That is the longest match, not the
/// first closing delimiter, so `host: r"h", user: "u"` reads as one field whose
/// value runs to the last quote on the line — `user` vanishes from the tree and
/// is reported missing — and a raw string spanning lines does not lex at all.
///
/// The grammar's block comment neither nests nor closes on a `*/` whose `*`
/// ends an even run of them, where `ron`'s does both: `/* a /* b */ c */` ends at
/// the first `*/` for the grammar, leaving ` c */` as an `ERROR`, and
/// `/** doc **/` or `/***/` runs on to the next `*/` in the file, or to its
/// end. The `*`s and `/`s inside such a comment become spaces, which leaves
/// its outer `/*` and `*/` the only delimiters the grammar sees.
///
/// The grammar has `()` for a single token and wants two values in a tuple, so
/// it knows neither `( )` — an unnamed struct the moment Enter is pressed
/// between its parentheses — nor `(5)` or `(5,)`. The `ERROR` each leaves takes
/// the field it is the value of with it, and the server reported a field the
/// document writes as missing and stopped checking the ones around it. As
/// `[ ]`, `[5]` and `[5,]` the grammar reads all three, comments inside
/// included. [`value_kind`] tells what such a node is from the parenthesis
/// `content` still has there. Parentheses after a name (`Foo( )`, `Foo(5)`)
/// are left alone: the grammar reads those.
///
/// The grammar has `true` and `false` for booleans wherever they are written,
/// so a field of that name, `(true: 1)`, broke the struct around it. `ron` reads
/// a name there, and an identifier of the same length stands in for it. A map's
/// key, `{true: 1}`, is left the boolean it may well be.
///
/// Masking keeps every byte offset, row and column where it was, so the nodes
/// tree-sitter returns still line up with `content`, and their text is still
/// read from `content`: only the tree's shape comes from the masked text. Only
/// ASCII bytes are rewritten, so the result stays valid UTF-8. The opening
/// `r`/`#`s/`"` become `"` and filler, the contents keep everything but the
/// `"`s and `\`s that would end or escape a quoted string, and the closing
/// `"`/`#`s become filler and `"`.
///
/// Comments, strings and chars are skipped the way RON lexes them, so an `r"`
/// inside one is left alone. Borrowed when there is nothing to mask, which is
/// almost always.
pub fn mask_for_grammar(content: &str) -> Cow<'_, str> {
    let bytes = content.as_bytes();
    let mut masked: Option<Vec<u8>> = None;
    let mut delimiters = Delimiters::default();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(end) = skip_comment_or_quoted(bytes, i) {
            if bytes[i] != b'/' {
                delimiters.token(false);
            }
            // A block comment the grammar would close early, or not at all.
            if bytes[i..].starts_with(b"/*") && end <= bytes.len() {
                let interior = i + 2..end - 2;
                let body = &bytes[interior.clone()];
                // The grammar reads a `*` and the byte after it as one, so it
                // only closes on a `*/` whose `*` ends an odd run of them.
                let trailing_stars = body.iter().rev().take_while(|&&b| b == b'*').count();
                if body.windows(2).any(|w| w == b"/*") || trailing_stars % 2 == 1 {
                    let out = masked.get_or_insert_with(|| bytes.to_vec());
                    for b in &mut out[interior] {
                        if matches!(*b, b'*' | b'/') {
                            *b = b' ';
                        }
                    }
                }
            }
            i = end;
            continue;
        }
        match bytes[i] {
            b if b.is_ascii_alphabetic() || b == b'_' => {
                delimiters.token(true);
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                // A byte string, `b"..."`: the grammar knows no `b` prefix and
                // reads it as a name followed by a string. Moving its opening
                // quote onto the `b` leaves a string spanning all of it, with
                // contents and escapes the grammar reads as it is.
                if &bytes[start..i] == b"b"
                    && bytes.get(i) == Some(&b'"')
                    && let Some(end) = skip_comment_or_quoted(bytes, i)
                {
                    let out = masked.get_or_insert_with(|| bytes.to_vec());
                    out[start] = b'"';
                    out[i] = b'x';
                    delimiters.token(false);
                    i = end;
                    continue;
                }
                if matches!(&bytes[start..i], b"true" | b"false")
                    && delimiters.in_parentheses()
                    && next_token(bytes, i) == Some(b':')
                {
                    masked.get_or_insert_with(|| bytes.to_vec())[start] = b'_';
                    continue;
                }
                // `r"..."`, or the raw byte string `br"..."`, whose `b` is
                // masked along with the `r`.
                if !matches!(&bytes[start..i], b"r" | b"br") {
                    continue;
                }
                let r = start;
                let hashes = bytes[i..].iter().take_while(|&&b| b == b'#').count();
                let open_quote = i + hashes;
                if bytes.get(open_quote) != Some(&b'"') {
                    // A raw identifier such as `r#type` or `r#max-size`, which
                    // the grammar reads as an `ERROR` holding `r#` and then
                    // whatever part of the name it can lex. Its `#` and the
                    // `.`, `+` and `-` only a raw identifier may hold become
                    // `_`, which leaves one identifier spanning all of it.
                    if r == start && hashes == 1 {
                        let name_len = bytes[i + 1..]
                            .iter()
                            .take_while(|&&b| is_raw_identifier_byte(b))
                            .count();
                        if name_len > 0 {
                            let out = masked.get_or_insert_with(|| bytes.to_vec());
                            for b in &mut out[i..i + 1 + name_len] {
                                if !(b.is_ascii_alphanumeric() || *b == b'_') {
                                    *b = b'_';
                                }
                            }
                            i += 1 + name_len;
                        }
                    }
                    continue;
                }
                let body = open_quote + 1;
                // Unterminated: everything after it is its contents, so there is
                // nothing further to find, and nothing that masking would help.
                let Some(end) = raw_string_end(bytes, i) else {
                    break;
                };
                let close = end - 1 - hashes;
                delimiters.token(false);

                let out = masked.get_or_insert_with(|| bytes.to_vec());
                out[r] = b'"';
                for b in &mut out[r + 1..body] {
                    *b = b'x';
                }
                for b in &mut out[body..close] {
                    if matches!(*b, b'"' | b'\\') {
                        *b = b'x';
                    }
                }
                for b in &mut out[close..end - 1] {
                    *b = b'x';
                }
                out[end - 1] = b'"';
                i = end;
            }
            // A number. Identifiers are consumed whole above, so a digit here
            // always starts a literal and never sits inside a name.
            b'0'..=b'9' => {
                delimiters.token(false);
                let start = i;
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'.'))
                {
                    i += 1;
                }
                if let Some(suffix) = number_suffix(&content[start..i]) {
                    // The grammar's number tokens take `_` anywhere after the
                    // first digit, so filling the suffix with it keeps the
                    // literal one token spanning the whole of what was written.
                    let out = masked.get_or_insert_with(|| bytes.to_vec());
                    out[i - suffix.len()..i].fill(b'_');
                }
            }
            // A sign, which `ron` reads on any number: the grammar knows `-` on
            // one, but not `+`, and no sign at all on `inf` or `NaN`, so
            // `+80`, `-inf` and `+NaN` each read as an `ERROR` and a value.
            // The one inside an exponent (`1e+3`) is turned into a `-` as well,
            // which leaves the float the float it was.
            b'+' | b'-' => {
                delimiters.token(false);
                let word = &bytes[i + 1..];
                let word = &word[..word
                    .iter()
                    .take_while(|b| b.is_ascii_alphanumeric() || **b == b'_')
                    .count()];
                if matches!(word, b"inf" | b"NaN") {
                    // A float literal of the same length.
                    let out = masked.get_or_insert_with(|| bytes.to_vec());
                    out[i..i + 4].copy_from_slice(b"-0.0");
                    i += 4;
                } else {
                    let leading_point = bytes.get(i + 1) == Some(&b'.')
                        && bytes.get(i + 2).is_some_and(u8::is_ascii_digit);
                    if bytes[i] == b'+'
                        && (word.first().is_some_and(u8::is_ascii_digit) || leading_point)
                    {
                        // The number itself, its suffix included, is masked by
                        // the arm above on the next byte.
                        masked.get_or_insert_with(|| bytes.to_vec())[i] = b'-';
                    }
                    i += 1;
                }
            }
            // A float written without a digit before its point, `.5`. Numbers
            // are consumed whole above, so a `.` here never sits inside one.
            // Swapping the point with the digit after it gives `5.`, which
            // the grammar reads as a float; the rest of the literal, a suffix
            // included, is left to the number arm on the next byte.
            b'.' if bytes.get(i + 1).is_some_and(u8::is_ascii_digit) => {
                let out = masked.get_or_insert_with(|| bytes.to_vec());
                out.swap(i, i + 1);
                i += 1;
            }
            b'(' | b'[' | b'{' => {
                delimiters.open(bytes[i], i);
                i += 1;
            }
            b')' | b']' | b'}' => {
                if let Some(open) = delimiters.close(bytes[i], i) {
                    let out = masked.get_or_insert_with(|| bytes.to_vec());
                    out[open] = b'[';
                    out[i] = b']';
                }
                i += 1;
            }
            b',' | b':' => {
                delimiters.separator(bytes[i]);
                i += 1;
            }
            b if b.is_ascii_whitespace() => i += 1,
            // Anything outside ASCII is part of a name.
            b => {
                delimiters.token(!b.is_ascii());
                i += 1;
            }
        }
    }
    match masked {
        // Only ASCII bytes were replaced, and only with ASCII bytes.
        Some(out) => Cow::Owned(String::from_utf8(out).expect("masking keeps UTF-8 valid")),
        None => Cow::Borrowed(content),
    }
}

/// The delimiters open at one point of [`mask_for_grammar`]'s pass over a
/// document, which finds the parentheses the grammar can't read with them.
#[derive(Default)]
struct Delimiters {
    open: Vec<OpenDelimiter>,
    /// Whether the last token, comments aside, was a name: the parentheses
    /// after one are its struct's or variant's.
    after_name: bool,
}

struct OpenDelimiter {
    byte: u8,
    at: usize,
    /// Whether this is a parenthesis with no name in front, holding no more
    /// so far than one value and a comma after it.
    single: bool,
    has_value: bool,
    has_comma: bool,
}

impl Delimiters {
    /// Pass a token that is no delimiter or separator, `name` telling whether
    /// it is a name.
    fn token(&mut self, name: bool) {
        self.after_name = name;
        if let Some(around) = self.open.last_mut() {
            around.single &= !around.has_comma;
            around.has_value = true;
        }
    }

    /// Whether the innermost open delimiter is a parenthesis.
    fn in_parentheses(&self) -> bool {
        self.open.last().is_some_and(|around| around.byte == b'(')
    }

    fn separator(&mut self, byte: u8) {
        self.after_name = false;
        if let Some(around) = self.open.last_mut() {
            around.single &= byte == b',' && around.has_value && !around.has_comma;
            around.has_comma = true;
        }
    }

    fn open(&mut self, byte: u8, at: usize) {
        let single = byte == b'(' && !self.after_name;
        self.token(false);
        self.open.push(OpenDelimiter {
            byte,
            at,
            single,
            has_value: false,
            has_comma: false,
        });
    }

    /// Pass the closing delimiter `byte` at `at`. Returns where the
    /// parenthesis it closes was opened when the grammar can't read the two:
    /// they hold one value, or nothing but don't touch.
    fn close(&mut self, byte: u8, at: usize) -> Option<usize> {
        self.after_name = false;
        let open = self.open.pop()?;
        let matching = matches!(
            (open.byte, byte),
            (b'(', b')') | (b'[', b']') | (b'{', b'}')
        );
        (matching && open.single && (open.has_value || open.at + 1 < at)).then_some(open.at)
    }
}

/// The first byte at or after `i` that is neither whitespace nor in a comment.
fn next_token(bytes: &[u8], mut i: usize) -> Option<u8> {
    loop {
        match *bytes.get(i)? {
            b if b.is_ascii_whitespace() => i += 1,
            b'/' => i = skip_comment_or_quoted(bytes, i)?,
            b => return Some(b),
        }
    }
}

/// An ASCII byte `ron` takes in a raw identifier's name: what a plain
/// identifier takes, and `.`, `+` and `-`.
fn is_raw_identifier_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'+' | b'-')
}

/// The type suffixes `ron` reads on a number literal.
pub const NUMBER_SUFFIXES: [&str; 12] = [
    "i8", "i16", "i32", "i64", "i128", "u8", "u16", "u32", "u64", "u128", "f32", "f64",
];

/// The type suffix a number literal is written with — `u8` in `5u8`, `f32` in
/// `1.5f32` — if it has one.
///
/// A hexadecimal literal takes no float suffix: `f` is one of its digits, so
/// `0x1f32` is the number 0x1f32 to `ron` too.
pub fn number_suffix(literal: &str) -> Option<&'static str> {
    let digits = literal.trim_start_matches(['-', '+']);
    let hex = digits.starts_with("0x");
    NUMBER_SUFFIXES.into_iter().find(|suffix| {
        digits.len() > suffix.len() && digits.ends_with(suffix) && !(hex && suffix.starts_with('f'))
    })
}

thread_local! {
    // Building a `Parser` allocates and loads the RON grammar via `set_language`,
    // which is wasteful to repeat on every parse (e.g. once per keystroke through
    // `Document::apply_change`). Keep one parser per thread and reuse it.
    static PARSER: RefCell<Parser> = RefCell::new({
        let mut parser = Parser::new();
        parser
            .set_language(&ron_lsp_tree_sitter::language())
            .expect("Error loading RON language");
        parser
    });
}

/// Parse RON content using the thread-local reusable parser.
pub fn parse(content: &str) -> Tree {
    parse_with(content, None).0
}

/// Re-parse content reusing a previous (edited) tree for incremental parsing,
/// backed by the thread-local reusable parser.
///
/// Alongside the tree comes whether it may be handed back here as `old_tree`
/// after the next edit. It may not when `content` holds a raw string or a
/// suffixed number: tree-sitter was then shown [masked](mask_for_grammar) text,
/// and an edit can change the masking of bytes well outside the edited range
/// (opening a `"` earlier on turns a later raw string into string contents),
/// which an incremental re-parse would never look at again. For the same
/// reason `old_tree` is ignored when `content` holds one.
///
/// Parsing always yields a tree: tree-sitter recovers from any syntax error,
/// and the only ways `Parser::parse` can come back empty — no language set, a
/// timeout, a cancellation flag — are never set up here.
pub fn parse_with(content: &str, old_tree: Option<&Tree>) -> (Tree, bool) {
    PARSER.with(|parser| {
        let mut parser = parser.borrow_mut();
        let (tree, reusable) = match mask_for_grammar(content) {
            Cow::Borrowed(text) => (parser.parse(text, old_tree), true),
            Cow::Owned(text) => (parser.parse(&text, None), false),
        };
        (
            tree.expect("tree-sitter parses without a timeout or cancellation flag"),
            reusable,
        )
    })
}

/// The text of row `row`, counting rows the way tree-sitter does: one per `\n`,
/// with any `\r` left in place. Empty when the row is past the end of `content`.
pub fn line_at(content: &str, row: usize) -> &str {
    content.split('\n').nth(row).unwrap_or("")
}

/// The length of `s` in UTF-16 code units, which is what LSP counts columns in.
fn utf16_len(s: &str) -> u32 {
    if s.is_ascii() {
        return s.len() as u32;
    }
    s.encode_utf16().count() as u32
}

/// The UTF-16 column that a byte column on `line` corresponds to.
///
/// LSP counts `Position::character` in UTF-16 code units, while tree-sitter
/// counts `Point::column` in bytes. The two only agree on an all-ASCII line, so
/// everything the server hands back to the editor has to go through here or the
/// ranges land one position too far right for every extra byte earlier on the
/// line.
pub fn utf16_column(line: &str, byte_column: usize) -> u32 {
    utf16_len(&line[..floor_char_boundary(line, byte_column)])
}

/// `offset` clamped into `s` and back to the nearest character boundary at or
/// before it, so that slicing `s` there cannot panic.
fn floor_char_boundary(s: &str, offset: usize) -> usize {
    let mut offset = offset.min(s.len());
    while offset > 0 && !s.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

/// The byte offset at which the row containing `byte_offset` begins.
///
/// Rows are counted the way tree-sitter counts them: one per `\n`. Finding the
/// row's start by scanning *backwards* from the offset costs one line, where
/// counting rows forwards from the start of the document costs everything that
/// precedes it — the difference between answering a request in time
/// proportional to the node and in time proportional to the whole file.
pub fn line_start(content: &str, byte_offset: usize) -> usize {
    content[..byte_offset]
        .rfind('\n')
        .map(|newline| newline + 1)
        .unwrap_or(0)
}

/// The byte column on `line` that a UTF-16 column corresponds to, clamped to the
/// end of the line. The inverse of [`utf16_column`].
pub fn utf16_column_to_byte(line: &str, utf16_column: usize) -> usize {
    if line.is_ascii() {
        return utf16_column.min(line.len());
    }
    let mut units = 0;
    for (byte, ch) in line.char_indices() {
        if units >= utf16_column {
            return byte;
        }
        units += ch.len_utf16();
    }
    line.len()
}

/// The width of row `row` in UTF-16 code units, i.e. the column just past its
/// last character. Counts rows from the start of `content`; prefer
/// [`line_end_column`] where a byte offset on the row is already to hand.
pub fn line_width(content: &str, row: usize) -> u32 {
    let line = strip_cr(line_at(content, row));
    utf16_column(line, line.len())
}

/// The column just past the last character of the row that `byte_offset` falls
/// on, in UTF-16 code units.
pub fn line_end_column(content: &str, byte_offset: usize) -> u32 {
    let start = line_start(content, floor_char_boundary(content, byte_offset));
    let end = content[start..]
        .find('\n')
        .map(|newline| start + newline)
        .unwrap_or(content.len());
    utf16_len(strip_cr(&content[start..end]))
}

/// A row with the `\r` of a `\r\n` terminator taken off.
///
/// LSP counts the terminator as part of no line, so the end of a row in a CRLF
/// document is before its `\r`. A position past it lands inside the line break:
/// the spec has a client clamp it back, and one that doesn't splits the `\r\n`.
fn strip_cr(line: &str) -> &str {
    line.strip_suffix('\r').unwrap_or(line)
}

/// The line terminator `content` uses: `\r\n` if its first line ends in one,
/// `\n` otherwise (including when it has no line break at all).
///
/// Text the server writes into a document — a formatted layout, an inserted
/// field — has to end its lines the way the document already does. An edit
/// that writes `\n` into a CRLF file leaves it with mixed line endings, which
/// a client applying the edit verbatim keeps.
pub fn line_ending(content: &str) -> &'static str {
    match content.find('\n') {
        Some(newline) if content[..newline].ends_with('\r') => "\r\n",
        _ => "\n",
    }
}

/// Convert a byte offset into `content` to an LSP `Position` (line + UTF-16
/// column). `row` is the row the offset falls on, which every caller already
/// knows: tree-sitter reports it alongside the byte offset, and deriving it
/// here instead would mean counting newlines from the start of the document.
pub fn byte_offset_to_position(content: &str, byte_offset: usize, row: usize) -> Position {
    let offset = floor_char_boundary(content, byte_offset);
    position_on_row(content, line_start(content, offset), offset, row)
}

/// The LSP position of the byte offset `offset`, which falls on row `row` and
/// whose row begins at byte `row_start`.
///
/// The UTF-16 column is the width of what precedes the offset on its own row,
/// which [`utf16_len`] answers without looking at the rest of the document.
fn position_on_row(content: &str, row_start: usize, offset: usize, row: usize) -> Position {
    Position {
        line: row as u32,
        character: utf16_len(&content[row_start..offset]),
    }
}

/// The LSP position of the byte offset a tree-sitter [`Point`] describes.
///
/// A `Point` carries the row *and the byte column* of the offset, and
/// tree-sitter counts that column from the start of the row exactly as
/// [`line_start`] does — so the row's start is a subtraction away, where
/// [`byte_offset_to_position`] has to search the text backwards for the newline
/// that precedes the offset. Every node range the server hands the editor is
/// two of these conversions, and a large document is converted tens of
/// thousands of times per request, so skipping that search is worth the
/// narrower entry point.
fn point_to_position(content: &str, byte_offset: usize, point: Point) -> Position {
    let offset = floor_char_boundary(content, byte_offset);

    // The point and the content only disagree if the tree was parsed from
    // different text than it is being read against; fall back to finding the
    // row's start in the text rather than slicing at an offset it doesn't have.
    match offset.checked_sub(point.column) {
        Some(row_start) if content.is_char_boundary(row_start) => {
            position_on_row(content, row_start, offset, point.row)
        }
        _ => byte_offset_to_position(content, offset, point.row),
    }
}

/// The LSP position of a node's first byte.
pub fn node_start_position(node: &Node, content: &str) -> Position {
    point_to_position(content, node.start_byte(), node.start_position())
}

/// The LSP position just past a node's last byte.
pub fn node_end_position(node: &Node, content: &str) -> Position {
    point_to_position(content, node.end_byte(), node.end_position())
}

/// Convert LSP Position to byte offset in content
pub fn position_to_byte_offset(content: &str, position: Position) -> usize {
    let mut offset = 0;

    for (row, line) in content.split('\n').enumerate() {
        if row == position.line as usize {
            // Clamped to the end of the line, which is before a `\r\n`'s `\r`.
            return offset + utf16_column_to_byte(strip_cr(line), position.character as usize);
        }
        offset += line.len() + 1; // + the '\n' that split consumed
    }

    content.len()
}

/// Convert a node's byte range to an LSP Range
pub fn node_to_lsp_range(node: &Node, content: &str) -> Range {
    Range {
        start: node_start_position(node, content),
        end: node_end_position(node, content),
    }
}

/// Get the text content of a node
///
/// Sliced out of `content` rather than read through `Node::utf8_text`, which
/// takes the source as bytes and so has to validate the node's whole span as
/// UTF-8 to hand back a `&str`. `content` is already a `&str`, so the only
/// thing left to check is that the node's bounds fall on character boundaries
/// — which `str::get` answers by looking at two bytes instead of at every byte
/// of the node. Every value and every name the server reads goes through here,
/// and the root value's span is the whole document, so the difference is a pass
/// over the file per level of nesting.
///
/// An identifier is read as the name it is to `ron`, which is a raw
/// identifier's without its `r#`: `r#type` names the field `type`. Use
/// [`source_text`] for the text as written.
pub fn node_text<'a>(node: &Node, content: &'a str) -> Option<&'a str> {
    let text = source_text(node, content)?;
    if node.kind() == "identifier" {
        return Some(text.strip_prefix("r#").unwrap_or(text));
    }
    Some(text)
}

/// The text of a node exactly as the document writes it.
pub fn source_text<'a>(node: &Node, content: &'a str) -> Option<&'a str> {
    content.get(node.start_byte()..node.end_byte())
}

/// The kind of value `node` is in the document: its node's kind, but for the
/// parentheses the grammar is shown as brackets (see [`mask_for_grammar`]).
/// Those are a `unit` when they hold nothing, `( )`, and a `tuple` of one
/// value otherwise, `(5)`, where the node itself says `array`.
///
/// Such a `unit` has its delimiters for children, unlike the single token `()`.
pub fn value_kind(node: &Node, content: &str) -> &'static str {
    if node.kind() != "array" || content.as_bytes().get(node.start_byte()) != Some(&b'(') {
        return node.kind();
    }
    let mut cursor = node.walk();
    let empty = node.named_children(&mut cursor).all(|c| is_comment(&c));
    if empty { "unit" } else { "tuple" }
}

/// How long a row has to be before [`LineIndex`] checkpoints it, and so how
/// much of one a single conversion can end up counting.
const CHECKPOINT_BYTES: usize = 1024;

/// Byte offset to [`Position`] for a request that converts many of them, in
/// time that doesn't depend on how long the rows are.
///
/// [`byte_offset_to_position`] finds the start of the row by scanning backwards
/// from the offset, then counts the UTF-16 width of everything between: one
/// conversion costs as much as the row is long. A request converting a single
/// position can afford that. One converting a position per node — the outline
/// carries two ranges for every value and every field, and a rename one for
/// every occurrence of the field — pays it per node, so the request costs the
/// document's size multiplied by its longest row. A RON document written on a
/// single line makes those the same number and the request quadratic, and
/// nothing stops a RON document from being written on a single line.
///
/// This records the UTF-16 column at intervals along the rows long enough to be
/// worth it, leaving a conversion on one to count at most
/// [`CHECKPOINT_BYTES`] of it. Rows shorter than that are left to
/// [`byte_offset_to_position`], which already costs no more than they are long,
/// so an ordinary document is indexed by doing nothing and converted exactly as
/// it was before.
pub struct LineIndex {
    /// `(byte offset, row, UTF-16 column)` at each checkpoint, by ascending
    /// offset. Empty for a document whose every row is short.
    checkpoints: Vec<(usize, u32, u32)>,
}

impl LineIndex {
    /// Index the rows of `content` that are long enough to need it.
    pub fn new(content: &str) -> Self {
        let mut checkpoints = Vec::new();
        let mut row_start = 0;

        for (row, line) in content.split('\n').enumerate() {
            // Only a long row is walked character by character; splitting on
            // `\n` to find out is a pass over the bytes and nothing more.
            if line.len() > CHECKPOINT_BYTES {
                let mut column = 0u32;
                let mut next = CHECKPOINT_BYTES;
                for (byte, ch) in line.char_indices() {
                    if byte >= next {
                        checkpoints.push((row_start + byte, row as u32, column));
                        next = byte + CHECKPOINT_BYTES;
                    }
                    column += ch.len_utf16() as u32;
                }
            }
            row_start += line.len() + 1; // + the '\n' that split consumed
        }

        Self { checkpoints }
    }

    /// The LSP position of `byte_offset`, which falls on `row`.
    ///
    /// Takes the row the way [`byte_offset_to_position`] does — from the caller,
    /// which has it from tree-sitter — and clamps the offset the same way, so
    /// the two cannot disagree about where an offset lands.
    pub fn position(&self, content: &str, byte_offset: usize, row: usize) -> Position {
        let offset = floor_char_boundary(content, byte_offset);
        let passed = self
            .checkpoints
            .partition_point(|&(byte, _, _)| byte <= offset)
            .checked_sub(1)
            .map(|last| self.checkpoints[last])
            .filter(|&(_, checkpoint_row, _)| checkpoint_row as usize == row);

        match passed {
            // Carry on counting from the last checkpoint passed on this row.
            Some((from, _, counted)) => Position {
                line: row as u32,
                character: counted + utf16_len(&content[from..offset]),
            },
            // The row holds no checkpoint, so it is short enough to scan.
            None => byte_offset_to_position(content, offset, row),
        }
    }

    /// The LSP range `node` spans: the indexed counterpart of
    /// [`node_to_lsp_range`].
    pub fn node_range(&self, node: &Node, content: &str) -> Range {
        Range {
            start: self.position(content, node.start_byte(), node.start_position().row),
            end: self.position(content, node.end_byte(), node.end_position().row),
        }
    }
}

/// Whether a node is a RON comment (`// ...` line or `/* ... */` block).
pub fn is_comment(node: &Node) -> bool {
    matches!(node.kind(), "line_comment" | "block_comment")
}

/// The deepest parse tree the server will walk.
///
/// Tree-sitter parses iteratively and happily builds a tree as deep as the
/// document nests, but the walks over it here are recursive, so a document
/// nested deeply enough exhausts the thread's stack. That is not an error a
/// server can recover from: the runtime aborts the whole process, taking the
/// language server down with whatever file the editor happened to open. The
/// walks therefore refuse to start on a tree deeper than this.
///
/// Nothing a RON document can legitimately contain comes close. `ron` itself
/// gives up past 64 levels of nesting, which is a tree about 130 nodes deep, so
/// a document that trips this limit already fails to deserialize and is already
/// reported as a syntax error.
pub const MAX_TREE_DEPTH: usize = 256;

/// Whether `node`'s subtree is nested deeper than [`MAX_TREE_DEPTH`].
///
/// Deliberately iterative: a recursive depth check would blow the stack on
/// exactly the input it exists to reject.
///
/// A subtree is only ever as deep as it has nodes, so one holding fewer nodes
/// than the walk has levels left cannot reach the limit however it is shaped,
/// and is skipped whole. Tree-sitter keeps that node count on the node itself,
/// so the question costs one field read. An ordinary document is mostly small
/// subtrees — a value, its fields, their literals — which is why this matters:
/// the guard runs before every outline request and every format, and visiting
/// every node of the document to find out it is shallow cost more than the
/// request it was guarding.
pub fn exceeds_max_depth(node: &Node) -> bool {
    let mut stack = vec![(*node, 1usize)];
    while let Some((node, depth)) = stack.pop() {
        if depth > MAX_TREE_DEPTH {
            return true;
        }
        // A subtree is never deeper than it has nodes, and tree-sitter keeps
        // that count on the node itself, so a subtree with no room left to
        // exceed the limit needs no walking at all.
        if node.descendant_count() <= MAX_TREE_DEPTH - depth + 1 {
            continue;
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            stack.push((child, depth + 1));
        }
    }
    false
}

/// Find the deepest node at a given position
pub fn node_at_position<'a>(tree: &'a Tree, content: &str, position: Position) -> Option<Node<'a>> {
    let byte_offset = position_to_byte_offset(content, position);
    let root = tree.root_node();
    root.descendant_for_byte_range(byte_offset, byte_offset)
}

/// Every node from the root of `tree` down to `node`, outermost first, with
/// `node` itself last.
///
/// `Node::parent` is not the single step it looks like. Tree-sitter stores no
/// parent pointers: it answers `parent` by descending from the root of the tree
/// again, so one parent costs the node's depth and a node's whole ancestry,
/// asked for one `parent` at a time, costs the *square* of it. Resolving what
/// a value's type is means collecting every struct value it is nested in, which
/// is that ancestry, so on a deeply nested document the square is the
/// difference between answering a request and hanging the editor that sent it.
///
/// Descending from the root once costs the depth instead. The descent is
/// steered by `node`'s byte range: a node's ancestor at each level is the one
/// child of that level spanning the range, so following it down arrives at
/// `node` having passed through exactly its ancestors.
pub fn ancestor_chain<'a>(tree: &'a Tree, node: Node<'a>) -> Vec<Node<'a>> {
    let mut chain = vec![tree.root_node()];
    while let Some(&current) = chain.last() {
        if current.id() == node.id() {
            return chain;
        }
        let mut cursor = current.walk();
        let spanning = current.children(&mut cursor).find(|child| {
            child.start_byte() <= node.start_byte() && node.end_byte() <= child.end_byte()
        });
        match spanning {
            Some(child) => chain.push(child),
            // The descent lost `node` — because it belongs to another tree, or
            // because two nodes sharing a byte range sent it down the wrong
            // one. Nothing here needs either to be impossible: fall back to
            // the walk up, which is slow but cannot miss.
            None => break,
        }
    }

    let mut chain = Vec::new();
    let mut next = Some(node);
    while let Some(current) = next {
        chain.push(current);
        next = current.parent();
    }
    chain.reverse();
    chain
}

/// Iterate over `node` and each of its ancestors, innermost first (the node
/// itself comes first, then its parent, and so on up to the root of `tree`).
///
/// Prefer [`ancestor_chain`] where the ancestry is wanted outermost first, or
/// where more than one node's ancestry is: an ancestry costs a descent from
/// the root, so a walk that asks per value should carry the answer down with
/// it instead, as [`super::navigation::Place`] does.
pub fn ancestors<'a>(tree: &'a Tree, node: Node<'a>) -> impl Iterator<Item = Node<'a>> {
    ancestor_chain(tree, node).into_iter().rev()
}

/// The innermost node of `kind` that `node` is inside of, `node` itself
/// included: the `field` a cursor is in whether it landed on the field node or
/// on something within it.
pub fn innermost_of_kind<'a>(tree: &'a Tree, node: Node<'a>, kind: &str) -> Option<Node<'a>> {
    ancestors(tree, node).find(|n| n.kind() == kind)
}

/// Get all children of a node with a specific kind
pub fn children_by_kind<'a>(node: &Node<'a>, kind: &str) -> Vec<Node<'a>> {
    let mut results = Vec::new();
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == kind {
            results.push(child);
        }
    }
    results
}

/// `node`'s named children of a given kind, in document order.
///
/// Reached through tree-sitter's indexed accessor rather than a [`TreeCursor`].
/// A cursor visits *every* child — each comma, colon and paren between the
/// ones being looked for — and costs several times as much per visit as the
/// indexed accessor does, which only ever stops on the named ones. The indexed
/// accessor is in turn linear in the index, so this is for nodes whose children
/// are few: a struct value's, which are its fields and their punctuation.
/// A container of unbounded width — an array's elements — keeps the cursor,
/// where walking the punctuation costs less than re-descending per element.
///
/// [`TreeCursor`]: tree_sitter::TreeCursor
fn named_children_by_kind<'a>(node: &Node<'a>, kind: &str) -> Vec<Node<'a>> {
    let mut results = Vec::new();
    for index in 0..node.named_child_count() {
        if let Some(child) = node.named_child(index)
            && child.kind() == kind
        {
            results.push(child);
        }
    }
    results
}

/// Get the first child of a node with a specific kind
pub fn child_by_kind<'a>(node: &Node<'a>, kind: &str) -> Option<Node<'a>> {
    let mut cursor = node.walk();

    node.children(&mut cursor)
        .find(|child| child.kind() == kind)
}

/// Get the text of a node's leading `identifier` child, if the node has the
/// expected kind. Both `struct` and `field` nodes store their name this way.
fn leading_identifier<'a>(node: &Node, content: &'a str, expected_kind: &str) -> Option<&'a str> {
    if node.kind() != expected_kind {
        return None;
    }

    let first_child = node.child(0)?;
    if first_child.kind() == "identifier" {
        node_text(&first_child, content)
    } else {
        None
    }
}

/// Get the struct/variant name from a struct node
/// Returns None if it's an anonymous struct (no identifier child)
pub fn struct_name<'a>(node: &Node, content: &'a str) -> Option<&'a str> {
    leading_identifier(node, content, "struct")
}

/// Get the field name from a field node
pub fn field_name<'a>(node: &Node, content: &'a str) -> Option<&'a str> {
    leading_identifier(node, content, "field")
}

/// Get the value node from a field node
pub fn field_value<'a>(node: &Node<'a>) -> Option<Node<'a>> {
    if node.kind() != "field" {
        return None;
    }

    // Field structure: identifier ":" value — so the value is the first child
    // past the colon that isn't a comment, which the grammar always puts there
    // (tree-sitter fills a value not typed yet in as `MISSING`). A comment is a
    // child like any other, and taking the child right after the colon read
    // `port: /* why */ 1` as a field whose value is the comment: the `1` was
    // never checked, and formatting wrote the comment in its place. Reached
    // through the indexed accessor rather than a `TreeCursor`, which costs
    // several times as much per child visited (see [`named_children_by_kind`]);
    // a field has few children, so the accessor's linear scan has little to
    // scan.
    let colon =
        (0..node.child_count()).find(|&i| node.child(i).is_some_and(|c| c.kind() == ":"))?;
    (colon + 1..node.child_count())
        .filter_map(|i| node.child(i))
        .find(|child| !is_comment(child))
}

/// Find all fields in a struct node (non-recursive, only direct children)
pub fn struct_fields<'a>(node: &Node<'a>) -> Vec<Node<'a>> {
    if node.kind() != "struct" {
        return Vec::new();
    }

    named_children_by_kind(node, "field")
}

/// The names of the fields a struct node writes itself — its direct
/// [`struct_fields`], not those of the values nested inside them.
pub fn struct_field_names<'a>(node: &Node, content: &'a str) -> HashSet<&'a str> {
    struct_fields(node)
        .iter()
        .filter_map(|field| field_name(field, content))
        .collect()
}

/// The values of a tuple-style struct — `Point(1, 2)`, `Some("value")` — with
/// its name, its fields, punctuation and comments left out. Empty for any other
/// node kind.
///
/// A comment is a named child like any value, and counting it as one made
/// `Some(/* why */ 1)` a two-value struct rather than a `Some`, and
/// `Unit(/* nothing */)` a unit variant carrying data.
pub fn struct_values<'a>(node: &Node<'a>, content: &str) -> Vec<Node<'a>> {
    if node.kind() != "struct" {
        return Vec::new();
    }

    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        // The name, when there is one, is the struct's first child.
        .skip(usize::from(struct_name(node, content).is_some()))
        .filter(|child| child.kind() != "field" && !is_comment(child))
        .collect()
}

/// The element values of an `array` node, with punctuation and comments left
/// out. Empty for any other node kind.
pub fn array_elements<'a>(node: &Node<'a>, content: &str) -> Vec<Node<'a>> {
    if value_kind(node, content) != "array" {
        return Vec::new();
    }

    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .filter(|child| !is_comment(child))
        .collect()
}

/// The `(key, value)` nodes of each entry of a `map` node, with punctuation and
/// comments left out. An entry missing either half — an unfinished `{"a": }` —
/// is left out too. Empty for any other node kind.
pub fn map_entries<'a>(node: &Node<'a>) -> Vec<(Node<'a>, Node<'a>)> {
    if node.kind() != "map" {
        return Vec::new();
    }

    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .filter(|child| child.kind() == "map_entry")
        .filter_map(|entry| map_entry_halves(&entry))
        .collect()
}

/// The key and value nodes of a `map_entry` node, with punctuation and comments
/// left out. `None` for an entry missing either half, and for any other node
/// kind.
pub fn map_entry_halves<'a>(entry: &Node<'a>) -> Option<(Node<'a>, Node<'a>)> {
    if entry.kind() != "map_entry" {
        return None;
    }

    let mut cursor = entry.walk();
    let mut halves = entry
        .named_children(&mut cursor)
        .filter(|child| !is_comment(child) && !child.is_missing());
    Some((halves.next()?, halves.next()?))
}

/// The element values of a `tuple` node — `("a", 2)`, which is how RON writes
/// both a Rust tuple and a fixed-size array — with punctuation and comments
/// left out. Empty for any other node kind.
///
/// A `MISSING` node is left out too: an unfinished tuple such as `("a",)`
/// parses as its one element plus a `MISSING unit` standing in for what the
/// trailing comma promised, and counting that as an element would make the
/// tuple look one element longer than it is.
pub fn tuple_elements<'a>(node: &Node<'a>, content: &str) -> Vec<Node<'a>> {
    if value_kind(node, content) != "tuple" {
        return Vec::new();
    }

    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .filter(|child| !is_comment(child) && !child.is_missing())
        .collect()
}

/// Find the main value node (the actual RON data, skipping annotation and comments)
pub fn find_main_value(tree: &Tree) -> Option<Node<'_>> {
    let root = tree.root_node();
    let mut cursor = root.walk();

    // Skip type_annotation, extensions, and comments - find the first actual value node
    for child in root.children(&mut cursor) {
        if child.is_named() {
            let kind = child.kind();
            if kind != "type_annotation"
                && kind != "extensions"
                && kind != "extension"
                && !is_comment(&child)
            {
                return Some(child);
            }
        }
    }

    None
}

/// The single value inside an explicit `Some(...)`, which is how RON spells an
/// inhabited `Option`. `None` for every other shape, including the bare `value`
/// form that RON also accepts and a struct that happens to be named `Some`.
pub fn unwrap_some<'a>(node: &Node<'a>, content: &str) -> Option<Node<'a>> {
    if struct_name(node, content) != Some("Some") {
        return None;
    }
    match struct_values(node, content).as_slice() {
        [only] => Some(*only),
        _ => None,
    }
}

/// Whether `node` is written as an `Option`'s `Some(..)`, whatever is inside:
/// a single value, `Some(5)`, or what `unwrap_variant_newtypes` lets one hold
/// without parentheses of its own — `Some(a: 1)`, `Some(1, 2)`, `Some()`.
pub fn is_some(node: &Node, content: &str) -> bool {
    struct_name(node, content) == Some("Some")
}

/// Whether `node` is an `Option`'s `Some(..)` around a single value. It parses
/// as a `struct` named `Some`, but it is no struct value of the document's
/// types: walks that resolve the type of each struct value see straight
/// through it to the value it wraps, the way diagnostics do.
///
/// An empty `Some()` counts too. It is what a document holds the moment the
/// `Some` completion is accepted, with the caret between the parentheses, and
/// read as a struct named `Some` it resolved to no type at all, so completion
/// had nothing to offer for the value it is waiting for.
pub fn is_some_wrapper(node: &Node, content: &str) -> bool {
    struct_name(node, content) == Some("Some")
        && struct_fields(node).is_empty()
        && struct_values(node, content).len() <= 1
}

/// The `None` or `Some(..)` written in the parentheses of `node`, a newtype
/// variant's or a `Some(..)`'s, when the value `held` there is an `Option`:
/// the `Option`'s own spelling, which `ron` looks for before it unwraps
/// anything (`O(None)`, `O(Some(a: 1))`). `None` when what is written is what
/// the `Option` holds (`O(a: 1)`), or `held` is no `Option`.
pub fn option_spelled_in<'a>(
    node: &Node<'a>,
    content: &str,
    held: &str,
    analyzer: &RustAnalyzer,
) -> Option<Node<'a>> {
    use super::type_utils::is_option_through_wrappers;

    if !struct_fields(node).is_empty() {
        return None;
    }
    match struct_values(node, content).as_slice() {
        [only]
            if (node_text(only, content) == Some("None") || is_some(only, content))
                && is_option_through_wrappers(held, analyzer) =>
        {
            Some(*only)
        }
        _ => None,
    }
}

/// The enum variant a value names, and where that name is written.
#[derive(Debug, Clone)]
pub struct ParsedEnumVariant {
    pub name: String,
    pub range: Range,
}

/// The enum variant a value names, if it names one.
///
/// RON spells a unit variant as a bare name (`Prod`), and tuple and struct
/// variants as `Prod(30)` / `Prod(retries: 3)` — the latter two both parsing as
/// a `struct` node whose leading identifier is the variant name. `None` for
/// anything that names no variant, including a struct written with RON's
/// unnamed syntax (`(retries: 3)`).
pub fn extract_enum_variant(node: &Node, content: &str) -> Option<ParsedEnumVariant> {
    let name_node = match node.kind() {
        "struct" => node.child(0).filter(|c| c.kind() == "identifier")?,
        "identifier" => *node,
        _ => return None,
    };

    let name = node_text(&name_node, content)?.trim();
    if name.is_empty() {
        return None;
    }

    Some(ParsedEnumVariant {
        name: name.to_string(),
        range: node_to_lsp_range(&name_node, content),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Collect all descendant nodes of a given kind, depth-first.
    fn descendants_by_kind<'a>(tree: &'a Tree, kind: &str) -> Vec<Node<'a>> {
        let mut results = Vec::new();
        let mut stack = vec![tree.root_node()];
        while let Some(node) = stack.pop() {
            if node.kind() == kind {
                results.push(node);
            }
            for i in (0..node.child_count()).rev() {
                if let Some(child) = node.child(i) {
                    stack.push(child);
                }
            }
        }
        results
    }

    /// A RON document nesting `depth` structs inside each other.
    fn nested(depth: usize) -> String {
        format!("{}1{}", "Outer(inner: ".repeat(depth), ")".repeat(depth))
    }

    /// Every node of a document, breadth-first from the root.
    fn all_nodes<'a>(tree: &'a Tree) -> Vec<Node<'a>> {
        let mut nodes = vec![tree.root_node()];
        let mut visited = 0;
        while visited < nodes.len() {
            let node = nodes[visited];
            visited += 1;
            let mut cursor = node.walk();
            let children: Vec<Node> = node.children(&mut cursor).collect();
            nodes.extend(children);
        }
        nodes
    }

    /// The ancestry a descent from the root collects has to be exactly the one
    /// walking up with `Node::parent` gives. The walk up is the definition;
    /// the descent is only the way to get it without paying the depth over
    /// again at every level.
    #[test]
    fn test_ancestor_chain_matches_the_walk_up() {
        let documents = [
            "Config()",
            "Config(port: 8080)",
            "Config(\n    server: Server(\n        host: \"münchen\",\n    ),\n)",
            "Config(servers: [Server(port: 1), (port: 2)], mode: Prod)",
            "Some(Inner(a: [1, 2, {\"k\": (b: 3)}]))",
            "Config(\n    // a comment\n    port: 1, /* and another */\n)",
            // Documents the grammar can only make an error node of still have
            // an ancestry, and the handlers still ask for it.
            "Config(port: ",
            "(((",
            "Config(port: 1) trailing garbage",
            // Deep enough that a chain of more than a handful of nodes is
            // checked; the walk up it is compared against is quadratic, so
            // deeper than this costs the test suite more than it proves.
            &nested(40),
        ];

        for content in documents {
            let tree = parse(content);
            let nodes = all_nodes(&tree);
            assert!(nodes.len() > 1, "fixture must have children: {content:?}");

            for node in nodes {
                let mut expected = Vec::new();
                let mut next = Some(node);
                while let Some(current) = next {
                    expected.push(current.id());
                    next = current.parent();
                }
                expected.reverse();

                let chain: Vec<usize> =
                    ancestor_chain(&tree, node).iter().map(|n| n.id()).collect();
                assert_eq!(
                    chain,
                    expected,
                    "chain for {} in {content:?}",
                    node.to_sexp()
                );
            }
        }
    }

    #[test]
    fn test_exceeds_max_depth_passes_realistic_documents() {
        // The deepest document `ron` will deserialize must still be walkable,
        // or formatting and the outline would quietly stop working on a file
        // the rest of the server considers valid.
        let content = nested(64);
        assert!(
            ron::from_str::<ron::Value>(&content).is_ok(),
            "fixture must be a document ron accepts"
        );
        let tree = parse(&content);
        assert!(!exceeds_max_depth(&tree.root_node()));
    }

    #[test]
    fn test_exceeds_max_depth_rejects_deeply_nested_documents() {
        let tree = parse(&nested(MAX_TREE_DEPTH + 1));
        assert!(exceeds_max_depth(&tree.root_node()));
    }

    /// [`exceeds_max_depth`] skips a subtree whose node count leaves no room to
    /// reach the limit, so what it answers now depends on arithmetic rather than
    /// only on the walk. Check it against the walk it replaced, over every
    /// nesting depth either side of the limit: a guard that fires one level
    /// early silently costs a legitimate document its outline and its
    /// formatting, and one that fires one level late is a stack overflow that
    /// takes the server down.
    #[test]
    fn test_exceeds_max_depth_matches_a_full_walk_at_every_depth() {
        /// The whole-tree walk, with no subtree skipped.
        fn full_walk(node: &Node) -> bool {
            let mut stack = vec![(*node, 1usize)];
            while let Some((node, depth)) = stack.pop() {
                if depth > MAX_TREE_DEPTH {
                    return true;
                }
                let mut cursor = node.walk();
                for child in node.children(&mut cursor) {
                    stack.push((child, depth + 1));
                }
            }
            false
        }

        // Each shape nests a different number of tree levels per level of
        // document nesting, so between them they cross the limit at different
        // points and no single off-by-one can satisfy them all.
        let shapes: [fn(usize) -> String; 3] = [
            nested,
            |d| format!("{}1{}", "[".repeat(d), "]".repeat(d)),
            |d| format!("{}1{}", "Some(".repeat(d), ")".repeat(d)),
        ];
        for shape in shapes {
            for depth in 0..=MAX_TREE_DEPTH + 2 {
                let content = shape(depth);
                let tree = parse(&content);
                let root = tree.root_node();
                assert_eq!(
                    exceeds_max_depth(&root),
                    full_walk(&root),
                    "disagreed on a document nesting {depth} levels"
                );
            }
        }
    }

    /// Each raw string becomes a quoted string of the same length, each number
    /// suffix digit separators, and nothing else moves: the tree's offsets, rows
    /// and columns all index `content`.
    #[test]
    fn test_mask_for_grammar() {
        let cases = [
            (r#"(a: r"h", b: "u")"#, r#"(a: "xh", b: "u")"#),
            (r##"(a: r#"q"x"#, b: 1)"##, r#"(a: "xxqxxx", b: 1)"#),
            (r##"(a: r#"\"#)"##, r#"(a: "xxxx")"#),
            (r##"(a: br#"z"#)"##, r#"(a: "xxxzx")"#),
            // A byte string's opening quote moves onto its `b`.
            (r#"(a: b"z\x00", b: 1)"#, r#"(a: "xz\x00", b: 1)"#),
            ("(a: b\"x\ny\")", "(a: \"xx\ny\")"),
            ("(a: r\"x\ny\")", "(a: \"xx\ny\")"),
            // Non-ASCII contents are left alone.
            ("(a: r\"é🚀\")", "(a: \"xé🚀\")"),
            // A number's suffix becomes digit separators.
            ("(a: 5u8, b: -1i64)", "(a: 5__, b: -1___)"),
            (
                "(a: 1.5f32, b: 2e3f64, c: 3f32)",
                "(a: 1.5___, b: 2e3___, c: 3___)",
            ),
            ("(a: 0x1Fu16, b: 1_000_u32)", "(a: 0x1F___, b: 1_000____)"),
            // A `+` on a number becomes the `-` the grammar knows, and a signed
            // `inf` or `NaN` a float literal.
            ("(a: +80, b: +1.5, c: +5u8)", "(a: -80, b: -1.5, c: -5__)"),
            (
                "(a: -inf, b: +inf, c: -NaN, d: [+NaN])",
                "(a: -0.0, b: -0.0, c: -0.0, d: [-0.0])",
            ),
            // A float with no digit before its point trades the point for its
            // first digit, whatever sign, exponent or suffix comes with it.
            (
                "(a: .5, b: -.25, c: +.5, d: .5e3, e: .5f64, f: [.5_5])",
                "(a: 5., b: -2.5, c: -5., d: 5.e3, e: 5.___, f: [5._5])",
            ),
            // A nested block comment, and one closing after an even run of
            // `*`s, keep only their outer delimiters. What looks like a raw
            // string inside one is left alone.
            (
                r#"(a: /* /* r"y" */ r"z" */ 1)"#,
                r#"(a: /*    r"y"    r"z" */ 1)"#,
            ),
            ("/** doc **/ /***/ (a: 1)", "/*  doc  */ /* */ (a: 1)"),
            // Parentheses around nothing or around one value become brackets,
            // nested and commented ones included.
            (
                "( ) (\n) (5) (5,) ((1, 2)) ((a: 1)) (S(1)) (-1.5) ('c') (())",
                "[ ] [\n] [5] [5,] [(1, 2)] [(a: 1)] [S(1)] [-1.5] ['c'] [()]",
            ),
            (
                "(a: ( /* ) */ ), b: (/* ( */ \"x\" /* , */), c: ((5)))",
                "(a: [ /* ) */ ], b: [/* ( */ \"x\" /* , */], c: [[5]])",
            ),
            // A raw identifier becomes a plain one, along with the `.`, `+`
            // and `-` only a raw identifier takes. A `#` that starts nothing
            // is left for the grammar to refuse.
            (
                "r#Cfg(r#type: r#struct, r#max-size: 1, r#a.b+c: 2, r#: 3)",
                "r_Cfg(r_type: r_struct, r_max_size: 1, r_a_b_c: 2, r#: 3)",
            ),
        ];
        for (content, expected) in cases {
            let masked = mask_for_grammar(content);
            assert_eq!(masked, expected, "masking {content}");
            assert_eq!(masked.len(), content.len());
        }
    }

    /// What only looks like a raw string is left as it is, and the common case
    /// of no raw string at all costs no copy.
    #[test]
    fn test_mask_for_grammar_leaves_lookalikes() {
        for content in [
            r#"(a: "r\"x\"", b: 1)"#,
            r#"(a: "x", // r"y"
                b: 1)"#,
            r#"(a: /* r"y" */ 1)"#,
            // Block comments the grammar closes where `ron` does, and one `ron`
            // never closes at all.
            "/**/ /* a * b */ /* x ***/ (a: 1)",
            "(a: 1) /* /* unterminated */",
            r#"(a: '"', b: "r#type")"#,
            r#"(bar: 1, var: "x")"#,
            r#"(a: r"unterminated, b: 1)"#,
            // A field or a value named `b`, and a `b"` inside a string.
            r#"(b: "x", c: b, d: "b\"y\"", e: ab)"#,
            // Numbers with no suffix, a hex number ending in digits that spell
            // one, and suffix-like names, strings and comments.
            r#"(a: 5, b: -1.5e3, c: 0xf32, d: u8, e: x5u8, f: "5u8" /* 5u8 */)"#,
            // Signs the grammar already reads, an unsigned `inf`/`NaN`, and
            // signed words that are neither.
            r#"(a: -5, b: inf, c: NaN, d: -infinity, e: "+1", f: '+' // -inf
                )"#,
            // Points that start no float: inside a number, a string, a
            // comment or a raw identifier, and one followed by no digit.
            r#"(a: 1.5, b: 1., c: ".5", d: '.' /* .5 */, e: ._5, f: +.e3) // .5"#,
            // Parentheses the grammar reads: after a name, touching, or around
            // a field or several values. And some it doesn't, nor does `ron`.
            "#![enable(implicit_some)] Cfg( ) /* c */ Some(5) Some (5) é(5)",
            "(a: (), b: (1, 2), c: (x: 1), d: (1, 2,))",
            "(,) (5,,) (a:) (5] [5) (5",
        ] {
            assert!(
                matches!(mask_for_grammar(content), Cow::Borrowed(_)),
                "{content} was masked"
            );
        }
    }

    /// The tree parsed from masked text has the shape the real text has: one
    /// field per field, each value a `string` spanning exactly its literal.
    #[test]
    fn test_parse_raw_string_fields() {
        let content = r##"User(a: r#"x"#, b: "y", c: r"z")"##;
        let tree = parse(content);
        let value = find_main_value(&tree).unwrap();
        let values: Vec<_> = struct_fields(&value)
            .iter()
            .map(|field| {
                let value = field_value(field).unwrap();
                (
                    field_name(field, content).unwrap(),
                    value.kind(),
                    node_text(&value, content).unwrap(),
                )
            })
            .collect();
        assert_eq!(
            values,
            [
                ("a", "string", r##"r#"x"#"##),
                ("b", "string", r#""y""#),
                ("c", "string", r#"r"z""#),
            ]
        );
    }

    /// A byte string is one `string` spanning its `b`, and the document around
    /// it parses without an `ERROR`, which is what lets the formatter at it.
    #[test]
    fn test_parse_byte_string_fields() {
        let content = r##"Blob(a: b"x\x00", b: br#"y"#, c: [b"z"], d: 1)"##;
        let tree = parse(content);
        assert!(
            !tree.root_node().has_error(),
            "{}",
            tree.root_node().to_sexp()
        );
        let value = find_main_value(&tree).unwrap();
        let values: Vec<_> = struct_fields(&value)
            .iter()
            .map(|field| {
                let value = field_value(field).unwrap();
                (value.kind(), node_text(&value, content).unwrap())
            })
            .collect();
        assert_eq!(
            values,
            [
                ("string", r#"b"x\x00""#),
                ("string", r##"br#"y"#"##),
                ("array", r#"[b"z"]"#),
                ("integer", "1"),
            ]
        );
    }

    /// A block comment `ron` reads whole is one comment node spanning all of
    /// it, and the value next to it keeps its shape.
    #[test]
    fn test_parse_block_comments_the_grammar_misreads() {
        for comment in ["/* a /* b */ c */", "/** doc **/", "/***/"] {
            let content = format!("{comment}\nCfg(a: 1, b: 2)");
            let tree = parse(&content);
            assert!(
                !tree.root_node().has_error(),
                "{comment}: {}",
                tree.root_node().to_sexp()
            );
            let root = tree.root_node();
            let first = root.child(0).unwrap();
            assert_eq!(first.kind(), "block_comment");
            assert_eq!(node_text(&first, &content), Some(comment));
            let value = find_main_value(&tree).unwrap();
            assert_eq!(
                struct_field_names(&value, &content),
                HashSet::from(["a", "b"])
            );
        }
    }

    /// A suffixed number is one literal spanning its suffix, and the value
    /// around it keeps its shape: the grammar alone split `30u64` into `30` and
    /// an `ERROR`, which turned `Some(30u64)` into something that was no `Some`.
    #[test]
    fn test_parse_suffixed_number_fields() {
        let content = "Cfg(a: 5u8, b: Some(30u64), c: 1.5f32, d: 2)";
        let tree = parse(content);
        assert!(
            !tree.root_node().has_error(),
            "{}",
            tree.root_node().to_sexp()
        );
        let value = find_main_value(&tree).unwrap();
        let values: Vec<_> = struct_fields(&value)
            .iter()
            .map(|field| {
                let value = field_value(field).unwrap();
                (value.kind(), node_text(&value, content).unwrap())
            })
            .collect();
        assert_eq!(
            values,
            [
                ("integer", "5u8"),
                ("struct", "Some(30u64)"),
                ("float", "1.5f32"),
                ("integer", "2"),
            ]
        );
        let some = field_value(&struct_fields(&value)[1]).unwrap();
        assert_eq!(
            unwrap_some(&some, content).map(|n| n.kind()),
            Some("integer")
        );
    }

    /// A signed literal `ron` reads is one literal spanning its sign: the
    /// grammar alone split `+80` and `-inf` into an `ERROR` and a value, and a
    /// tree with an `ERROR` in it is one the formatter leaves alone.
    #[test]
    fn test_parse_signed_number_fields() {
        let content = "Cfg(a: +80, b: -inf, c: Some(+NaN), d: +1.5e3, e: inf)";
        let tree = parse(content);
        assert!(
            !tree.root_node().has_error(),
            "{}",
            tree.root_node().to_sexp()
        );
        let value = find_main_value(&tree).unwrap();
        let values: Vec<_> = struct_fields(&value)
            .iter()
            .map(|field| {
                let value = field_value(field).unwrap();
                (value.kind(), node_text(&value, content).unwrap())
            })
            .collect();
        assert_eq!(
            values,
            [
                ("integer", "+80"),
                ("float", "-inf"),
                ("struct", "Some(+NaN)"),
                ("float", "+1.5e3"),
                ("identifier", "inf"),
            ]
        );
    }

    /// `true` and `false` are names in front of a field's colon, and booleans
    /// everywhere else, a map's key included.
    #[test]
    fn test_parse_fields_named_true_and_false() {
        let content = "(true: true, false // why\n : {true: 1}, c: (true, false))";
        let tree = parse(content);
        assert!(
            !tree.root_node().has_error(),
            "{}",
            tree.root_node().to_sexp()
        );
        let value = find_main_value(&tree).unwrap();
        assert_eq!(
            struct_field_names(&value, content),
            HashSet::from(["true", "false", "c"])
        );
        let sexp = tree.root_node().to_sexp();
        assert_eq!(sexp.matches("(boolean)").count(), 4, "{sexp}");
    }

    /// A float written without a digit before its point is one `float`
    /// spanning all of it: the grammar alone read `.5` as an `ERROR` and the
    /// integer `5`, so `port: .5` was checked as the integer it isn't.
    #[test]
    fn test_parse_leading_point_float_fields() {
        let content = "Cfg(a: .5, b: -.25, c: Some(+.5e3), d: [.5f64], e: 2)";
        let tree = parse(content);
        assert!(
            !tree.root_node().has_error(),
            "{}",
            tree.root_node().to_sexp()
        );
        let value = find_main_value(&tree).unwrap();
        let values: Vec<_> = struct_fields(&value)
            .iter()
            .map(|field| {
                let value = field_value(field).unwrap();
                (value.kind(), node_text(&value, content).unwrap())
            })
            .collect();
        assert_eq!(
            values,
            [
                ("float", ".5"),
                ("float", "-.25"),
                ("struct", "Some(+.5e3)"),
                ("array", "[.5f64]"),
                ("integer", "2"),
            ]
        );
        let some = field_value(&struct_fields(&value)[2]).unwrap();
        assert_eq!(unwrap_some(&some, content).map(|n| n.kind()), Some("float"));
    }

    #[test]
    fn test_struct_name() {
        let tree = parse("User(id: 1)");
        let root = tree.root_node();

        if let Some(struct_node) = child_by_kind(&root, "struct") {
            let name = struct_name(&struct_node, "User(id: 1)");
            assert_eq!(name, Some("User"));
        } else {
            panic!("No struct node found");
        }
    }

    /// A struct's fields come back in document order with the punctuation and
    /// the comments between them left out. Pinned because the fields are
    /// collected by walking tree-sitter's *named* children, and a comment is a
    /// named child too.
    #[test]
    fn test_struct_fields_in_order_past_comments() {
        let content = "User(\n    // who\n    id: 1, // the id\n    /* and */ name: \"a\",\n)";
        let tree = parse(content);
        let value = find_main_value(&tree).unwrap();

        let names: Vec<_> = struct_fields(&value)
            .iter()
            .map(|field| field_name(field, content).unwrap())
            .collect();
        assert_eq!(names, ["id", "name"]);
    }

    /// A field's value is whatever its colon is followed by, at every field of
    /// the struct and not just the first.
    #[test]
    fn test_field_value_follows_the_colon() {
        let content = "User(id: 1, name: \"a\", tags: [1, 2])";
        let tree = parse(content);
        let value = find_main_value(&tree).unwrap();

        let values: Vec<_> = struct_fields(&value)
            .iter()
            .map(|field| node_text(&field_value(field).unwrap(), content).unwrap())
            .collect();
        assert_eq!(values, ["1", "\"a\"", "[1, 2]"]);
    }

    #[test]
    fn test_empty_structure() {
        let content = "Unit()";
        let tree = parse(content);

        if let Some(value) = find_main_value(&tree) {
            assert_eq!(value.kind(), "struct");
            let values = struct_values(&value, content);
            let fields = struct_fields(&value);
            assert_eq!(values.len(), 0);
            assert_eq!(fields.len(), 0);
        }
    }

    /// A comment inside a tuple-style struct is no value of it: `Some` with a
    /// comment beside its value still wraps that one value, and a unit
    /// variant holding only a comment still holds nothing.
    #[test]
    fn test_struct_values_leave_out_comments() {
        let content = "Some(/* why */ 1)";
        let tree = parse(content);
        let value = find_main_value(&tree).unwrap();
        let values = struct_values(&value, content);
        assert_eq!(values.len(), 1);
        assert_eq!(node_text(&values[0], content), Some("1"));
        assert!(unwrap_some(&value, content).is_some());

        let content = "Active(// nothing\n)";
        let tree = parse(content);
        let value = find_main_value(&tree).unwrap();
        assert!(struct_values(&value, content).is_empty());
    }

    #[test]
    fn test_position_to_byte_offset() {
        let content = "abc\ndef";
        let offset = position_to_byte_offset(content, Position::new(1, 1));
        assert_eq!(offset, 5); // After "abc\nd"
    }

    /// LSP columns count UTF-16 code units and tree-sitter columns count bytes.
    /// Converting between them has to account for both multibyte characters
    /// (`ü` is 2 bytes, 1 code unit) and surrogate pairs (`🚀` is 4 bytes, 2
    /// code units).
    #[test]
    fn test_utf16_column_conversions() {
        let line = "a(\"ü🚀\", b: 1)";

        // byte column -> UTF-16 column, at every character boundary
        let boundaries: [(usize, u32); 6] = [
            (0, 0),   // start
            (3, 3),   // after `a("`
            (5, 4),   // after `ü` (2 bytes, 1 unit)
            (9, 6),   // after `🚀` (4 bytes, 2 units)
            (12, 9),  // after `", `
            (13, 10), // after `b`
        ];
        for (byte, utf16) in boundaries {
            assert_eq!(
                utf16_column(line, byte),
                utf16,
                "byte column {byte} is UTF-16 column {utf16}"
            );
            assert_eq!(
                utf16_column_to_byte(line, utf16 as usize),
                byte,
                "UTF-16 column {utf16} is byte column {byte}"
            );
        }

        // Both directions clamp past the end of the line rather than panicking,
        // and a byte column in the middle of a character snaps back to its start.
        assert_eq!(utf16_column(line, line.len() + 10), 14);
        assert_eq!(utf16_column_to_byte(line, 999), line.len());
        assert_eq!(utf16_column(line, 4), 3, "mid-`ü` snaps back to its start");
        assert_eq!(utf16_column(line, 7), 4, "mid-`🚀` snaps back to its start");
    }

    /// A node's reported range is in UTF-16 columns, so an editor underlines
    /// the node itself and not whatever sits that many *bytes* along the line.
    #[test]
    fn test_node_range_is_utf16_not_bytes() {
        let content = "Config(host: \"münchen\", port: 80)";
        let tree = parse(content);

        let port = descendants_by_kind(&tree, "field")
            .into_iter()
            .find(|f| field_name(f, content) == Some("port"))
            .expect("the `port` field should parse");
        let range = node_to_lsp_range(&port.child(0).unwrap(), content);

        let expected = content.char_indices().position(|(_, c)| c == 'p').unwrap();
        assert_eq!(range.start.character as usize, expected);
        assert_eq!(range.end.character as usize, expected + "port".len());
    }

    /// Round-tripping a position through a byte offset has to be lossless, or
    /// requests land on the wrong node once a line holds anything non-ASCII.
    #[test]
    fn test_position_byte_offset_round_trip() {
        // The field names sit *after* the surrogate pair on the same line, so
        // a column counted in anything but UTF-16 code units resolves to the
        // wrong node.
        let content = "Config(\n    host: \"🚀 prod\", port: 80, debug: true,\n)";
        let tree = parse(content);

        for field in descendants_by_kind(&tree, "field") {
            let name = field.child(0).unwrap();
            let position = node_start_position(&name, content);
            assert_eq!(
                position_to_byte_offset(content, position),
                name.start_byte(),
                "position {position:?} should map back to the node it came from"
            );
            assert_eq!(
                node_at_position(&tree, content, position).map(|n| n.id()),
                Some(name.id()),
                "position {position:?} should resolve to the field name node"
            );
        }
    }

    /// The outline and a rename convert a position per node, so they go through
    /// [`LineIndex`] instead of scanning the row each offset lands on. The two
    /// have to answer identically at every offset: the indexed answer is what
    /// the editor is given, and a column off by one highlights the wrong text.
    #[test]
    fn test_line_index_agrees_with_scanning_the_row() {
        // Rows long enough to carry several checkpoints each, of differing
        // lengths so offsets land both just after a checkpoint and far past
        // one, with CRLF endings, a two-byte character and a surrogate pair.
        let mut content = String::new();
        for row in 0..4 {
            content.push_str(&"aä🚀b".repeat(row * 150 + 150));
            content.push_str(if row % 2 == 0 { "\r\n" } else { "\n" });
        }
        // A short row too, which is left to the unindexed path.
        content.push_str("trailing");

        let index = LineIndex::new(&content);
        assert!(
            index.checkpoints.len() > 8,
            "the fixture has to checkpoint its rows several times over"
        );

        // Every offset, mid-character ones included: both snap back to the
        // character boundary before them, and have to snap to the same one.
        let mut row = 0;
        for offset in 0..=content.len() {
            assert_eq!(
                index.position(&content, offset, row),
                byte_offset_to_position(&content, offset, row),
                "offset {offset} on row {row} should land in the same place either way"
            );
            if content.as_bytes().get(offset) == Some(&b'\n') {
                row += 1;
            }
        }

        // And an offset past the end of the document is clamped into it.
        assert_eq!(
            index.position(&content, content.len() + 99, row),
            byte_offset_to_position(&content, content.len(), row)
        );
    }

    /// An empty document has no row to index and no offset that isn't the start
    /// of it, which still has to convert rather than reach past the end.
    #[test]
    fn test_line_index_of_empty_document() {
        let index = LineIndex::new("");
        assert_eq!(index.position("", 0, 0), Position::new(0, 0));
        assert_eq!(index.position("", 10, 0), Position::new(0, 0));
    }

    #[test]
    fn test_line_at_and_line_width() {
        let content = "ü\nab🚀\n";
        assert_eq!(line_at(content, 0), "ü");
        assert_eq!(line_at(content, 1), "ab🚀");
        assert_eq!(line_at(content, 2), "");
        assert_eq!(line_at(content, 9), "");

        assert_eq!(line_width(content, 0), 1);
        assert_eq!(line_width(content, 1), 4, "`ab` plus a surrogate pair");
        assert_eq!(line_width(content, 2), 0);
    }

    /// `line_end_column` has to answer for whichever row the byte offset lands
    /// on, and agree with `line_width`'s count of that row.
    #[test]
    fn test_line_end_column_matches_line_width() {
        let content = "ü\nab🚀\nxy";

        // An offset anywhere on a row, including in the middle of it, answers
        // for that row.
        assert_eq!(line_end_column(content, 0), line_width(content, 0));
        assert_eq!(line_end_column(content, 3), line_width(content, 1));
        assert_eq!(
            line_end_column(content, content.len()),
            line_width(content, 2)
        );

        assert_eq!(line_end_column(content, 3), 4, "`ab` plus a surrogate pair");
        assert_eq!(line_end_column(content, content.len()), 2);
    }

    /// In a CRLF document a row ends before its `\r`: the terminator belongs to
    /// no line, so a column past it would point into the line break.
    #[test]
    fn test_line_end_excludes_carriage_return() {
        let content = "ab\r\nü\r\nxy";
        assert_eq!(line_width(content, 0), 2);
        assert_eq!(line_width(content, 1), 1);
        assert_eq!(line_end_column(content, 0), 2);
        assert_eq!(line_end_column(content, 4), 1);
        assert_eq!(line_end_column(content, content.len()), 2);

        // A position past the end of a row clamps to before its `\r`.
        assert_eq!(position_to_byte_offset(content, Position::new(0, 99)), 2);
        assert_eq!(position_to_byte_offset(content, Position::new(1, 99)), 6);
    }

    #[test]
    fn test_line_ending() {
        assert_eq!(line_ending("a\r\nb\r\n"), "\r\n");
        assert_eq!(
            line_ending("a\nb\r\n"),
            "\n",
            "the first line break decides"
        );
        assert_eq!(
            line_ending("a\r\nb\n"),
            "\r\n",
            "the first line break decides"
        );
        assert_eq!(line_ending("a\n"), "\n");
        assert_eq!(line_ending("a\r"), "\n", "a lone \\r is not a line break");
        assert_eq!(line_ending(""), "\n");
    }

    /// Node positions are derived from the byte column tree-sitter reports for
    /// the node, rather than by counting rows forward from the start of the
    /// document. The two have to answer identically for every node — including
    /// on lines carrying multi-byte and astral characters, where a byte offset
    /// and a UTF-16 column come apart.
    #[test]
    fn test_node_ranges_agree_with_row_scan() {
        let content =
            "Config(\n    city: \"münchen\",\n    rockets: \"🚀🚀\",\n    tag: \"ü🚀x\",\n)";
        let tree = parse(content);

        let mut walked = 0;
        let mut stack = vec![tree.root_node()];
        while let Some(node) = stack.pop() {
            let range = node_to_lsp_range(&node, content);
            let (start, end) = (node.start_position(), node.end_position());

            assert_eq!(
                range.start,
                Position::new(
                    start.row as u32,
                    utf16_column(line_at(content, start.row), start.column)
                ),
                "start of `{}`",
                node.kind()
            );
            assert_eq!(
                range.end,
                Position::new(
                    end.row as u32,
                    utf16_column(line_at(content, end.row), end.column)
                ),
                "end of `{}`",
                node.kind()
            );

            walked += 1;
            let mut cursor = node.walk();
            stack.extend(node.children(&mut cursor));
        }
        assert!(walked > 10, "expected a non-trivial tree, walked {walked}");
    }

    /// A node's position is read off the byte column its own tree recorded,
    /// which only describes the text that tree was parsed from. Reading a tree
    /// against text it doesn't belong to is a bug in the caller, but it must
    /// not take the server down: a panic here would abort the process over one
    /// stale document. Every offset is clamped into the content at hand, and a
    /// column the content cannot account for falls back to finding the row's
    /// start in it.
    #[test]
    fn test_node_ranges_against_mismatched_content() {
        let parsed = "Config(\n    city: \"münchen\",\n    port: 8080,\n)";
        let tree = parse(parsed);

        // Each of these truncates or re-encodes the text the tree describes,
        // so the nodes' byte offsets and columns no longer fit it.
        for other in ["", "x", "Config(\n", "ü", "Config(\n    city: \"m"] {
            let mut stack = vec![tree.root_node()];
            while let Some(node) = stack.pop() {
                let range = node_to_lsp_range(&node, other);
                assert!(
                    range.start.character as usize <= other.len(),
                    "column of {range:?} should be bounded by {other:?}"
                );

                let mut cursor = node.walk();
                stack.extend(node.children(&mut cursor));
            }
        }
    }
}
