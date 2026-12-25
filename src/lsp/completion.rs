use super::navigation::holds_itself;
use super::tree_sitter_parser;
use super::type_utils::{
    MAP_WRAPPERS, NewtypePayload, TRANSPARENT_WRAPPERS, array_element_type, extract_inner_type,
    is_number_type, is_option_through_wrappers, is_wrapped_by, map_entry_types, missing_fields,
    newtype_payload, normalize_type, ron_identifier, tuple_element_types, variant_written_fields,
    wrapped_type,
};
use crate::rust_analyzer::{
    EnumVariant, FieldInfo, RustAnalyzer, StdShape, TypeInfo, TypeKind, std_type,
};
use std::borrow::Cow;
use tower_lsp_server::ls_types::{
    CompletionItem, CompletionItemKind, CompletionTextEdit, Documentation, InsertTextFormat,
    MarkupContent, MarkupKind, Position,
};
use tree_sitter::Tree;

/// What the cursor is positioned to complete. The value contexts carry the field
/// being given a value, which the tree node under the cursor cannot always be
/// used to recover: at the end of a value being typed it resolves to the
/// enclosing struct rather than to the field.
#[derive(Debug, PartialEq)]
enum CompletionContext {
    /// Completing field names (e.g., after comma or opening paren)
    FieldName,
    /// Completing a value after a colon, whether none of it is typed yet
    /// (`mode: |`) or it is a word half typed (`mode: Pr|`): the client
    /// filters what is offered by that word, so both are offered the same.
    FieldValue(ValueSlot),
    /// Completing the name of a value whose parentheses are already written —
    /// `Serv|erConfig(host: "x")`, `cus|tom(verbosity: 3)` — so only the name
    /// is inserted, not another pair of them.
    ValueName(ValueSlot),
}

/// Where a value being completed sits: the field it is written for, and the
/// containers between that field's colon and the cursor.
#[derive(Debug, Clone, PartialEq, Default)]
struct ValueSlot {
    /// The field whose value it is.
    field: String,
    /// The containers the cursor is inside of, outermost first.
    steps: Vec<ValueStep>,
}

impl ValueSlot {
    fn field(field: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            steps: Vec::new(),
        }
    }

    /// The type of the value at the cursor, given the type the field is
    /// declared as, followed down through [`Self::steps`].
    ///
    /// Directly in a `Some(..)` it is the whole of what the `Option` holds: a
    /// struct or a tuple held there is written without parentheses of its own,
    /// so the cursor may be at a field name or a position of it. For the type
    /// of a value already written there, see [`Self::written`].
    fn resolve(&self, declared: String, analyzer: &RustAnalyzer) -> Option<String> {
        let mut steps = self.steps.iter().peekable();
        let mut current = declared;
        while let Some(step) = steps.next() {
            current = step.apply(&current, analyzer)?;
            if let (ValueStep::Some(index), Some(next)) = (step, steps.peek()) {
                // `Some(Some(..))` is the inner `Option`'s own spelling.
                let nested_option = matches!(next, ValueStep::Some(_))
                    && is_option_through_wrappers(&normalize_type(&current));
                if !nested_option {
                    current = position_in_some(current, *index, analyzer)?;
                }
            }
        }
        Some(current)
    }

    /// The type of the value written out at the cursor, given what
    /// [`Self::resolve`] made of this slot: in a `Some(1, Fast)`, the type of
    /// the position it is written in.
    fn written(&self, resolved: String, analyzer: &RustAnalyzer) -> Option<String> {
        match self.steps.last() {
            Some(ValueStep::Some(index)) => position_in_some(resolved, *index, analyzer),
            _ => Some(resolved),
        }
    }
}

/// The type of the `index`-th value written in the `Some(..)` of an `Option`
/// of `held`: that of the position when `held` is a tuple, whose values go
/// straight in the `Some` (see [`NewtypePayload`]), and otherwise `held`.
fn position_in_some(held: String, index: usize, analyzer: &RustAnalyzer) -> Option<String> {
    match newtype_payload(&held, analyzer) {
        NewtypePayload::Tuple { fields, .. } => {
            fields.get(index).map(|field| field.type_name.clone())
        }
        _ => Some(held),
    }
}

/// One step from the type a field is declared as down to the type of the value
/// the cursor is in. Without them a cursor inside `shapes: [|]` was completed
/// as though it were the whole `Vec<Shape>`, and offered another `[]` where a
/// `Shape` belongs.
#[derive(Debug, Clone, Copy, PartialEq)]
enum ValueStep {
    /// An element of a sequence or set, written `[...]`.
    Element,
    /// What an `Option`'s `Some(...)` wraps, at the position the cursor is
    /// at among the values written in it: a tuple held there is written with
    /// its values straight in the `Some` (`unwrap_variant_newtypes`).
    Some(usize),
    /// The key of a map entry, written `{key: value}`.
    MapKey,
    /// The value of a map entry.
    MapValue,
    /// The element at this position of a tuple or fixed-size array, both
    /// written `(a, b, ...)`.
    TupleElement(usize),
}

impl ValueStep {
    /// The type of the value one step inside a value declared as `declared`,
    /// or `None` when `declared` is not the container the document wrote.
    fn apply(self, declared: &str, analyzer: &RustAnalyzer) -> Option<String> {
        // What the document writes straight through holds the container: a
        // `Box`, a newtype struct (the `[..]` of a `Tags(Vec<Tag>)`) and,
        // for any container but its own `Some(..)`, an `Option`, which
        // `implicit_some` has written as the bare `[..]` too.
        let through_option = !matches!(self, ValueStep::Some(_));
        let clean = super::navigation::written_through(declared, analyzer, through_option);
        match self {
            ValueStep::Element => array_element_type(&clean),
            ValueStep::Some(_) => extract_inner_type(&clean, "Option<"),
            ValueStep::MapKey => map_entry_types(&clean).map(|(key, _)| key),
            ValueStep::MapValue => map_entry_types(&clean).map(|(_, value)| value),
            ValueStep::TupleElement(index) => match tuple_element_types(&clean) {
                Some(elements) => elements.get(index).copied(),
                // A tuple struct written without its name, `(1, Fast)` for a
                // `Pair(u32, Mode)`, holds its fields' values in order.
                None => match tuple_struct_fields(analyzer, &clean) {
                    Some(fields) => fields.get(index).map(|field| field.type_name.as_str()),
                    // Parentheses written for a type that is not a tuple are
                    // that value's own — an unnamed struct, `(host: "x")` — so
                    // the cursor is still completing the declared type itself.
                    None => return Some(declared.to_string()),
                },
            },
        }
        .map(str::to_string)
    }
}

/// The fields of `type_name` when it is a registered tuple struct, whose
/// fields are all positional, in order.
fn tuple_struct_fields<'a>(analyzer: &'a RustAnalyzer, type_name: &str) -> Option<&'a [FieldInfo]> {
    let fields = analyzer.get_type_info(type_name)?.fields()?;
    (!fields.is_empty() && fields.iter().all(FieldInfo::is_positional)).then_some(fields)
}

/// The declared type of the value at `position`, given `type_info`, the type
/// owning the fields there (see [`super::navigation::navigate_type_contexts`]): the type
/// the field the value is written for declares, followed down through the
/// containers the cursor is inside of, as completion follows it.
///
/// This is what tells hover and go-to-definition which enum a bare variant
/// name belongs to wherever it is written — in a position of a tuple, a key
/// of a map — rather than only directly behind a field's colon.
pub fn value_type_at(
    tree: &Tree,
    content: &str,
    position: Position,
    type_info: &TypeInfo,
    analyzer: &RustAnalyzer,
) -> Option<String> {
    match get_completion_context(tree, content, position) {
        CompletionContext::FieldValue(slot) | CompletionContext::ValueName(slot) => {
            let declared = analyzer.field_written_as(type_info, &slot.field)?;
            slot.written(
                slot.resolve(declared.type_name.clone(), analyzer)?,
                analyzer,
            )
        }
        // In the parentheses of a tuple struct or a tuple variant, at one of
        // its positions.
        CompletionContext::FieldName => {
            let fields = owner_fields(tree, content, position, type_info, analyzer)?;
            let (slot, _, field) = positional_slot(tree, content, position, &fields)?;
            slot.written(slot.resolve(field.type_name.clone(), analyzer)?, analyzer)
        }
    }
}

/// The fields serde accepts in the value at `position`, as
/// `(serialized_name, field)` pairs: those of the struct `type_info`, or of
/// the variant of the enum `type_info` the cursor is spelling out. `None` when
/// the cursor is in an enum's value but in none of its variants'.
fn owner_fields<'a>(
    tree: &Tree,
    content: &str,
    position: Position,
    type_info: &'a TypeInfo,
    analyzer: &'a RustAnalyzer,
) -> Option<Cow<'a, [(String, FieldInfo)]>> {
    match &type_info.kind {
        TypeKind::Struct(_) => Some(analyzer.effective_fields(type_info)),
        TypeKind::Enum(_) => {
            tree_sitter_parser::find_current_variant_context(tree, content, position)
                .and_then(|variant_name| type_info.find_variant(&variant_name))
                .map(|variant| variant_written_fields(type_info, variant, analyzer).0)
        }
    }
}

/// Descend from a field's `value` through the containers the cursor (a byte
/// offset) is inside of: an array, a `Some(...)`, a map. Returns the steps
/// taken, outermost first, and the value the cursor is on inside the innermost
/// of them — `None` when it is in the space between values, where a new one is
/// about to be written.
fn value_steps<'a>(
    value: tree_sitter::Node<'a>,
    content: &str,
    cursor: usize,
) -> (Vec<ValueStep>, Option<tree_sitter::Node<'a>>) {
    use super::ts_utils;

    let contains =
        |node: &tree_sitter::Node| node.start_byte() <= cursor && cursor <= node.end_byte();
    let mut steps = Vec::new();
    let mut current = value;
    loop {
        let (step, inner) = match current.kind() {
            "array" => (
                ValueStep::Element,
                ts_utils::array_elements(&current)
                    .into_iter()
                    .find(contains),
            ),
            // A `Some(..)` holding a tuple's values (`Some(1, |)`) is stepped
            // into like one holding a single value, at the position the
            // cursor is at.
            "struct" if !tree_sitter_parser::is_struct_value(&current, content) => (
                ValueStep::Some(element_index(&current, cursor)),
                ts_utils::struct_values(&current, content)
                    .into_iter()
                    .find(contains),
            ),
            "map" => {
                // The entry the cursor is in is the last one started before it
                // with no comma since. Its span is no guide: an entry whose
                // value is not typed yet (`"a": |`) ends at its colon.
                let mut walk = current.walk();
                let mut entry = None;
                for child in current.children(&mut walk) {
                    if child.start_byte() > cursor {
                        break;
                    }
                    match child.kind() {
                        "map_entry" => entry = Some(child),
                        "," if child.end_byte() <= cursor => entry = None,
                        _ => {}
                    }
                }
                match entry {
                    // Past the entry's colon is its value; before it, its key.
                    // A comment on either side of the colon is neither.
                    Some(entry) => {
                        let mut walk = entry.walk();
                        let mut halves = entry
                            .named_children(&mut walk)
                            .filter(|child| !ts_utils::is_comment(child));
                        let key = halves.next();
                        match ts_utils::child_by_kind(&entry, ":") {
                            Some(colon) if cursor >= colon.end_byte() => (
                                ValueStep::MapValue,
                                halves.find(|value| {
                                    value.start_byte() >= colon.end_byte() && contains(value)
                                }),
                            ),
                            _ => (ValueStep::MapKey, key),
                        }
                    }
                    // Between entries a new key is about to be written.
                    None => (ValueStep::MapKey, None),
                }
            }
            "tuple" => {
                // The element the cursor is at is the one after however many
                // commas precede it; one not typed yet (`(1, |)`) is a
                // `MISSING` node, which `tuple_elements` leaves out.
                (
                    ValueStep::TupleElement(element_index(&current, cursor)),
                    ts_utils::tuple_elements(&current)
                        .into_iter()
                        .find(contains),
                )
            }
            // `()` is a single token, so the cursor is inside it only when it
            // sits between its two characters — where a tuple's first element
            // is about to be written.
            "unit" if cursor == current.start_byte() + 1 => {
                steps.push(ValueStep::TupleElement(0));
                return (steps, None);
            }
            _ => return (steps, Some(current)),
        };
        if !inside_delimiters(&current, cursor) {
            return (steps, Some(current));
        }
        steps.push(step);
        // A value tree-sitter had to make up (`{"a": }`) has nothing written.
        match inner.filter(|node| !node.is_missing()) {
            Some(inner) => current = inner,
            None => return (steps, None),
        }
    }
}

/// Whether `cursor` is between a container's opening delimiter and its
/// closing one (or its end, if it is not closed yet), rather than on the
/// container as a whole — the `Some` of `Some(..)`, or past its closing `]`.
fn inside_delimiters(node: &tree_sitter::Node, cursor: usize) -> bool {
    let mut walk = node.walk();
    let children: Vec<_> = node.children(&mut walk).collect();
    let Some(open) = children
        .iter()
        .find(|c| matches!(c.kind(), "[" | "(" | "{"))
    else {
        return false;
    };
    let close = children
        .iter()
        .rev()
        .find(|c| matches!(c.kind(), "]" | ")" | "}") && !c.is_missing());
    cursor >= open.end_byte() && close.is_none_or(|close| cursor <= close.start_byte())
}

/// The field name the parentheses of an unnamed struct value are given by
/// [`with_open_unnamed_struct`] so that they parse as a struct. No Rust field can
/// be named this way and it is never offered, so it stands for nothing but
/// "a field goes here".
const PLACEHOLDER_FIELD: &str = "__roniker_placeholder__: ()";

/// `content` rewritten so that the unnamed struct value the cursor has only
/// just opened parses as a struct, or `None` when the cursor is anywhere else.
///
/// A struct value written without its name has nothing but its fields to tell
/// it apart from a unit or a tuple, so until the first `name:` is typed the
/// grammar can't read it as one: `server: ()` is a unit value, and `( )`,
/// `(\n    \n)` and a half-typed `(ho)` don't parse at all. Completion then found
/// no struct around the cursor, and offered either the type name — which can't
/// go inside its own parentheses — or, from the error recovery, the fields of
/// the struct *around* the value ([#157]).
///
/// The rewrite blanks the half-typed word (completion filters on it client-side)
/// and puts [`PLACEHOLDER_FIELD`] at the cursor, so the parentheses become a
/// struct body with the cursor on a field name. Nothing before the cursor moves,
/// so `position` means the same in both documents.
///
/// Only parentheses written where a value goes are rewritten — after a field's
/// colon, inside a `[..]`, a `{..}` or another value's parentheses, or after a
/// comma — not ones that follow a name: `ServerConfig(|)` and `Some(|)` already
/// parse as what they are.
///
/// [#157]: https://git.cilki.net/cilki/roniker/issues/157
pub fn with_open_unnamed_struct(content: &str, position: Position) -> Option<String> {
    with_placeholder_in_open_parens(content, position, PLACEHOLDER_FIELD)
}

/// The values the parentheses of an unnamed tuple are given by
/// [`with_open_unnamed_tuple`] so that they parse as a tuple — two of them,
/// since the grammar has no one-element tuple. Like [`PLACEHOLDER_FIELD`] it
/// names nothing.
const PLACEHOLDER_VALUES: &str = "__roniker_placeholder__, __roniker_placeholder__";

/// `content` rewritten so that the unnamed parentheses the cursor has only just
/// opened parse as a tuple with the cursor on its first value, or `None` when
/// the cursor is anywhere else.
///
/// This is the counterpart of [`with_open_unnamed_struct`] for a value that
/// isn't a struct with named fields — a tuple, a fixed-size array, a tuple
/// struct. `retries: (|)` parses as a `()` with the cursor in it, and the
/// value's first position is completed. But the grammar only knows `()` as one
/// token ([#130]), so the `( )` or `(\n    |\n)` an editor leaves after `(` and
/// Enter doesn't parse at all, and completion offered the fields of the struct
/// *around* the value instead. [`PLACEHOLDER_VALUES`] at the cursor make the
/// parentheses a tuple again, completed the way `(|)` is.
///
/// [#130]: https://git.cilki.net/cilki/roniker/issues/130
pub fn with_open_unnamed_tuple(content: &str, position: Position) -> Option<String> {
    with_placeholder_in_open_parens(content, position, PLACEHOLDER_VALUES)
}

/// `content` with `placeholder` put at the cursor when it is in parentheses
/// just opened where a value goes, and whatever else is in them blanked; see
/// [`with_open_unnamed_struct`].
fn with_placeholder_in_open_parens(
    content: &str,
    position: Position,
    placeholder: &str,
) -> Option<String> {
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let bytes = content.as_bytes();
    let cursor = super::ts_utils::position_to_byte_offset(content, position);

    // `(`, whitespace, at most one word with the cursor in or around it,
    // whitespace, `)`.
    let word_start = cursor
        - bytes[..cursor]
            .iter()
            .rev()
            .take_while(|&&b| is_word(b))
            .count();
    let open = content[..word_start].trim_end_matches(|c: char| c.is_ascii_whitespace());
    let open = open.strip_suffix('(')?.len();
    let word_end = cursor + bytes[cursor..].iter().take_while(|&&b| is_word(b)).count();
    let close = word_end
        + bytes[word_end..]
            .iter()
            .take_while(|b| b.is_ascii_whitespace())
            .count();
    if bytes.get(close) != Some(&b')') {
        return None;
    }
    if !last_significant_byte(&content[..open]).is_some_and(|b| b":[{(,".contains(&b)) {
        return None;
    }

    let blank = |text: &str| -> String {
        text.chars()
            .map(|c| if c.is_ascii_whitespace() { c } else { ' ' })
            .collect()
    };
    let mut patched = String::with_capacity(content.len() + placeholder.len());
    patched.push_str(&content[..=open]);
    patched.push_str(&blank(&content[open + 1..cursor]));
    patched.push_str(placeholder);
    patched.push_str(&blank(&content[cursor..close]));
    patched.push_str(&content[close..]);
    Some(patched)
}

/// The last byte of `text` that is neither whitespace nor in a comment, lexed
/// the way `ron` lexes it — what decides whether the parentheses after it are
/// where a value goes. A comment may sit between a field's colon and its
/// value (`server: /* primary */ (|)`), and it was read as the value's name,
/// so the fields of the struct were not offered.
///
/// A string or char counts as its closing quote, so a `//` or `/*` inside one
/// is not read as a comment.
fn last_significant_byte(text: &str) -> Option<u8> {
    let masked = super::ts_utils::mask_for_grammar(text);
    let bytes = masked.as_bytes();
    let mut last = None;
    let mut i = 0;
    while i < bytes.len() {
        if let Some(end) = crate::lex::skip_comment_or_quoted(bytes, i) {
            if bytes[i] != b'/' {
                last = Some(bytes[i]);
            }
            i = end;
        } else {
            if !bytes[i].is_ascii_whitespace() {
                last = Some(bytes[i]);
            }
            i += 1;
        }
    }
    last
}

/// `content` with the delimiters it leaves open closed at its end, or `None`
/// when it closes everything it opens.
///
/// A document typed top to bottom has none of its closing delimiters yet, and
/// tree-sitter makes one `ERROR` of it, holding the names typed so far as loose
/// identifiers. Neither a struct nor a field can be found around the cursor in
/// that, so completion answered for the root type wherever the cursor was:
/// `AppConfig(\n    server: ServerConfig(\n        |` offered the root's
/// fields, and so did `AppConfig(\n    log_level: |`, where the field's values
/// belong ([#183]). Closing what is open makes the document the one the user
/// is on the way to writing, which parses, so the tree says where the cursor
/// is.
///
/// The closers go after everything in the document, on a line of their own so
/// that a line comment at its end doesn't swallow them. Nothing moves, so a
/// position means the same in both documents, and the fields written after the
/// cursor are still there to be left out of the field-name completions.
///
/// Delimiters inside comments, strings and chars are not counted. A document
/// that ends inside a string or block comment is left alone: closing it is a
/// guess at where the literal ends.
///
/// [#183]: https://git.cilki.net/cilki/roniker/issues/183
pub fn with_closed_delimiters(content: &str) -> Option<String> {
    let masked = super::ts_utils::mask_for_grammar(content);
    let bytes = masked.as_bytes();
    let mut open = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(end) = crate::lex::skip_comment_or_quoted(bytes, i) {
            // Past the end means unterminated; only a line comment ends there
            // on its own.
            if end > bytes.len() && !bytes[i..].starts_with(b"//") {
                return None;
            }
            i = end;
            continue;
        }
        match bytes[i] {
            b'(' => open.push(b')'),
            b'[' => open.push(b']'),
            b'{' => open.push(b'}'),
            b')' | b']' | b'}' => {
                open.pop();
            }
            _ => {}
        }
        i += 1;
    }
    if open.is_empty() {
        return None;
    }

    let mut closed = String::with_capacity(content.len() + 1 + open.len());
    closed.push_str(content);
    closed.push('\n');
    closed.extend(open.iter().rev().map(|&b| b as char));
    Some(closed)
}

/// What an empty position is given by [`with_filled_positions`]: the shortest
/// value there is.
const PLACEHOLDER_VALUE: &str = "()";

/// `content` with a value put in every position of a parenthesized value that
/// has none yet, and `position` moved along with what was put in before it —
/// or `None` when there is no such position other than the cursor's own.
///
/// The `(...)` offered for a tuple or a fixed-size array is the snippet
/// `($1, $2, $3)`, and a tuple struct's is `Window(${1}, ${2}, ${3})`.
/// Accepting one leaves `(|, , )`: the cursor in the first position, and
/// nothing in the others until the user has tabbed through them. The grammar
/// reads one missing value as the gap it is, but not two in a row, and not
/// the `(, )` of a pair at all: the value is an `ERROR`, and so is what is
/// around it. A completion asked for there — an enum's variants, a struct's
/// snippet — found no tuple around the cursor, and offered the fields of the
/// struct *around* the value instead.
///
/// An empty position is one a comma closes straight after the `(` or the comma
/// before it, comments aside — and the last one of parentheses that have such
/// a position, between its comma and the `)`, which is a trailing comma
/// anywhere else. Each but the cursor's is given [`PLACEHOLDER_VALUE`], which
/// leaves the grammar the one gap to read, where the value being completed
/// goes.
///
/// Only parentheses holding values are filled in. Ones with a `name:` in them
/// are a struct's, and a comma with nothing in front of it there is a field
/// that was deleted, not a value still to come.
pub fn with_filled_positions(content: &str, position: Position) -> Option<(String, Position)> {
    use super::ts_utils;

    /// A delimiter still open.
    struct Open {
        /// Whether it is a `(`.
        parenthesis: bool,
        /// Whether a `:` was seen directly inside it.
        named: bool,
        /// Whether it has an empty position, the cursor's own included.
        has_empty: bool,
        /// Where each of its empty positions ends, the cursor's own left out.
        empty: Vec<usize>,
    }

    let cursor = ts_utils::position_to_byte_offset(content, position);
    let masked = ts_utils::mask_for_grammar(content);
    let bytes = masked.as_bytes();

    // Where each empty position to fill in ends.
    let mut empty = Vec::new();
    let mut open: Vec<Open> = Vec::new();
    // The last byte that isn't whitespace or in a comment, and where it ends.
    let mut previous = (b' ', 0);
    let mut i = 0;
    while i < bytes.len() {
        if let Some(end) = crate::lex::skip_comment_or_quoted(bytes, i) {
            if bytes[i] != b'/' {
                previous = (bytes[i], end);
            }
            i = end;
            continue;
        }
        let byte = bytes[i];
        if let Some(innermost) = open.last_mut().filter(|open| open.parenthesis) {
            let closes_empty = match byte {
                b',' => matches!(previous.0, b'(' | b','),
                b')' => previous.0 == b',' && innermost.has_empty,
                b':' => {
                    innermost.named = true;
                    false
                }
                _ => false,
            };
            if closes_empty {
                innermost.has_empty = true;
                if !(previous.1..=i).contains(&cursor) {
                    innermost.empty.push(i);
                }
            }
        }
        match byte {
            b'(' | b'[' | b'{' => open.push(Open {
                parenthesis: byte == b'(',
                named: false,
                has_empty: false,
                empty: Vec::new(),
            }),
            b')' | b']' | b'}' => {
                if let Some(closed) = open.pop().filter(|closed| !closed.named) {
                    empty.extend(closed.empty);
                }
            }
            _ => {}
        }
        if !byte.is_ascii_whitespace() {
            previous = (byte, i + 1);
        }
        i += 1;
    }
    // Parentheses nest, so the ones closed first were not the first opened.
    empty.sort_unstable();
    if empty.is_empty() {
        return None;
    }

    let mut filled = String::with_capacity(content.len() + empty.len() * PLACEHOLDER_VALUE.len());
    let mut written = 0;
    for &end in &empty {
        filled.push_str(&content[written..end]);
        filled.push_str(PLACEHOLDER_VALUE);
        written = end;
    }
    filled.push_str(&content[written..]);

    // Only what went in before the cursor on its own line moves it. The
    // placeholder is ASCII, so it is as long in UTF-16 units as in bytes.
    let line_start = content[..cursor]
        .rfind('\n')
        .map_or(0, |newline| newline + 1);
    let before = empty
        .iter()
        .filter(|&&end| (line_start..cursor).contains(&end))
        .count();
    let moved = (before * PLACEHOLDER_VALUE.len()) as u32;
    Some((
        filled,
        Position::new(position.line, position.character + moved),
    ))
}

/// Determine what we're completing based on cursor position using tree-sitter
fn get_completion_context(tree: &Tree, content: &str, position: Position) -> CompletionContext {
    use super::ts_utils;

    let node = match ts_utils::node_at_position(tree, content, position) {
        Some(n) => n,
        None => return CompletionContext::FieldName,
    };

    // Walk outward from the cursor and stop at whichever comes first: the body
    // of a struct, or a field. Looking only for a `field` ancestor is not
    // enough, because a nested struct is itself the value of an enclosing
    // field — a cursor anywhere inside `server: ServerConfig(...)` would be
    // read as the `server` field's value position, so field names of the
    // nested struct were never offered.
    for ancestor in ts_utils::ancestors(tree, node) {
        match ancestor.kind() {
            // Inside this struct's parentheses. A cursor still on the struct's
            // own name is not in the body yet, so it falls through to the
            // enclosing field instead. A `Some(..)` has no fields to name
            // either: what it wraps is the enclosing field's value.
            "struct" if inside_struct_body(&ancestor, content, position) => {
                return struct_body_context(&ancestor, tree, content, position);
            }
            "field" => return field_completion_context(&ancestor, content, position),
            _ => {}
        }
    }

    // Default to field name completion
    CompletionContext::FieldName
}

/// Whether `node` is a struct value and `position` is inside its parentheses
/// rather than on the struct name that precedes them. A `Some(..)` is no
/// struct of its own: what it wraps is the enclosing value — unless it is
/// writing a struct's fields, which `unwrap_variant_newtypes` has go straight
/// in it (`Some(host: |)`).
fn inside_struct_body(node: &tree_sitter::Node, content: &str, position: Position) -> bool {
    use super::ts_utils;

    tree_sitter_parser::is_struct_value(node, content)
        // The grammar gives every `struct` its `(`, so there is always one to find.
        && ts_utils::child_by_kind(node, "(").is_some_and(|open| {
            ts_utils::position_to_byte_offset(content, position) >= open.end_byte()
        })
}

/// The position inside the parenthesized `node` that `cursor` is at: one past
/// however many commas precede it.
///
/// A comma with no value in front of it — the one before the cursor in
/// `(1, |, 3)` — is not a child of `node` but of an `ERROR` in it, and counts
/// all the same.
fn element_index(node: &tree_sitter::Node, cursor: usize) -> usize {
    let commas = |node: &tree_sitter::Node| {
        let mut walk = node.walk();
        node.children(&mut walk)
            .filter(|child| child.kind() == "," && child.end_byte() <= cursor)
            .count()
    };
    let mut walk = node.walk();
    let stray: usize = node
        .children(&mut walk)
        .filter(|child| child.is_error())
        .map(|error| commas(&error))
        .sum();
    commas(node) + stray
}

/// The context for a cursor inside a struct's parentheses: the value position of
/// the field it is in the middle of, or a field name when it sits in the space
/// between fields.
///
/// The cursor's deepest node is unreliable here — at the end of a value being
/// typed it resolves to the enclosing struct rather than the value — so the
/// struct's own children are what decide.
fn struct_body_context(
    struct_node: &tree_sitter::Node,
    tree: &Tree,
    content: &str,
    position: Position,
) -> CompletionContext {
    use super::ts_utils;

    let cursor = ts_utils::position_to_byte_offset(content, position);
    let mut walk = struct_node.walk();
    let field = struct_node.children(&mut walk).find(|child| {
        child.kind() == "field" && cursor >= child.start_byte() && cursor <= child.end_byte()
    });
    if let Some(field) = field {
        return field_completion_context(&field, content, position);
    }

    // In a value written without a name, `(mode: )`, tree-sitter does build the
    // `field`, giving it a zero-width `MISSING` value right after the colon.
    // The field then ends there, so a cursor past the space typed after the
    // colon is outside it, and was read as a new field name.
    let mut walk = struct_node.walk();
    let valueless = struct_node
        .children(&mut walk)
        .take_while(|child| child.end_byte() <= cursor)
        .last()
        .filter(|child| {
            child.kind() == "field"
                && ts_utils::field_value(child).is_some_and(|value| value.is_missing())
                && content
                    .get(child.end_byte()..cursor)
                    .is_some_and(|gap| gap.trim().is_empty())
        });
    if let Some(name) = valueless.and_then(|field| ts_utils::field_name(&field, content)) {
        return CompletionContext::FieldValue(ValueSlot::field(name));
    }

    // A value with no terminator yet (`mode: `) defeats tree-sitter's `field`
    // production entirely, so there is no field child to find above.
    match tree_sitter_parser::unterminated_value_field(tree, content, position) {
        Some(field) => CompletionContext::FieldValue(ValueSlot::field(field)),
        None => CompletionContext::FieldName,
    }
}

/// The context for a cursor somewhere within `field_node`: a value (or the name
/// of one whose parentheses are already written) once the cursor is past the
/// field's name, and otherwise the field name itself.
fn field_completion_context(
    field_node: &tree_sitter::Node,
    content: &str,
    position: Position,
) -> CompletionContext {
    use super::ts_utils;

    // The grammar makes every `field` an identifier, a colon and a value —
    // tree-sitter fills one not typed yet in as `MISSING`.
    let (Some(name_node), Some(value_node)) =
        (field_node.child(0), ts_utils::field_value(field_node))
    else {
        return CompletionContext::FieldName;
    };

    // Only a cursor past the field's name is completing its value.
    let cursor = ts_utils::position_to_byte_offset(content, position);
    if cursor <= name_node.end_byte() {
        return CompletionContext::FieldName;
    }

    let (steps, innermost) = value_steps(value_node, content, cursor);
    let slot = ValueSlot {
        field: ts_utils::node_text(&name_node, content)
            .unwrap_or_default()
            .to_string(),
        steps,
    };
    value_context(slot, innermost, content, cursor)
}

/// The context for a cursor completing the value `slot` describes, given the
/// value it is on inside the innermost container — `None` in the space where a
/// new one is about to be written.
fn value_context(
    slot: ValueSlot,
    innermost: Option<tree_sitter::Node>,
    content: &str,
    cursor: usize,
) -> CompletionContext {
    // On the name of a struct value or variant that already has its
    // parentheses.
    let on_name = innermost.is_some_and(|value| {
        tree_sitter_parser::is_struct_value(&value, content)
            && tree_sitter_parser::cursor_on_struct_name(&value, cursor)
    });
    match on_name {
        true => CompletionContext::ValueName(slot),
        false => CompletionContext::FieldValue(slot),
    }
}

/// Generate completions for a given type (already navigated to the innermost type).
/// Type context navigation happens before this call in [`navigation::navigate_type_contexts`],
/// invoked from `lsp/mod.rs`.
///
/// [`navigation::navigate_type_contexts`]: super::navigation::navigate_type_contexts
pub fn generate_completions_for_type(
    tree: &Tree,
    content: &str,
    position: Position,
    type_info: &TypeInfo,
    analyzer: &RustAnalyzer,
) -> Vec<CompletionItem> {
    // The type of the value being completed: the declared type of the field it
    // is written for, found under the name serde reads it by, followed down
    // through the containers the cursor is inside of.
    let field_type = |slot: ValueSlot| {
        let declared = analyzer.field_written_as(type_info, &slot.field)?;
        slot.resolve(declared.type_name.clone(), analyzer)
    };

    // Outside the root value's parentheses there are no fields to name: before
    // them is where the root value itself is written, and after them nothing
    // more may be.
    let cursor = super::ts_utils::position_to_byte_offset(content, position);
    match root_slot(content, cursor) {
        RootSlot::Name { parenthesized } => {
            let items = workspace_type_completions(type_info, analyzer);
            return match parenthesized {
                true => items.into_iter().map(name_only).collect(),
                false => items,
            };
        }
        // Neither after the root value nor in a comment or string is there
        // anything to offer: `:`, ` ` and `,` are trigger characters, so
        // writing `// port: 80` or `"a, b"` would otherwise pop up field
        // names, or a `""` that splits the string it is inserted into.
        RootSlot::Past | RootSlot::Literal => return Vec::new(),
        RootSlot::Inside => {}
    }

    match get_completion_context(tree, content, position) {
        CompletionContext::FieldName => {
            generate_field_completions(tree, content, position, type_info, analyzer)
        }
        context => value_completions(context, field_type, analyzer),
    }
}

/// Completions for a value being written, given the context the cursor is in
/// and how to find the type of the value a [`ValueSlot`] stands for.
fn value_completions(
    context: CompletionContext,
    field_type: impl Fn(ValueSlot) -> Option<String>,
    analyzer: &RustAnalyzer,
) -> Vec<CompletionItem> {
    match context {
        // Not a value: answered by `generate_field_completions`.
        CompletionContext::FieldName => Vec::new(),
        CompletionContext::FieldValue(slot) => {
            let last = slot.steps.last().copied();
            let container = ValueSlot {
                field: slot.field.clone(),
                steps: slot.steps[..slot.steps.len().saturating_sub(1)].to_vec(),
            };
            match (field_type(slot), last) {
                (Some(t), Some(ValueStep::Some(index))) => {
                    some_payload_completions(&t, index, analyzer)
                }
                (Some(t), _) => value_or_any_completions(&t, analyzer),
                // A tuple whose type is known has no type for a position only
                // when the cursor is past its last one.
                (None, Some(ValueStep::TupleElement(_))) if field_type(container).is_some() => {
                    Vec::new()
                }
                (None, _) => get_all_workspace_types(analyzer),
            }
        }
        CompletionContext::ValueName(slot) => field_type(slot.clone())
            .and_then(|resolved| slot.written(resolved, analyzer))
            .map(|t| generate_type_completions_by_type(&t, analyzer))
            .unwrap_or_default()
            .into_iter()
            .map(name_only)
            .collect(),
    }
}

/// The values of `type_name`, or those of every workspace type when it is one
/// nothing is known about.
///
/// Only then: next to the type-directed suggestions, which are the right (and
/// only) ones, every type would just bury them under, e.g., unrelated struct
/// constructors for a `bool` or enum field.
fn value_or_any_completions(type_name: &str, analyzer: &RustAnalyzer) -> Vec<CompletionItem> {
    let completions = generate_value_completions_by_type(type_name, analyzer);
    if completions.is_empty() {
        get_all_workspace_types(analyzer)
    } else {
        completions
    }
}

/// Completions in the parentheses of an `Option`'s `Some(..)` holding a value
/// of `held`, at the `index`-th position among the values written there.
///
/// Under `unwrap_variant_newtypes` a struct, a tuple or a unit held by a
/// `Some` takes no parentheses of its own (see [`NewtypePayload`]): what goes
/// in `Some(|)` for an `Option<Server>` is `Server`'s fields, as it would be
/// in `Server(|)`, and for an `Option<(u8, Mode)>` the values of each position
/// in turn. Anything else is a single value, completed as one. Nothing is
/// offered where nothing more can be written: in the `Some()` of a unit, or
/// past the last value.
fn some_payload_completions(
    held: &str,
    index: usize,
    analyzer: &RustAnalyzer,
) -> Vec<CompletionItem> {
    match newtype_payload(held, analyzer) {
        NewtypePayload::Struct(info) => analyzer
            .effective_fields(info)
            .iter()
            .map(|(name, field)| field_completion(name, field))
            .collect(),
        NewtypePayload::Tuple { fields, .. } => fields
            .get(index)
            .map(|field| value_or_any_completions(&field.type_name, analyzer))
            .unwrap_or_default(),
        NewtypePayload::Unit(_) => Vec::new(),
        NewtypePayload::Value | NewtypePayload::Unknown if index == 0 => {
            value_or_any_completions(held, analyzer)
        }
        NewtypePayload::Value | NewtypePayload::Unknown => Vec::new(),
    }
}

/// `item` inserting its name and nothing else, for a value whose parentheses
/// are already written.
fn name_only(item: CompletionItem) -> CompletionItem {
    CompletionItem {
        insert_text: Some(ron_identifier(&item.label).into_owned()),
        insert_text_format: None,
        ..item
    }
}

/// Where a cursor sits relative to the document's root value.
#[derive(Debug, PartialEq)]
enum RootSlot {
    /// Where the root value's name is written: an empty document, one holding
    /// only comments and a `#![enable(..)]` header, or the root's name half
    /// typed. `parenthesized` when the parentheses already follow the name.
    Name { parenthesized: bool },
    /// After a complete root value, where `ron` accepts nothing more.
    Past,
    /// Inside the root value's delimiters.
    Inside,
    /// Inside a comment or a string (or char) literal, wherever it is written.
    Literal,
}

/// Find the cursor's [`RootSlot`] from the text before it.
///
/// This is read off the text rather than the tree because the documents it
/// matters for are the ones tree-sitter makes least of: an empty file parses
/// to a bare `ERROR`, and one whose root is still being typed (`AppConfig(`
/// with nothing closed) to an `ERROR` holding loose identifiers, neither of
/// which says whether the cursor is inside the root's parentheses. Counting
/// the delimiters before the cursor does, once comments and strings are
/// skipped.
fn root_slot(content: &str, cursor: usize) -> RootSlot {
    let masked = super::ts_utils::mask_for_grammar(content);
    let bytes = masked.as_bytes();
    let cursor = cursor.min(bytes.len());
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';

    let mut depth = 0usize;
    // Whether something other than the word under the cursor was written at
    // the top level: a root value the cursor is already past.
    let mut written = false;
    let mut i = 0;
    while i < cursor {
        if let Some(end) = crate::lex::skip_comment_or_quoted(bytes, i) {
            // One that runs past the cursor holds it.
            if end > cursor {
                return RootSlot::Literal;
            }
            written |= depth == 0 && matches!(bytes[i], b'"' | b'\'');
            i = end;
            continue;
        }
        match bytes[i] {
            // The `#![enable(..)]` header comes before the root value and is
            // not part of it.
            b'#' if depth == 0 && !written && bytes[i..].starts_with(b"#![") => {
                let mut brackets = 0;
                while i < bytes.len() {
                    match bytes[i] {
                        b'[' => brackets += 1,
                        b']' => brackets -= 1,
                        _ => {}
                    }
                    i += 1;
                    if brackets == 0 && bytes[i - 1] == b']' {
                        break;
                    }
                }
            }
            b'(' | b'[' | b'{' => {
                written |= depth == 0;
                depth += 1;
                i += 1;
            }
            b')' | b']' | b'}' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b if b.is_ascii_whitespace() => i += 1,
            b if is_word(b) => {
                while i < cursor && is_word(bytes[i]) {
                    i += 1;
                }
                // A word running up to the cursor is the one being typed.
                written |= depth == 0 && i < cursor;
            }
            _ => {
                written |= depth == 0;
                i += 1;
            }
        }
    }

    // A `#![enable(..)]` header that runs past the cursor holds it.
    if i > cursor || depth > 0 {
        return RootSlot::Inside;
    }
    if written {
        return RootSlot::Past;
    }
    let rest = &bytes[cursor..];
    let after_word = rest.iter().position(|&b| !is_word(b)).unwrap_or(rest.len());
    let parenthesized = rest[after_word..]
        .iter()
        .find(|b| !b.is_ascii_whitespace())
        .is_some_and(|&b| b == b'(');
    RootSlot::Name { parenthesized }
}

/// The field [`with_root_as_field`] writes the root value for. Like
/// [`PLACEHOLDER_FIELD`] it names nothing a document could write.
pub const ROOT_FIELD: &str = "__roniker_root__";

/// `content` with its root value written as the value of [`ROOT_FIELD`] in an
/// unnamed struct around it, and where `position` lands in it — or `None` when
/// the cursor is past the root value or in a comment or a string, where
/// nothing is offered.
///
/// This is for a root type whose fields are positional: a newtype struct, or a
/// tuple struct. Completion finds what to offer by the field a value is
/// written for and the containers between that field's colon and the cursor,
/// and the root value is written for no field. A struct with named fields
/// doesn't need one, since the cursor is always in one of its fields or among
/// them, but a newtype struct is written as the value it holds
/// (`unwrap_newtypes`), and a tuple struct as its values in order: the `[..]`
/// of a `Servers(Vec<Server>)` and the `("a", ..)` of a `Route(String,
/// Server)` hold no field at all, and nothing was offered inside them. Before
/// the root value was typed, its own name was, `Servers(..)`, which `ron`
/// refuses for a newtype.
///
/// Written for a field declared as the root type, the root value is
/// completed as a value of that type is anywhere else in a document. The
/// prefix goes in front of the root value, or of the cursor if that comes
/// first; it holds no line break, so it moves only the cursor's column, and
/// only when the cursor is on the line it went into. The closing parenthesis
/// goes on a line of its own at the end, out of reach of a line comment.
///
/// The byte offset of `content` the prefix went in at comes last.
pub fn with_root_as_field(content: &str, position: Position) -> Option<(String, Position, usize)> {
    let cursor = super::ts_utils::position_to_byte_offset(content, position);
    if matches!(
        root_slot(content, cursor),
        RootSlot::Past | RootSlot::Literal
    ) {
        return None;
    }
    let at = root_value_start(content).min(cursor);
    let wrapped = format!("{}{}{}\n)", &content[..at], root_prefix(), &content[at..]);
    let on_its_line = !content[at..cursor].contains('\n');
    let moved = if on_its_line {
        root_prefix().len() as u32
    } else {
        0
    };
    Some((
        wrapped,
        Position::new(position.line, position.character + moved),
        at,
    ))
}

/// What [`with_root_as_field`] writes in front of the root value.
fn root_prefix() -> String {
    format!("({ROOT_FIELD}: ")
}

/// A document read as [`with_root_as_field`] writes it, and the type its
/// outermost value is then a value of.
pub struct RootAsField {
    /// A struct of one field, [`ROOT_FIELD`], declared as the root type.
    pub holder: TypeInfo,
    pub content: String,
    pub tree: Tree,
    /// Where the cursor lands in `content`.
    pub position: Position,
    /// The byte offset of the original document the prefix went in at.
    inserted_at: usize,
}

impl RootAsField {
    /// The byte offset of the original document that `offset`, one of
    /// `content`'s, copies. The prefix holds no line break, so the row is the
    /// same in both.
    pub fn original_offset(&self, offset: usize) -> usize {
        let prefix = root_prefix().len();
        match offset.checked_sub(prefix) {
            Some(original) if original >= self.inserted_at => original,
            _ => offset.min(self.inserted_at),
        }
    }
}

/// The document `content` read with its root value as a field's, when `root`
/// — the root type — is one whose fields are positional and
/// [`with_root_as_field`] has a copy to read it from. `None` for any other
/// root type, which is found its way around as it is written.
pub fn root_as_field(root: &TypeInfo, content: &str, position: Position) -> Option<RootAsField> {
    let positional = root
        .fields()
        .is_some_and(|fields| !fields.is_empty() && fields.iter().all(FieldInfo::is_positional));
    if !positional {
        return None;
    }
    let (content, position, inserted_at) = with_root_as_field(content, position)?;
    Some(RootAsField {
        inserted_at,
        holder: TypeInfo {
            name: ROOT_FIELD.to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: ROOT_FIELD.to_string(),
                type_name: root.name.clone(),
                ..Default::default()
            }]),
            ..Default::default()
        },
        tree: super::ts_utils::parse(&content),
        content,
        position,
    })
}

/// The byte offset at which the root value of `content` starts: past the
/// whitespace, the comments and the `#![enable(..)]` header in front of it.
/// The end of `content` when nothing else is written.
fn root_value_start(content: &str) -> usize {
    let bytes = content.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(end) = crate::lex::comment_end(bytes, i) {
            i = end;
        } else if bytes[i].is_ascii_whitespace() {
            i += 1;
        } else if bytes[i..].starts_with(b"#![") {
            // The header's brackets hold nothing but extension names.
            i = crate::lex::memchr(b']', bytes, i).map_or(bytes.len(), |close| close + 1);
        } else {
            return i;
        }
    }
    bytes.len()
}

/// The values of every type in the workspace: a struct's snippet, an enum's
/// variants — an enum's own name is never written.
fn get_all_workspace_types(analyzer: &RustAnalyzer) -> Vec<CompletionItem> {
    analyzer
        .get_all_types()
        .into_iter()
        .flat_map(|info| workspace_type_completions(info, analyzer))
        .collect()
}

/// Wrap Markdown text as LSP completion documentation.
fn markdown_docs(value: String) -> Documentation {
    Documentation::MarkupContent(MarkupContent {
        kind: MarkupKind::Markdown,
        value,
    })
}

/// Build a completion item for a struct/variant field, labeled with the name
/// serde expects in the RON file.
fn field_completion(name: &str, field: &FieldInfo) -> CompletionItem {
    let signature = format!("```rust\n{}: {}\n```", name, field.type_name);
    let mut value = match &field.docs {
        Some(docs) => format!("{}\n\n{}", signature, docs),
        None => signature,
    };
    value.push_str(&super::rules::rules_markdown(&field.rules));

    CompletionItem {
        label: name.to_string(),
        kind: Some(CompletionItemKind::FIELD),
        detail: Some(field.type_name.clone()),
        documentation: Some(markdown_docs(value)),
        insert_text: Some(format!("{}: ", ron_identifier(name))),
        ..Default::default()
    }
}

fn generate_field_completions(
    tree: &Tree,
    content: &str,
    position: Position,
    type_info: &TypeInfo,
    analyzer: &RustAnalyzer,
) -> Vec<CompletionItem> {
    let Some(fields) = owner_fields(tree, content, position, type_info, analyzer) else {
        // Not inside a variant's fields: complete the variant names.
        return match &type_info.kind {
            TypeKind::Enum(variants) => variant_completions(type_info, variants, analyzer),
            TypeKind::Struct(_) => Vec::new(),
        };
    };

    // A tuple struct's or tuple variant's fields are named by their index,
    // which RON never writes: `Rect(Point(..), Point(..))`, not `Rect(0: ..)`.
    // Inside their parentheses is where the values go, in order.
    if !fields.is_empty() && fields.iter().all(|(_, field)| field.is_positional()) {
        return positional_completions(tree, content, position, &fields, analyzer);
    }

    // Offer only the fields not already written, under any name serde
    // accepts for them.
    let used_fields = tree_sitter_parser::extract_fields_from_ron(tree, content, position);
    missing_fields(&fields, |name| used_fields.contains(name))
        .map(|(name, field)| field_completion(name, field))
        .collect()
}

/// Completions inside the parentheses of a tuple struct or tuple variant,
/// whose (positional) `fields` are given: the values of the element the cursor
/// is at, which is the one after however many commas precede it.
fn positional_completions(
    tree: &Tree,
    content: &str,
    position: Position,
    fields: &[(String, FieldInfo)],
    analyzer: &RustAnalyzer,
) -> Vec<CompletionItem> {
    let cursor = super::ts_utils::position_to_byte_offset(content, position);
    // Past the last element there is nothing more to write.
    let Some((slot, innermost, field)) = positional_slot(tree, content, position, fields) else {
        return Vec::new();
    };
    value_completions(
        value_context(slot, innermost, content, cursor),
        |slot| slot.resolve(field.type_name.clone(), analyzer),
        analyzer,
    )
}

/// Where the cursor sits in the parentheses of a tuple struct or tuple
/// variant whose (positional) `fields` are given: the slot of the element it
/// is at, the one after however many commas precede it, the value it is on
/// inside that element (see [`value_steps`]), and the field declaring it.
/// `None` past the last element, or outside any parentheses.
fn positional_slot<'t, 'f>(
    tree: &'t Tree,
    content: &str,
    position: Position,
    fields: &'f [(String, FieldInfo)],
) -> Option<(ValueSlot, Option<tree_sitter::Node<'t>>, &'f FieldInfo)> {
    use super::ts_utils;

    let cursor = ts_utils::position_to_byte_offset(content, position);
    let body = ts_utils::node_at_position(tree, content, position).and_then(|node| {
        ts_utils::ancestors(tree, node)
            .find(|ancestor| inside_struct_body(ancestor, content, position))
    })?;
    let (name, field) = fields.get(element_index(&body, cursor))?;

    let element = ts_utils::struct_values(&body, content)
        .into_iter()
        .find(|value| {
            !value.is_missing() && value.start_byte() <= cursor && cursor <= value.end_byte()
        });
    let (steps, innermost) = match element {
        Some(element) => value_steps(element, content, cursor),
        None => (Vec::new(), None),
    };
    let slot = ValueSlot {
        field: name.clone(),
        steps,
    };
    Some((slot, innermost, field))
}

/// A snippet of a value named `name` whose (non-empty) `fields` are given as
/// `(serialized_name, field)` pairs, with a tab stop for each field's value.
///
/// Positional fields — a tuple or newtype struct's, a tuple variant's — are
/// written as their values in order, `Point(${1}, ${2})`: their names are their
/// indices, and `Point(0: 1, 1: 2)` isn't RON. Named fields are laid out one
/// per line, `name: ${1},`.
fn parenthesized_snippet<N: AsRef<str>>(name: &str, fields: &[(N, &FieldInfo)]) -> String {
    if fields.iter().all(|(_, f)| f.is_positional()) {
        let stops: Vec<String> = (1..=fields.len()).map(|i| format!("${{{i}}}")).collect();
        format!("{}({})", ron_identifier(name), stops.join(", "))
    } else {
        let field_snippets: Vec<String> = fields
            .iter()
            .enumerate()
            .map(|(i, (field_name, _))| {
                format!(
                    "    {}: ${{{}}}",
                    ron_identifier(field_name.as_ref()),
                    i + 1
                )
            })
            .collect();
        format!(
            "{}(\n{},\n)",
            ron_identifier(name),
            field_snippets.join(",\n")
        )
    }
}

/// Completion items offering an enum's variants, serialized (honoring
/// rename/rename_all), both where a variant is being named and as a field's
/// value. A variant that carries data is inserted the way a struct of the same
/// shape is: a tab stop per position of a tuple variant, and every field of a
/// struct variant laid out. A newtype variant holding a struct or a tuple is
/// laid out with what it holds, which `unwrap_variant_newtypes` has written
/// straight in the variant's parentheses: `Run(a: ..)`, `Pair(.., ..)`.
fn variant_completions(
    type_info: &TypeInfo,
    variants: &[EnumVariant],
    analyzer: &RustAnalyzer,
) -> Vec<CompletionItem> {
    let rename_all = type_info.rename_all.as_deref();
    variants
        .iter()
        .map(|variant| {
            let name = variant.serialized_name(rename_all);
            let value = match &variant.docs {
                Some(docs) => format!("```rust\n{}\n```\n\n{}", name, docs),
                None => format!("```rust\n{}\n```", name),
            };
            let (fields, _) = variant_written_fields(type_info, variant, analyzer);
            let fields: Vec<_> = fields.iter().map(|(n, f)| (n, f)).collect();
            let (insert_text, insert_text_format) = if variant.is_unit() {
                (ron_identifier(&name).into_owned(), None)
            } else if fields.is_empty() {
                // Every field is skipped, or none is declared in the variant's
                // `{}` or `()`: leave the caret in the parentheses.
                (
                    format!("{}($0)", ron_identifier(&name)),
                    Some(InsertTextFormat::SNIPPET),
                )
            } else {
                (
                    parenthesized_snippet(&name, &fields),
                    Some(InsertTextFormat::SNIPPET),
                )
            };

            CompletionItem {
                label: name.into_owned(),
                kind: Some(CompletionItemKind::ENUM_MEMBER),
                detail: Some(format!("Variant of {}", type_info.name)),
                documentation: Some(markdown_docs(value)),
                insert_text: Some(insert_text),
                insert_text_format,
                ..Default::default()
            }
        })
        .collect()
}

/// The values a field declared as the workspace type `type_info` takes: an
/// enum's variants, or a snippet of the whole struct.
fn workspace_type_completions(
    type_info: &TypeInfo,
    analyzer: &RustAnalyzer,
) -> Vec<CompletionItem> {
    match &type_info.kind {
        TypeKind::Enum(variants) => variant_completions(type_info, variants, analyzer),
        TypeKind::Struct(_) => vec![struct_completion(type_info, analyzer)],
    }
}

/// The names a value already written with its parentheses can take, for a
/// field declared as `field_type`: the workspace type it holds, found through
/// the wrappers it is declared with — see
/// [`value_type`](super::navigation::value_type). The wrappers are looked
/// through because the name sits inside whatever the document wrote for them.
///
/// An enum's value is named by a variant, so an enum offers its variants
/// rather than its own name.
fn generate_type_completions_by_type(
    field_type: &str,
    analyzer: &RustAnalyzer,
) -> Vec<CompletionItem> {
    super::navigation::value_type(analyzer, field_type)
        .map(|info| workspace_type_completions(info, analyzer))
        .unwrap_or_default()
}

/// The completion offering a whole value of the struct `type_info`: its name
/// with every field serde reads laid out, under the names it reads them by,
/// a `flatten`ed field as the fields it brings in.
fn struct_completion(type_info: &TypeInfo, analyzer: &RustAnalyzer) -> CompletionItem {
    // Written, and so offered, under its serde name: a struct renamed `Win` is
    // `Win(..)`, and `ron` refuses `Window(..)`.
    let type_name = type_info.written_name();
    let fields = analyzer.effective_fields(type_info);
    let fields: Vec<_> = fields.iter().map(|(n, f)| (n, f)).collect();

    let snippet = if type_info.unit {
        // `Marker` is a whole unit struct, and `Marker()` is one `ron` refuses.
        ron_identifier(type_name).into_owned()
    } else if fields.is_empty() {
        format!("{}()", ron_identifier(type_name))
    } else {
        parenthesized_snippet(type_name, &fields)
    };

    CompletionItem {
        label: type_name.to_string(),
        kind: Some(CompletionItemKind::STRUCT),
        detail: Some(format!("struct {}", type_info.name)),
        documentation: type_info
            .docs
            .as_ref()
            .map(|docs| markdown_docs(docs.clone())),
        insert_text: Some(snippet),
        insert_text_format: Some(InsertTextFormat::SNIPPET),
        ..Default::default()
    }
}

/// A completion offering a RON value, inserted exactly as written.
fn value_item(
    label: impl Into<String>,
    detail: impl Into<String>,
    insert_text: impl Into<String>,
) -> CompletionItem {
    CompletionItem {
        label: label.into(),
        kind: Some(CompletionItemKind::VALUE),
        detail: Some(detail.into()),
        insert_text: Some(insert_text.into()),
        ..Default::default()
    }
}

/// A [`value_item`] whose insert text is a snippet, with tab stops (`$0`,
/// `$1`, ...) for the editor to put the caret at.
fn snippet_item(
    label: impl Into<String>,
    detail: impl Into<String>,
    insert_text: impl Into<String>,
) -> CompletionItem {
    CompletionItem {
        insert_text_format: Some(InsertTextFormat::SNIPPET),
        ..value_item(label, detail, insert_text)
    }
}

/// `item` for a client that takes no snippets: one whose text is a snippet
/// inserts the text the snippet expands to, as plain text. Left as a snippet,
/// such a client inserts `Server(\n    host: ${1},\n)` exactly as written.
pub fn without_snippet(mut item: CompletionItem) -> CompletionItem {
    if item.insert_text_format != Some(InsertTextFormat::SNIPPET) {
        return item;
    }
    item.insert_text_format = Some(InsertTextFormat::PLAIN_TEXT);
    if let Some(text) = &mut item.insert_text {
        *text = expand_snippet(text);
    }
    match &mut item.text_edit {
        Some(CompletionTextEdit::Edit(edit)) => edit.new_text = expand_snippet(&edit.new_text),
        Some(CompletionTextEdit::InsertAndReplace(edit)) => {
            edit.new_text = expand_snippet(&edit.new_text)
        }
        None => {}
    }
    item
}

/// The text `snippet` inserts with its tab stops left as they are: nothing for
/// a bare one (`$1`, `${1}`), a placeholder's default (`${1:0.0.0.0}`), a
/// choice's first option (`${1|a,b|}`), and an escaped `$`, `}` or `\` as
/// itself.
fn expand_snippet(snippet: &str) -> String {
    fn expand(chars: &mut std::iter::Peekable<std::str::Chars>, out: &mut String, nested: bool) {
        while let Some(c) = chars.next() {
            match c {
                '\\' => match chars.peek() {
                    Some(&escaped @ ('$' | '}' | '\\')) => {
                        out.push(escaped);
                        chars.next();
                    }
                    _ => out.push('\\'),
                },
                '}' if nested => return,
                '$' if chars.peek().is_some_and(char::is_ascii_digit) => {
                    while chars.next_if(char::is_ascii_digit).is_some() {}
                }
                '$' if chars.peek() == Some(&'{') => {
                    chars.next();
                    while chars.next_if(char::is_ascii_digit).is_some() {}
                    match chars.next() {
                        Some(':') => expand(chars, out, true),
                        Some('|') => {
                            let choices: String =
                                chars.by_ref().take_while(|&c| c != '}').collect();
                            let choices = choices.strip_suffix('|').unwrap_or(&choices);
                            out.push_str(choices.split(',').next().unwrap_or_default());
                        }
                        _ => {}
                    }
                }
                _ => out.push(c),
            }
        }
    }

    let mut out = String::with_capacity(snippet.len());
    expand(&mut snippet.chars().peekable(), &mut out, false);
    out
}

/// The `Some(..)` offered for an `Option<held>` when what it holds is a
/// struct, a tuple or a unit, which `unwrap_variant_newtypes` has written
/// straight in the `Some`'s parentheses: `Some(host: ..)`, `Some(.., ..)`,
/// `Some()`. `None` for anything else, which goes in as the value it is.
fn unwrapped_some_completion(held: &str, analyzer: &RustAnalyzer) -> Option<CompletionItem> {
    let (label, snippet) = match newtype_payload(held, analyzer) {
        NewtypePayload::Struct(info) => {
            // A standard-library record has no fields of the analyzer's to lay
            // out, but its spelling is known: `(secs: 0, nanos: 0)`.
            if analyzer.get_type_info(&info.name).is_none()
                && let Some(std) = std_type(&normalize_type(held))
            {
                let fields = std.placeholder.trim_start_matches('(');
                (
                    format!("Some({})", info.written_name()),
                    format!("Some({fields}"),
                )
            } else {
                let fields = analyzer.effective_fields(info);
                let fields: Vec<_> = fields.iter().map(|(n, f)| (n, f)).collect();
                let snippet = match fields.is_empty() {
                    true => "Some($0)".to_string(),
                    false => parenthesized_snippet("Some", &fields),
                };
                (format!("Some({})", info.written_name()), snippet)
            }
        }
        NewtypePayload::Tuple { fields, .. } => {
            let fields: Vec<_> = fields.iter().map(|f| (&f.name, f)).collect();
            (
                "Some(...)".to_string(),
                parenthesized_snippet("Some", &fields),
            )
        }
        NewtypePayload::Unit(_) => ("Some()".to_string(), "Some()".to_string()),
        NewtypePayload::Value | NewtypePayload::Unknown => return None,
    };
    Some(snippet_item(label, "Some variant", snippet))
}

/// Generate value completions based on field type
fn generate_value_completions_by_type(
    field_type: &str,
    analyzer: &RustAnalyzer,
) -> Vec<CompletionItem> {
    // Clean up the type string (remove spaces)
    let clean_type = normalize_type(field_type);

    // First check if this is a custom type (struct or enum) in the workspace:
    // an enum's values are its variants (serialized names), a struct's is the
    // struct itself, as a snippet.
    if let Some(type_info) = analyzer.get_type_info(field_type) {
        // A newtype struct is written as the value it holds
        // (`unwrap_newtypes`), and takes the values that does.
        if let Some(held) = type_info.newtype_field() {
            // One that holds itself has no innermost type to take values from,
            // only the spellings of an `Option` on the way round, if any.
            if holds_itself(&held.type_name, analyzer, true) {
                return match holds_itself(&held.type_name, analyzer, false) {
                    true => Vec::new(),
                    false => vec![
                        snippet_item("Some()", "Some variant", "Some($0)"),
                        value_item("None", "None variant", "None"),
                    ],
                };
            }
            return generate_value_completions_by_type(&held.type_name, analyzer);
        }
        return workspace_type_completions(type_info, analyzer);
    }

    // A wrapper the document writes straight through — `Box<T>`, `Cow<T>`,
    // `NonZero<T>` — takes exactly the values its inner type does.
    if let Some(inner) = wrapped_type(&clean_type, &TRANSPARENT_WRAPPERS) {
        return generate_value_completions_by_type(inner, analyzer);
    }

    // An `Option<T>` takes `None` and `Some(..)` of every value `T` takes, so
    // the inner type's completions are offered wrapped in `Some(..)`: an enum's
    // variants, a struct's snippet, a `bool`'s `true`/`false`. Spelling the
    // inner type's *name* inside the `Some` instead offered `Some(Auth($0))`
    // for an `Option<Auth>` enum, which is not how a variant is written.
    if let Some(inner) = extract_inner_type(&clean_type, "Option<") {
        if let Some(item) = unwrapped_some_completion(inner, analyzer) {
            return vec![item, value_item("None", "None variant", "None")];
        }
        let inner_items = generate_value_completions_by_type(inner, analyzer);
        let mut items: Vec<CompletionItem> = if inner_items.is_empty() {
            // Nothing is known about the inner type's values: leave the caret
            // inside the parens for whatever it turns out to be.
            vec![snippet_item("Some()", "Some variant", "Some($0)")]
        } else {
            inner_items
                .into_iter()
                .map(|item| CompletionItem {
                    label: format!("Some({})", item.label),
                    insert_text: Some(format!(
                        "Some({})",
                        item.insert_text.as_deref().unwrap_or(&item.label)
                    )),
                    ..item
                })
                .collect()
        };
        items.push(value_item("None", "None variant", "None"));
        return items;
    }

    // Handle primitive types
    if clean_type == "bool" {
        vec![
            value_item("true", "Boolean value", "true"),
            value_item("false", "Boolean value", "false"),
        ]
    } else if clean_type == "char" {
        vec![snippet_item("''", "Character value", "'$0'")]
    } else if array_element_type(&clean_type).is_some() {
        // A set and a slice are written as a sequence too, so they take the
        // same values. Asked before the tuple branch, which would otherwise
        // take a slice `[T]` for a fixed-size array by its brackets.
        vec![
            value_item("[]", "Empty vector/array", "[]"),
            snippet_item("[...]", "Vector/array with elements", "[$0]"),
        ]
    } else if clean_type.starts_with(['(', '[']) {
        // A tuple and a fixed-size array are both written as a parenthesized
        // list of exactly as many values as the type declares — brackets
        // belong to the sequence types, and `ron` refuses them here, so the
        // `[]`/`[...]` these fields used to be offered could not be used.
        let arity = tuple_element_types(&clean_type).map(|elements| elements.len());
        vec![match arity {
            // The unit type `()` takes exactly one value, and it is its own
            // spelling.
            Some(0) => value_item("()", "Unit value", "()"),
            // `ron` takes `(1)` as well, but the grammar loses the rest of the
            // document over it, and with it every diagnostic after it.
            Some(1) => snippet_item("(...)", format!("{field_type} as a tuple of 1"), "($1,)"),
            // One tab stop per position, so the value can be filled in
            // left to right without counting the commas out by hand.
            Some(count) => snippet_item(
                "(...)",
                format!("{field_type} as a tuple of {count}"),
                format!(
                    "({})",
                    (1..=count)
                        .map(|stop| format!("${stop}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            ),
            // An arity the type name doesn't spell out — an array whose
            // length is a const generic. Still a tuple in RON.
            None => snippet_item("(...)", format!("{field_type} as a tuple"), "($0)"),
        }]
    } else if is_wrapped_by(&clean_type, &MAP_WRAPPERS) {
        vec![
            value_item("{}", "Empty map", "{}"),
            snippet_item("{...}", "Map with entries", "{$0}"),
        ]
    } else if let Some(std) = std_type(&clean_type) {
        // A standard-library type the analyzer never registers. There is no
        // definition to offer a snippet from, but its RON spelling is known,
        // and offering it is what keeps a `PathBuf` field from falling through
        // to "every type in the workspace".
        vec![match std.shape {
            StdShape::Text => {
                // A type whose placeholder spells out a value — an `IpAddr`'s
                // `"0.0.0.0"` — offers it pre-selected, as a starting point to
                // edit rather than a value anybody wants as is. One with
                // nothing to seed (`PathBuf`) just puts the caret in the
                // quotes, exactly as a `String` field does.
                let seed = std.placeholder.trim_matches('"');
                snippet_item(
                    std.placeholder,
                    format!("{field_type} as a string"),
                    match seed.is_empty() {
                        true => "\"$0\"".to_string(),
                        false => format!("\"${{1:{seed}}}\""),
                    },
                )
            }
            StdShape::Integer => value_item(
                std.placeholder,
                format!("{field_type} value"),
                std.placeholder,
            ),
            StdShape::Record => value_item(
                std.placeholder,
                format!("{field_type} as serde writes it"),
                std.placeholder,
            ),
            // Nobody types a ciphertext: the value starts out as the plaintext,
            // which the diagnostics then flag for encryption.
            StdShape::Secret => snippet_item(
                std.placeholder,
                format!("{field_type}, typed in plaintext to be encrypted"),
                "Plaintext(\"$0\")",
            ),
        }]
    } else if is_number_type(&clean_type) {
        vec![value_item("0", format!("{field_type} value"), "0")]
    } else {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rust_analyzer::{EnumVariant, FieldInfo, TypeInfo, TypeKind};

    #[test]
    fn test_expand_snippet() {
        for (snippet, expanded) in [
            (
                "Server(\n    host: ${1},\n    port: ${2},\n)",
                "Server(\n    host: ,\n    port: ,\n)",
            ),
            ("Some($0)", "Some()"),
            ("Some(($1, $2))", "Some((, ))"),
            ("\"${1:0.0.0.0}\"", "\"0.0.0.0\""),
            ("${1:a${2:b}c}d", "abcd"),
            ("${1|Low,High|}", "Low"),
            ("\\$1 \\} \\\\ \\n", "$1 } \\ \\n"),
            ("{$0}", "{}"),
            ("cost: $", "cost: $"),
        ] {
            assert_eq!(expand_snippet(snippet), expanded, "{snippet:?}");
        }
    }

    #[test]
    fn test_with_closed_delimiters() {
        for (content, closed) in [
            ("Config(", Some("Config(\n)")),
            (
                "Config(\n    a: [Some((1, ",
                Some("Config(\n    a: [Some((1, \n))])"),
            ),
            ("Config(a: {\"k\": X(", Some("Config(a: {\"k\": X(\n)})")),
            // Closed delimiters are not closed again.
            (
                "Config(a: [1], b: X(c: 1), ",
                Some("Config(a: [1], b: X(c: 1), \n)"),
            ),
            // Delimiters in comments, strings, raw strings and chars don't count.
            (
                "Config(a: \"(\", b: '[', c: r#\"{\"#, /* ( */",
                Some("Config(a: \"(\", b: '[', c: r#\"{\"#, /* ( */\n)"),
            ),
            // A line comment at the end is fine; the closers go below it.
            ("Config( // (", Some("Config( // (\n)")),
            // Nothing left open.
            ("Config(a: 1)", None),
            ("", None),
            // Inside a string or block comment the literal's end is unknown.
            ("Config(a: \"(", None),
            ("Config(/* (", None),
        ] {
            assert_eq!(
                with_closed_delimiters(content).as_deref(),
                closed,
                "{content:?}"
            );
        }
    }

    #[test]
    fn test_with_filled_positions() {
        // `|` is the cursor, in the document and in what it is rewritten to.
        for (marked, filled) in [
            ("C(v: (|, , ))", Some("C(v: (|, (), ()))")),
            ("C(v: (, |, ))", Some("C(v: ((), |, ()))")),
            ("C(v: (, , |))", Some("C(v: ((), (), |))")),
            ("C(v: (1, |, , ))", Some("C(v: (1, |, (), ()))")),
            ("C(v: (Fa|, , ))", Some("C(v: (Fa|, (), ()))")),
            // A pair has no two commas in a row, only a first position that
            // is empty.
            ("C(p: [(|, )])", Some("C(p: [(|, ())])")),
            ("C(p: [(, |)])", Some("C(p: [((), |)])")),
            ("C(w: W(|, ))", Some("C(w: W(|, ()))")),
            // Only what goes in on the cursor's own line moves it.
            (
                "C(\n    v: (, , ),\n    w: (, |, ),\n)",
                Some("C(\n    v: ((), (), ()),\n    w: ((), |, ()),\n)"),
            ),
            (
                "C(n: \"é\", v: (, |, ))",
                Some("C(n: \"é\", v: ((), |, ()))"),
            ),
            // A comment is not a value.
            (
                "C(v: (/* a */, // b\n |, ))",
                Some("C(v: (/* a */(), // b\n |, ()))"),
            ),
            // The cursor's own position is the only empty one.
            ("C(v: (|, 2, 3))", None),
            ("C(v: (1, |))", None),
            ("C(v: (|))", None),
            // Positions of a tuple inside a tuple are filled in in order.
            (
                "C(v: (, (, |), ), w: (, ))",
                Some("C(v: ((), ((), |), ()), w: ((), ()))"),
            ),
            // A trailing comma is no position, and neither is a field's
            // missing value.
            ("C(v: (1, 2, ), a: 1, |)", None),
            ("C(v: [1, ], m: {1: 2, }, a: , |)", None),
            // Nor is the place of a field that was deleted, in parentheses
            // that name their fields.
            ("C(, a: 1, , b: |)", None),
            ("C(s: S(, a: 1, , ), b: |)", None),
            ("C(s: S(, a: (, |), ))", Some("C(s: S(, a: ((), |), ))")),
            // Brackets and braces hold no positions.
            ("C(v: [, , ], m: {, , }, |)", None),
            // Parentheses never closed are left as they are.
            ("C(v: (, , |", None),
            // Nothing in a string, a char or a comment counts.
            ("C(n: \"(, , )\", c: ',', /* (, , ) */ | // (, , )\n)", None),
            ("C(n: r#\"(, \"#, |)", None),
        ] {
            let split = |marked: &str| {
                let offset = marked.find('|').unwrap();
                let content = marked.replacen('|', "", 1);
                let position = super::super::ts_utils::byte_offset_to_position(
                    &content,
                    offset,
                    content[..offset].matches('\n').count(),
                );
                (content, position)
            };
            let (content, position) = split(marked);
            assert_eq!(
                with_filled_positions(&content, position),
                filled.map(split),
                "{marked:?}"
            );
        }
    }

    #[tokio::test]
    async fn test_enum_variant_field_completion() {
        // Create a mock enum with a struct variant
        let variant = EnumVariant {
            name: "StructVariant".to_string(),
            fields: vec![
                FieldInfo {
                    name: "field_a".to_string(),
                    type_name: "String".to_string(),
                    docs: Some("Field A documentation".to_string()),
                    line: Some(10),
                    column: Some(8),
                    has_default: false,
                    ..Default::default()
                },
                FieldInfo {
                    name: "field_b".to_string(),
                    type_name: "i32".to_string(),
                    docs: None,
                    line: Some(11),
                    column: Some(8),
                    has_default: false,
                    ..Default::default()
                },
            ],
            docs: Some("A struct variant".to_string()),
            line: Some(9),
            column: Some(4),
            ..Default::default()
        };

        let type_info = TypeInfo {
            name: "MyEnum".to_string(),
            kind: TypeKind::Enum(vec![variant]),
            docs: None,
            source_file: None,
            line: Some(8),
            column: Some(0),
            has_default: false,
            ..Default::default()
        };

        // Test content with a struct variant (RON uses parentheses)
        let content = "MyEnum::StructVariant(\n    \n)";
        let position = Position::new(1, 4); // Inside the parens

        let analyzer = crate::rust_analyzer::RustAnalyzer::new();
        let tree = crate::lsp::ts_utils::parse(content);
        let completions =
            generate_completions_for_type(&tree, content, position, &type_info, &analyzer);

        // Should complete with variant fields
        assert!(!completions.is_empty());
        let field_labels: Vec<String> = completions.iter().map(|c| c.label.clone()).collect();
        assert!(field_labels.contains(&"field_a".to_string()));
        assert!(field_labels.contains(&"field_b".to_string()));

        // Check that field_a has documentation
        let field_a = completions.iter().find(|c| c.label == "field_a").unwrap();
        assert!(field_a.documentation.is_some());
        if let Some(Documentation::MarkupContent(content)) = &field_a.documentation {
            assert!(content.value.contains("Field A documentation"));
        }
    }

    /// A field declared as a standard-library type the analyzer never
    /// registers used to yield no value completion at all, so the caller fell
    /// back to offering every type in the workspace — a list of structs where
    /// a path or an address belongs. Its RON spelling is known even though its
    /// definition is not, and that is what gets offered.
    #[test]
    fn test_std_type_value_completions() {
        let analyzer = crate::rust_analyzer::RustAnalyzer::new();
        let labels = |type_name: &str| -> Vec<String> {
            generate_value_completions_by_type(type_name, &analyzer)
                .into_iter()
                .map(|c| c.label)
                .collect()
        };

        assert_eq!(labels("PathBuf"), vec!["\"\""]);
        assert_eq!(labels("std::path::PathBuf"), vec!["\"\""]);
        assert_eq!(labels("IpAddr"), vec!["\"0.0.0.0\""]);
        assert_eq!(labels("SocketAddr"), vec!["\"0.0.0.0:0\""]);
        assert_eq!(labels("Ipv6Addr"), vec!["\"::\""]);
        assert_eq!(labels("NonZeroU32"), vec!["1"]);
        assert_eq!(labels("Duration"), vec!["(secs: 0, nanos: 0)"]);
        // roniker's own `Secret` starts out as the plaintext to encrypt, a
        // string whatever the plaintext parses into.
        assert_eq!(labels("Secret<u16>"), vec!["Plaintext(\"\")"]);
        assert_eq!(labels("roniker::Secret"), vec!["Plaintext(\"\")"]);

        // A wrapper the document writes straight through offers what the type
        // it wraps does — including `str`, which only ever arrives that way and
        // which the string branch used to miss.
        assert_eq!(labels("Cow<'static, str>"), vec!["\"\""]);
        assert_eq!(labels("Box<PathBuf>"), vec!["\"\""]);
        assert_eq!(labels("Arc<RwLock<Duration>>"), vec!["(secs: 0, nanos: 0)"]);

        // `NonZero<u32>` is `NonZeroU32` under its other spelling, and must not
        // be offered the `0` a bare `u32` would be: `ron` refuses it.
        assert_eq!(labels("NonZero<u32>"), vec!["1"]);
        assert_eq!(labels("std::num::NonZero<u32>"), vec!["1"]);

        // The sequences that were missing from the wrapper list take the array
        // spelling, like a `Vec`.
        assert_eq!(labels("VecDeque<String>"), vec!["[]", "[...]"]);
        assert_eq!(labels("BinaryHeap<u8>"), vec!["[]", "[...]"]);

        // The snippet puts the caret where the value goes: inside the quotes
        // for a path, over the seed value for an address.
        let inserted = |type_name: &str| -> Option<String> {
            generate_value_completions_by_type(type_name, &analyzer)
                .first()?
                .insert_text
                .clone()
        };
        assert_eq!(inserted("PathBuf").as_deref(), Some("\"$0\""));
        assert_eq!(inserted("IpAddr").as_deref(), Some("\"${1:0.0.0.0}\""));
    }

    #[tokio::test]
    async fn test_enum_variant_completion() {
        // Create a mock enum with multiple variants
        let variant1 = EnumVariant {
            name: "UnitVariant".to_string(),
            fields: vec![],
            docs: Some("A unit variant".to_string()),
            line: Some(9),
            column: Some(4),
            ..Default::default()
        };

        let variant2 = EnumVariant {
            name: "TupleVariant".to_string(),
            fields: vec![FieldInfo {
                name: "0".to_string(),
                type_name: "i32".to_string(),
                docs: None,
                line: None,
                column: None,
                has_default: false,
                ..Default::default()
            }],
            docs: Some("A tuple variant".to_string()),
            line: Some(10),
            column: Some(4),
            ..Default::default()
        };

        // Declared `EmptyVariant {}`: no fields, but written `EmptyVariant()`.
        let variant3 = EnumVariant {
            name: "EmptyVariant".to_string(),
            parenthesized: true,
            ..Default::default()
        };

        let type_info = TypeInfo {
            name: "MyEnum".to_string(),
            kind: TypeKind::Enum(vec![variant1, variant2, variant3]),
            docs: None,
            source_file: None,
            line: Some(8),
            column: Some(0),
            has_default: false,
            ..Default::default()
        };

        // Test in FieldName context - should get variant completions
        let content = "";
        let position = Position::new(0, 0);

        let analyzer = crate::rust_analyzer::RustAnalyzer::new();
        let tree = crate::lsp::ts_utils::parse(content);
        let completions =
            generate_completions_for_type(&tree, content, position, &type_info, &analyzer);

        // Should complete with variant names
        assert!(!completions.is_empty());
        let variant_labels: Vec<String> = completions.iter().map(|c| c.label.clone()).collect();
        assert!(variant_labels.contains(&"UnitVariant".to_string()));
        assert!(variant_labels.contains(&"TupleVariant".to_string()));

        // A variant carrying data opens its parens with a tab stop inside, which
        // only works when the client is told the `${1}` is a tab stop.
        let item = |label: &str| completions.iter().find(|c| c.label == label).unwrap();
        let tuple = item("TupleVariant");
        assert_eq!(tuple.insert_text.as_deref(), Some("TupleVariant(${1})"));
        assert_eq!(tuple.insert_text_format, Some(InsertTextFormat::SNIPPET));
        let unit = item("UnitVariant");
        assert_eq!(unit.insert_text.as_deref(), Some("UnitVariant"));
        assert_eq!(unit.insert_text_format, None);
        // `ron` refuses the bare name of a variant declared with an empty
        // `{}` or `()`, so it gets its parentheses like any other.
        let empty = item("EmptyVariant");
        assert_eq!(empty.insert_text.as_deref(), Some("EmptyVariant($0)"));
        assert_eq!(empty.insert_text_format, Some(InsertTextFormat::SNIPPET));
    }

    /// A variant carrying data is laid out the way a struct of the same shape
    /// is: one tab stop per position of a tuple variant, and every field of a
    /// struct variant under the name serde reads, skipped fields left out.
    /// Both used to be offered as a bare `Pair($0)`, leaving the positions
    /// and field names to be typed out by hand.
    #[test]
    fn test_data_variant_completion_lays_out_its_fields() {
        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };
        let type_info = TypeInfo {
            name: "Backend".to_string(),
            kind: TypeKind::Enum(vec![
                EnumVariant {
                    name: "Pair".to_string(),
                    fields: vec![field("0", "u8"), field("1", "String")],
                    ..Default::default()
                },
                EnumVariant {
                    name: "Named".to_string(),
                    fields: vec![
                        field("host", "String"),
                        FieldInfo {
                            rename: Some("p".to_string()),
                            ..field("port", "u16")
                        },
                        FieldInfo {
                            skip: true,
                            ..field("cache", "u8")
                        },
                    ],
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        let TypeKind::Enum(variants) = &type_info.kind else {
            unreachable!()
        };
        let completions = variant_completions(&type_info, variants, &RustAnalyzer::new());
        let insert = |label: &str| {
            let item = completions.iter().find(|c| c.label == label).unwrap();
            assert_eq!(item.insert_text_format, Some(InsertTextFormat::SNIPPET));
            item.insert_text.clone().unwrap()
        };

        assert_eq!(insert("Pair"), "Pair(${1}, ${2})");
        assert_eq!(insert("Named"), "Named(\n    host: ${1},\n    p: ${2},\n)");
    }

    /// Value completion keys off the field's declared type, which a crate that
    /// doesn't import its standard-library types spells with the module path.
    /// Matching the bare name only meant none of these fields got the values
    /// they take; they fell through to the "every registered type" fallback.
    #[test]
    fn test_value_completion_for_qualified_std_field_types() {
        let analyzer = crate::rust_analyzer::RustAnalyzer::new();
        let labels = |type_name: &str| -> Vec<String> {
            generate_value_completions_by_type(type_name, &analyzer)
                .iter()
                .map(|c| c.label.clone())
                .collect()
        };

        for (type_name, expected) in [
            (
                "std::collections::HashMap<String, u32>",
                vec!["{}", "{...}"],
            ),
            (
                "std::collections::BTreeMap<String, u32>",
                vec!["{}", "{...}"],
            ),
            // A set is a sequence, so it takes the same values as a `Vec`.
            ("std::collections::HashSet<String>", vec!["[]", "[...]"]),
            ("HashSet<String>", vec!["[]", "[...]"]),
            ("std::vec::Vec<String>", vec!["[]", "[...]"]),
            ("std::option::Option<u64>", vec!["Some(0)", "None"]),
            ("std::string::String", vec!["\"\""]),
        ] {
            assert_eq!(labels(type_name), expected, "type: {type_name}");
        }
    }

    /// A tuple field and a fixed-size array field are both written as a
    /// parenthesized tuple in RON — brackets belong to the sequence types, and
    /// `ron` refuses them here. A tuple field used to yield no values at all
    /// and fall through to the "every registered type" fallback, and an array
    /// field was offered the `[]`/`[...]` that cannot be used.
    #[test]
    fn test_value_completion_for_tuples_arrays_and_chars() {
        let mut analyzer = crate::rust_analyzer::RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "Server".to_string(),
            kind: TypeKind::Struct(Vec::new()),
            ..Default::default()
        });

        let completions = |type_name: &str| -> Vec<(String, String)> {
            generate_value_completions_by_type(type_name, &analyzer)
                .iter()
                .map(|c| {
                    (
                        c.label.clone(),
                        c.insert_text.clone().unwrap_or_else(|| c.label.clone()),
                    )
                })
                .collect()
        };

        // One tab stop per position, so the value can be filled in left to
        // right without counting the commas out by hand.
        assert_eq!(
            completions("(String, u16)"),
            vec![("(...)".to_string(), "($1, $2)".to_string())]
        );
        assert_eq!(
            completions("[u32; 3]"),
            vec![("(...)".to_string(), "($1, $2, $3)".to_string())]
        );
        // A single value keeps a trailing comma, without which the grammar
        // can't read it.
        for type_name in ["(u16,)", "[u32; 1]"] {
            assert_eq!(
                completions(type_name),
                vec![("(...)".to_string(), "($1,)".to_string())]
            );
        }
        // The unit type takes the one value it has.
        assert_eq!(
            completions("()"),
            vec![("()".to_string(), "()".to_string())]
        );
        // An arity the type name doesn't spell out is still a tuple.
        assert_eq!(
            completions("[u8; LEN]"),
            vec![("(...)".to_string(), "($0)".to_string())]
        );
        assert_eq!(
            completions("char"),
            vec![("''".to_string(), "'$0'".to_string())]
        );
        // A sequence type keeps the bracket spelling.
        assert_eq!(
            completions("Vec<u8>")
                .into_iter()
                .map(|(label, _)| label)
                .collect::<Vec<_>>(),
            vec!["[]", "[...]"]
        );
        // And so does a slice, which `ron` reads like a `Vec` rather than as
        // the tuple a fixed-size array is.
        assert_eq!(
            completions("Box<[u8]>")
                .into_iter()
                .map(|(label, _)| label)
                .collect::<Vec<_>>(),
            vec!["[]", "[...]"]
        );
    }

    /// A newtype struct that holds itself through nothing a document writes
    /// used to be expanded until the stack ran out. What it takes is its
    /// `Option`'s own spellings, the caret in the `Some(..)` for the next level.
    #[test]
    fn test_value_completion_for_a_newtype_holding_itself() {
        let mut analyzer = RustAnalyzer::new();
        for (name, held) in [
            ("Chain", "Option<Box<Chain>>"),
            ("A", "Box<B>"),
            ("B", "Option<A>"),
            ("Endless", "Box<Endless>"),
        ] {
            analyzer.add_type(TypeInfo {
                name: format!("crate::{name}"),
                kind: TypeKind::Struct(vec![FieldInfo {
                    name: "0".to_string(),
                    type_name: held.to_string(),
                    ..Default::default()
                }]),
                ..Default::default()
            });
        }
        let labels = |type_name: &str| -> Vec<String> {
            generate_value_completions_by_type(type_name, &analyzer)
                .into_iter()
                .map(|c| c.label)
                .collect()
        };

        for type_name in ["Chain", "Box<Chain>", "A", "B"] {
            assert_eq!(labels(type_name), ["Some()", "None"], "{type_name}");
        }
        assert_eq!(
            labels("Option<Chain>"),
            ["Some(Some())", "Some(None)", "None"]
        );
        // No value of this one can be written at all.
        assert_eq!(labels("Endless"), Vec::<String>::new());
    }

    /// An `Option<T>` field takes `None` and `Some(..)` of whatever `T` takes.
    /// An `Option<Auth>` enum field used to be offered `Some(Auth($0))`, which
    /// spells the enum's *name* where one of its variants belongs and is not a
    /// value `ron` accepts; the primitives were offered an empty `Some()` and
    /// left the user to type the value `Some(true)` or `Some("")` by hand.
    #[test]
    fn test_option_value_completion_wraps_the_inner_types_values() {
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "crate::config::Auth".to_string(),
            kind: TypeKind::Enum(vec![
                EnumVariant {
                    name: "Anonymous".to_string(),
                    ..Default::default()
                },
                EnumVariant {
                    name: "Token".to_string(),
                    fields: vec![FieldInfo {
                        name: "0".to_string(),
                        type_name: "String".to_string(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            ]),
            rename_all: Some("lowercase".to_string()),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "crate::config::Tls".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "cert".to_string(),
                type_name: "String".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        });

        let completions = |type_name: &str| -> Vec<(String, String)> {
            generate_value_completions_by_type(type_name, &analyzer)
                .iter()
                .map(|c| {
                    (
                        c.label.clone(),
                        c.insert_text.clone().unwrap_or_else(|| c.label.clone()),
                    )
                })
                .collect()
        };
        let pair = |label: &str, insert: &str| (label.to_string(), insert.to_string());

        // An enum: one `Some(..)` per variant, under its serialized name, with
        // the caret inside a data-carrying variant's parens.
        assert_eq!(
            completions("Option<Auth>"),
            vec![
                pair("Some(anonymous)", "Some(anonymous)"),
                pair("Some(token)", "Some(token(${1}))"),
                pair("None", "None"),
            ]
        );
        // A struct: its fields laid out straight in the `Some`, which is how
        // `unwrap_variant_newtypes` reads one. `ron` refuses the
        // `Some(Tls(..))` a field of its own is written with.
        assert_eq!(
            completions("Option<Tls>"),
            vec![
                pair("Some(Tls)", "Some(\n    cert: ${1},\n)"),
                pair("None", "None"),
            ]
        );
        // The wrappers between the `Option` and the type are seen through.
        assert_eq!(
            completions("Option<Box<Auth>>")
                .into_iter()
                .map(|(label, _)| label)
                .collect::<Vec<_>>(),
            vec!["Some(anonymous)", "Some(token)", "None"]
        );
        // Primitives: the values themselves, not an empty `Some()`.
        assert_eq!(
            completions("Option<bool>"),
            vec![
                pair("Some(true)", "Some(true)"),
                pair("Some(false)", "Some(false)"),
                pair("None", "None"),
            ]
        );
        assert_eq!(
            completions("Option<String>"),
            vec![pair("Some(\"\")", "Some(\"$0\")"), pair("None", "None")]
        );
        assert_eq!(
            completions("Option<(u32, u32)>"),
            vec![pair("Some(...)", "Some(${1}, ${2})"), pair("None", "None")]
        );
        assert_eq!(
            completions("Option<()>"),
            vec![pair("Some()", "Some()"), pair("None", "None")]
        );
        assert_eq!(
            completions("Option<Duration>"),
            vec![
                pair("Some(Duration)", "Some(secs: 0, nanos: 0)"),
                pair("None", "None")
            ]
        );
        assert_eq!(
            completions("Option<Option<u8>>"),
            vec![
                pair("Some(Some(0))", "Some(Some(0))"),
                pair("Some(None)", "Some(None)"),
                pair("None", "None"),
            ]
        );
        // A type nothing is known about keeps the caret inside the parens.
        assert_eq!(
            completions("Option<Ghost>"),
            vec![pair("Some()", "Some($0)"), pair("None", "None")]
        );
    }

    #[test]
    fn test_serde_renamed_field_completion() {
        let type_info = TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "max_connections".to_string(),
                    type_name: "u32".to_string(),
                    ..Default::default()
                },
                FieldInfo {
                    name: "config_kind".to_string(),
                    type_name: "String".to_string(),
                    rename: Some("kind".to_string()),
                    ..Default::default()
                },
                FieldInfo {
                    name: "runtime_state".to_string(),
                    type_name: "String".to_string(),
                    skip: true,
                    ..Default::default()
                },
            ]),
            rename_all: Some("camelCase".to_string()),
            ..Default::default()
        };

        let content = "(\n    \n)";
        let position = Position::new(1, 4);
        let analyzer = crate::rust_analyzer::RustAnalyzer::new();
        let tree = crate::lsp::ts_utils::parse(content);
        let completions =
            generate_completions_for_type(&tree, content, position, &type_info, &analyzer);

        let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();
        assert!(labels.contains(&"maxConnections"), "got: {:?}", labels);
        assert!(labels.contains(&"kind"), "got: {:?}", labels);
        assert!(
            !labels.contains(&"max_connections") && !labels.contains(&"config_kind"),
            "Rust names should not be suggested: {:?}",
            labels
        );
        assert!(
            !labels.contains(&"runtimeState") && !labels.contains(&"runtime_state"),
            "Skipped fields should not be suggested: {:?}",
            labels
        );
    }

    #[test]
    fn test_serde_renamed_variant_completion() {
        let type_info = TypeInfo {
            name: "Mode".to_string(),
            kind: TypeKind::Enum(vec![
                EnumVariant {
                    name: "FastMode".to_string(),
                    ..Default::default()
                },
                EnumVariant {
                    name: "OldMode".to_string(),
                    rename: Some("legacy".to_string()),
                    ..Default::default()
                },
            ]),
            rename_all: Some("kebab-case".to_string()),
            ..Default::default()
        };

        let content = "";
        let position = Position::new(0, 0);
        let analyzer = crate::rust_analyzer::RustAnalyzer::new();
        let tree = crate::lsp::ts_utils::parse(content);
        let completions =
            generate_completions_for_type(&tree, content, position, &type_info, &analyzer);

        let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();
        assert!(labels.contains(&"fast-mode"), "got: {:?}", labels);
        assert!(labels.contains(&"legacy"), "got: {:?}", labels);

        // `ron` reads a kebab-case name only as a raw identifier.
        let inserted: Vec<_> = completions
            .iter()
            .map(|c| c.insert_text.as_deref().unwrap())
            .collect();
        assert_eq!(inserted, ["r#fast-mode", "legacy"]);
    }

    /// A field or variant name that isn't a plain identifier is labeled with
    /// the name serde reads and inserted as the raw identifier `ron` requires,
    /// wherever completion writes one: a field name, a field laid out in a
    /// struct's or a variant's snippet, and a variant named in front of the
    /// parentheses already written.
    #[test]
    fn test_kebab_case_names_are_inserted_as_raw_identifiers() {
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "Cfg".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "max_size".to_string(),
                    type_name: "u32".to_string(),
                    ..Default::default()
                },
                FieldInfo {
                    name: "speed".to_string(),
                    type_name: "Speed".to_string(),
                    ..Default::default()
                },
            ]),
            rename_all: Some("kebab-case".to_string()),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Speed".to_string(),
            kind: TypeKind::Enum(vec![EnumVariant {
                name: "SlowIo".to_string(),
                // An enum's `rename_all` names its variants, not their fields.
                fields: vec![FieldInfo {
                    name: "retry_limit".to_string(),
                    type_name: "u8".to_string(),
                    rename: Some("retry-limit".to_string()),
                    ..Default::default()
                }],
                ..Default::default()
            }]),
            rename_all: Some("kebab-case".to_string()),
            ..Default::default()
        });
        let root = analyzer.get_type_info("Cfg").unwrap().clone();
        let complete = |marked: &str| -> Vec<(String, String)> {
            let offset = marked.find('|').unwrap();
            let content = marked.replace('|', "");
            let position = Position::new(0, offset as u32);
            let tree = crate::lsp::ts_utils::parse(&content);
            generate_completions_for_type(&tree, &content, position, &root, &analyzer)
                .into_iter()
                .map(|c| (c.label, c.insert_text.unwrap()))
                .collect()
        };

        assert_eq!(
            complete("Cfg(|)"),
            [
                ("max-size".to_string(), "r#max-size: ".to_string()),
                ("speed".to_string(), "speed: ".to_string()),
            ]
        );
        assert_eq!(
            complete("Cfg(r#max-size: 1, speed: |)"),
            [(
                "slow-io".to_string(),
                "r#slow-io(\n    r#retry-limit: ${1},\n)".to_string()
            )]
        );
        assert_eq!(
            complete("Cfg(r#max-size: 1, speed: Sl|ow(r#retry-limit: 1))"),
            [("slow-io".to_string(), "r#slow-io".to_string())]
        );
    }

    /// `AppConfig { server: ServerConfig { host, mode: ServerMode } }`, which is
    /// enough nesting to exercise a cursor inside a struct that is itself a
    /// field value.
    fn nested_fixture() -> (TypeInfo, RustAnalyzer) {
        let server = TypeInfo {
            name: "ServerConfig".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "host".to_string(),
                    type_name: "String".to_string(),
                    ..Default::default()
                },
                FieldInfo {
                    name: "mode".to_string(),
                    type_name: "ServerMode".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        let mode = TypeInfo {
            name: "ServerMode".to_string(),
            kind: TypeKind::Enum(vec![
                EnumVariant {
                    name: "Development".to_string(),
                    ..Default::default()
                },
                EnumVariant {
                    name: "Production".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        let root = TypeInfo {
            name: "AppConfig".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "debug".to_string(),
                    type_name: "bool".to_string(),
                    ..Default::default()
                },
                FieldInfo {
                    name: "server".to_string(),
                    type_name: "ServerConfig".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };

        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(root);
        analyzer.add_type(server.clone());
        analyzer.add_type(mode);
        (server, analyzer)
    }

    fn labels_at(
        content: &str,
        position: Position,
        type_info: &TypeInfo,
        analyzer: &RustAnalyzer,
    ) -> Vec<String> {
        let tree = crate::lsp::ts_utils::parse(content);
        generate_completions_for_type(&tree, content, position, type_info, analyzer)
            .into_iter()
            .map(|item| item.label)
            .collect()
    }

    #[test]
    fn test_value_completed_for_an_empty_field_of_an_unnamed_value() {
        // Written without its name, `(mode: )` parses as a field whose value is
        // a zero-width MISSING node ending at the colon, so the cursor after
        // the space was outside every field and was offered field names.
        let (server, analyzer) = nested_fixture();

        for (content, position) in [
            ("(mode: )", Position::new(0, 7)),
            ("(mode:)", Position::new(0, 6)),
            ("(\n    mode: \n)", Position::new(1, 10)),
            ("(\n    mode:\n    \n)", Position::new(2, 4)),
        ] {
            let labels = labels_at(content, position, &server, &analyzer);
            assert!(
                labels.contains(&"Production".to_string()),
                "the enum field's variants should be offered for {content:?}: {labels:?}"
            );
            assert!(
                !labels.contains(&"host".to_string()),
                "a value position is not a field name position for {content:?}: {labels:?}"
            );
        }

        // A field that has its value is done with: what follows is a new field.
        let labels = labels_at(
            "(mode: Production, )",
            Position::new(0, 19),
            &server,
            &analyzer,
        );
        assert!(
            labels.contains(&"host".to_string()),
            "field names should be offered after a finished field: {labels:?}"
        );
    }

    #[test]
    fn test_field_names_completed_after_a_field_left_without_a_value() {
        // In a named value, `mode: ,` parses as a bare `mode` identifier and an
        // ERROR holding the colon, not as a field. That pair used to claim
        // every cursor after it in the struct, so the rest of the value was
        // offered `mode`'s variants instead of field names — on the next line,
        // and even after further fields — until `mode` got its value.
        let (server, analyzer) = nested_fixture();

        for (content, position) in [
            (
                "AppConfig(\n    server: ServerConfig(\n        mode: ,\n        \n    ),\n)\n",
                Position::new(3, 8),
            ),
            ("ServerConfig(mode: , )", Position::new(0, 21)),
        ] {
            let labels = labels_at(content, position, &server, &analyzer);
            assert!(
                labels.contains(&"host".to_string()),
                "field names should be offered for {content:?}: {labels:?}"
            );
            assert!(
                !labels.contains(&"Production".to_string()),
                "past the comma is not `mode`'s value for {content:?}: {labels:?}"
            );
        }

        // Nor once another field has been written after it.
        let labels = labels_at(
            "AppConfig(\n    server: ServerConfig(\n        mode: ,\n        host: \"x\",\n        \n    ),\n)\n",
            Position::new(4, 8),
            &server,
            &analyzer,
        );
        assert!(
            !labels.contains(&"Production".to_string()),
            "a later field's line is not `mode`'s value: {labels:?}"
        );

        // Before its comma, the cursor is still on `mode`'s value.
        let labels = labels_at(
            "ServerConfig(mode: , )",
            Position::new(0, 19),
            &server,
            &analyzer,
        );
        assert!(
            labels.contains(&"Production".to_string()),
            "the enum field's variants should be offered before the comma: {labels:?}"
        );
    }

    /// A word half typed used to be completed along a path of its own, which
    /// looked through every wrapper of the field's type for a workspace type
    /// to name. An `Option<Mode>` was offered a bare `Fast` and no `None`, a
    /// `Vec<Mode>` a `Fast` with no brackets around it, a map its value type
    /// with no braces, and a field whose type was never registered nothing at
    /// all. The word is what the client filters the list by, so it is offered
    /// what the same field is offered before anything is typed.
    #[test]
    fn test_half_typed_word_completed_like_a_value_not_typed_yet() {
        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };
        let mode = TypeInfo {
            name: "Mode".to_string(),
            kind: TypeKind::Enum(vec![EnumVariant {
                name: "Fast".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let limits = TypeInfo {
            name: "Limits".to_string(),
            kind: TypeKind::Struct(vec![field("max", "u32")]),
            ..Default::default()
        };

        for (type_name, expected) in [
            ("Mode", vec!["Fast"]),
            ("Option<Mode>", vec!["Some(Fast)", "None"]),
            ("Vec<Mode>", vec!["[]", "[...]"]),
            ("HashMap<String, Limits>", vec!["{}", "{...}"]),
            ("Option<Limits>", vec!["Some(Limits)", "None"]),
            ("Option<Box<Mode>>", vec!["Some(Fast)", "None"]),
            // The fallback: a value of every registered type. An enum's is
            // one of its variants; `Mode(..)` is no value `ron` reads.
            ("Unregistered", vec!["Config", "Limits", "Fast"]),
        ] {
            let root = TypeInfo {
                name: "Config".to_string(),
                kind: TypeKind::Struct(vec![field("value", type_name)]),
                ..Default::default()
            };
            let mut analyzer = RustAnalyzer::new();
            analyzer.add_type(root.clone());
            analyzer.add_type(mode.clone());
            analyzer.add_type(limits.clone());

            for (content, character) in [
                ("Config(value: )", 14),
                ("Config(value: S)", 15),
                ("Config(value: No,)", 16),
            ] {
                let mut labels = labels_at(content, Position::new(0, character), &root, &analyzer);
                labels.sort();
                let mut expected: Vec<String> = expected.iter().map(|l| l.to_string()).collect();
                expected.sort();
                assert_eq!(labels, expected, "{type_name} for {content:?}");
            }
        }
    }

    /// A tuple struct's fields are named by their index, so spelling them out
    /// the way a named struct's are offered `Point(\n    0: ${1},\n ...)`,
    /// which `ron` can't parse. Its values are written in order instead.
    #[test]
    fn test_tuple_struct_completed_as_its_values_in_order() {
        let positional = |index: usize, type_name: &str| FieldInfo {
            name: index.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };
        let snippet = |fields: Vec<FieldInfo>| {
            struct_completion(
                &TypeInfo {
                    name: "crate::Point".to_string(),
                    kind: TypeKind::Struct(fields),
                    ..Default::default()
                },
                &RustAnalyzer::new(),
            )
            .insert_text
            .unwrap()
        };

        assert_eq!(
            snippet(vec![positional(0, "i32"), positional(1, "i32")]),
            "Point(${1}, ${2})"
        );
        assert_eq!(snippet(vec![positional(0, "u16")]), "Point(${1})");
        assert_eq!(
            snippet(vec![FieldInfo {
                name: "x".to_string(),
                type_name: "i32".to_string(),
                ..Default::default()
            }]),
            "Point(\n    x: ${1},\n)",
            "a named struct keeps one field per line"
        );
    }

    /// A unit struct is a whole value by its bare name, and `ron` refuses it
    /// with parentheses — which is what completing one used to insert. A
    /// struct declared with empty braces has no fields either, but is the
    /// other way round.
    #[test]
    fn test_unit_struct_completed_as_its_bare_name() {
        let snippet = |unit: bool| {
            struct_completion(
                &TypeInfo {
                    name: "crate::Marker".to_string(),
                    kind: TypeKind::Struct(Vec::new()),
                    unit,
                    ..Default::default()
                },
                &RustAnalyzer::new(),
            )
            .insert_text
            .unwrap()
        };
        assert_eq!(snippet(true), "Marker");
        assert_eq!(snippet(false), "Marker()");
    }

    /// A struct with a container `#[serde(rename)]` is offered, and inserted,
    /// under that name: `ron` refuses the `Window(..)` that used to be
    /// inserted for a `Window` renamed `Win`.
    #[test]
    fn test_renamed_struct_completed_under_its_serde_name() {
        let item = struct_completion(
            &TypeInfo {
                name: "crate::Window".to_string(),
                kind: TypeKind::Struct(vec![FieldInfo {
                    name: "w".to_string(),
                    type_name: "u32".to_string(),
                    ..Default::default()
                }]),
                rename: Some("Win".to_string()),
                ..Default::default()
            },
            &RustAnalyzer::new(),
        );
        assert_eq!(item.label, "Win");
        assert_eq!(item.insert_text.as_deref(), Some("Win(\n    w: ${1},\n)"));
        assert_eq!(item.detail.as_deref(), Some("struct crate::Window"));
    }

    /// A struct's snippet lays out the fields serde reads: a `flatten`ed one
    /// as the fields it brings in. It used to lay out `common: ${1}`, which
    /// serde ignores and the server reports as an `unknown-field`, and leave
    /// out `name`, which is then missing.
    #[test]
    fn test_struct_snippet_lays_out_flattened_fields() {
        let field = |name: &str, type_name: &str, flatten: bool| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            flatten,
            ..Default::default()
        };
        let common = TypeInfo {
            name: "Common".to_string(),
            kind: TypeKind::Struct(vec![field("name", "String", false)]),
            ..Default::default()
        };
        let server = TypeInfo {
            name: "Server".to_string(),
            kind: TypeKind::Struct(vec![
                field("common", "Common", true),
                field("port", "u16", false),
            ]),
            ..Default::default()
        };
        let root = TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![field("server", "Server", false)]),
            ..Default::default()
        };
        let mut analyzer = RustAnalyzer::new();
        for info in [&common, &server, &root] {
            analyzer.add_type(info.clone());
        }

        let snippet = Some("Server(\n    name: ${1},\n    port: ${2},\n)".to_string());
        let content = "Config(server: )";
        let items: Vec<_> = generate_completions_for_type(
            &crate::lsp::ts_utils::parse(content),
            content,
            Position::new(0, 15),
            &root,
            &analyzer,
        )
        .into_iter()
        .map(|item| (item.label, item.insert_text))
        .collect();
        assert_eq!(items, vec![("Server".to_string(), snippet.clone())]);
        assert_eq!(
            items_at_end("", &server, &analyzer),
            vec![("Server".to_string(), snippet)]
        );
    }

    /// The "already written" filter has to be read off the same value the
    /// offered fields come from: the innermost one. Reading it off the root
    /// value hid a nested field whose name the root also uses and re-offered
    /// one the nested value had already written; see
    /// <https://git.cilki.net/cilki/roniker/issues/101>.
    #[test]
    fn test_nested_field_filter_uses_the_nested_values_field_names() {
        let database = TypeInfo {
            name: "DatabaseConfig".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "host".to_string(),
                    type_name: "String".to_string(),
                    ..Default::default()
                },
                FieldInfo {
                    name: "port".to_string(),
                    type_name: "u16".to_string(),
                    ..Default::default()
                },
                FieldInfo {
                    name: "username".to_string(),
                    type_name: "String".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        // The root value has a `port` of its own, as config roots routinely do.
        let root = TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "port".to_string(),
                    type_name: "u16".to_string(),
                    ..Default::default()
                },
                FieldInfo {
                    name: "database".to_string(),
                    type_name: "DatabaseConfig".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };

        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(root);
        analyzer.add_type(database.clone());

        let content = "Config(\n    port: 8080,\n    database: DatabaseConfig(\n        host: \"localhost\",\n        \n    ),\n)\n";
        // The blank line inside DatabaseConfig's parentheses.
        let labels = labels_at(content, Position::new(4, 8), &database, &analyzer);

        assert!(
            labels.contains(&"username".to_string()),
            "a field neither value has written should be offered: {:?}",
            labels
        );
        assert!(
            labels.contains(&"port".to_string()),
            "the root value's `port` must not mask the nested one: {:?}",
            labels
        );
        assert!(
            !labels.contains(&"host".to_string()),
            "a field this value has already written must not be offered again: {:?}",
            labels
        );
    }

    /// The same filter inside an enum variant's fields: the variant value is
    /// the innermost struct, so what it has written is what gets filtered, not
    /// what the root value has.
    #[test]
    fn test_variant_field_filter_uses_the_variants_field_names() {
        let kind = TypeInfo {
            name: "Kind".to_string(),
            kind: TypeKind::Enum(vec![EnumVariant {
                name: "Detailed".to_string(),
                fields: vec![
                    FieldInfo {
                        name: "name".to_string(),
                        type_name: "String".to_string(),
                        ..Default::default()
                    },
                    FieldInfo {
                        name: "length".to_string(),
                        type_name: "u32".to_string(),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }]),
            ..Default::default()
        };
        let root = TypeInfo {
            name: "Post".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "name".to_string(),
                    type_name: "String".to_string(),
                    ..Default::default()
                },
                FieldInfo {
                    name: "kind".to_string(),
                    type_name: "Kind".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };

        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(root);
        analyzer.add_type(kind.clone());

        let content = "Post(\n    name: \"x\",\n    kind: Detailed(\n        length: 1,\n        \n    ),\n)\n";
        let labels = labels_at(content, Position::new(4, 8), &kind, &analyzer);

        assert_eq!(labels, vec!["name".to_string()]);
    }

    /// The completion at the end of `content`, which is where the cursor is,
    /// as `(label, insert_text)` pairs.
    fn items_at_end(
        content: &str,
        type_info: &TypeInfo,
        analyzer: &RustAnalyzer,
    ) -> Vec<(String, Option<String>)> {
        let tree = crate::lsp::ts_utils::parse(content);
        let row = content.matches('\n').count() as u32;
        let column = content
            .rsplit('\n')
            .next()
            .unwrap_or("")
            .encode_utf16()
            .count() as u32;
        generate_completions_for_type(
            &tree,
            content,
            Position::new(row, column),
            type_info,
            analyzer,
        )
        .into_iter()
        .map(|item| (item.label, item.insert_text))
        .collect()
    }

    /// Outside the root value's parentheses no field can be written, so field
    /// names were exactly the wrong thing to offer there: on an empty document
    /// they were all a new file got, and inserting one left `debug: ` as the
    /// whole document. Before the root's parentheses, the root value itself is
    /// what goes; after them, nothing does.
    #[test]
    fn test_root_value_completed_outside_its_parentheses() {
        let (_, analyzer) = nested_fixture();
        let root = analyzer.get_type_info("AppConfig").unwrap().clone();
        let snippet = Some("AppConfig(\n    debug: ${1},\n    server: ${2},\n)".to_string());
        let root_value = vec![("AppConfig".to_string(), snippet)];

        for content in [
            "",
            "App",
            "AppConfig",
            "// settings for the app\n",
            "/* a /* nested */ comment */ ",
            "#![enable(implicit_some)]\n",
            "#![enable(implicit_some)]\n// header\nApp",
        ] {
            assert_eq!(
                items_at_end(content, &root, &analyzer),
                root_value,
                "{content:?}"
            );
        }

        // A complete root value leaves nothing to add.
        for content in [
            "AppConfig(debug: true)\n",
            "(debug: true) ",
            "AppConfig(\n)\n// done\n",
        ] {
            assert_eq!(
                items_at_end(content, &root, &analyzer),
                vec![],
                "{content:?}"
            );
        }

        // Inside a comment or string, or inside the root's own parentheses —
        // closed or not yet — this is not the root's to answer.
        let slot = |content: &str| root_slot(content, content.len());
        assert_eq!(slot("// App"), RootSlot::Literal);
        assert_eq!(slot("/* App"), RootSlot::Literal);
        assert_eq!(slot("(debug: true, "), RootSlot::Inside);
        assert_eq!(slot("AppConfig(\n    debug: true,\n    "), RootSlot::Inside);
        // A `)` in a raw string closes nothing.
        assert_eq!(slot("AppConfig(name: r#\")\"#, "), RootSlot::Inside);
        let labels = items_at_end("AppConfig(\n    ", &root, &analyzer);
        assert!(
            labels.iter().any(|(label, _)| label == "server"),
            "{labels:?}"
        );
    }

    /// A comment or a string is prose, not a value: `:`, ` ` and `,` are
    /// trigger characters, so without this every `// port: 80` comment popped
    /// up field names, and `host: "a, |"` offered a `""` that would split the
    /// string it was typed into.
    #[test]
    fn test_nothing_completed_in_comments_or_strings() {
        let (server, analyzer) = nested_fixture();
        let root = analyzer.get_type_info("AppConfig").unwrap().clone();

        for content in [
            // Before the root value, inside it, and nested inside a struct.
            "// port: ",
            "AppConfig(\n    debug: true, // server: ",
            "AppConfig(\n    /* server: ",
            "AppConfig(\n    server: ServerConfig(\n        // mode: ",
            "AppConfig(\n    server: (host: /* nested /* block */ ",
            // In a string value, terminated or not, and a raw string.
            "AppConfig(\n    server: ServerConfig(host: \"a, ",
            "AppConfig(\n    server: ServerConfig(host: r#\"a: ",
            "AppConfig(\n    server: (host: 'x",
        ] {
            assert_eq!(
                items_at_end(content, &root, &analyzer),
                vec![],
                "{content:?}"
            );
        }

        // On the closing quote the cursor is still in the string; past it, it
        // is back in the struct, where its fields are offered.
        let content = "AppConfig(\n    server: ServerConfig(host: \"a\", ";
        let quote = Position::new(1, content.rsplit('\n').next().unwrap().len() as u32 - 3);
        assert_eq!(
            labels_at(content, quote, &server, &analyzer),
            Vec::<String>::new()
        );
        let labels = items_at_end(content, &server, &analyzer);
        assert!(
            labels.iter().any(|(label, _)| label == "mode"),
            "{labels:?}"
        );
        // The line after a line comment is no longer in it.
        let labels = items_at_end("// header\nAppConfig(\n    ", &root, &analyzer);
        assert!(
            labels.iter().any(|(label, _)| label == "server"),
            "{labels:?}"
        );
    }

    /// On the name of a root value whose parentheses are already written, only
    /// the name is inserted, as for a nested value — not a second set of
    /// parentheses with every field laid out again.
    #[test]
    fn test_root_name_completed_before_its_parentheses() {
        let (_, analyzer) = nested_fixture();
        let root = analyzer.get_type_info("AppConfig").unwrap().clone();
        let content = "AppConfig(debug: true)";

        let items: Vec<_> = generate_completions_for_type(
            &crate::lsp::ts_utils::parse(content),
            content,
            Position::new(0, 3),
            &root,
            &analyzer,
        )
        .into_iter()
        .map(|item| (item.label, item.insert_text, item.insert_text_format))
        .collect();

        assert_eq!(
            items,
            vec![("AppConfig".to_string(), Some("AppConfig".to_string()), None)]
        );
    }

    /// A root that is an enum is written as one of its variants.
    #[test]
    fn test_enum_root_completed_with_its_variants() {
        let (_, analyzer) = nested_fixture();
        let mode = analyzer.get_type_info("ServerMode").unwrap().clone();

        let labels: Vec<_> = items_at_end("Prod", &mode, &analyzer)
            .into_iter()
            .map(|(label, _)| label)
            .collect();

        assert_eq!(labels, vec!["Development", "Production"]);
    }
}
