use super::navigation::registered_or_std_record;
use super::rules::{drop_rule_violations, is_rule_violation, rule_violations};
use super::type_utils::{
    MAP_WRAPPERS, NewtypePayload, array_element_type, closest_name, fixed_array, is_custom_type,
    is_wrapped_by, map_entry_types, missing_required_fields, newtype_payload, normalize_type,
    short_name, single_value_wrapped_type, tuple_element_types,
};
use crate::rust_analyzer::{
    FieldInfo, IntegerBounds, RustAnalyzer, StdShape, TypeInfo, TypeKind, integer_bounds,
    is_primitive, matching_field, std_type,
};
use std::borrow::Cow;
use tower_lsp_server::ls_types::{
    Diagnostic, DiagnosticSeverity, LSPAny, NumberOrString, Position, Range,
};
use tree_sitter::Tree;

/// Stable diagnostic codes. Clients and code actions can match on these
/// instead of parsing diagnostic messages.
pub mod codes {
    pub const SYNTAX_ERROR: &str = "syntax-error";
    pub const UNKNOWN_FIELD: &str = "unknown-field";
    pub const DUPLICATE_FIELD: &str = "duplicate-field";
    pub const MISSING_REQUIRED_FIELD: &str = "missing-required-field";
    pub const UNKNOWN_VARIANT: &str = "unknown-variant";
    pub const UNKNOWN_TYPE: &str = "unknown-type";
    pub const TYPE_MISMATCH: &str = "type-mismatch";
    /// A value of the right type that breaks a rule declared on its field.
    pub const RULE_VIOLATION: &str = "rule-violation";
    /// An `#![enable(..)]` header turning on an extension that documents are
    /// never read with: `explicit_struct_names`.
    pub const UNSUPPORTED_EXTENSION: &str = "unsupported-extension";
    /// A hint rather than an error: an `#![enable(..)]` header listing an
    /// extension that is always on anyway.
    pub const REDUNDANT_EXTENSION: &str = "redundant-extension";
}

/// The RON extensions [`crate::ron_options`] turns on for every document.
const DEFAULT_EXTENSIONS: [&str; 3] = [
    "unwrap_newtypes",
    "implicit_some",
    "unwrap_variant_newtypes",
];

fn code(code: &str) -> Option<NumberOrString> {
    Some(NumberOrString::String(code.to_string()))
}

/// An error diagnostic: every problem the validator reports is one of these,
/// told apart by its stable `code`, but for the one hint,
/// [`codes::REDUNDANT_EXTENSION`].
pub(super) fn error(range: Range, error_code: &str, message: String) -> Diagnostic {
    Diagnostic {
        range,
        severity: Some(DiagnosticSeverity::ERROR),
        message,
        code: code(error_code),
        ..Default::default()
    }
}

/// A "Type mismatch: ..." error at `node`, clipped to its first line.
fn type_mismatch(node: &tree_sitter::Node, content: &str, tail: &str) -> Diagnostic {
    error(
        first_line_range(node, content),
        codes::TYPE_MISMATCH,
        format!("Type mismatch: {tail}"),
    )
}

/// Build a `" (did you mean 'x'?)"` suffix when one of `candidates` is a close
/// match for the misspelled `target`, or an empty string otherwise. The suffix
/// is meant to be appended directly to a diagnostic message.
fn did_you_mean<'a>(target: &str, candidates: impl IntoIterator<Item = &'a str>) -> String {
    match closest_name(target, candidates) {
        Some(best) => format!(" (did you mean '{}'?)", best),
        None => String::new(),
    }
}

/// An error for the misspelled name `target`, written at `range`, that serde
/// would have accepted spelled as one of `candidates`. When one of them is a
/// close match, `message` is followed by a "did you mean" suffix naming it, and
/// the diagnostic's `data` carries it as a string: that is what the "Change
/// to" quick-fix reads back to replace `range` with, since a client hands the
/// diagnostic, `data` and all, back with its code action request.
fn misspelled_name<'a>(
    range: Range,
    error_code: &str,
    message: String,
    target: &str,
    candidates: impl IntoIterator<Item = &'a str>,
) -> Diagnostic {
    let suggestion = closest_name(target, candidates);
    let message = match suggestion {
        Some(best) => format!("{message} (did you mean '{best}'?)"),
        None => message,
    };
    Diagnostic {
        data: suggestion.map(|best| LSPAny::String(best.to_string())),
        ..error(range, error_code, message)
    }
}

/// What a `struct` node in the document is expected to contain.
///
/// RON spells a struct value and an enum's struct variant the same way, so both
/// are described by this and validated by [`validate_struct_node`]. Everything
/// that differs between the two lives here.
struct ExpectedStruct<'a> {
    /// The names serde accepts, as `(serialized_name, field)` pairs: `skip`
    /// excluded, `flatten` expanded. Borrowed from the analyzer's memo for a
    /// registered struct, which is every struct a document walk reaches; owned
    /// only for an enum variant, whose fields are not indexed separately.
    fields: Cow<'a, [(String, FieldInfo)]>,
    /// A `flatten` target the analyzer can't resolve (e.g. a `HashMap`) makes
    /// serde accept arbitrary extra keys, so unknown fields aren't reported.
    allow_unknown_fields: bool,
    /// The container carries `#[serde(default)]`, so an absent field is not an
    /// error. Note that a bare `#[derive(Default)]` does *not* do this.
    has_default: bool,
    /// The enum variant this value spells out, when it is one. Only affects the
    /// wording of the diagnostics.
    variant: Option<&'a str>,
    /// True only for the document's root value, which is the only place the
    /// informational "field: Type" hints are emitted.
    at_root: bool,
}

impl<'a> ExpectedStruct<'a> {
    /// What a value of the struct `info` contains.
    fn of(info: &TypeInfo, analyzer: &'a RustAnalyzer, at_root: bool) -> Self {
        Self {
            fields: analyzer.effective_fields(info),
            allow_unknown_fields: info.has_unresolved_flatten(analyzer),
            has_default: info.has_default,
            variant: None,
            at_root,
        }
    }

    /// `" in variant 'V'"` when this value is an enum variant, else empty.
    fn in_variant(&self) -> String {
        match self.variant {
            Some(name) => format!(" in variant '{}'", name),
            None => String::new(),
        }
    }
}

/// Every diagnostic for a RON document whose root value is declared to be
/// `type_info`: a syntax error if it doesn't parse, and otherwise whatever a
/// walk of the parse tree turns up.
pub fn validate_ron_with_analyzer(
    content: &str,
    tree: Option<&Tree>,
    type_info: &TypeInfo,
    analyzer: &RustAnalyzer,
) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();

    // Reuse the document's tree if provided; otherwise parse the content here.
    let local_tree;
    let tree = match tree {
        Some(t) => t,
        None => {
            local_tree = super::ts_utils::parse(content);
            &local_tree
        }
    };

    // Whether the document parses as RON at all. `IgnoredAny` makes `ron` run
    // its parser over the whole document and throw the result away, which is
    // all this needs: the only thing read from it is the error. Deserializing
    // into a `Value` instead would build a copy of the entire document as an
    // owned tree, which on a large file costs more than the rest of validation
    // put together.
    //
    // The header is judged first, and whether or not the rest parses: it is
    // complete long before the value under it is.
    diagnostics.extend(extension_diagnostics(tree, content));
    if let Err(e) = crate::ron_options().from_str::<serde::de::IgnoredAny>(content) {
        // `e.code` is the message without the span prefix that `e` itself
        // would print; the span is already carried by the range.
        diagnostics.push(error(
            parse_error_range(&e.span, content),
            codes::SYNTAX_ERROR,
            format!("RON syntax error: {}", e.code),
        ));
        return diagnostics;
    }

    // Everything else is a single walk of the parse tree from the root value
    // down, validating each value against the type it is declared as. Each
    // value is visited once, so nothing is reported twice.
    if let Some(main_value) = super::ts_utils::find_main_value(tree) {
        diagnostics.extend(validate_node_with_type_info(
            &main_value,
            content,
            type_info,
            analyzer,
            true,
        ));
    }

    diagnostics
}

/// What the document's `#![enable(..)]` header asks for, against the
/// extensions every document is read with (see [`crate::ron_options`]).
///
/// Listing one of the three that are always on changes nothing, which is
/// worth a hint, tagged unnecessary so that editors fade it out.
/// `explicit_struct_names` is an error: a header can turn an extension on but
/// never off, so `ron` would honor it and refuse every struct written without
/// its name — while the server, which always reads names as optional, would
/// report nothing. A name `ron` doesn't know at all is its syntax error.
fn extension_diagnostics(tree: &Tree, content: &str) -> Vec<Diagnostic> {
    use super::ts_utils;
    use tower_lsp_server::ls_types::DiagnosticTag;

    let root = tree.root_node();
    let mut walk = root.walk();
    let headers: Vec<_> = root
        .children(&mut walk)
        .flat_map(|child| match child.kind() {
            "extensions" => ts_utils::children_by_kind(&child, "extension"),
            "extension" => vec![child],
            _ => Vec::new(),
        })
        .collect();

    let mut diagnostics = Vec::new();
    for header in headers {
        let mut walk = header.walk();
        // The first identifier is the `enable` itself.
        let names = header
            .named_children(&mut walk)
            .filter(|child| child.kind() == "identifier")
            .skip(1);
        for name in names {
            let Some(text) = ts_utils::node_text(&name, content) else {
                continue;
            };
            let range = ts_utils::node_to_lsp_range(&name, content);
            if DEFAULT_EXTENSIONS.contains(&text) {
                diagnostics.push(Diagnostic {
                    range,
                    severity: Some(DiagnosticSeverity::HINT),
                    code: code(codes::REDUNDANT_EXTENSION),
                    message: format!(
                        "'{text}' is always enabled, so it doesn't need to be listed here"
                    ),
                    tags: Some(vec![DiagnosticTag::UNNECESSARY]),
                    ..Default::default()
                });
            } else if text == "explicit_struct_names" {
                diagnostics.push(error(
                    range,
                    codes::UNSUPPORTED_EXTENSION,
                    format!(
                        "'{text}' is not supported: struct names are always optional in this file"
                    ),
                ));
            }
        }
    }
    diagnostics
}

/// Validate a `struct` node's named fields against what it is expected to
/// contain: duplicate fields, unknown fields, each field's value, and missing
/// required fields.
///
/// Every named-field value in the document goes through here — a struct type's
/// value and an enum's struct variant alike — so the field-matching,
/// type-checking and missing-field rules exist in exactly one place.
fn validate_struct_node(
    node: &tree_sitter::Node<'_>,
    content: &str,
    expected: &ExpectedStruct<'_>,
    analyzer: &RustAnalyzer,
) -> Vec<Diagnostic> {
    use super::ts_utils;
    let mut diagnostics = Vec::new();

    // RON's unnamed struct syntax with no field written is just `()`, which the
    // grammar reports as a `unit` node of its own rather than as an empty
    // `struct`. serde still reads it as the struct the field declares, and
    // still refuses it when that struct has a field with no default — so it is
    // validated here as a struct value that supplied nothing, which is exactly
    // what it is. Skipping it instead left `server: ()`, and a whole document
    // of `()`, reported as clean and then rejected by the application.
    if !matches!(ts_utils::value_kind(node, content), "struct" | "unit") {
        return diagnostics;
    }
    // Tuple/newtype structs and variants have positional fields ("0", "1", ...)
    // and are checked by [`validate_positional_values`] instead. A struct that reads no field by name at all — `struct Empty {}`, or one
    // whose every field is `#[serde(skip)]` — is still walked, so each name
    // written in it is reported as the unknown field it is, as it would be
    // next to any field the struct does read.
    if is_positional(&expected.fields) {
        return diagnostics;
    }

    // The field names the document writes out, in the order it writes them.
    // A list rather than a set: a struct has a handful of fields, few enough
    // that scanning them costs less than hashing each name into a table — and
    // this is built once per struct value in the document, not once per
    // document.
    let mut present_fields: Vec<&str> = Vec::new();

    for field_node in ts_utils::struct_fields(node) {
        let Some(field_name) = ts_utils::field_name(&field_node, content) else {
            continue;
        };
        // Only ever needed by a diagnostic, and almost no field has one, so it
        // is derived where it is reported rather than for every field walked.
        let name_range =
            || ts_utils::node_to_lsp_range(&field_node.child(0).unwrap_or(field_node), content);

        let matched = matching_field(&expected.fields, field_name);

        // Duplicate field — report at the second occurrence. A field answers
        // to its serde name and to each of its aliases, and serde refuses the
        // second of any two of them (`addr: "a", host: "b"` for a `host` that
        // carries `alias = "addr"`), so it is the field the name fills that
        // counts, not the spelling.
        let earlier = present_fields.iter().copied().find(|&written| {
            written == field_name
                || matched.is_some_and(|f| {
                    matching_field(&expected.fields, written).is_some_and(|g| std::ptr::eq(f, g))
                })
        });
        if let Some(earlier) = earlier {
            let message = if earlier == field_name {
                format!("Duplicate field '{}'", field_name)
            } else {
                format!(
                    "Duplicate field '{}': '{}' already sets it",
                    field_name, earlier
                )
            };
            diagnostics.push(error(name_range(), codes::DUPLICATE_FIELD, message));
            continue;
        }
        present_fields.push(field_name);

        let Some(field_info) = matched else {
            if !expected.allow_unknown_fields {
                diagnostics.push(misspelled_name(
                    name_range(),
                    codes::UNKNOWN_FIELD,
                    format!("Unknown field '{}'{}", field_name, expected.in_variant()),
                    field_name,
                    expected.fields.iter().map(|(name, _)| name.as_str()),
                ));
            }
            continue;
        };

        let Some(value_node) = ts_utils::field_value(&field_node) else {
            continue;
        };

        // Hint the field's declared type, but only when the RON doesn't name it already
        if expected.at_root
            && ts_utils::struct_name(&value_node, content).is_none()
            && value_node.kind() != "identifier"
        {
            diagnostics.push(Diagnostic {
                range: name_range(),
                severity: Some(DiagnosticSeverity::INFORMATION),
                message: format!("{}: {}", field_info.name, field_info.type_name),
                ..Default::default()
            });
        }

        diagnostics.extend(validate_field_value(
            &value_node,
            content,
            field_info,
            analyzer,
        ));
    }

    // Missing required fields: compare expected fields against those we saw above.
    if !expected.has_default {
        let missing = missing_required_fields(&expected.fields, analyzer, |name| {
            present_fields.contains(&name)
        });
        if !missing.is_empty() {
            let missing_names: Vec<&str> = missing.iter().map(|(name, _)| name.as_str()).collect();
            diagnostics.push(error(
                struct_name_range(node, content),
                codes::MISSING_REQUIRED_FIELD,
                format!(
                    "Required fields{}: {}",
                    expected.in_variant(),
                    missing_names.join(", ")
                ),
            ));
        }
    }

    diagnostics
}

/// Validate the value written for `field` against the type the field is
/// declared as, through [`validate_typed_value`].
///
/// Unless the field is read by a function of the consumer's own
/// (`#[serde(with = "...")]`, `#[serde(deserialize_with = "...")]`). The
/// declared type is then what that function returns, not what it reads: a
/// `Duration` behind `humantime_serde` is written `"30s"`, and a timestamp
/// from a crate the build script never saw as a string or a number. Only the
/// function knows which, so nothing is reported for the value, whatever it
/// is — where holding it to the declared type marked a file the application
/// loads as `expected Duration, got string`, or `unknown-type`.
///
/// A value that fits is then held to the field's rules. One that doesn't never
/// loads, and garde only ever checks a value that did.
fn validate_field_value(
    value_node: &tree_sitter::Node<'_>,
    content: &str,
    field: &FieldInfo,
    analyzer: &RustAnalyzer,
) -> Vec<Diagnostic> {
    if field.deserialize_with {
        return Vec::new();
    }
    let mut diagnostics = validate_typed_value(value_node, content, &field.type_name, analyzer);
    if field.skips_nested_rules {
        drop_rule_violations(&mut diagnostics);
    }
    if diagnostics.iter().all(is_rule_violation) {
        diagnostics.extend(rule_violations(value_node, content, field));
    }
    diagnostics
}

/// Validate one value against the type it is declared as.
///
/// Recursion into the value comes first: a custom struct/enum, or a generic
/// wrapper around one, is checked field by field. Only when that finds nothing
/// — including when the type isn't one we recurse into at all — is the value's
/// own shape checked against the declared primitive or std type.
///
/// Every typed value in the document is checked here, whether it is a struct
/// field's value or a tuple variant's payload.
fn validate_typed_value(
    value_node: &tree_sitter::Node<'_>,
    content: &str,
    declared_type: &str,
    analyzer: &RustAnalyzer,
) -> Vec<Diagnostic> {
    let declared = normalize_type(declared_type);

    // A suffixed number names its own type, and nothing below looks at the
    // suffix: the tree calls `5u8` an integer like any other.
    if let Some(tail) = number_suffix_mismatch(value_node, content, &declared) {
        return vec![type_mismatch(value_node, content, &tail)];
    }

    // A `ron::Value` or `serde_json::Value` reads whatever is written for it.
    if crate::rust_analyzer::is_any_value(&declared) {
        return Vec::new();
    }

    // Deep validation: Vec<T>, Option<T>, plain custom structs/enums. Where the
    // walk goes through the value itself, it reports whatever it finds there at
    // each value's own position. A primitive, most of what a configuration
    // file is made of, has nothing to walk.
    if !is_primitive(&declared)
        && let Some(diagnostics) =
            validate_nested_value(value_node, content, declared_type, &declared, analyzer)
    {
        return diagnostics;
    }

    // What is left by now is a primitive or a standard-library type: a struct
    // or an enum of the workspace's own was settled by the walk above, and one
    // it doesn't define was reported there.
    check_declared_type(value_node, content, &declared)
        .map(|tail| type_mismatch(value_node, content, &tail))
        .into_iter()
        .collect()
}

/// What is wrong with the spelling of a number literal written for `declared`,
/// an already-normalized type name, worded as the tail of a "Type mismatch:
/// ..." message.
///
/// `ron` reads a suffixed literal only into the type its suffix names, however
/// well the value would fit another: `5u8` for a `u16` is "Expected an 16-bit
/// unsigned integer but found 5u8 instead", and `5i32` for an `f64` is not a
/// float at all. Nor does it read a hexadecimal, octal or binary literal
/// (`0x10`, `0o7`, `0b1`) into a float: serde widens a decimal integer into a
/// float field, but `ron` parses a float's digits as a float, stops at the
/// `x` and refuses the document with "Expected comma".
///
/// A byte literal, `b'a'`, is a `u8` the same way: `ron` reads it as an
/// integer already typed `u8`, and refuses it for an `i8` or a `u32` just as
/// it refuses `97u8`.
///
/// `None` for a literal spelled in a way the declared type reads, and for a
/// declared type that is no number, which the checks after this one report by
/// shape.
fn number_suffix_mismatch(
    node: &tree_sitter::Node,
    content: &str,
    declared: &str,
) -> Option<String> {
    let text = super::ts_utils::node_text(node, content)?;
    let suffix = match node.kind() {
        "integer" | "float" => super::ts_utils::number_suffix(text),
        "char" if is_byte_literal(text) => Some("u8"),
        _ => return None,
    };
    let Some(suffix) = suffix else {
        return (has_radix_prefix(text) && matches!(declared, "f32" | "f64"))
            .then(|| format!("expected {declared}, got {text}, which reads only as an integer"));
    };
    let required = required_number_suffix(declared)?;
    (suffix != required)
        .then(|| format!("expected {declared}, got {text}, which reads only as {suffix}"))
}

/// Whether the `char` node's text `text` is a byte literal, `b'a'`, which the
/// grammar reads as a char but `ron` reads as a `u8` and nothing else.
fn is_byte_literal(text: &str) -> bool {
    text.starts_with("b'")
}

/// Whether the number literal `text` is written in hexadecimal, octal or
/// binary (`0x10`, `-0o7`, `+0b1`), which `ron` reads only as an integer.
fn has_radix_prefix(text: &str) -> bool {
    let digits = text.trim_start_matches(['-', '+']);
    ["0x", "0o", "0b"]
        .into_iter()
        .any(|prefix| digits.starts_with(prefix))
}

/// The suffix `ron` requires on a number written for the numeric type
/// `declared`: the type serde asks it to deserialize. That is the type itself,
/// but for `usize`/`isize`, which serde reads as `u64`/`i64`, and the
/// `NonZero` integers, which it reads as the integer inside.
fn required_number_suffix(declared: &str) -> Option<&'static str> {
    if let Some(tail) = declared.strip_prefix("NonZero") {
        return match tail.strip_prefix('<').and_then(|r| r.strip_suffix('>')) {
            Some(argument) => required_number_suffix(argument),
            None => required_number_suffix(&tail.to_ascii_lowercase()),
        };
    }
    match declared {
        "usize" => Some("u64"),
        "isize" => Some("i64"),
        _ => super::ts_utils::NUMBER_SUFFIXES
            .into_iter()
            .find(|suffix| *suffix == declared),
    }
}

/// The node's range, clipped to its first line. A multi-line node would
/// otherwise produce an inverted column range.
pub(super) fn first_line_range(node: &tree_sitter::Node, content: &str) -> Range {
    use super::ts_utils;

    let start = ts_utils::node_start_position(node, content);
    let end_col = if node.end_position().row > node.start_position().row {
        ts_utils::line_end_column(content, node.start_byte())
    } else {
        ts_utils::node_end_position(node, content).character
    };
    Range::new(start, Position::new(start.line, end_col))
}

/// The range to report a whole-struct diagnostic at: the struct's name, or —
/// when it is written with unnamed syntax — its opening parenthesis (all of
/// `()`, which the grammar hands back as one `unit` token). Never empty: a
/// zero-width diagnostic doesn't render in most editors, so an unnamed struct
/// missing a field would show no underline at all.
fn struct_name_range(node: &tree_sitter::Node, content: &str) -> Range {
    let anchor = node.child(0).unwrap_or(*node);
    first_line_range(&anchor, content)
}

/// Recurse into a value whose declared type is a custom struct/enum, or a
/// generic wrapper around one.
///
/// This is the single place that decides how to unwrap generic wrappers
/// (Vec<T>, Option<T>, …).
///
/// `None` when there was nothing to recurse into — a primitive or a
/// standard-library type, or a value that isn't written the way its wrapper is
/// — which the caller ([`validate_typed_value`]) then checks by the value's own
/// shape. `Some` settles the value, whether or not anything was reported.
///
/// `clean` is `field_type` normalized; `field_type` itself, spelled as the
/// source has it, is only for a message to quote.
fn validate_nested_value<'a>(
    value_node: &tree_sitter::Node<'a>,
    content: &str,
    field_type: &str,
    clean: &str,
    analyzer: &RustAnalyzer,
) -> Option<Vec<Diagnostic>> {
    let unknown_type = |inner: &str| {
        Some(vec![error(
            super::ts_utils::node_to_lsp_range(value_node, content),
            codes::UNKNOWN_TYPE,
            format!("Unknown type '{}'", inner),
        )])
    };

    // A wrapper around a custom type the analyzer never registered is reported
    // once, at the value as a whole, rather than once per element it holds.
    let unregistered =
        |inner: &str| is_custom_type(inner) && analyzer.get_type_info(inner).is_none();

    if let Some(inner_type) = array_element_type(clean) {
        // A `Vec<T>` (or a `HashSet<T>`, which RON writes the same way)
        // written as an array: every element is validated against
        // `T` exactly the way a field's value is validated against the field's
        // type, so an element of the wrong shape is reported where it is
        // written rather than at the array as a whole — and an element that is
        // itself a wrapper, a map or a struct is recursed into in turn.
        //
        // An array of plain literals that all fit never gets here: the tree
        // check in [`validate_typed_value`] has already settled it.
        if unregistered(inner_type) {
            return unknown_type(inner_type);
        }
        (super::ts_utils::value_kind(value_node, content) == "array").then(|| {
            super::ts_utils::array_elements(value_node, content)
                .iter()
                .flat_map(|element| validate_typed_value(element, content, inner_type, analyzer))
                .collect()
        })
    } else if let Some(inner_type) = single_value_wrapped_type(clean) {
        // A single-element wrapper. An `Option` field is usually written
        // `Some(value)`, and what is inside is checked against the inner type
        // exactly the way a field's value is checked against the field's type
        // — the same way a `Vec`'s elements are above — so a wrapped value of
        // the wrong shape is reported where it is written and against the type
        // that was actually expected there.
        //
        // A bare value written for the `Option`, which RON accepts under
        // `implicit_some`, and the value written for a `Box`/`Rc`/... are the
        // inner type's own value with no wrapper to see through, and are
        // checked against the inner type the same way. Leaving one to the
        // surface check instead read it against the wrapper, where `ron` parses
        // a unit variant such as `Fast` into `()` and a correct value came back
        // as `expected Mode, got ()`.
        //
        // An `Option`'s `None` is the one spelling with nothing wrapped to look
        // at. Its `Some(..)` is filled in the way a newtype variant is (see
        // [`validate_newtype_payload`]): `Some(a: 1)` for an `Option<Inner>`.
        // Only an `Option` has one: a `Some(..)` written for a `Box` is held to
        // the type inside like any other value, and `ron` refuses it.
        if unregistered(inner_type) {
            return unknown_type(inner_type);
        }
        let is_option = clean.starts_with("Option<");
        let diagnostics = if is_option && super::ts_utils::is_some(value_node, content) {
            let held = FieldInfo {
                name: "0".to_string(),
                type_name: inner_type.to_string(),
                ..Default::default()
            };
            validate_newtype_payload(value_node, content, "Some", &held, analyzer)
        } else if is_option && super::ts_utils::node_text(value_node, content) == Some("None") {
            Vec::new()
        } else {
            validate_typed_value(value_node, content, inner_type, analyzer)
        };
        Some(diagnostics)
    } else if let Some(element_types) = tuple_element_types(clean) {
        // A tuple or a fixed-size array, which RON writes the same way: a
        // parenthesized list of a fixed number of values, each with a type of
        // its own.
        validate_tuple_value(value_node, content, field_type, &element_types, analyzer)
    } else if let Some((element_type, _)) = fixed_array(clean) {
        // An array of a length that isn't known, or too long to list: written
        // as a tuple like any other, of however many elements there are.
        let count = match super::ts_utils::value_kind(value_node, content) {
            "tuple" => super::ts_utils::tuple_elements(value_node, content).len(),
            _ => 0,
        };
        let element_types = vec![element_type; count];
        validate_tuple_value(value_node, content, field_type, &element_types, analyzer)
    } else if let Some((key_type, entry_type)) = map_entry_types(clean) {
        // A `HashMap`/`BTreeMap` written as a map: every key and every value is
        // checked against the type the map declares for it, exactly the way a
        // `Vec`'s elements are above, and reported where it is written. The
        // surface check only ever asks whether the value is a map at all, so
        // without this a `{"main": Listener(prt: 80)}` passed silently and
        // then failed to load. It reports anything not written as a map.
        (value_node.kind() == "map").then(|| {
            let mut diagnostics = Vec::new();
            for (key, value) in super::ts_utils::map_entries(value_node) {
                let mut in_key = validate_typed_value(&key, content, key_type, analyzer);
                // garde descends into a map's values, never into its keys.
                drop_rule_violations(&mut in_key);
                diagnostics.extend(in_key);
                diagnostics.extend(validate_typed_value(&value, content, entry_type, analyzer));
            }
            diagnostics
        })
    } else if let Some(nested_type_info) = registered_or_std_record(analyzer, clean) {
        // A plain struct/enum the workspace defines, or a `Duration`, a
        // `SystemTime` or an `OsString` — validate the node directly. Asked before the
        // standard-library table below, so a configuration crate that defines
        // a `Path` of its own is validated against its own definition rather
        // than being mistaken for std's.
        //
        // That judges the value whole — what it is, what it names and what is
        // inside it — so the surface check in [`validate_typed_value`], which
        // only knows the standard library's types, has nothing to add. Left to
        // it, a correct `V4` written for an `IpAddr` enum of the workspace's
        // own came back as a string missing its quotes.
        Some(validate_node_with_type_info(
            value_node,
            content,
            nested_type_info,
            analyzer,
            false,
        ))
    } else if std_type(clean).map(|std| std.shape) == Some(StdShape::Secret) {
        // After the analyzer, so a `Secret` of the workspace's own keeps its
        // own meaning. Judged whole here: the surface check knows neither of
        // the two names a secret is written under.
        Some(validate_secret(value_node, content, clean))
    } else if is_custom_type(clean) {
        // Unknown custom type — report an error at the value node. A
        // standard-library type is not one of these: it is absent from the
        // analyzer because it is not defined in the workspace the analyzer
        // read, which says nothing about the build script.
        unknown_type(clean)
    } else {
        None
    }
}

/// Check a value written for a tuple or a fixed-size array against the types
/// its positions declare — by arity, and then position by position, each
/// against the type that position declares and at the position's own place in
/// the document.
///
/// `None` when the value is not written as a sequence of any kind — a bare
/// literal, a struct, a `Some(..)`. There is nothing positional to check
/// there, and the surface check in [`validate_typed_value`] already reports
/// what such a value is in the same words it uses for every other type.
fn validate_tuple_value(
    value_node: &tree_sitter::Node,
    content: &str,
    field_type: &str,
    element_types: &[&str],
    analyzer: &RustAnalyzer,
) -> Option<Vec<Diagnostic>> {
    let mismatch = |tail: String| vec![type_mismatch(value_node, content, &tail)];

    let elements = match super::ts_utils::value_kind(value_node, content) {
        "tuple" => super::ts_utils::tuple_elements(value_node, content),
        // `()` is the whole of how RON writes a tuple of no elements, and the
        // only value the unit type takes.
        "unit" => Vec::new(),
        // Brackets are the sequence spelling, and `ron` refuses them for a
        // tuple and for a fixed-size array alike — `(triple: [1, 2, 3])` for a
        // `[u32; 3]` field fails to deserialize however many elements it
        // holds, so the arity below is beside the point.
        "array" => {
            return Some(mismatch(format!(
                "{field_type} is written as a tuple, not an array"
            )));
        }
        // A name in front of the parentheses makes it a tuple struct, and
        // `ron` refuses one for a tuple or a fixed-size array at the name
        // ("Expected opening `(`"), whatever is inside.
        "struct" => {
            let name = super::ts_utils::struct_name(value_node, content)?;
            return Some(mismatch(format!(
                "{field_type} is written as a tuple, without a name, not as {name}(..)"
            )));
        }
        _ => return None,
    };

    Some(validate_elements(
        value_node,
        content,
        field_type,
        &elements,
        element_types,
        element_types.len(),
        |value, declared| validate_typed_value(value, content, declared, analyzer),
    ))
}

/// Check the `values` written inside `node` against the `positions` it
/// declares: by count first — no more than `positions`, and no fewer than
/// `required` — and then value by value, each handed to `validate` along with
/// what its position declares. `label` names the type in the count message.
fn validate_elements<'t, P>(
    node: &tree_sitter::Node,
    content: &str,
    label: &str,
    values: &[tree_sitter::Node<'t>],
    positions: &[P],
    required: usize,
    validate: impl Fn(&tree_sitter::Node<'t>, &P) -> Vec<Diagnostic>,
) -> Vec<Diagnostic> {
    if values.len() > positions.len() || values.len() < required {
        let expected = match required {
            r if r == positions.len() => r.to_string(),
            0 => format!("at most {}", positions.len()),
            r => format!("{r} to {}", positions.len()),
        };
        return vec![type_mismatch(
            node,
            content,
            &format!(
                "expected {expected} element{} for {label}, got {}",
                if positions.len() == 1 { "" } else { "s" },
                values.len()
            ),
        )];
    }

    values
        .iter()
        .zip(positions)
        .flat_map(|(value, declared)| validate(value, declared))
        .collect()
}

/// Whether `fields` are those of a tuple or newtype struct or variant: named by
/// position (`"0"`, `"1"`, ...) and written as values in order. A struct that
/// declares no fields at all is not one — it has nothing to be positional.
fn is_positional(fields: &[(String, FieldInfo)]) -> bool {
    !fields.is_empty() && fields.iter().all(|(_, f)| f.is_positional())
}

/// Check the value written for a tuple struct (`Route("a", 80)`, `("a", 80)`)
/// or a tuple variant's payload (`Rect(1, 2)`) against the positional `fields`
/// it declares, through [`validate_elements`] like a Rust tuple. A newtype
/// struct or variant, with a single position, is not one of these: see
/// [`validate_node_with_type_info`] and [`validate_newtype_payload`].
///
/// `ron` refuses a value with more elements than the type declares ("Expected
/// closing `)`") and one with fewer ("Expected tuple struct Route with 2
/// elements but found one element instead") — fewer is fine only where serde
/// has a default to fill the rest in from: a container-level
/// `#[serde(default)]`, or a `#[serde(default)]` on each position left out.
/// `label` names the type or variant in the message.
///
/// Values written as named fields are refused, the way `ron` refuses them. A
/// payload the grammar could not parse is left alone, since the
/// values it would count are not the ones written.
fn validate_positional_values(
    node: &tree_sitter::Node,
    content: &str,
    label: &str,
    fields: &[(String, FieldInfo)],
    has_default: bool,
    analyzer: &RustAnalyzer,
) -> Vec<Diagnostic> {
    use super::ts_utils;

    let values = match ts_utils::value_kind(node, content) {
        "struct" => {
            if !ts_utils::struct_fields(node).is_empty() {
                let how = if fields.len() == 1 {
                    "its value alone"
                } else {
                    "its values in order"
                };
                return vec![type_mismatch(
                    node,
                    content,
                    &format!("{label} is written with {how}, not with named fields"),
                )];
            }
            ts_utils::struct_values(node, content)
        }
        "tuple" => ts_utils::tuple_elements(node, content),
        "unit" => Vec::new(),
        // A literal, an array or a map: the surface check reports it by shape.
        _ => return Vec::new(),
    };
    if has_parse_error(node) {
        return Vec::new();
    }

    validate_elements(
        node,
        content,
        label,
        &values,
        fields,
        required_positions(fields.iter().map(|(_, f)| f), has_default),
        |value, (_, field)| validate_field_value(value, content, field, analyzer),
    )
}

/// The fewest values serde accepts for `positions`: up to the last one it has
/// no default for, or none at all under a container-level `#[serde(default)]`.
pub(super) fn required_positions<'f>(
    mut positions: impl DoubleEndedIterator<Item = &'f FieldInfo> + ExactSizeIterator,
    has_default: bool,
) -> usize {
    if has_default {
        return 0;
    }
    positions
        .rposition(|f| !f.has_default)
        .map_or(0, |last| last + 1)
}

/// Whether the grammar gave up somewhere directly inside `node`.
fn has_parse_error(node: &tree_sitter::Node) -> bool {
    let mut cursor = node.walk();
    node.children(&mut cursor).any(|child| child.is_error())
}

/// Check what is written in the parentheses of `node` — a newtype variant's,
/// `Run(..)`, or an `Option`'s explicit `Some(..)` — against `held`, the one
/// value they hold. `label` names them in a message: `variant 'Run'`, `Some`.
///
/// [`crate::ron_options`] turns `unwrap_variant_newtypes` on, and `ron` reads
/// a `Some(..)` the same way as a newtype variant: a struct, a tuple or a unit
/// held there takes no parentheses of its own (see [`NewtypePayload`]). So an
/// `Option<Inner>` is `Some(a: 1)`, and the `Some(Inner(a: 1))` and
/// `Some((a: 1))` that read the same as a field's own value are refused
/// ("Expected colon", "Expected identifier"). Everything else goes in as one
/// value, checked against `held` like any other.
///
/// Nothing is reported for a value read by a function of the consumer's own,
/// whose business its spelling is, nor for one the grammar could not parse.
fn validate_newtype_payload(
    node: &tree_sitter::Node,
    content: &str,
    label: &str,
    held: &FieldInfo,
    analyzer: &RustAnalyzer,
) -> Vec<Diagnostic> {
    use super::ts_utils;

    if held.deserialize_with || has_parse_error(node) {
        return Vec::new();
    }
    let named = ts_utils::struct_fields(node);
    let values = ts_utils::struct_values(node, content);
    let mismatch = |tail: String| vec![type_mismatch(node, content, &tail)];
    // A struct or a tuple held here has no value of its own in the document for
    // [`validate_field_value`] to be asked about.
    let nested = |mut diagnostics: Vec<Diagnostic>| {
        if held.skips_nested_rules {
            drop_rule_violations(&mut diagnostics);
        }
        diagnostics
    };

    if let Some(option) = ts_utils::option_spelled_in(node, content, &held.type_name, analyzer) {
        return validate_field_value(&option, content, held, analyzer);
    }

    match newtype_payload(&held.type_name, analyzer) {
        NewtypePayload::Unknown => Vec::new(),
        NewtypePayload::Struct(inner) => {
            let name = inner.written_name();
            if named.is_empty() && !values.is_empty() {
                let what = if values.len() == 1 {
                    "a value"
                } else {
                    "values in order"
                };
                return vec![type_mismatch(
                    &values[0],
                    content,
                    &format!(
                        "{label} is written with the fields of {name} directly in its parentheses, not with {what}"
                    ),
                )];
            }
            let expected = ExpectedStruct::of(inner, analyzer, false);
            nested(validate_struct_node(node, content, &expected, analyzer))
        }
        NewtypePayload::Tuple {
            name,
            fields,
            has_default,
        } => {
            if !named.is_empty() {
                return mismatch(format!(
                    "{label} is written with the values of {name} directly in its parentheses, not with named fields"
                ));
            }
            // The tuple written whole, in parentheses of its own or with its
            // name in front: the one value can't make up the arity anyway.
            if fields.len() != 1
                && let [only] = values.as_slice()
                && matches!(
                    ts_utils::value_kind(only, content),
                    "tuple" | "struct" | "unit"
                )
            {
                return vec![type_mismatch(
                    only,
                    content,
                    &format!(
                        "{label} is written with the values of {name} directly in its parentheses, not as one value"
                    ),
                )];
            }
            nested(validate_elements(
                node,
                content,
                &format!("{name} in {label}"),
                &values,
                &fields,
                required_positions(fields.iter(), has_default),
                |value, field| validate_field_value(value, content, field, analyzer),
            ))
        }
        NewtypePayload::Unit(name) => {
            if named.is_empty() && values.is_empty() {
                return Vec::new();
            }
            mismatch(format!(
                "{label} holds {name}, written with nothing inside its parentheses"
            ))
        }
        NewtypePayload::Untagged(info) => validate_untagged(node, content, info, analyzer, true),
        NewtypePayload::Value => {
            if !named.is_empty() {
                return mismatch(format!(
                    "{label} is written with its value alone, not with named fields"
                ));
            }
            validate_elements(
                node,
                content,
                label,
                &values,
                std::slice::from_ref(held),
                1,
                |value, field| validate_field_value(value, content, field, analyzer),
            )
        }
    }
}

/// The "unknown variant" diagnostic for a name the enum `type_info` does not
/// accept, reported at `range` with a "did you mean" suggestion drawn from the
/// enum's serialized variant names.
fn unknown_variant(type_info: &TypeInfo, variant_name: &str, range: Range) -> Diagnostic {
    let rename_all = type_info.rename_all.as_deref();
    let known: Vec<String> = match &type_info.kind {
        TypeKind::Enum(variants) => variants
            .iter()
            .map(|v| v.serialized_name(rename_all).into_owned())
            .collect(),
        TypeKind::Struct(_) => Vec::new(),
    };
    misspelled_name(
        range,
        codes::UNKNOWN_VARIANT,
        format!(
            "Unknown variant '{}' for enum '{}'",
            variant_name, type_info.name
        ),
        variant_name,
        known.iter().map(|s| s.as_str()),
    )
}

/// Validate the value `node` against the type it is declared as, recursing into
/// the tree. The document's root value and every nested value go through here,
/// so a type is validated the same way wherever it appears.
///
/// The value is first held to what it is and what it names, through
/// [`value_kind_mismatch`], and only then to what is inside it. `ron` stops at
/// `Route(..)` written for a `Backend` (`ExpectedDifferentStructName`) without
/// reading a field, and so does this: the fields inside are `Route`'s, not
/// `Backend`'s gone wrong, and walking them as `Backend`'s reported an unknown
/// field for each one and a missing field for each of `Backend`'s — a cascade
/// that named every mistake but the one made, and hid an unregistered name
/// (`Bogus(..)`) behind it entirely.
///
/// `at_root` is true only for the document's root value, and gates the
/// informational type hints, which are deliberately top-level only.
fn validate_node_with_type_info<'a>(
    node: &tree_sitter::Node<'a>,
    content: &str,
    type_info: &TypeInfo,
    analyzer: &RustAnalyzer,
    at_root: bool,
) -> Vec<Diagnostic> {
    // A type with a `Deserialize` of its own is read by code the analyzer
    // can't see into, and the declaration says nothing about what that code
    // takes: a `Size { bytes: u64 }` parsed from `"10k"` is a string in the
    // document. Held to its declaration, the spelling the application loads
    // was `expected Size, got string`.
    if type_info.custom_deserialize {
        return Vec::new();
    }
    if type_info.untagged {
        return validate_untagged(node, content, type_info, analyzer, false);
    }
    // A newtype struct is written as the value it holds and nothing else,
    // under the `unwrap_newtypes` every document is read with: `port: 8080`
    // for a `Port(u16)`, which `ron` refuses spelled `Port(8080)` ("Expected
    // integer"). Its own name in front is the one mistake worth naming; the
    // rest is the held value's to judge.
    if let Some(held) = type_info.newtype_field() {
        let written = match node.kind() {
            "struct" => super::ts_utils::struct_name(node, content),
            "identifier" => super::ts_utils::node_text(node, content),
            _ => None,
        };
        if let Some(written) = written
            && (written == type_info.written_name() || written == short_name(&type_info.name))
        {
            return vec![type_mismatch(
                node,
                content,
                &format!("{written} is written as the value it holds alone, without {written}(..)"),
            )];
        }
        // A newtype that holds itself comes back here with the same value,
        // unless that is a `None` or a `Some(..)` for an `Option` on the way.
        // There is no type to hold any other value to.
        let spells_option = super::ts_utils::is_some(node, content)
            || super::ts_utils::node_text(node, content) == Some("None");
        if super::navigation::holds_itself(&held.type_name, analyzer, !spells_option) {
            return Vec::new();
        }
        return validate_field_value(node, content, held, analyzer);
    }
    if let Some(tail) = value_kind_mismatch(node, content, type_info, analyzer) {
        return vec![type_mismatch(node, content, &tail)];
    }
    match &type_info.kind {
        TypeKind::Struct(_) => {
            if let Some(diagnostic) = struct_spelling_error(node, content, type_info) {
                return vec![diagnostic];
            }
            let expected = ExpectedStruct::of(type_info, analyzer, at_root);
            if is_positional(&expected.fields) {
                return validate_positional_values(
                    node,
                    content,
                    type_info.written_name(),
                    &expected.fields,
                    type_info.has_default,
                    analyzer,
                );
            }
            if let Some(diagnostic) = values_in_order_error(node, content, type_info.written_name())
            {
                return vec![diagnostic];
            }
            validate_struct_node(node, content, &expected, analyzer)
        }
        TypeKind::Enum(_) => validate_enum_node(node, content, type_info, analyzer),
    }
}

/// Check `node`, a value written for the `#[serde(untagged)]` enum `type_info`,
/// or with `in_parentheses`, the one in the parentheses of `node`.
///
/// serde tries the variants one after the other on what is written and says no
/// more than that none of them took it, so that is what is reported, with what
/// each would have taken: which one was meant is anyone's guess. Nothing is
/// for a value the grammar could not parse.
fn validate_untagged(
    node: &tree_sitter::Node<'_>,
    content: &str,
    type_info: &TypeInfo,
    analyzer: &RustAnalyzer,
    in_parentheses: bool,
) -> Vec<Diagnostic> {
    use super::{ts_utils, untagged};

    if node.has_error() {
        return Vec::new();
    }
    let fits = match in_parentheses {
        true => ts_utils::child_by_kind(node, "(").is_none_or(|open| {
            let parentheses = &content[open.start_byte()..node.end_byte()];
            untagged::fits_untagged_payload(parentheses, type_info, analyzer)
        }),
        false => ts_utils::node_text(node, content)
            .is_none_or(|text| untagged::fits_untagged(text, type_info, analyzer)),
    };
    if fits {
        return Vec::new();
    }
    let mut message = format!(
        "expected {}, written as {}",
        type_info.written_name(),
        untagged::spelled_out(type_info, analyzer)
    );
    // What is refused may be the name alone: that of the variant, which is how
    // any other enum is written, or that of the struct it holds.
    if !in_parentheses
        && let Some(name) = ts_utils::struct_name(node, content)
        && (type_info.find_variant(name).is_some() || analyzer.get_written_type(name).is_some())
    {
        message.push_str(&format!(", without {name} in front"));
    }
    vec![type_mismatch(node, content, &message)]
}

/// A struct or struct variant with named fields written with values in order
/// instead — `Limits(1, 2)`, `(1, 2)`, `Basic("u", "p")` — the mirror image of
/// a tuple struct written with named fields in [`validate_positional_values`].
///
/// `ron` reads such a value's fields by name, and stops at the first value
/// with "Found invalid std identifier", before reading anything else. Nothing
/// was reported for it: the value has no named fields to walk, so a struct
/// whose fields all have defaults came out clean, and any other one only
/// listed every field as missing. `label` names the type or variant in the
/// message. A value the grammar could not parse is left alone.
fn values_in_order_error(
    node: &tree_sitter::Node<'_>,
    content: &str,
    label: &str,
) -> Option<Diagnostic> {
    let in_order = match super::ts_utils::value_kind(node, content) {
        "struct" => !super::ts_utils::struct_values(node, content).is_empty(),
        "tuple" => true,
        _ => false,
    };
    if !in_order || has_parse_error(node) {
        return None;
    }
    Some(type_mismatch(
        node,
        content,
        &format!("{label} is written with named fields, not with values in order"),
    ))
}

/// A struct value written in the spelling of the other kind of struct, which
/// `ron` refuses before reading anything inside it: a unit struct
/// (`struct Marker;`) with parentheses after its name, or any other struct
/// as its bare name.
///
/// A unit struct is `Marker` or `()`, and `Marker()` stops `ron` at the `(`
/// whether or not anything is written inside. A struct with fields — or with
/// an empty `{}` or `()` for them — is `Name(..)` or `(..)`, and a bare `Name`
/// is "expected named struct-like" however many of its fields have defaults:
/// so `server: ServerConfig` is no shorthand for a server built of defaults,
/// and was passing as clean because a bare name has no fields to walk.
fn struct_spelling_error(
    node: &tree_sitter::Node<'_>,
    content: &str,
    type_info: &TypeInfo,
) -> Option<Diagnostic> {
    let name = type_info.written_name();
    if type_info.unit {
        // `(1, 2)` carries data just as `Marker(1, 2)` does.
        if !matches!(
            super::ts_utils::value_kind(node, content),
            "struct" | "tuple"
        ) {
            return None;
        }
        let message = if super::ts_utils::struct_name(node, content).is_some()
            && super::ts_utils::struct_values(node, content).is_empty()
            && super::ts_utils::struct_fields(node).is_empty()
        {
            format!(
                "Struct '{name}' is a unit struct and must be written without parentheses: {name}"
            )
        } else {
            format!("Struct '{name}' is a unit struct and cannot have data")
        };
        return Some(error(
            struct_name_range(node, content),
            codes::TYPE_MISMATCH,
            message,
        ));
    }
    if node.kind() == "identifier" && super::ts_utils::node_text(node, content) == Some(name) {
        return Some(error(
            super::ts_utils::node_to_lsp_range(node, content),
            codes::TYPE_MISMATCH,
            format!("Struct '{name}' must be written with parentheses: {name}(...)"),
        ));
    }
    None
}

/// Validate a value written where an enum is expected: the variant it names
/// must exist, and whatever data it carries must match that variant's fields.
///
/// RON spells a unit variant as a bare name (`Prod`), a tuple variant as
/// `Prod(30)` and a struct variant as `Prod(retries: 3)` — the last two both
/// parsing as a `struct` node whose leading identifier is the variant name.
fn validate_enum_node(
    node: &tree_sitter::Node<'_>,
    content: &str,
    type_info: &TypeInfo,
    analyzer: &RustAnalyzer,
) -> Vec<Diagnostic> {
    use super::ts_utils;

    // A value that names no variant — an unnamed struct, a tuple, `()` or a
    // primitive written where the enum belongs — has already been reported by
    // [`value_kind_mismatch`].
    let Some(named) = ts_utils::extract_enum_variant(node, content) else {
        return Vec::new();
    };

    // A name the enum doesn't declare is still read, as its `#[serde(other)]`
    // variant, when it has one: `level: Medium` loads as `Unknown`.
    let Some(variant) = type_info.variant_read_as(&named.name) else {
        return vec![unknown_variant(type_info, &named.name, named.range)];
    };
    let read_as_other = type_info.find_variant(&named.name).is_none();

    // A bare name is how RON writes a unit variant, and only a unit variant:
    // `ron` wants the opening parenthesis of any variant that declares a field,
    // even when every field has a default or is skipped, so `storage: S3` for
    // `S3(String)` fails to load however the payload is declared. So does one
    // declared with an empty `{}` or `()`, which is written `Nothing()`.
    if node.kind() != "struct" {
        if variant.is_unit() {
            return Vec::new();
        }
        let message = if variant.fields.is_empty() {
            format!(
                "Variant '{}' is not a unit variant and must be written with parentheses: {}()",
                named.name, named.name
            )
        } else {
            format!(
                "Variant '{}' carries data and must be written with parentheses: {}(...)",
                named.name, named.name
            )
        };
        return vec![error(named.range, codes::TYPE_MISMATCH, message)];
    }

    let payload = ts_utils::struct_values(node, content);
    let named_fields = ts_utils::struct_fields(node);

    // The bare name is also the *only* way RON writes a unit variant: `ron`
    // reads `Memory` and then takes a `(` after it for data the variant can't
    // carry, so `Memory()` fails to load whether or not anything is written
    // between the parentheses — a comment included. (A unit *struct* is
    // different, `()` being one of its spellings, but it never gets here.)
    if variant.is_unit() {
        let message = if read_as_other {
            // serde only allows `other` on a unit variant, so this is the one
            // way a name read as it can go wrong.
            format!(
                "'{}' is read as the unit variant '{}' and must be written without parentheses: {}",
                named.name,
                variant.serialized_name(type_info.rename_all.as_deref()),
                named.name
            )
        } else if payload.is_empty() && named_fields.is_empty() {
            format!(
                "Variant '{}' is a unit variant and must be written without parentheses: {}",
                named.name, named.name
            )
        } else {
            format!(
                "Variant '{}' is a unit variant and cannot have data",
                named.name
            )
        };
        return vec![error(named.range, codes::TYPE_MISMATCH, message)];
    }

    let expected = variant.effective_fields();
    let label = format!("variant '{}'", named.name);

    // A newtype variant holds one value, filled into its parentheses the way
    // `unwrap_variant_newtypes` has it: `Run(a: 1)` for a `Run(Inner)`.
    if let [(_, held)] = expected.as_slice()
        && held.is_positional()
    {
        return validate_newtype_payload(node, content, &label, held, analyzer);
    }
    // A tuple variant's fields are named by position ("0", "1", ...), so they
    // are matched to the payload values in order rather than by name.
    if is_positional(&expected) {
        return validate_positional_values(
            node,
            content,
            &label,
            &expected,
            type_info.has_default,
            analyzer,
        );
    }
    if let Some(diagnostic) = values_in_order_error(node, content, &label) {
        return vec![diagnostic];
    }

    let expected = ExpectedStruct {
        fields: Cow::Owned(expected),
        allow_unknown_fields: false,
        has_default: type_info.has_default,
        variant: Some(&named.name),
        at_root: false,
    };
    validate_struct_node(node, content, &expected, analyzer)
}

/// What is wrong with what `node` is, written where a value of the struct or
/// enum `type_info` belongs, worded as the tail of a "Type mismatch: ..."
/// message; `None` when it is something such a value is written as.
///
/// `ron` refuses each of these before it reads anything inside the value: a
/// literal, an array or a map, which name no type at all, and for a struct a
/// name that is not the struct's own. What the value is comes from the parse
/// tree, which has already told a `0x10` from a `r"raw"` from a `[..]`; what a
/// value of an enum names is one of its variants, and [`validate_enum_node`]'s
/// to judge.
fn value_kind_mismatch(
    node: &tree_sitter::Node<'_>,
    content: &str,
    type_info: &TypeInfo,
    analyzer: &RustAnalyzer,
) -> Option<String> {
    use super::ts_utils;

    let expected = type_info.written_name();
    let is_enum = matches!(type_info.kind, TypeKind::Enum(_));
    let kind = ts_utils::value_kind(node, content);
    let found = match kind {
        // An enum value is always written as the name of its variant, which
        // `ron` reads before anything else ("Expected identifier"): RON's
        // unnamed struct syntax `(..)`, a tuple and `()` name none, so nothing
        // inside one is read either. A struct takes all three (see below).
        // Left alone when the grammar couldn't parse the value, and for an enum
        // that is internally or adjacently tagged, whose value names no
        // variant in front of it (see #72).
        "struct" | "tuple" | "unit"
            if is_enum
                && !type_info.not_externally_tagged
                && !node.has_error()
                && ts_utils::extract_enum_variant(node, content).is_none() =>
        {
            match kind {
                "struct" => "unnamed struct",
                "tuple" => "tuple",
                _ => "()",
            }
        }
        // `Name(..)` or a bare `Name`. RON's unnamed struct syntax, `(..)`,
        // names nothing and leaves the type to be inferred, so it always fits
        // a struct.
        "struct" | "identifier" => {
            let name = match kind {
                "struct" => ts_utils::struct_name(node, content)?,
                _ => ts_utils::node_text(node, content)?,
            };
            if is_enum || name == expected {
                return None;
            }
            // `Some(..)` and `None` are an `Option`'s spellings, not a
            // misspelled type: say what was written, the way a primitive
            // field does.
            if analyzer.get_written_type(name).is_none() {
                match name {
                    "Some" => return Some(format!("expected {expected}, got Some(...)")),
                    "None" => return Some(format!("expected {expected}, got None")),
                    _ => {}
                }
            }
            // A different name that nothing in the workspace defines is a
            // misspelled or missing type, which is worth saying instead of
            // just reporting it as the wrong one. Only an uppercase name is
            // read as a type at all.
            if !is_primitive(name)
                && name.starts_with(char::is_uppercase)
                && analyzer.get_written_type(name).is_none()
            {
                return Some(format!("unknown type '{name}'"));
            }
            name
        }
        "array" => "array",
        // An internally or adjacently tagged enum reads its tag from a map as
        // readily as from an unnamed struct: `{"kind": "Memory"}`.
        "map" if is_enum && type_info.not_externally_tagged => return None,
        "map" => "map",
        "integer" => "integer",
        "float" => "float",
        "string" if is_byte_string(node, content) => "byte string",
        "string" => "string",
        "char" => "char",
        // Where `ron` wants a variant's name it reads `true` as one, so an enum
        // of `true`, `false` and `auto` is written with either.
        "boolean"
            if !type_info.not_externally_tagged
                && ts_utils::node_text(node, content)
                    .and_then(|name| type_info.variant_read_as(name))
                    .is_some_and(|variant| variant.is_unit()) =>
        {
            return None;
        }
        "boolean" => "bool",
        // `()` and `(1, 2)` written for a struct, which name nothing and are
        // judged by the struct checks, and whatever the grammar could not
        // parse.
        _ => return None,
    };
    Some(format!("expected {expected}, got {found}"))
}

/// Whether the `string` node `node` is a byte string, `b"..."` or `br"..."`,
/// which the grammar is shown as an ordinary one (see
/// [`super::ts_utils::mask_for_grammar`]).
fn is_byte_string(node: &tree_sitter::Node<'_>, content: &str) -> bool {
    super::ts_utils::node_text(node, content).is_some_and(|text| text.starts_with('b'))
}

/// What is wrong with a value declared to be the primitive or
/// standard-library type `clean`, an already-normalized name, worded as the
/// tail of a "Type mismatch: ..." message, or `None` when nothing is.
///
/// A struct or an enum of the workspace's own never gets here, and neither does
/// an `Option`, a `Box` or the like: [`validate_nested_value`] settles each.
fn check_declared_type(node: &tree_sitter::Node, content: &str, clean: &str) -> Option<String> {
    use super::ts_utils;

    let text = ts_utils::node_text(node, content)?;
    let found = match ts_utils::value_kind(node, content) {
        "identifier" if text == "None" => "None",
        // The floats `ron` writes as names.
        "identifier"
            if matches!(
                text,
                "inf" | "inff32" | "inff64" | "NaN" | "NaNf32" | "NaNf64"
            ) =>
        {
            match clean {
                "f32" | "f64" => return None,
                _ => "float",
            }
        }
        "identifier" => return Some(bare_name_mismatch(text, clean)),
        "unit" if clean != "()" => "()",
        "boolean" if clean != "bool" => "bool",
        // `ron` reads a byte literal, `b'a'`, only as a `u8`; what is wrong with
        // one for any other number is [`number_suffix_mismatch`]'s to say.
        "char" if is_byte_literal(text) => match integer_bounds(clean) {
            Some(_) => return None,
            None => "number",
        },
        // A char literal (`'a'`) only ever deserializes into a `char`: `ron`
        // refuses it for a string, a number or a bool alike.
        "char" if clean != "char" => "char",
        // Any number fits a float field: serde widens an integer into one.
        "integer" | "float" if matches!(clean, "f32" | "f64") => return None,
        // `ron` will not truncate a float literal into an integer.
        "float" => "float",
        "integer" => {
            let Some(bounds) = integer_bounds(clean) else {
                return Some(format!("expected {clean}, got number"));
            };
            // `None` for one too long for even a `u128` or an `i128`.
            let literal = IntegerValue::parse(text);
            if literal.is_some_and(|literal| literal.within(bounds)) {
                return None;
            }
            // `ron` refuses the document with "Integer is out of bounds", so it
            // looks fine in the editor and then fails to load.
            let literal = literal.map_or_else(
                || text.trim_start_matches('+').to_string(),
                |literal| literal.to_string(),
            );
            return Some(format!("{literal} is out of range for {clean}"));
        }
        // A byte string, `b"..."`, is read only where serde asks for bytes:
        // a borrowed `&[u8]`, or a field read through `serde_bytes`, which is
        // never checked at all. `ron` refuses one for a `String` ("Expected
        // string") and for a `Vec<u8>` ("Expected opening `[`") alike.
        "string" if is_byte_string(node, content) => match clean {
            "&[u8]" => return unborrowable_mismatch(clean, "byte string", text),
            _ => "byte string",
        },
        "string" if clean == "&str" => return unborrowable_mismatch(clean, "string", text),
        "string" if matches!(clean, "String" | "str") => return None,
        // A string fits the other types RON writes as one, too: a path, an
        // address. An address is handed to the type's `FromStr`, and a
        // document whose string doesn't parse fails to load ("invalid IP
        // address syntax") however much it looks like a string field.
        "string" if std_type(clean).map(|std| std.shape) == Some(StdShape::Text) => {
            let string: String = crate::ron_options().from_str(text).ok()?;
            return (from_str_accepts(clean, &string) == Some(false))
                .then(|| format!("\"{string}\" is not a valid {clean}"));
        }
        "string" => "string",
        "map" if is_wrapped_by(clean, &MAP_WRAPPERS) => return None,
        // The struct spelling, `(main: Listener(..))`, with or without a name
        // in front: the mirror image of the `{..}` written for a struct, and
        // `ron` refuses it the same way, at the parenthesis ("Expected opening
        // `{`"), without reading what is inside.
        "struct"
            if is_wrapped_by(clean, &MAP_WRAPPERS) && !ts_utils::struct_fields(node).is_empty() =>
        {
            return Some(format!(
                "{clean} is written as a map, in braces, not as a struct"
            ));
        }
        "struct" if ts_utils::is_some(node, content) => "Some(...)",
        "map" => "map/struct",
        "struct" if !ts_utils::struct_fields(node).is_empty() => "map/struct",
        // What is left is a list of values: `[1, 2]`, `(1, 2)` or `Foo(1, 2)`.
        // [`validate_nested_value`] walks a `Vec`, a set or a slice written as
        // an array element by element and never falls back on this, so one that
        // gets here is in parentheses, which `ron` refuses ("Expected opening
        // `[`").
        "array" | "tuple" | "struct" if array_element_type(clean).is_some() => {
            return Some(format!("{clean} is written as an array, not a tuple"));
        }
        // A `Result`'s `Ok(..)` and `Err(..)` are not looked into. For a
        // fixed-size array or a tuple, [`validate_tuple_value`] has checked
        // what the type fixes.
        "array" | "tuple" | "struct"
            if clean.starts_with("Result<") || clean.starts_with(['[', '(', '&']) =>
        {
            return None;
        }
        "array" => "array",
        "tuple" | "struct" => "tuple",
        _ => return None,
    };
    Some(format!("expected {clean}, got {found}"))
}

/// What is wrong with `text`, a `what` (a string or a byte string) written for
/// the borrowed type `clean` (`&str`, `&[u8]`), worded as the tail of a "Type
/// mismatch: ..." message. `None` when it can be borrowed.
///
/// A borrowed field points into the document itself, so `ron` can only hand it
/// a literal whose contents are written there byte for byte. An escape
/// (`"a\nb"`, `b"\x00"`) has to be decoded into a buffer of its own first,
/// and `ron` refuses the document ("Expected a borrowed string but found the
/// string ... instead"). A raw string has no escapes, so it is always fine.
fn unborrowable_mismatch(clean: &str, what: &str, text: &str) -> Option<String> {
    let escapable = text.starts_with(['"', 'b']) && !text.starts_with("br");
    (escapable && text.contains('\\')).then(|| {
        format!("{clean} borrows from the document and can't hold a {what} with an escape in it")
    })
}

/// What is wrong with the bare name `name` written for the non-custom type
/// `clean`, worded as the tail of a "Type mismatch: ..." message.
///
/// The usual causes are a string missing its quotes and a misspelled `true` or
/// `false`, so those two get a hint at the fix.
fn bare_name_mismatch(name: &str, clean: &str) -> String {
    // `ron` reads a bare name into the same `Value::Unit` as `()`, but the
    // unit type itself is only ever written `()`: `nothing: Unit` fails to
    // load with "Expected unit".
    let hint = if clean == "()" {
        " (the unit value is written ())".to_string()
    } else if std_type(clean).map(|std| std.shape) == Some(StdShape::Text) {
        format!(" (strings are written in quotes: \"{name}\")")
    } else if clean == "bool" {
        did_you_mean(name, ["true", "false"])
    } else {
        String::new()
    };
    format!("expected {clean}, got '{name}'{hint}")
}

/// The exact value of an integer literal.
///
/// Ordered by value: whatever only a `u128` holds is above every `Signed`.
#[derive(Clone, Copy, PartialEq, PartialOrd)]
pub(super) enum IntegerValue {
    Signed(i128),
    /// Above `i128::MAX`, which only a `u128` holds.
    Unsigned(u128),
}

impl IntegerValue {
    /// The value of the number literal `text`, or `None` for a float and for an
    /// integer too long for even a `u128` or an `i128`.
    pub(super) fn parse(text: &str) -> Option<Self> {
        use ron::{Number, Value};

        // Nearly every integer is written in plain decimal, which needs no
        // parser of `ron`'s to read.
        if let Ok(value) = text.parse() {
            return Some(Self::Signed(value));
        }
        let Value::Number(number) = crate::ron_options().from_str(text).ok()? else {
            return None;
        };
        Some(match number {
            Number::I8(v) => Self::Signed(v.into()),
            Number::I16(v) => Self::Signed(v.into()),
            Number::I32(v) => Self::Signed(v.into()),
            Number::I64(v) => Self::Signed(v.into()),
            Number::I128(v) => Self::Signed(v),
            Number::U8(v) => Self::Signed(v.into()),
            Number::U16(v) => Self::Signed(v.into()),
            Number::U32(v) => Self::Signed(v.into()),
            Number::U64(v) => Self::Signed(v.into()),
            Number::U128(v) => i128::try_from(v).map_or(Self::Unsigned(v), Self::Signed),
            _ => return None,
        })
    }

    pub(super) fn within(self, IntegerBounds { min, max }: IntegerBounds) -> bool {
        match self {
            // A negative value is below every `max`, so only `min` can rule it
            // out.
            Self::Signed(v) => v >= min && (v < 0 || v as u128 <= max),
            // Above `i128::MAX`, and so above every `min`.
            Self::Unsigned(v) => v <= max,
        }
    }
}

impl std::fmt::Display for IntegerValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Signed(v) => v.fmt(f),
            Self::Unsigned(v) => v.fmt(f),
        }
    }
}

/// Whether `s` parses with the `FromStr` of `target`, an already-normalized
/// type name, or `None` when `target` is a type whose `FromStr` the server
/// doesn't know: one of the consumer's own, say.
///
/// That is what decides the `T` of a `Secret<T>`, and an address wherever it is
/// written, since serde reads one through its `FromStr`: `"127.0.0.1"` is an
/// `IpAddr` but not a `SocketAddr`, and `"[::1]:80"` the other way around.
pub(super) fn from_str_accepts(target: &str, s: &str) -> Option<bool> {
    use std::net::*;
    use std::num::*;
    macro_rules! parses {
        ($($name:literal $(| $alias:literal)* => $ty:ty),* $(,)?) => {
            match target {
                $($name $(| $alias)* => Some(s.parse::<$ty>().is_ok()),)*
                // `String`, `PathBuf`: any string at all.
                _ => std_type(target)
                    .filter(|std| std.shape == StdShape::Text)
                    .map(|_| true),
            }
        };
    }
    parses! {
        "u8" => u8, "u16" => u16, "u32" => u32, "u64" => u64, "u128" => u128,
        "usize" => usize,
        "i8" => i8, "i16" => i16, "i32" => i32, "i64" => i64, "i128" => i128,
        "isize" => isize,
        "f32" => f32, "f64" => f64, "bool" => bool, "char" => char,
        "NonZeroU8" | "NonZero<u8>" => NonZeroU8,
        "NonZeroU16" | "NonZero<u16>" => NonZeroU16,
        "NonZeroU32" | "NonZero<u32>" => NonZeroU32,
        "NonZeroU64" | "NonZero<u64>" => NonZeroU64,
        "NonZeroU128" | "NonZero<u128>" => NonZeroU128,
        "NonZeroUsize" | "NonZero<usize>" => NonZeroUsize,
        "NonZeroI8" | "NonZero<i8>" => NonZeroI8,
        "NonZeroI16" | "NonZero<i16>" => NonZeroI16,
        "NonZeroI32" | "NonZero<i32>" => NonZeroI32,
        "NonZeroI64" | "NonZero<i64>" => NonZeroI64,
        "NonZeroI128" | "NonZero<i128>" => NonZeroI128,
        "NonZeroIsize" | "NonZero<isize>" => NonZeroIsize,
        "IpAddr" => IpAddr, "Ipv4Addr" => Ipv4Addr, "Ipv6Addr" => Ipv6Addr,
        "SocketAddr" => SocketAddr, "SocketAddrV4" => SocketAddrV4,
        "SocketAddrV6" => SocketAddrV6, "OsString" => std::ffi::OsString,
    }
}

/// The `T` of roniker's `Secret<T>` (`clean`, already normalized), which the
/// plaintext is parsed into, with its own path dropped as `Secret`'s was:
/// `u16` for `Secret<u16>`, `IpAddr` for `Secret<std::net::IpAddr>`, and
/// `String` for the bare `Secret`.
fn secret_plaintext_type(clean: &str) -> Cow<'_, str> {
    normalize_type(
        clean
            .strip_prefix("Secret<")
            .and_then(|rest| rest.strip_suffix('>'))
            .unwrap_or("String"),
    )
}

/// Whether the application reads `plaintext` as the value of the `Secret<T>`
/// `clean`, which it parses with `T`'s `FromStr`, or `None` when `T` is a type
/// whose `FromStr` the server doesn't know.
pub(super) fn secret_plaintext_accepted(clean: &str, plaintext: &str) -> Option<bool> {
    from_str_accepts(&secret_plaintext_type(clean), plaintext)
}

/// Check a value written for roniker's `Secret<T>` (`clean`, already
/// normalized): `Plaintext("...")` or `Encrypted("...")`, whatever `T` is.
///
/// The server holds no passphrase, so what it can hold an `Encrypted` to is
/// what age's own reader checks before it needs one. A malformed one is a
/// `type-mismatch`, since it will never decrypt. A `Plaintext` is what the
/// application reads, and what a secret starts out as before it is encrypted:
/// nothing is reported for one, unless `T` doesn't parse it.
///
/// No message quotes a string or a number written here, which is as likely as
/// not the secret itself.
fn validate_secret(node: &tree_sitter::Node, content: &str, clean: &str) -> Vec<Diagnostic> {
    use super::ts_utils;

    let mismatch = |tail: String| vec![type_mismatch(node, content, &tail)];
    let kind_of = |value: &tree_sitter::Node| match ts_utils::value_kind(value, content) {
        "string" if is_byte_string(value, content) => "byte string".to_string(),
        "unit" => "()".to_string(),
        "identifier" => format!(
            "'{}'",
            ts_utils::node_text(value, content).unwrap_or_default()
        ),
        "struct" => ts_utils::struct_name(value, content)
            .unwrap_or("struct")
            .to_string(),
        kind => kind.to_string(),
    };

    let name = match node.kind() {
        "struct" => ts_utils::struct_name(node, content),
        _ => None,
    };
    let Some(name) = name.filter(|name| matches!(*name, "Plaintext" | "Encrypted")) else {
        return mismatch(format!(
            "expected {clean}, got {} (a secret is written Plaintext(\"...\") or Encrypted(\"...\"))",
            kind_of(node)
        ));
    };
    if !ts_utils::struct_fields(node).is_empty() {
        return mismatch(format!("{name} holds a single string, not named fields"));
    }
    let value = match ts_utils::struct_values(node, content).as_slice() {
        [only] => *only,
        values => {
            return mismatch(format!(
                "expected 1 element for {name}, got {}",
                values.len()
            ));
        }
    };
    if value.kind() != "string" || is_byte_string(&value, content) {
        return mismatch(format!(
            "{name} holds the secret as a string, got {}",
            match value.kind() {
                // Typed where the secret goes, a bare word is likely the secret.
                "identifier" => "a name".to_string(),
                _ => kind_of(&value),
            }
        ));
    }

    let Some(secret) = ts_utils::node_text(&value, content)
        .and_then(|text| crate::ron_options().from_str::<String>(text).ok())
    else {
        return Vec::new();
    };
    if name == "Plaintext" {
        // The application parses the plaintext into `T` with `FromStr`, so a
        // `Plaintext("eighty")` for a `Secret<u16>` fails to load however it
        // is written. Once encrypted it can't be told any more, so this is
        // the one chance to catch it.
        if secret_plaintext_accepted(clean, &secret) == Some(false) {
            return mismatch(format!(
                "invalid {clean}: the plaintext is not a valid {}",
                secret_plaintext_type(clean)
            ));
        }
        return Vec::new();
    }
    match crate::secret::ciphertext_error(&secret) {
        Some(reason) => mismatch(format!(
            "invalid {clean}: {}",
            reason.trim_start_matches("invalid secret: ")
        )),
        None => Vec::new(),
    }
}

/// Where to report a syntax error: the span RON failed in, translated into LSP
/// coordinates.
///
/// RON numbers lines and columns from one and counts columns in characters; LSP
/// numbers lines from zero and counts columns in UTF-16 code units.
///
/// RON opens the span of an unexpected character where it started skipping
/// whitespace, not at the character itself: `host: )` comes back as the space
/// before the `)`, and a `)` on the line after `host:` as the end of the
/// `host:` line. That whitespace is dropped from the front of the span, so the
/// range lands on what the parser actually stumbled over.
fn parse_error_range(span: &ron::error::Span, content: &str) -> Range {
    use super::ts_utils;

    let (end_row, end) = error_offset(&span.end, content);
    let (start_row, start) = error_offset(&span.start, content);
    let (start_row, start) = if start < end {
        let skipped = &content[start..end];
        let skipped = &skipped[..skipped.len() - skipped.trim_start().len()];
        (
            start_row + skipped.matches('\n').count(),
            start + skipped.len(),
        )
    } else {
        (start_row, start)
    };

    let start = ts_utils::byte_offset_to_position(content, start, start_row);
    let end = ts_utils::byte_offset_to_position(content, end, end_row);

    // An empty range is invisible in most editors, so widen it to cover the
    // character the parser stopped on.
    if start >= end {
        Range::new(start, Position::new(start.line, start.character + 1))
    } else {
        Range::new(start, end)
    }
}

/// One end of a RON error span as a zero-based row and a byte offset into
/// `content`.
fn error_offset(position: &ron::error::Position, content: &str) -> (usize, usize) {
    let row = position.line.saturating_sub(1);
    let char_col = position.col.saturating_sub(1);

    let row_start: usize = content.split_inclusive('\n').take(row).map(str::len).sum();
    let text = super::ts_utils::line_at(content, row);
    let byte_col = text
        .char_indices()
        .nth(char_col)
        .map_or(text.len(), |(byte, _)| byte);
    (row, (row_start + byte_col).min(content.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rust_analyzer::{EnumVariant, FieldInfo};

    /// A struct with two required fields, for tests that only care about where a
    /// diagnostic lands rather than what it says.
    fn two_field_config() -> TypeInfo {
        TypeInfo {
            name: "Config".to_string(),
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
            ]),
            ..Default::default()
        }
    }

    fn syntax_error(content: &str) -> Diagnostic {
        let analyzer = RustAnalyzer::new();
        let diagnostics = validate_ron_with_analyzer(content, None, &two_field_config(), &analyzer);
        assert_eq!(
            diagnostics.len(),
            1,
            "a document that doesn't parse gets exactly one diagnostic. Got: {:?}",
            diagnostics
        );
        assert_eq!(
            diagnostics[0].code,
            Some(NumberOrString::String(codes::SYNTAX_ERROR.to_string())),
            "Got: {:?}",
            diagnostics[0]
        );
        diagnostics[0].clone()
    }

    /// A syntax error has to be reported where it is. RON hands back the span it
    /// failed in, and anchoring every error at the start of the file instead
    /// underlines the first character of a document whose mistake is twenty
    /// lines down.
    #[test]
    fn test_syntax_error_reported_at_the_offending_line() {
        // The colon after `port` is missing.
        let content = "Config(\n    host: \"localhost\",\n    port 8080,\n)";
        let diagnostic = syntax_error(content);

        assert_eq!(
            diagnostic.range.start.line, 2,
            "the error is on the `port` line. Got: {:?}",
            diagnostic
        );
        assert!(
            diagnostic.range.start.character >= 4,
            "the error is at or past the start of `port`. Got: {:?}",
            diagnostic
        );
    }

    /// An unclosed container is reported at the end of the document, not at its
    /// start.
    #[test]
    fn test_syntax_error_at_end_of_document() {
        let content = "Config(\n    host: \"localhost\",\n    port: 8080,\n";
        let diagnostic = syntax_error(content);

        assert!(
            diagnostic.range.start.line >= 2,
            "an unterminated struct is reported at the end. Got: {:?}",
            diagnostic
        );
    }

    /// The reported range is never empty: a zero-width diagnostic doesn't render
    /// in most editors.
    #[test]
    fn test_syntax_error_range_is_not_empty() {
        for content in [
            "Config(",
            "Config(\n    host: \"localhost\"\n    port: 8080,\n)",
            "Config(\n    host: ,\n)",
            ")",
            "Config(\n    host: \"unterminated,\n)",
        ] {
            let range = syntax_error(content).range;
            let start = (range.start.line, range.start.character);
            let end = (range.end.line, range.end.character);
            assert!(
                start < end,
                "range should be non-empty for {content:?}. Got: {range:?}"
            );
        }
    }

    /// The message is RON's own description of what went wrong, without the
    /// `3:6-4:1:` span prefix that `SpannedError` prints — the span is already
    /// carried by the diagnostic's range, and repeating it as text is noise the
    /// editor shows inline.
    #[test]
    fn test_syntax_error_message_has_no_span_prefix() {
        let content = "Config(\n    host: \"localhost\",\n    port 8080,\n)";
        let diagnostic = syntax_error(content);

        assert_eq!(
            diagnostic.message, "RON syntax error: Expected colon",
            "Got: {:?}",
            diagnostic
        );
    }

    /// An unexpected character is underlined itself, not the whitespace RON
    /// skipped on the way to it. Left to RON's span, a value missing after
    /// `host:` underlines the blank before the `,` — or, when the `)` is on the
    /// next line, the end of the `host:` line and the indentation after it.
    #[test]
    fn test_syntax_error_skips_whitespace_before_the_offending_character() {
        for (content, offending) in [
            ("Config(\n    host: ,\n)", (1, 10)),
            ("Config(host: \"🚀\", port: )", (0, 25)),
            ("Config(\n    host:\n\n    )", (3, 4)),
            ("Config(\n    host: // pending\n    )", (2, 4)),
        ] {
            let range = syntax_error(content).range;
            assert_eq!(
                (range.start.line, range.start.character),
                offending,
                "the error should start on the offending character in {content:?}. Got: {range:?}"
            );
            assert_eq!(
                (range.end.line, range.end.character),
                (offending.0, offending.1 + 1),
                "the error should cover that one character in {content:?}. Got: {range:?}"
            );
        }
    }

    /// Columns go out in UTF-16 code units, while RON counts them in characters.
    /// A non-ASCII string earlier on the line is what tells the two apart.
    #[test]
    fn test_syntax_error_column_is_utf16() {
        // The comma after the string is missing, so the error lands on `port`.
        let content = "Config(host: \"münchen 🚀\" port: 80)";
        let diagnostic = syntax_error(content);

        let expected = content
            .split_once("port")
            .map(|(before, _)| before.encode_utf16().count() as u32)
            .unwrap();
        assert_eq!(
            diagnostic.range.start.line, 0,
            "Got: {:?}",
            diagnostic.range
        );
        assert_eq!(
            diagnostic.range.start.character, expected,
            "column should be the UTF-16 offset of `port` ({expected}). Got: {:?}",
            diagnostic.range
        );
    }

    /// The fields of a struct variant used deep inside a document are checked
    /// against the variant's definition, which means resolving the type that
    /// owns the variant's field. That has to work however the enclosing values
    /// are spelled: on one line or several, and with or without their struct
    /// names (RON lets those be omitted).
    #[test]
    fn test_struct_variant_fields_in_nested_value() {
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "PostType".to_string(),
            kind: TypeKind::Enum(vec![EnumVariant {
                name: "Detailed".to_string(),
                fields: vec![FieldInfo {
                    name: "length".to_string(),
                    type_name: "u32".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            }]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Server".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "post_type".to_string(),
                type_name: "PostType".to_string(),
                ..Default::default()
            }]),
            has_default: true,
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "server".to_string(),
                type_name: "Server".to_string(),
                ..Default::default()
            }]),
            has_default: true,
            ..Default::default()
        });
        let config = analyzer.get_type_info("Config").unwrap().clone();

        for (root, nested) in [
            ("Config", "Server"),
            ("Config", ""),
            ("", "Server"),
            ("", ""),
        ] {
            let label = format!("root {:?}, nested {:?}", root, nested);

            // The variant's fields spread over several lines.
            let multiline = format!(
                "{root}(\n    server: {nested}(\n        post_type: Detailed(\n            length: 1,\n            bogus: 2,\n        ),\n    ),\n)"
            );
            // ...and all on one line, where column 0 of the field's line lands
            // in the containing value rather than in the variant itself.
            let single_line = format!(
                "{root}(\n    server: {nested}(\n        post_type: Detailed(length: 1, bogus: 2),\n    ),\n)"
            );

            for (shape, content) in [("multi-line", multiline), ("single-line", single_line)] {
                let diagnostics = validate_ron_with_analyzer(&content, None, &config, &analyzer);
                assert!(
                    diagnostics.iter().any(|d| {
                        d.severity == Some(DiagnosticSeverity::ERROR)
                            && d.message
                                .contains("Unknown field 'bogus' in variant 'Detailed'")
                    }),
                    "a field the variant doesn't have should be reported ({shape}, {label}). Got: {diagnostics:?}"
                );
            }

            // The same documents without the stray field must be clean.
            let good = format!(
                "{root}(\n    server: {nested}(\n        post_type: Detailed(\n            length: 1,\n        ),\n    ),\n)"
            );
            let diagnostics = validate_ron_with_analyzer(&good, None, &config, &analyzer);
            assert!(
                !diagnostics
                    .iter()
                    .any(|d| d.severity == Some(DiagnosticSeverity::ERROR)),
                "a well-formed variant should not error ({label}). Got: {diagnostics:?}"
            );
        }
    }

    #[test]
    fn test_serde_alias_field_accepted() {
        let analyzer = RustAnalyzer::new();
        let type_info = TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "port".to_string(),
                type_name: "u16".to_string(),
                aliases: vec!["old_port".to_string()],
                ..Default::default()
            }]),
            has_default: true,
            ..Default::default()
        };

        // The alias is accepted — no "Unknown field" diagnostic
        let content = r#"(old_port: 8080)"#;
        let diagnostics = validate_ron_with_analyzer(content, None, &type_info, &analyzer);
        assert!(
            !diagnostics
                .iter()
                .any(|d| d.message.contains("Unknown field")),
            "Aliased field name should be accepted. Got: {:?}",
            diagnostics
        );

        // The canonical name still works
        let content = r#"(port: 8080)"#;
        let diagnostics = validate_ron_with_analyzer(content, None, &type_info, &analyzer);
        assert!(
            !diagnostics
                .iter()
                .any(|d| d.message.contains("Unknown field")),
            "Canonical field name should be accepted. Got: {:?}",
            diagnostics
        );

        // A genuinely unknown field is still reported
        let content = r#"(bogus: 8080)"#;
        let diagnostics = validate_ron_with_analyzer(content, None, &type_info, &analyzer);
        assert!(
            diagnostics
                .iter()
                .any(|d| d.message.contains("Unknown field 'bogus'")),
            "Unknown field should still be reported. Got: {:?}",
            diagnostics
        );
    }

    /// A single-field struct whose field has the given declared type, for
    /// driving the numeric checks below.
    fn single_field_type(type_name: &str) -> TypeInfo {
        TypeInfo {
            name: "Cfg".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "n".to_string(),
                type_name: type_name.to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        }
    }

    /// The error messages validation produces for `Cfg(n: <literal>)` where `n`
    /// is declared as `type_name`.
    fn numeric_errors(type_name: &str, literal: &str) -> Vec<String> {
        let analyzer = RustAnalyzer::new();
        let type_info = single_field_type(type_name);
        let content = format!("Cfg(n: {literal})");
        validate_ron_with_analyzer(&content, None, &type_info, &analyzer)
            .into_iter()
            .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
            .map(|d| d.message)
            .collect()
    }

    /// A comment between a field's colon and its value was read as the value,
    /// so whatever followed it was never checked: `n: /* c */ "x"` for a `u16`
    /// came back clean.
    #[test]
    fn test_value_behind_a_comment_is_checked() {
        for literal in [r#"/* c */ "x""#, "// c\n\"x\"", r#"/* a */ /* b */ "x""#] {
            let errors = numeric_errors("u16", literal);
            assert!(
                matches!(errors.as_slice(), [message] if message.contains("expected u16, got string")),
                "{literal:?} got {errors:?}"
            );
        }
        assert_eq!(numeric_errors("u16", "/* c */ 8080"), Vec::<String>::new());
    }

    /// A suffixed number is read only into the type its suffix names. The
    /// grammar knew no suffixes, so `Some(30u64)` — which `ron` reads fine —
    /// was reported as `expected u64, got Some(...)`, while `5u8` for a `u16`,
    /// which `ron` refuses, passed as the integer 5.
    #[test]
    fn test_suffixed_number_must_name_the_declared_type() {
        for (type_name, literal) in [
            ("u8", "5u8"),
            ("u16", "0x1Fu16"),
            ("i64", "-5i64"),
            ("u32", "1_000_u32"),
            ("usize", "5u64"),
            ("isize", "-5i64"),
            ("NonZeroU16", "5u16"),
            ("NonZero<u32>", "5u32"),
            ("f32", "1.5f32"),
            ("f64", "2e3f64"),
            ("f32", "3f32"),
            ("Option<u64>", "Some(30u64)"),
            ("Option<u64>", "30u64"),
            ("Vec<u8>", "[1u8, 2]"),
            ("Box<i8>", "-1i8"),
            ("Option<f32>", "Some(1.5f32)"),
            ("Vec<f64>", "[2f64, 1, 0.5]"),
        ] {
            let errors = numeric_errors(type_name, literal);
            assert!(
                errors.is_empty(),
                "{literal} is a valid {type_name}, got {errors:?}"
            );
        }

        for (type_name, literal, expected) in [
            (
                "u16",
                "5u8",
                "expected u16, got 5u8, which reads only as u8",
            ),
            (
                "u64",
                "5i32",
                "expected u64, got 5i32, which reads only as i32",
            ),
            (
                "usize",
                "5u32",
                "expected usize, got 5u32, which reads only as u32",
            ),
            (
                "NonZeroU16",
                "5u32",
                "expected NonZeroU16, got 5u32, which reads only as u32",
            ),
            (
                "f64",
                "1.5f32",
                "expected f64, got 1.5f32, which reads only as f32",
            ),
            (
                "f32",
                "5u8",
                "expected f32, got 5u8, which reads only as u8",
            ),
            (
                "Option<u16>",
                "Some(5u8)",
                "expected u16, got 5u8, which reads only as u8",
            ),
            (
                "Vec<u16>",
                "[1u16, 2u8]",
                "expected u16, got 2u8, which reads only as u8",
            ),
            // Behind a wrapper, a float field was settled by the literal's
            // kind alone, suffix or not.
            (
                "Option<f32>",
                "Some(1.5f64)",
                "expected f32, got 1.5f64, which reads only as f64",
            ),
            (
                "Option<f64>",
                "Some(5u8)",
                "expected f64, got 5u8, which reads only as u8",
            ),
            (
                "Vec<f32>",
                "[1.5f32, 2e3f64]",
                "expected f32, got 2e3f64, which reads only as f64",
            ),
            (
                "Box<f64>",
                "1.5f32",
                "expected f64, got 1.5f32, which reads only as f32",
            ),
        ] {
            let errors = numeric_errors(type_name, literal);
            assert!(
                errors.iter().any(|e| e.contains(expected)),
                "{literal} for {type_name} should report '{expected}', got {errors:?}"
            );
        }
    }

    /// What a value is comes from the parse tree, which keeps apart what
    /// `ron::Value` reads alike: a name `ron` only takes as a raw identifier, a
    /// `( )` with a space in it, and values with a name in front of them.
    #[test]
    fn test_value_of_the_wrong_kind_is_named_as_it_is_written() {
        for (declared, value, expected) in [
            ("u16", "r#a-b", "expected u16, got 'a-b'"),
            ("u16", "( )", "expected u16, got ()"),
            ("Vec<u8>", "( )", "expected Vec<u8>, got ()"),
            ("&str", "( )", "expected &str, got ()"),
            ("u16", "Foo(1)", "expected u16, got tuple"),
            ("u16", "[1]", "expected u16, got array"),
            ("u16", "Foo(a: 1)", "expected u16, got map/struct"),
            ("u16", "inff32", "expected u16, got float"),
        ] {
            assert_eq!(
                numeric_errors(declared, value),
                [format!("Type mismatch: {expected}")],
                "{value} for a {declared}"
            );
        }
    }

    /// serde widens an integer into a float field, but only a decimal one gets
    /// that far: `ron` parses a float's digits as a float, so `0x10` for an
    /// `f64` stops at the `x` ("Expected comma") and the document fails to
    /// load. It used to pass as the integer 16, at any depth.
    #[test]
    fn test_radix_integer_is_not_a_float() {
        for (type_name, literal) in [
            ("f64", "16"),
            ("f64", "-3"),
            ("f32", "1_000"),
            ("u8", "0x10"),
            ("i8", "-0b1"),
            ("u16", "0o7"),
            ("Vec<f64>", "[1, 2.5]"),
        ] {
            let errors = numeric_errors(type_name, literal);
            assert!(
                errors.is_empty(),
                "{literal} is a valid {type_name}, got {errors:?}"
            );
        }

        for (type_name, literal, expected) in [
            (
                "f64",
                "0x10",
                "expected f64, got 0x10, which reads only as an integer",
            ),
            (
                "f32",
                "-0o7",
                "expected f32, got -0o7, which reads only as an integer",
            ),
            (
                "f64",
                "+0b1",
                "expected f64, got +0b1, which reads only as an integer",
            ),
            // `f` is a hexadecimal digit, so this is no `f32` suffix either.
            (
                "f32",
                "0x1f32",
                "expected f32, got 0x1f32, which reads only as an integer",
            ),
            (
                "Option<f64>",
                "Some(0x10)",
                "expected f64, got 0x10, which reads only as an integer",
            ),
            (
                "Vec<f32>",
                "[1.5, 0b11]",
                "expected f32, got 0b11, which reads only as an integer",
            ),
        ] {
            let errors = numeric_errors(type_name, literal);
            assert!(
                errors.iter().any(|e| e.contains(expected)),
                "{literal} for {type_name} should report '{expected}', got {errors:?}"
            );
        }
    }

    /// `ron` reads a sign on any number, `inf` and `NaN` included. The grammar
    /// knew only a `-` on digits, so `-inf` and `+80` each parsed as an `ERROR`
    /// next to a value, and what they were written for went unchecked: `-inf`
    /// for a `u16`, which `ron` refuses, passed without a word.
    #[test]
    fn test_signed_number_is_checked_against_the_declared_type() {
        for (type_name, literal) in [
            ("u16", "+80"),
            ("u8", "+0x10"),
            ("u8", "+5u8"),
            ("f64", "-inf"),
            ("f64", "+inf"),
            ("f32", "-NaN"),
            ("f64", "+1.5"),
            ("Option<f64>", "Some(-inf)"),
            ("Vec<f64>", "[+NaN, -inf, +2]"),
        ] {
            let errors = numeric_errors(type_name, literal);
            assert!(
                errors.is_empty(),
                "{literal} is a valid {type_name}, got {errors:?}"
            );
        }

        for (type_name, literal, expected) in [
            ("u16", "-inf", "expected u16, got float"),
            ("u8", "+300", "300 is out of range for u8"),
            ("bool", "+1", "expected bool, got number"),
        ] {
            let errors = numeric_errors(type_name, literal);
            assert!(
                errors.iter().any(|e| e.contains(expected)),
                "{literal} for {type_name} should report '{expected}', got {errors:?}"
            );
        }
    }

    /// A char literal deserializes into a `char` and nothing else: `ron` refuses
    /// `'a'` for a string ("Expected string"), a number or a bool. It used to
    /// pass every check, so a config holding one looked clean in the editor and
    /// then failed to load.
    #[test]
    fn test_char_literal_is_only_a_char() {
        for (type_name, literal) in [
            ("char", "'a'"),
            ("Option<char>", "Some('a')"),
            ("Vec<char>", "['a', 'b']"),
        ] {
            let errors = numeric_errors(type_name, literal);
            assert!(
                errors.is_empty(),
                "{literal} is a valid {type_name}, got {errors:?}"
            );
        }

        for (type_name, literal, expected) in [
            ("String", "'a'", "expected String, got char"),
            ("u16", "'a'", "expected u16, got char"),
            ("f64", "'a'", "expected f64, got char"),
            ("bool", "'a'", "expected bool, got char"),
            ("PathBuf", "'a'", "expected PathBuf, got char"),
            ("Option<String>", "Some('a')", "expected String, got char"),
            ("Vec<u8>", "['a']", "got char"),
            ("char", r#""a""#, "expected char, got string"),
        ] {
            let errors = numeric_errors(type_name, literal);
            assert!(
                errors.iter().any(|m| m.contains(expected)),
                "{literal} for {type_name} should report {expected:?}, got {errors:?}"
            );
        }

        // A struct field is judged from the source text, not a parsed value.
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "Retry".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "attempts".to_string(),
                type_name: "u8".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        });
        let errors: Vec<String> =
            validate_ron_with_analyzer("Cfg(n: 'a')", None, &single_field_type("Retry"), &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| d.message)
                .collect();
        assert!(
            errors
                .iter()
                .any(|m| m.contains("expected Retry, got char")),
            "'a' for Retry should be reported, got {errors:?}"
        );
    }

    /// A byte literal, `b'a'`, is a `u8` to `ron` and nothing else: it refuses
    /// one for an `i8` ("Expected an 8-bit signed integer but found b'a'
    /// instead"), any wider integer, a float or a char. The grammar reads it
    /// as a char, and its value fit every integer and float, so each of those
    /// came back clean.
    #[test]
    fn test_byte_literal_is_only_a_u8() {
        for (type_name, literal) in [
            ("u8", "b'a'"),
            ("u8", r"b'\n'"),
            ("u8", r"b'\x41'"),
            ("NonZeroU8", "b'a'"),
            ("Option<u8>", "Some(b'a')"),
            ("Vec<u8>", "[b'a', b'b']"),
        ] {
            let errors = numeric_errors(type_name, literal);
            assert!(
                errors.is_empty(),
                "{literal} is a valid {type_name}, got {errors:?}"
            );
        }

        for (type_name, literal, expected) in [
            (
                "i8",
                "b'a'",
                "expected i8, got b'a', which reads only as u8",
            ),
            (
                "u16",
                "b'a'",
                "expected u16, got b'a', which reads only as u8",
            ),
            (
                "usize",
                "b'a'",
                "expected usize, got b'a', which reads only as u8",
            ),
            (
                "f32",
                "b'a'",
                "expected f32, got b'a', which reads only as u8",
            ),
            ("char", "b'a'", "expected char, got number"),
            ("Option<char>", "Some(b'a')", "expected char, got number"),
            ("Vec<u16>", "[1, b'a']", "expected u16, got b'a'"),
            (
                "HashMap<i32, String>",
                r#"{b'a': "x"}"#,
                "expected i32, got b'a'",
            ),
        ] {
            let errors = numeric_errors(type_name, literal);
            assert!(
                errors.iter().any(|m| m.contains(expected)),
                "{literal} for {type_name} should report {expected:?}, got {errors:?}"
            );
        }
    }

    /// An array, a map or a string written where a struct or an enum belongs
    /// names no type, and `ron` refuses each of them (`ExpectedNamedStructLike`
    /// / `ExpectedIdentifier`). Everything before the first `(` was taken for
    /// the name the value wrote, so the messages quoted a fragment of the
    /// value — `got [Server`, `unknown variant '"Empty"'` — and an array with
    /// no `(` in it was not reported at all.
    #[test]
    fn test_array_map_or_string_for_a_struct_or_enum_is_named_by_its_shape() {
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "Server".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "port".to_string(),
                type_name: "u16".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Shape".to_string(),
            kind: TypeKind::Enum(vec![
                EnumVariant {
                    name: "Empty".to_string(),
                    ..Default::default()
                },
                EnumVariant {
                    name: "Rect".to_string(),
                    fields: vec![FieldInfo {
                        name: "0".to_string(),
                        type_name: "u32".to_string(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            ]),
            ..Default::default()
        });
        let errors = |type_name: &str, value: &str| -> Vec<String> {
            validate_ron_with_analyzer(
                &format!("Cfg(n: {value})"),
                None,
                &single_field_type(type_name),
                &analyzer,
            )
            .into_iter()
            .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
            .map(|d| d.message)
            .collect()
        };

        for (type_name, value, expected) in [
            ("Server", "[1, 2]", "expected Server, got array"),
            ("Server", "[]", "expected Server, got array"),
            ("Server", "[Server(port: 1)]", "expected Server, got array"),
            (
                "Server",
                r#"{"a": Server(port: 1)}"#,
                "expected Server, got map",
            ),
            ("Server", r#""a(b""#, "expected Server, got string"),
            ("Shape", "[Empty]", "expected Shape, got array"),
            ("Shape", "[Rect(1)]", "expected Shape, got array"),
            ("Shape", r#""Empty""#, "expected Shape, got string"),
            ("Shape", r#""Rect(1)""#, "expected Shape, got string"),
            ("Shape", "{}", "expected Shape, got map"),
        ] {
            let found = errors(type_name, value);
            assert!(
                found.len() == 1 && found[0].contains(expected),
                "{value} for {type_name} should report only {expected:?}, got {found:?}"
            );
        }

        // What a value does name is still held to the declared type.
        for (type_name, value) in [
            ("Server", "Server(port: 1)"),
            ("Server", "(port: 1)"),
            ("Shape", "Empty"),
            ("Shape", "Rect(1)"),
        ] {
            let found = errors(type_name, value);
            assert!(
                found.is_empty(),
                "{value} is a valid {type_name}, got {found:?}"
            );
        }
        assert!(
            errors("Server", "Shape(port: 1)")
                .iter()
                .any(|m| m.contains("expected Server, got Shape")),
        );
        assert!(
            errors("Shape", "Circle")
                .iter()
                .any(|m| m.contains("Unknown variant 'Circle'")),
        );
    }

    /// RON writes a Rust tuple and a fixed-size array alike as a parenthesized
    /// tuple, and neither names a type the analyzer could have registered.
    /// Both used to be classified as user-defined types, so a field declared
    /// as one was resolved against the registered types, failed, and came back
    /// `unknown-type` — whatever value was written for it, which made every
    /// such field unusable on an otherwise correct file.
    #[test]
    fn test_tuple_and_array_fields_accept_the_values_ron_reads() {
        for (type_name, literal) in [
            ("(String, u16)", r#"("a", 2)"#),
            ("[u32; 3]", "(1, 2, 3)"),
            // The unit type takes the one value it has.
            ("()", "()"),
            // A composite is seen through to the types its positions declare,
            // wrappers and all.
            ("(Vec<u8>, HashMap<String, u8>)", r#"([1], {"a": 2})"#),
            // ...and a wrapper around one is seen through to the composite.
            ("Vec<(String, u16)>", r#"[("a", 1), ("b", 2)]"#),
            ("Option<(String, u16)>", r#"Some("a", 1)"#),
            ("Option<(String, u16)>", r#"("a", 1)"#),
            ("Option<(String, u16)>", "None"),
            ("Option<()>", "Some()"),
            ("Box<[u32; 2]>", "(1, 2)"),
            // The number of elements is only the compiler's to know.
            ("[u32; N * 2]", "(1, 2, 3)"),
            ("Option<[u32; N * 2]>", "Some(1, 2, 3)"),
            // A sequence type still takes the bracket spelling.
            ("Vec<u8>", "[1, 2]"),
        ] {
            let errors = numeric_errors(type_name, literal);
            assert!(
                errors.is_empty(),
                "{literal} is a valid {type_name}, got {errors:?}"
            );
        }
    }

    /// What a tuple or a fixed-size array field is checked *for* instead, now
    /// that it is no longer reported as an unknown type. Every one of these is
    /// a document `ron` refuses to deserialize, so letting it through means the
    /// config looks clean in the editor and then fails to load.
    #[test]
    fn test_tuple_and_array_field_mismatches_are_reported() {
        for (type_name, literal, expected) in [
            // Brackets are the sequence spelling, and `ron` refuses them for
            // a tuple and for a fixed-size array alike, however many elements
            // they hold — which is the one thing `ron::Value` cannot see, both
            // spellings reaching it as the same `Seq`.
            ("[u32; 3]", "[1, 2, 3]", "written as a tuple, not an array"),
            (
                "(String, u16)",
                r#"["a", 2]"#,
                "written as a tuple, not an array",
            ),
            // Nor does it take knowing how many there should be.
            ("[u32; N * 2]", "[1, 2]", "written as a tuple, not an array"),
            ("[u32; 300]", "[1, 2]", "written as a tuple, not an array"),
            ("[u32; N * 2]", r#"(1, "x")"#, "expected u32, got string"),
            ("[u32; N * 2]", "Pair(1, 2)", "not as Pair(..)"),
            // Arity is the type's to fix, not the value's.
            ("[u32; 3]", "(1, 2)", "expected 3 elements"),
            ("(String, u16)", r#"("a", 2, 3)"#, "expected 2 elements"),
            ("()", "(1, 2)", "expected 0 elements"),
            // `ron` reads a bare name into the same unit value as `()`, but
            // refuses it for the unit type ("Expected unit").
            ("()", "Unit", "expected (), got 'Unit'"),
            (
                "Option<()>",
                "Some(Nothing)",
                "Some holds (), written with nothing inside its parentheses",
            ),
            // Each position is checked against the type it declares.
            ("(String, u16)", "(1, 2)", "expected String, got number"),
            ("(String, u16)", r#"("a", 99999)"#, "out of range for u16"),
            ("[u32; 2]", r#"(1, "x")"#, "expected u32, got string"),
            // A value that is no kind of sequence is reported as what it is.
            ("(String, u16)", "5", "got number"),
            ("(String, u16)", r#""x""#, "got string"),
            ("(String, u16)", r#"(host: "h")"#, "got map/struct"),
            // A name makes it a tuple struct, which `ron` refuses at the name
            // however well the elements fit — and `ron::Value`, dropping the
            // name, used to let through whatever elements it held.
            (
                "(String, u16)",
                r#"Pair("a", 2)"#,
                "written as a tuple, without a name, not as Pair(..)",
            ),
            (
                "(String, u16)",
                "Pair(300, 4)",
                "written as a tuple, without a name, not as Pair(..)",
            ),
            ("[u32; 2]", "Pair()", "not as Pair(..)"),
            ("Vec<(String, u16)>", r#"[Pair("a", 1)]"#, "not as Pair(..)"),
            // A wrapper around a composite is seen through to it.
            (
                "Vec<(String, u16)>",
                r#"[("a", 1, 2)]"#,
                "expected 2 elements",
            ),
            (
                "Vec<(String, u16)>",
                r#"[["a", 1]]"#,
                "written as a tuple, not an array",
            ),
            ("Option<[u32; 2]>", "Some(1, 2, 3)", "expected 2 elements"),
            (
                "Option<[u32; 2]>",
                "Some((1, 2))",
                "Some is written with the values of [u32;2] directly in its parentheses",
            ),
            // The other way round: `ron` wants brackets for a `Vec`, and
            // refuses its elements in parentheses however well they fit.
            ("Vec<u8>", "(1, 2)", "written as an array, not a tuple"),
            (
                "Vec<Option<u8>>",
                "(Some(1), None)",
                "written as an array, not a tuple",
            ),
            ("Box<Vec<u8>>", "(1, 2)", "written as an array, not a tuple"),
        ] {
            let errors = numeric_errors(type_name, literal);
            assert!(
                errors.iter().any(|m| m.contains(expected)),
                "{literal} in {type_name} should report {expected:?}, got {errors:?}"
            );
            assert!(
                !errors.iter().any(|m| m.contains("Unknown type")),
                "{literal} in {type_name} is a std composite, not an unknown type: {errors:?}"
            );
        }
    }

    /// A set is written exactly like a `Vec` — brackets, and every element of
    /// the set's element type — and `ron` refuses it on the same terms. Sets
    /// used to be waved through whatever they held: `[70000]` for a
    /// `HashSet<u16>`, `["a"]` for a `BTreeSet<u8>` and the tuple spelling
    /// `(1, 2)` all passed, and then failed to load.
    #[test]
    fn test_set_is_checked_like_a_vec() {
        for (type_name, literal, expected) in [
            (
                "HashSet<u16>",
                "[1, 70000]",
                "70000 is out of range for u16",
            ),
            ("BTreeSet<u8>", r#"["a"]"#, "expected u8, got string"),
            (
                "std::collections::HashSet<String>",
                "[1]",
                "expected String, got number",
            ),
            ("HashSet<u8>", "(1, 2)", "written as an array, not a tuple"),
            ("BTreeSet<u8>", "(1, 2)", "written as an array, not a tuple"),
            ("Option<HashSet<u8>>", "Some([256])", "out of range for u8"),
            ("HashSet<u8, RandomState>", "[256]", "out of range for u8"),
            (
                "HashSet<(u8, bool)>",
                "[(1, 2)]",
                "expected bool, got number",
            ),
        ] {
            let errors = numeric_errors(type_name, literal);
            assert!(
                errors.iter().any(|m| m.contains(expected)),
                "{literal} in {type_name} should report {expected:?}, got {errors:?}"
            );
        }

        // What `ron` reads into a set raises nothing — duplicates included,
        // which the set simply folds together.
        for (type_name, literal) in [
            ("HashSet<u16>", "[]"),
            ("HashSet<u16>", "[1, 2, 1]"),
            ("BTreeSet<String>", r#"["a", r"b"]"#),
            ("HashSet<(u8, bool)>", "[(1, true)]"),
            // A hasher is no part of what is written.
            ("HashSet<u8, BuildHasherDefault<FxHasher>>", "[1, 2]"),
        ] {
            assert_eq!(
                numeric_errors(type_name, literal),
                Vec::<String>::new(),
                "{literal} in {type_name}"
            );
        }
    }

    /// A slice — which serde reads only through an owning pointer, `Box<[T]>`
    /// — is a sequence like a `Vec`, not a fixed-size array: `ron` wants
    /// `[1, 2]` and refuses `(1, 2)`. Its brackets used to have it taken for
    /// an array of unknown length, so the tuple spelling `ron` refuses passed
    /// and the elements of the one it reads were never looked at.
    #[test]
    fn test_boxed_slice_is_checked_like_a_vec() {
        for (type_name, literal, expected) in [
            ("Box<[u32]>", "(1, 2)", "written as an array, not a tuple"),
            ("Box<[u32]>", r#"[1, "a"]"#, "expected u32, got string"),
            ("Box<[u8]>", "[-1]", "-1 is out of range for u8"),
            (
                "Option<Box<[u16]>>",
                "Some([1, 70000])",
                "70000 is out of range for u16",
            ),
            // A slice of fixed-size arrays: the `;` is the element's.
            ("Box<[[u8; 2]]>", "[(1, 2, 3)]", "expected 2 elements"),
        ] {
            let errors = numeric_errors(type_name, literal);
            assert!(
                errors.iter().any(|m| m.contains(expected)),
                "{literal} in {type_name} should report {expected:?}, got {errors:?}"
            );
        }

        for (type_name, literal) in [
            ("Box<[u32]>", "[]"),
            ("Box<[u32]>", "[1, 2]"),
            ("Box<[String]>", r#"["a", r"b"]"#),
            ("Box<[[u8; 2]]>", "[(1, 2)]"),
        ] {
            assert_eq!(
                numeric_errors(type_name, literal),
                Vec::<String>::new(),
                "{literal} in {type_name}"
            );
        }

        // A slice of an enum is walked element by element, like a `Vec` of one.
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "Mode".to_string(),
            kind: TypeKind::Enum(vec![EnumVariant {
                name: "Fast".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        });
        let root = single_field_type("Box<[Mode]>");
        let errors: Vec<_> =
            validate_ron_with_analyzer("Cfg(n: [Fast, Slow])", None, &root, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| d.message)
                .collect();
        assert_eq!(errors.len(), 1, "Got: {errors:?}");
        assert!(
            errors[0].contains("Unknown variant 'Slow'"),
            "Got: {errors:?}"
        );
    }

    /// A set of a struct or enum is walked element by element, the way a `Vec`
    /// of one is, so a bad element is reported where it is written.
    #[test]
    fn test_set_of_custom_type_is_checked_per_element() {
        let mode = TypeInfo {
            name: "Mode".to_string(),
            kind: TypeKind::Enum(vec![EnumVariant {
                name: "Fast".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let root = single_field_type("HashSet<Mode>");
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(mode);

        let content = "Cfg(n: [\n    Fast,\n    Slow,\n])";
        let errors: Vec<_> = validate_ron_with_analyzer(content, None, &root, &analyzer)
            .into_iter()
            .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
            .collect();
        assert_eq!(errors.len(), 1, "Got: {errors:?}");
        assert!(
            errors[0].message.contains("Unknown variant 'Slow'"),
            "Got: {errors:?}"
        );
        assert_eq!(errors[0].range.start.line, 2, "Got: {errors:?}");

        let content = "Cfg(n: [Fast])";
        assert_eq!(
            validate_ron_with_analyzer(content, None, &root, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .count(),
            0
        );
    }

    /// A map or a struct written where something else belongs used to pass
    /// whenever the declared type's name began with a capital letter, which
    /// took in `String`, `Vec<T>`, the sets and `PathBuf` along with the
    /// structs it meant. `ron` refuses every one of these.
    #[test]
    fn test_map_is_only_accepted_where_a_map_or_struct_belongs() {
        for (type_name, literal) in [
            ("String", "{}"),
            ("String", r#"{"a": 1}"#),
            ("String", "(a: 1)"),
            ("Vec<String>", "{}"),
            ("Vec<String>", r#"{"a": "b"}"#),
            ("VecDeque<u8>", "{}"),
            ("HashSet<String>", "{}"),
            ("PathBuf", "{}"),
            ("NonZeroU32", "{}"),
            ("Option<Vec<u8>>", "Some({})"),
        ] {
            let errors = numeric_errors(type_name, literal);
            assert!(
                errors.iter().any(|m| m.contains("got map/struct")),
                "{literal} is not a valid {type_name}, got {errors:?}"
            );
        }

        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "Inner".to_string(),
            kind: TypeKind::Struct(Vec::new()),
            ..Default::default()
        });
        for (type_name, literal) in [
            ("HashMap<String, u8>", r#"{"a": 1}"#),
            ("BTreeMap<String, u8>", "{}"),
            ("Option<HashMap<String, u8>>", "Some({})"),
            ("Duration", "(secs: 0, nanos: 0)"),
            ("Inner", "()"),
            ("Inner", "Inner()"),
        ] {
            let content = format!("Cfg(n: {literal})");
            let errors: Vec<_> = validate_ron_with_analyzer(
                &content,
                None,
                &single_field_type(type_name),
                &analyzer,
            )
            .into_iter()
            .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
            .map(|d| d.message)
            .collect();
            assert!(
                errors.is_empty(),
                "{literal} is a valid {type_name}, got {errors:?}"
            );
        }
    }

    /// A standard-library type the analyzer could never have registered —
    /// because it is not defined in the workspace the analyzer reads — used to
    /// be classified as user-defined, resolved against the registered types,
    /// and reported `unknown-type` on whatever value was written for it. Every
    /// one of the documents below is one `ron` deserializes, and every one of
    /// them came back broken.
    #[test]
    fn test_std_type_fields_accept_the_values_ron_reads() {
        for (type_name, literal) in [
            // Written as a string.
            ("PathBuf", r#""/var/log/app.log""#),
            ("std::path::PathBuf", r#""/etc/app""#),
            ("SocketAddr", r#""127.0.0.1:8080""#),
            ("IpAddr", r#""10.0.0.1""#),
            ("Ipv6Addr", r#""::1""#),
            // Written as an integer.
            ("NonZeroU32", "4"),
            ("NonZeroI32", "-4"),
            // Written as the struct serde gives it.
            ("Duration", "(secs: 30, nanos: 0)"),
            // The generics that were missing from the wrapper list.
            ("VecDeque<String>", r#"["a", "b"]"#),
            ("LinkedList<u8>", "[1, 2]"),
            ("BinaryHeap<u8>", "[1, 2]"),
            ("Cow<'static, str>", r#""prod""#),
            ("Mutex<u8>", "1"),
            ("NonZero<u32>", "4"),
            // The newtypes serde reads from the bare value they wrap.
            ("Wrapping<u8>", "255"),
            ("std::num::Wrapping<u32>", "1"),
            ("Reverse<u16>", "2"),
            ("Saturating<i8>", "-128"),
            ("Option<Wrapping<u8>>", "Some(1)"),
            // A lifetime is not part of what the document writes.
            ("&'a str", r#""prod""#),
            // ... and each of them through a wrapper, in a sequence, or in a
            // position of a composite.
            ("Option<PathBuf>", r#"Some("/run/app.pid")"#),
            ("Option<PathBuf>", "None"),
            ("Vec<PathBuf>", r#"["/usr/share", "/opt"]"#),
            ("Vec<Duration>", "[(secs: 1, nanos: 0)]"),
            ("HashMap<String, PathBuf>", r#"{"log": "/var/log"}"#),
            ("(PathBuf, NonZeroU32)", r#"("/etc", 1)"#),
            ("Box<SocketAddr>", r#""0.0.0.0:0""#),
        ] {
            let errors = numeric_errors(type_name, literal);
            assert!(
                errors.is_empty(),
                "{literal} is a valid {type_name}, got {errors:?}"
            );
        }
    }

    /// serde writes an `OsString` as an enum naming the platform it holds the
    /// units of, not as a string: `ron` refuses `"a"` for one. The server had
    /// it the other way round, on the string `ron` refuses and on the variant
    /// it reads alike.
    #[cfg(unix)]
    #[test]
    fn test_os_string_is_checked_as_the_enum_serde_writes() {
        for (type_name, literal) in [
            ("OsString", "Unix([104, 105])"),
            ("std::ffi::OsString", "Unix([])"),
            ("Option<OsString>", "Some(Unix([104]))"),
            ("Option<OsString>", "Unix([104])"),
            ("Box<OsStr>", "Unix([104])"),
            ("Vec<OsString>", "[Unix([104]), Unix([])]"),
            // Its `FromStr` still takes any string.
            ("Secret<OsString>", r#"Plaintext("hi")"#),
        ] {
            assert_eq!(
                numeric_errors(type_name, literal),
                Vec::<String>::new(),
                "{literal} in {type_name}"
            );
        }

        for (type_name, literal, expected) in [
            ("OsString", r#""hi""#, "expected OsString, got string"),
            ("Box<OsStr>", r#""hi""#, "expected OsString, got string"),
            (
                "Vec<OsString>",
                r#"["hi"]"#,
                "expected OsString, got string",
            ),
            ("OsString", "Windows([104])", "Unknown variant 'Windows'"),
            ("OsString", "Unix([256])", "256 is out of range for u8"),
            ("OsString", r#"Unix("hi")"#, "expected Vec<u8>, got string"),
        ] {
            let errors = numeric_errors(type_name, literal);
            assert!(
                errors.len() == 1 && errors[0].contains(expected),
                "{literal} in {type_name} should report {expected:?}, got {errors:?}"
            );
        }
    }

    /// What a standard-library field is checked *for* instead, now that it is
    /// no longer reported as an unknown type. Every one of these is a document
    /// `ron` refuses, so letting it through means the config looks clean in the
    /// editor and then fails to load.
    #[test]
    fn test_std_type_field_mismatches_are_reported() {
        for (type_name, literal, expected) in [
            ("PathBuf", "7", "expected PathBuf, got number"),
            ("PathBuf", "true", "expected PathBuf, got bool"),
            ("PathBuf", "[1]", "expected PathBuf, got array"),
            ("SocketAddr", "true", "expected SocketAddr, got bool"),
            ("Duration", r#""30s""#, "expected Duration, got string"),
            // `ron` refuses a zero for an unsigned `NonZero` outright, and the
            // range is what says so.
            ("NonZeroU32", "0", "0 is out of range for NonZeroU32"),
            ("NonZeroU8", "300", "300 is out of range for NonZeroU8"),
            ("NonZeroU32", r#""4""#, "expected NonZeroU32, got string"),
            ("NonZero<u32>", "0", "0 is out of range for NonZero<u32>"),
            // A sequence wrapper is checked element by element, like a `Vec`.
            ("VecDeque<String>", "[1]", "expected String, got number"),
            ("VecDeque<String>", r#""a""#, "expected VecDeque<String>"),
            // ... and so is a std type inside one.
            ("Vec<PathBuf>", "[1]", "expected PathBuf, got number"),
            ("Option<PathBuf>", "Some(7)", "expected PathBuf, got number"),
            ("(PathBuf, u16)", "(1, 2)", "expected PathBuf, got number"),
            // `Wrapping` and `Reverse` hold their value to the wrapped type,
            // and are never written with their own name in front of it.
            ("Wrapping<u8>", "256", "256 is out of range for u8"),
            ("Reverse<u16>", r#""2""#, "expected u16, got string"),
            ("Saturating<u8>", "300", "300 is out of range for u8"),
        ] {
            let errors = numeric_errors(type_name, literal);
            assert!(
                errors.iter().any(|m| m.contains(expected)),
                "{literal} in {type_name} should report {expected:?}, got {errors:?}"
            );
            assert!(
                !errors.iter().any(|m| m.contains("Unknown type")),
                "{literal} in {type_name} is a std type, not an unknown one: {errors:?}"
            );
        }
    }

    /// A `Duration` or `SystemTime` is written as the struct serde gives it,
    /// and its fields used to go unchecked: any parenthesized value passed, so
    /// a document missing `nanos` looked clean and then failed to load. Every
    /// document refused below is one `ron` refuses for the real type.
    #[test]
    fn test_std_record_fields_are_held_to_the_real_type() {
        for (type_name, literal) in [
            ("Duration", "(secs: 5, nanos: 0)"),
            ("Duration", "Duration(secs: 5, nanos: 0)"),
            ("Duration", "(nanos: 1, secs: 2)"),
            ("std::time::Duration", "(secs: 5, nanos: 0)"),
            ("SystemTime", "(secs_since_epoch: 5, nanos_since_epoch: 0)"),
            ("Option<Duration>", "Some(secs: 1, nanos: 0)"),
            ("Option<Duration>", "(secs: 1, nanos: 0)"),
            (
                "Vec<Duration>",
                "[(secs: 1, nanos: 0), (secs: 2, nanos: 3)]",
            ),
        ] {
            let errors = numeric_errors(type_name, literal);
            assert!(
                errors.is_empty(),
                "{literal} is a valid {type_name}, got {errors:?}"
            );
        }

        for (type_name, literal, expected) in [
            ("Duration", "(secs: 5)", "Required fields: nanos"),
            ("Duration", "()", "Required fields: secs, nanos"),
            (
                "Duration",
                "(secs: 5, nano: 0)",
                "Unknown field 'nano' (did you mean 'nanos'?)",
            ),
            (
                "Duration",
                r#"(secs: "5", nanos: 0)"#,
                "expected u64, got string",
            ),
            (
                "Duration",
                "(secs: -1, nanos: 0)",
                "-1 is out of range for u64",
            ),
            (
                "Duration",
                "(secs: 1.5, nanos: 0)",
                "expected u64, got float",
            ),
            (
                "Duration",
                r#"{"secs": 5, "nanos": 0}"#,
                "expected Duration, got map",
            ),
            (
                "Duration",
                "Timeout(secs: 5, nanos: 0)",
                "unknown type 'Timeout'",
            ),
            (
                "SystemTime",
                "(secs: 5, nanos: 0)",
                "Required fields: secs_since_epoch, nanos_since_epoch",
            ),
            // Wherever the record sits.
            (
                "Option<Duration>",
                "Some(secs: 1)",
                "Required fields: nanos",
            ),
            (
                "Option<Duration>",
                "Some((secs: 1, nanos: 0))",
                "Some is written with the fields of Duration directly in its parentheses",
            ),
            (
                "Vec<Duration>",
                "[(secs: 1, nanos: 0), (secs: 2)]",
                "Required fields: nanos",
            ),
        ] {
            let errors = numeric_errors(type_name, literal);
            assert!(
                errors.iter().any(|m| m.contains(expected)),
                "{literal} in {type_name} should report {expected:?}, got {errors:?}"
            );
        }

        // A workspace enum that happens to be called `Duration` is judged by
        // its own variants, not by std's record, even where a struct variant
        // is written in the record's shape.
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "Duration".to_string(),
            kind: TypeKind::Enum(vec![EnumVariant {
                name: "Long".to_string(),
                fields: vec![FieldInfo {
                    name: "secs".to_string(),
                    type_name: "u64".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            }]),
            ..Default::default()
        });
        let errors: Vec<_> = validate_ron_with_analyzer(
            "Cfg(n: Long(secs: 5))",
            None,
            &single_field_type("Duration"),
            &analyzer,
        )
        .into_iter()
        .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
        .map(|d| d.message)
        .collect();
        assert!(
            errors.is_empty(),
            "Long is a Duration variant, got {errors:?}"
        );
    }

    /// An address is a string `ron` reads through the type's `FromStr`, so a
    /// string that doesn't parse fails to load ("invalid IP address syntax").
    /// It used to pass as any string would, and the config looked clean.
    #[test]
    fn test_address_string_is_held_to_the_types_syntax() {
        for (type_name, literal) in [
            ("IpAddr", r#""127.0.0.1""#),
            ("IpAddr", r#""::1""#),
            ("Ipv4Addr", r#"r"10.0.0.1""#),
            // The escape is read before the address is.
            ("Ipv4Addr", r#""\u{31}0.0.0.1""#),
            ("Ipv6Addr", r#""fe80::1""#),
            ("SocketAddr", r#""[::1]:80""#),
            ("SocketAddrV4", r#""127.0.0.1:80""#),
            ("SocketAddrV6", r#""[::1]:80""#),
            ("std::net::IpAddr", r#""10.0.0.1""#),
            // A string that only looks like an address is still a string.
            ("String", r#""nope""#),
            ("PathBuf", r#""127.0.0.1:80""#),
        ] {
            let errors = numeric_errors(type_name, literal);
            assert!(
                errors.is_empty(),
                "{literal} is a valid {type_name}, got {errors:?}"
            );
        }

        for (type_name, literal, expected) in [
            ("IpAddr", r#""nope""#, r#""nope" is not a valid IpAddr"#),
            ("IpAddr", r#""127.0.0.1:80""#, "not a valid IpAddr"),
            ("IpAddr", r#"" 127.0.0.1""#, "not a valid IpAddr"),
            ("Ipv4Addr", r#""::1""#, "not a valid Ipv4Addr"),
            ("Ipv6Addr", r#""127.0.0.1""#, "not a valid Ipv6Addr"),
            ("SocketAddr", r#""127.0.0.1""#, "not a valid SocketAddr"),
            ("SocketAddrV4", r#""[::1]:80""#, "not a valid SocketAddrV4"),
            (
                "SocketAddrV6",
                r#""127.0.0.1:80""#,
                "not a valid SocketAddrV6",
            ),
            ("std::net::IpAddr", r#""nope""#, "not a valid IpAddr"),
            // Wherever the address sits.
            ("Option<IpAddr>", r#"Some("nope")"#, "not a valid IpAddr"),
            (
                "Vec<SocketAddr>",
                r#"["[::1]:80", "nope"]"#,
                "not a valid SocketAddr",
            ),
            (
                "HashMap<IpAddr, u8>",
                r#"{"nope": 1}"#,
                "not a valid IpAddr",
            ),
            ("Box<Ipv4Addr>", r#""nope""#, "not a valid Ipv4Addr"),
        ] {
            let errors = numeric_errors(type_name, literal);
            assert!(
                errors.iter().any(|m| m.contains(expected)),
                "{literal} in {type_name} should report {expected:?}, got {errors:?}"
            );
        }
    }

    /// A type the build script really did forget is still reported — the
    /// standard-library table must not become a blanket excuse for an
    /// unresolvable name.
    #[test]
    fn test_unregistered_custom_type_is_still_unknown() {
        for (type_name, literal) in [
            ("Ghost", "Ghost(a: 1)"),
            ("Option<Ghost>", "Some(Ghost(a: 1))"),
            ("Vec<Ghost>", "[Ghost(a: 1)]"),
            // A name that merely resembles a std one is nobody's.
            ("Durations", "Durations(a: 1)"),
            ("MyPathBuf", r#""/etc""#),
        ] {
            let errors = numeric_errors(type_name, literal);
            assert!(
                errors.iter().any(|m| m.contains("nknown type")),
                "{type_name} is not registered and not std, got {errors:?}"
            );
        }
    }

    /// The standard-library table must not shadow a type the workspace
    /// actually defines: a configuration crate with a `Duration` of its own
    /// gets its own definition validated, fields and all.
    #[test]
    fn test_a_workspace_type_wins_over_the_std_table() {
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "crate::config::Duration".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "millis".to_string(),
                type_name: "u64".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        });
        let type_info = single_field_type("Duration");

        let errors = |literal: &str| -> Vec<String> {
            let content = format!("Cfg(n: {literal})");
            validate_ron_with_analyzer(&content, None, &type_info, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| d.message)
                .collect()
        };

        // Its own spelling is accepted...
        assert!(
            errors("Duration(millis: 5)").is_empty(),
            "got {:?}",
            errors("Duration(millis: 5)")
        );
        // ... its own fields are checked, rather than being waved through as
        // serde's `Duration` record would be ...
        assert!(
            errors("Duration(secs: 5)")
                .iter()
                .any(|m| m.contains("Unknown field 'secs'")),
            "got {:?}",
            errors("Duration(secs: 5)")
        );
        // ... and so is their type.
        assert!(
            errors(r#"Duration(millis: "5")"#)
                .iter()
                .any(|m| m.contains("expected u64, got string")),
            "got {:?}",
            errors(r#"Duration(millis: "5")"#)
        );
    }

    /// A struct that borrows from the document (`struct Extra<'a> { name: &'a
    /// str }`) is declared with nothing but a lifetime between its brackets.
    /// Dropping the lifetime used to leave `Extra<>` behind, which resolved to
    /// nothing: every such field was an `unknown-type` and its value never
    /// checked.
    #[test]
    fn test_a_struct_declared_with_only_a_lifetime_is_resolved() {
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "crate::config::Extra".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "name".to_string(),
                type_name: "& 'a str".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        });

        for type_name in ["Extra < 'a >", "Option<Extra<'a>>", "Vec<Extra<'a>>"] {
            let type_info = single_field_type(type_name);
            let errors = |literal: &str| -> Vec<String> {
                let content = format!("Cfg(n: {literal})");
                validate_ron_with_analyzer(&content, None, &type_info, &analyzer)
                    .into_iter()
                    .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                    .map(|d| d.message)
                    .collect()
            };
            let (good, bad) = match type_name {
                "Vec<Extra<'a>>" => (r#"[(name: "x")]"#, "[(name: 1)]"),
                "Option<Extra<'a>>" => (r#"Some(name: "x")"#, "Some(name: 1)"),
                _ => (r#"Extra(name: "x")"#, "(name: 1)"),
            };

            assert!(
                errors(good).is_empty(),
                "{type_name}: got {:?}",
                errors(good)
            );
            assert_eq!(
                errors(bad),
                vec!["Type mismatch: expected &str, got number"],
                "{type_name}"
            );
        }
    }

    /// A struct nested inside a tuple is reached through the positional walk
    /// and validated like any other value, rather than being skipped along
    /// with the tuple around it.
    #[test]
    fn test_struct_inside_a_tuple_is_validated() {
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "Endpoint".to_string(),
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
            ]),
            ..Default::default()
        });
        let type_info = single_field_type("(String, Endpoint)");

        let errors = |literal: &str| -> Vec<String> {
            validate_ron_with_analyzer(&format!("Cfg(n: {literal})"), None, &type_info, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| d.message)
                .collect()
        };

        assert!(
            errors(r#"("t", Endpoint(host: "h", port: 1))"#).is_empty(),
            "a complete value is accepted: {:?}",
            errors(r#"("t", Endpoint(host: "h", port: 1))"#)
        );
        assert!(
            errors(r#"("t", Endpoint(host: "h"))"#)
                .iter()
                .any(|m| m.contains("port")),
            "the nested struct's missing field is reported: {:?}",
            errors(r#"("t", Endpoint(host: "h"))"#)
        );
        assert!(
            errors(r#"("t", Endpoint(host: "h", port: 1, bogus: 2))"#)
                .iter()
                .any(|m| m.contains("bogus")),
            "the nested struct's unknown field is reported"
        );
        assert!(
            errors(r#"("t", Ghost(host: "h", port: 1))"#)
                .iter()
                .any(|m| m.contains("Ghost")),
            "a value naming a type nothing registered is still reported: {:?}",
            errors(r#"("t", Ghost(host: "h", port: 1))"#)
        );
    }

    /// An integer literal the field's type cannot hold makes `ron` refuse the
    /// whole document with "Integer is out of bounds". Letting it through means
    /// the config looks clean in the editor and then fails to load, which is
    /// the one thing this diagnostic exists to prevent.
    #[test]
    fn test_integer_literal_out_of_range_is_reported() {
        for (type_name, literal) in [
            ("u16", "-1"),
            ("u16", "99999"),
            ("u8", "256"),
            ("u32", "-1"),
            ("usize", "-5"),
            ("i8", "128"),
            ("i8", "-129"),
            ("i16", "32768"),
            ("i32", "2147483648"),
            // A `u128` is as unsigned as a `u8`: `ron` refuses a negative one,
            // and a zero for the `NonZero` spelling of it.
            ("u128", "-1"),
            ("NonZeroU128", "0"),
            ("i128", "170141183460469231731687303715884105728"),
            // Past even the 128-bit range, where `ron` reads the literal as a
            // float: still an integer out of range, not a float.
            ("u128", "340282366920938463463374607431768211456"),
            ("i128", "-170141183460469231731687303715884105729"),
            ("u64", "99999999999999999999999999999999999999999"),
            (
                "u8",
                "1_000_000_000_000_000_000_000_000_000_000_000_000_000",
            ),
        ] {
            let errors = numeric_errors(type_name, literal);
            assert!(
                errors.iter().any(|m| m.contains(literal)
                    && m.contains("out of range")
                    && m.contains(type_name)),
                "{literal} should be out of range for {type_name}, got {errors:?}"
            );
        }

        // Nor is it a float where no number belongs.
        let errors = numeric_errors("String", "340282366920938463463374607431768211456");
        assert!(
            errors
                .iter()
                .any(|m| m.contains("expected String, got number")),
            "a long integer for a String is a number, got {errors:?}"
        );
    }

    /// The boundary values themselves, and anything inside them, deserialize
    /// fine and must not be reported.
    #[test]
    fn test_integer_literal_in_range_is_accepted() {
        for (type_name, literal) in [
            ("u8", "0"),
            ("u8", "255"),
            ("u16", "65535"),
            ("u32", "4294967295"),
            ("u64", "18446744073709551615"),
            ("i8", "-128"),
            ("i8", "127"),
            ("i16", "-32768"),
            ("i32", "2147483647"),
            ("i64", "-9223372036854775808"),
            ("i128", "18446744073709551615"),
            ("u128", "18446744073709551615"),
            // Past the 64-bit range, where only the 128-bit types reach. These
            // are integers like any other and must not be read as floats.
            ("u128", "18446744073709551616"),
            ("u128", "340282366920938463463374607431768211455"),
            ("i128", "-9223372036854775809"),
            ("i128", "-170141183460469231731687303715884105728"),
            ("i128", "170141183460469231731687303715884105727"),
        ] {
            let errors = numeric_errors(type_name, literal);
            assert!(
                errors.is_empty(),
                "{literal} is in range for {type_name}, got {errors:?}"
            );
        }
    }

    /// serde widens an integer literal into a float field, so `ratio: 1` for an
    /// `f64` is a perfectly good document. Reporting it put a red squiggle on
    /// config that loads without complaint.
    #[test]
    fn test_integer_literal_accepted_for_float_field() {
        for (type_name, literal) in [
            ("f32", "0"),
            ("f32", "1"),
            ("f64", "1"),
            ("f64", "-3"),
            ("f64", "1.5"),
            ("f64", "340282366920938463463374607431768211456"),
        ] {
            let errors = numeric_errors(type_name, literal);
            assert!(
                errors.is_empty(),
                "{literal} is valid for {type_name}, got {errors:?}"
            );
        }
    }

    /// A float literal in an integer field is still wrong — `ron` will not
    /// truncate it — and a number in a field that isn't numeric at all is still
    /// wrong too.
    #[test]
    fn test_float_literal_rejected_for_integer_field() {
        let errors = numeric_errors("u16", "1.5");
        assert!(
            errors.iter().any(|m| m.contains("expected u16, got float")),
            "got {errors:?}"
        );

        // Written without a digit before the point, a float is still one:
        // the grammar alone read `.5` as the integer `5`, which a `u16` holds.
        for literal in [".5", "-.5", "+.5", ".5e3", "Some(.5)"] {
            let errors = numeric_errors("Option<u16>", literal);
            assert!(
                errors.iter().any(|m| m.contains("expected u16, got float")),
                "{literal}: got {errors:?}"
            );
        }
        for (type_name, literal) in [
            ("f64", ".5"),
            ("f32", "-.25e-3"),
            ("Option<f64>", "Some(+.5)"),
        ] {
            let errors = numeric_errors(type_name, literal);
            assert!(
                errors.is_empty(),
                "{literal} is valid for {type_name}, got {errors:?}"
            );
        }

        let errors = numeric_errors("String", "1");
        assert!(
            errors
                .iter()
                .any(|m| m.contains("expected String, got number")),
            "got {errors:?}"
        );
    }

    /// The range check has to reach through the generic wrappers, since that is
    /// where the integer actually lands.
    #[test]
    fn test_integer_range_checked_through_wrappers() {
        for (type_name, literal) in [
            ("Option<u8>", "Some(300)"),
            ("Option<u8>", "300"),
            ("Box<u8>", "300"),
            ("Vec<u8>", "[1, 300]"),
        ] {
            let errors = numeric_errors(type_name, literal);
            assert!(
                errors
                    .iter()
                    .any(|m| m.contains("300") && m.contains("out of range") && m.contains("u8")),
                "{literal} should be out of range for {type_name}, got {errors:?}"
            );
        }

        // `None` and in-range payloads stay clean.
        for (type_name, literal) in [
            ("Option<u8>", "None"),
            ("Option<u8>", "Some(200)"),
            ("Box<u8>", "200"),
            ("Vec<u8>", "[1, 200]"),
        ] {
            let errors = numeric_errors(type_name, literal);
            assert!(
                errors.is_empty(),
                "{literal} is valid for {type_name}, got {errors:?}"
            );
        }
    }

    /// An `Option` of a custom type written as the bare value it holds, which
    /// `ron` reads under `implicit_some`. The value belongs to the inner type
    /// and has to be checked against it, not against the `Option` around it:
    /// read as the wrapper's, `ron` parses a unit variant such as `Fast` into
    /// `()` and the check reported `expected Mode, got ()`.
    #[test]
    fn test_bare_value_for_option_of_custom_type() {
        let errors_for = |type_name: &str, literal: &str| -> Vec<String> {
            let mut analyzer = RustAnalyzer::new();
            analyzer.add_type(TypeInfo {
                name: "Retry".to_string(),
                kind: TypeKind::Struct(vec![FieldInfo {
                    name: "attempts".to_string(),
                    type_name: "u8".to_string(),
                    ..Default::default()
                }]),
                ..Default::default()
            });
            analyzer.add_type(TypeInfo {
                name: "Mode".to_string(),
                kind: TypeKind::Enum(vec![EnumVariant {
                    name: "Fast".to_string(),
                    ..Default::default()
                }]),
                ..Default::default()
            });
            let config = single_field_type(type_name);
            validate_ron_with_analyzer(&format!("Cfg(n: {literal})"), None, &config, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| d.message)
                .collect()
        };

        for (type_name, literal) in [
            ("Option<Mode>", "Fast"),
            ("Option<Mode>", "Some(Fast)"),
            ("Option<Mode>", "None"),
            ("Option<Retry>", "Retry(attempts: 3)"),
            ("Option<Retry>", "(attempts: 3)"),
            ("Option<Retry>", "Some(attempts: 3)"),
        ] {
            let errors = errors_for(type_name, literal);
            assert!(
                errors.is_empty(),
                "{literal} is valid for {type_name}, got {errors:?}"
            );
        }

        // The bare value is still checked against the inner type.
        for (type_name, literal, expected) in [
            ("Option<Mode>", "Slow", "Slow"),
            ("Option<Retry>", "(attempts: 300)", "out of range"),
            ("Option<Retry>", "Some(attempts: 300)", "out of range"),
        ] {
            let errors = errors_for(type_name, literal);
            assert!(
                errors.iter().any(|m| m.contains(expected)),
                "{literal} for {type_name} should report {expected:?}, got {errors:?}"
            );
        }
    }

    /// A value whose declared type bottoms out in primitives is settled from
    /// the parse tree alone, which is only ever allowed to *skip* a check that
    /// would have found nothing. These are the spellings the tree looks right
    /// at a glance and is wrong about, so each has to come back reported
    /// exactly as it would be if nothing were skipped.
    #[test]
    fn test_tree_shortcut_does_not_swallow_wrapper_mismatches() {
        for (type_name, literal, expected) in [
            // A wrapper the tree can see through still gets its contents
            // checked, element by element and layer by layer.
            ("Vec<String>", r#"["a", 1]"#, "expected String, got"),
            ("Vec<u16>", r#"[1, "x"]"#, "expected u16, got string"),
            ("Option<String>", "Some(1)", "expected String, got"),
            ("Option<bool>", "Some(\"x\")", "expected bool, got string"),
            ("Box<u8>", "\"x\"", "expected u8, got string"),
            ("Vec<Vec<u8>>", "[[1], [300]]", "out of range for u8"),
            // A non-array written for a `Vec` is not an array of anything.
            ("Vec<String>", "5", "expected Vec<String>, got"),
            // `None` is the one spelling with nothing inside it to look at,
            // and it only fits an `Option`.
            ("Vec<String>", "None", "expected Vec<String>, got"),
            ("u8", "None", "expected u8, got None"),
        ] {
            let errors = numeric_errors(type_name, literal);
            assert!(
                errors.iter().any(|m| m.contains(expected)),
                "{literal} in {type_name} should report {expected:?}, got {errors:?}"
            );
        }
    }

    /// The analyzer resolves the type a wrapper wraps, and a wrapper around
    /// one it has never heard of is the build script missing a source file —
    /// which has to be reported however the document spells the wrapper,
    /// including the spellings that carry no value to look at.
    #[test]
    fn test_unknown_wrapped_type_reported_for_every_spelling() {
        for (type_name, literal) in [
            ("Option<Ghost>", "None"),
            ("Option<Ghost>", "Some(Ghost())"),
            ("Vec<Ghost>", "[]"),
            ("Vec<Ghost>", "[Ghost()]"),
            ("Box<Ghost>", "Ghost()"),
        ] {
            let errors = numeric_errors(type_name, literal);
            assert!(
                errors.iter().any(|m| m.contains("Unknown type 'Ghost'")),
                "{literal} in {type_name} should report the unregistered type, got {errors:?}"
            );
        }
    }

    /// `Some(..)` and `None` are an `Option`'s spellings and no other
    /// wrapper's: a `Box` is written as the bare value it holds, and `ron`
    /// refuses `Some(..)` and `None` for one ("Expected struct `Retry` but
    /// found `Some`"). Written where a struct belongs, either is reported as
    /// what was written, the way it is for a primitive, and not as an unknown
    /// type of that name: nobody misspelled a type called `None`.
    #[test]
    fn test_some_and_none_belong_to_option_alone() {
        let errors_for = |type_name: &str, literal: &str| -> Vec<String> {
            let mut analyzer = RustAnalyzer::new();
            analyzer.add_type(TypeInfo {
                name: "Retry".to_string(),
                kind: TypeKind::Struct(vec![FieldInfo {
                    name: "attempts".to_string(),
                    type_name: "u8".to_string(),
                    ..Default::default()
                }]),
                ..Default::default()
            });
            analyzer.add_type(TypeInfo {
                name: "Mode".to_string(),
                kind: TypeKind::Enum(vec![EnumVariant {
                    name: "Fast".to_string(),
                    ..Default::default()
                }]),
                ..Default::default()
            });
            let config = single_field_type(type_name);
            validate_ron_with_analyzer(&format!("Cfg(n: {literal})"), None, &config, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| d.message)
                .collect()
        };

        for (type_name, literal, expected) in [
            (
                "Box<Retry>",
                "Some(attempts: 3)",
                "expected Retry, got Some(...)",
            ),
            (
                "Box<Retry>",
                "Some((attempts: 3))",
                "expected Retry, got Some(...)",
            ),
            (
                "Box<Retry>",
                "Some(Retry(attempts: 3))",
                "expected Retry, got Some(...)",
            ),
            ("Box<Retry>", "None", "expected Retry, got None"),
            ("Retry", "None", "expected Retry, got None"),
            (
                "Retry",
                "Some(attempts: 3)",
                "expected Retry, got Some(...)",
            ),
            (
                "Vec<Retry>",
                "[Some(attempts: 3)]",
                "expected Retry, got Some(...)",
            ),
            ("Vec<Retry>", "[None]", "expected Retry, got None"),
            ("Arc<u8>", "Some(3)", "expected u8, got Some(...)"),
            ("Box<u8>", "None", "expected u8, got None"),
            ("Box<Mode>", "Some(Fast)", "Unknown variant 'Some'"),
        ] {
            let errors = errors_for(type_name, literal);
            assert!(
                errors.len() == 1 && errors[0].contains(expected),
                "{literal} in {type_name} should report only {expected:?}, got {errors:?}"
            );
        }

        // Through an `Option`, and through a `Box` around one, both spellings
        // still fit.
        for (type_name, literal) in [
            ("Option<Retry>", "Some(attempts: 3)"),
            ("Option<Retry>", "None"),
            ("Box<Option<Retry>>", "Some(attempts: 3)"),
            ("Box<Option<Retry>>", "None"),
            ("Box<Retry>", "(attempts: 3)"),
            ("Box<Mode>", "Fast"),
        ] {
            let errors = errors_for(type_name, literal);
            assert!(
                errors.is_empty(),
                "{literal} is valid for {type_name}, got {errors:?}"
            );
        }
        // Any other name nothing defines is still the misspelled or missing
        // type it reads as.
        assert_eq!(
            errors_for("Box<Retry>", "Bogus(attempts: 3)"),
            vec!["Type mismatch: unknown type 'Bogus'".to_string()]
        );
    }

    /// What an explicit `Some(..)` wraps is checked against the type the
    /// `Option` declares, the same way a `Vec`'s elements are: against the
    /// inner type, and reported where the offending value is written rather
    /// than at the wrapper around it.
    #[test]
    fn test_some_payload_checked_against_the_inner_type() {
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "Retry".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "attempts".to_string(),
                type_name: "u8".to_string(),
                has_default: true,
                ..Default::default()
            }]),
            ..Default::default()
        });
        let config = single_field_type("Option<Retry>");

        // A value where the wrapped struct's fields belong — which
        // `unwrap_variant_newtypes` has written straight in the `Some` — is a
        // mismatch, pointed at the value itself.
        let content = "Cfg(n: Some(42))";
        let errors: Vec<_> = validate_ron_with_analyzer(content, None, &config, &analyzer)
            .into_iter()
            .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
            .collect();
        assert_eq!(errors.len(), 1, "got {errors:?}");
        assert_eq!(
            errors[0].message,
            "Type mismatch: Some is written with the fields of Retry directly in its parentheses, \
             not with a value"
        );
        let offending = content.find("42").unwrap() as u32;
        assert_eq!(
            (
                errors[0].range.start.character,
                errors[0].range.end.character
            ),
            (offending, offending + 2),
            "the payload is underlined, not the `Some(..)` around it"
        );

        // And the well-formed spellings stay clean.
        for literal in [
            "None",
            "Some()",
            "Some(attempts: 3)",
            "(attempts: 3)",
            "Retry()",
        ] {
            let content = format!("Cfg(n: {literal})");
            let errors: Vec<_> = validate_ron_with_analyzer(&content, None, &config, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| d.message)
                .collect();
            assert!(errors.is_empty(), "{literal} is valid, got {errors:?}");
        }
    }

    #[test]
    fn test_unit_variant_with_data_error() {
        let analyzer = RustAnalyzer::new();
        let type_info = TypeInfo {
            name: "Status".to_string(),
            kind: TypeKind::Enum(vec![
                EnumVariant {
                    name: "Active".to_string(),
                    fields: vec![],
                    docs: None,
                    line: None,
                    column: None,
                    ..Default::default()
                },
                EnumVariant {
                    name: "Inactive".to_string(),
                    fields: vec![],
                    docs: None,
                    line: None,
                    column: None,
                    ..Default::default()
                },
            ]),
            docs: None,
            source_file: None,
            line: None,
            column: None,
            has_default: false,
            ..Default::default()
        };

        // Unit variant should not have data
        let content = "Active(123)";
        let diagnostics = validate_ron_with_analyzer(content, None, &type_info, &analyzer);
        // Should get error for providing data to unit variant
        assert!(
            diagnostics
                .iter()
                .any(|d| d.message.contains("unit variant")
                    || d.message.contains("cannot have data")),
            "Should error on unit variant with data. Got: {:?}",
            diagnostics
        );

        // A comment is not data, but the parentheses around it are still not
        // how a unit variant is written: `ron` refuses `Active()` with or
        // without a comment inside, so both are reported — as the spelling
        // mistake they are, not as data.
        for content in ["Active()", "Active(/* paused until Monday */)"] {
            let diagnostics = validate_ron_with_analyzer(content, None, &type_info, &analyzer);
            let messages: Vec<&str> = diagnostics.iter().map(|d| d.message.as_str()).collect();
            assert_eq!(
                messages,
                vec![
                    "Variant 'Active' is a unit variant and must be written without parentheses: Active"
                ],
                "'{content}' is refused by ron and should be reported once"
            );
            assert_eq!(
                diagnostics[0].code,
                Some(NumberOrString::String(codes::TYPE_MISMATCH.to_string()))
            );
        }
    }

    /// A unit struct is written `Marker` or `()`, and any other struct
    /// `Name(..)` or `(..)` — never the other way round, which `ron` refuses
    /// before reading anything inside. Both mistakes used to pass as clean:
    /// `Marker()` because it looks like any other struct, and `Braced` because
    /// a bare name has no fields to walk.
    #[test]
    fn test_unit_struct_and_bare_struct_name_spellings() {
        let mut analyzer = RustAnalyzer::new();
        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };
        analyzer.add_type(TypeInfo {
            name: "crate::Marker".to_string(),
            unit: true,
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "crate::Braced".to_string(),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "crate::Server".to_string(),
            kind: TypeKind::Struct(vec![field("port", "u16")]),
            has_default: true,
            ..Default::default()
        });
        let root = TypeInfo {
            name: "crate::Cfg".to_string(),
            kind: TypeKind::Struct(vec![
                field("m", "Marker"),
                field("b", "Braced"),
                field("s", "Option<Server>"),
            ]),
            ..Default::default()
        };
        let messages = |content: &str| -> Vec<String> {
            validate_ron_with_analyzer(content, None, &root, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| d.message)
                .collect()
        };

        // Every spelling `ron` reads.
        for content in [
            "Cfg(m: Marker, b: Braced(), s: Some())",
            "Cfg(m: (), b: (), s: Some(port: 1))",
            "Cfg(m: (), b: (), s: Server(port: 1))",
            "Cfg(m: Marker, b: Braced(), s: None)",
        ] {
            assert_eq!(messages(content), Vec::<String>::new(), "{content}");
        }

        assert_eq!(
            messages("Cfg(m: Marker(), b: (), s: None)"),
            vec![
                "Struct 'Marker' is a unit struct and must be written without parentheses: Marker"
            ]
        );
        for content in [
            "Cfg(m: Marker(1), b: (), s: None)",
            "Cfg(m: (x: 1), b: (), s: None)",
            "Cfg(m: (1, 2), b: (), s: None)",
        ] {
            assert_eq!(
                messages(content),
                vec!["Struct 'Marker' is a unit struct and cannot have data"],
                "{content}"
            );
        }
        assert_eq!(
            messages("Cfg(m: Marker, b: Braced, s: None)"),
            vec!["Struct 'Braced' must be written with parentheses: Braced(...)"]
        );
        // Not even when every field has a default: serde still wants the
        // parentheses, and so does what is behind an `Option`.
        assert_eq!(
            messages("Cfg(m: Marker, b: (), s: Server)"),
            vec!["Struct 'Server' must be written with parentheses: Server(...)"]
        );
    }

    /// A struct or struct variant with named fields written with values in
    /// order — `Limits(1, 2)`, `(1, 2)`, `Basic("u", "p")` — is refused by
    /// `ron` at the first value ("Found invalid std identifier"), and reported
    /// on the value and nothing else. It used to be clean when every field had
    /// a default, and otherwise a list of every field as missing.
    #[test]
    fn test_named_field_struct_written_with_values_in_order() {
        let mut analyzer = RustAnalyzer::new();
        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };
        analyzer.add_type(TypeInfo {
            name: "crate::Limits".to_string(),
            kind: TypeKind::Struct(vec![field("rps", "u32"), field("burst", "u32")]),
            has_default: true,
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "crate::Route".to_string(),
            kind: TypeKind::Struct(vec![field("path", "String")]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "crate::Auth".to_string(),
            kind: TypeKind::Enum(vec![
                EnumVariant {
                    name: "Basic".to_string(),
                    fields: vec![field("user", "String")],
                    ..Default::default()
                },
                EnumVariant {
                    name: "Token".to_string(),
                    fields: vec![field("0", "String")],
                    ..Default::default()
                },
            ]),
            ..Default::default()
        });
        let root = TypeInfo {
            name: "crate::Cfg".to_string(),
            kind: TypeKind::Struct(vec![
                field("limits", "Limits"),
                field("routes", "Vec<Route>"),
                field("auth", "Option<Auth>"),
            ]),
            ..Default::default()
        };
        let errors = |content: &str| -> Vec<(Position, String)> {
            validate_ron_with_analyzer(content, None, &root, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| (d.range.start, d.message))
                .collect()
        };

        // Every spelling `ron` reads.
        for content in [
            r#"Cfg(limits: Limits(rps: 1), routes: [(path: "/")], auth: Some(Basic(user: "u")))"#,
            r#"Cfg(limits: (), routes: [Route(path: "/")], auth: Some(Token("t")))"#,
        ] {
            assert_eq!(errors(content), Vec::new(), "{content}");
        }

        let mismatch = |column, label: &str| {
            vec![(
                Position::new(0, column),
                format!(
                    "Type mismatch: {label} is written with named fields, not with values in order"
                ),
            )]
        };
        for (content, expected) in [
            (
                "Cfg(limits: Limits(1, 2), routes: [], auth: None)",
                mismatch(12, "Limits"),
            ),
            (
                "Cfg(limits: (1, 2), routes: [], auth: None)",
                mismatch(12, "Limits"),
            ),
            (
                r#"Cfg(limits: (), routes: [Route("/")], auth: None)"#,
                mismatch(25, "Route"),
            ),
            (
                r#"Cfg(limits: (), routes: [("/", "/")], auth: None)"#,
                mismatch(25, "Route"),
            ),
            (
                r#"Cfg(limits: (), routes: [], auth: Some(Basic("u")))"#,
                mismatch(39, "variant 'Basic'"),
            ),
        ] {
            assert_eq!(errors(content), expected, "{content}");
        }
    }

    /// A field declared through a type alias — a generic one included — is
    /// validated as the type the alias stands for. It used to be an `unknown-type` on a correct document,
    /// and nothing written for it — a string for an aliased `u16`, a number for
    /// a `String` inside an aliased struct — was ever reported.
    #[cfg(feature = "analyze")]
    #[test]
    fn test_field_declared_through_alias_validated_as_its_target() {
        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "crate::config",
                r#"
                pub struct Config {
                    pub port: Port,
                    pub server: Srv,
                    pub names: Names,
                    pub by_name: ByName<Srv>,
                }

                pub struct Server {
                    pub host: String,
                }

                pub type Port = u16;
                pub type Srv = Server;
                pub type Names = Vec<String>;
                pub type ByName<V> = std::collections::HashMap<String, V>;
                "#,
            )
            .unwrap();
        let root = analyzer
            .get_type_info("crate::config::Config")
            .expect("Config")
            .clone();

        let errors = |content: &str| {
            validate_ron_with_analyzer(content, None, &root, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| d.message)
                .collect::<Vec<_>>()
        };

        let empty: Vec<String> = Vec::new();
        assert_eq!(
            errors(
                r#"Config(port: 1, server: Server(host: "h"), names: ["a"], by_name: {"a": (host: "h")})"#
            ),
            empty
        );
        assert_eq!(
            errors(
                r#"Config(port: "x", server: Server(host: 1), names: [2], by_name: {"a": (host: 3)})"#
            ),
            [
                "Type mismatch: expected u16, got string",
                "Type mismatch: expected String, got number",
                "Type mismatch: expected String, got number",
                "Type mismatch: expected String, got number",
            ]
        );
    }

    /// A field or variant declared with a raw identifier, `r#type`, is named
    /// `type` to serde, which is how `ron` reads and writes it. The `r#` used to
    /// be kept in the name, so the correct `type: ".."` was an unknown field
    /// (with "did you mean 'r#type'?") and the struct reported `r#type` as
    /// missing.
    #[cfg(feature = "analyze")]
    #[test]
    fn test_raw_identifier_field_and_variant_named_without_prefix() {
        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "crate",
                r#"
                pub struct Rule {
                    pub r#type: String,
                    pub r#match: Kind,
                }

                #[allow(non_camel_case_types)]
                pub enum Kind {
                    r#struct,
                    Other,
                }
                "#,
            )
            .unwrap();
        let root = analyzer.get_type_info("crate::Rule").expect("Rule").clone();

        let errors = |content: &str| {
            validate_ron_with_analyzer(content, None, &root, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| d.message)
                .collect::<Vec<_>>()
        };

        let empty: Vec<String> = Vec::new();
        assert_eq!(errors(r#"Rule(type: "a", match: struct)"#), empty);
        assert_eq!(errors(r#"Rule(type: "a", match: Other)"#), empty);
        assert_eq!(errors(r#"Rule(match: Other)"#), ["Required fields: type"]);
    }

    /// A struct, enum or module declared with a raw identifier is named
    /// without its `r#` too, and so is a field type that spells one: the
    /// `Inner(..)` that `ron` reads for a `struct r#Inner` was reported as an
    /// unknown type, and completion wrote `r#r#Inner(..)`.
    #[cfg(feature = "analyze")]
    #[test]
    fn test_raw_identifier_type_named_without_prefix() {
        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "crate",
                r#"
                pub struct r#Rule {
                    pub inner: r#Inner,
                    pub kind: self::r#Kind,
                    pub deep: r#type::Deep,
                    pub node: Option<r#node>,
                }

                pub struct r#Inner { pub x: u8 }

                pub enum r#Kind { Fast, Slow }

                #[allow(non_camel_case_types)]
                pub struct r#node { pub next: Vec<Self> }

                pub mod r#type {
                    pub struct Deep { pub y: u8, pub more: Option<Vec<Self>> }
                }
                "#,
            )
            .unwrap();
        assert!(analyzer.get_type_info("crate::Inner").is_some());
        assert!(analyzer.get_type_info("crate::type::Deep").is_some());
        let root = analyzer.get_type_info("crate::Rule").expect("Rule").clone();

        let errors = |content: &str| {
            validate_ron_with_analyzer(content, None, &root, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| d.message)
                .collect::<Vec<_>>()
        };

        let empty: Vec<String> = Vec::new();
        assert_eq!(
            errors(
                "Rule(inner: Inner(x: 1), kind: Fast, deep: Deep(y: 2), \
                 node: Some(next: [node(next: [])]))"
            ),
            empty
        );
        assert_eq!(
            errors("Rule(inner: Inner(x: \"a\"), kind: Fast, deep: Deep(y: 2), node: None)"),
            ["Type mismatch: expected u8, got string"]
        );
        assert_eq!(
            errors("Rule(inner: Inner(x: 1), kind: Fast, deep: Deep(y: 2), node: Some(next: [5]))"),
            ["Type mismatch: expected node, got integer"]
        );
        // `Self` in a type named after a keyword, `crate::type::Deep`.
        assert_eq!(
            errors(
                "Rule(inner: Inner(x: 1), kind: Fast, deep: Deep(y: 2, more: Some([Deep(y: \"a\")])), \
                 node: None)"
            ),
            ["Type mismatch: expected u8, got string"]
        );
    }

    /// `Memory()` is refused by `ron` wherever the enum sits, so it is reported
    /// wherever the enum sits: the root's field, a `Vec` element, a map value,
    /// `Some(..)`, and a document whose root value is the variant itself.
    #[cfg(feature = "analyze")]
    #[test]
    fn test_unit_variant_with_parentheses_reported_at_every_depth() {
        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "crate",
                r#"
                pub struct Config {
                    pub storage: Storage,
                    #[serde(default)]
                    pub list: Vec<Storage>,
                    #[serde(default)]
                    pub map: HashMap<String, Storage>,
                    #[serde(default)]
                    pub opt: Option<Storage>,
                }

                pub enum Storage {
                    Memory,
                    S3(String),
                }
                "#,
            )
            .unwrap();
        let root = analyzer
            .get_type_info("crate::Config")
            .expect("Config")
            .clone();

        let shape_errors = |content: &str, type_info: &TypeInfo| {
            validate_ron_with_analyzer(content, None, type_info, &analyzer)
                .into_iter()
                .filter(|d| d.message.contains("must be written without parentheses"))
                .map(|d| (d.range.start.line, d.range.start.character))
                .collect::<Vec<_>>()
        };

        let nested = "Config(\n    storage: Memory(),\n    list: [Memory(), S3(\"b\")],\n    map: {\"a\": Memory( )},\n    opt: Some(Memory()),\n)";
        assert_eq!(
            shape_errors(nested, &root),
            vec![(1, 13), (2, 11), (3, 15), (4, 14)]
        );

        let storage = analyzer
            .get_type_info("crate::Storage")
            .expect("Storage")
            .clone();
        assert_eq!(shape_errors("Memory()", &storage), vec![(0, 0)]);

        // The bare name, the one spelling ron accepts, raises nothing.
        let diagnostics = validate_ron_with_analyzer(
            "Config(\n    storage: Memory,\n    list: [Memory],\n    map: {\"a\": Memory},\n    opt: Some(Memory),\n)",
            None,
            &root,
            &analyzer,
        );
        assert!(
            !diagnostics
                .iter()
                .any(|d| d.severity == Some(DiagnosticSeverity::ERROR)),
            "the bare name is valid and should raise nothing. Got: {diagnostics:?}"
        );
    }

    /// A container `#[serde(rename)]` is the name `ron` checks a struct's
    /// value against: `Win(..)` loads for a `Window` renamed `Win`, and
    /// `Window(..)` is refused with "Expected struct `Win` but found
    /// `Window`". Both used to be judged by the Rust name instead, the right
    /// spelling reported as an unknown type and the wrong one passing — at
    /// the root, in a field, in a `Vec` and behind `Some(..)` alike.
    #[cfg(feature = "analyze")]
    #[test]
    fn test_container_rename_is_the_name_a_struct_is_written_by() {
        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "crate",
                r#"
                #[serde(rename = "Cfg")]
                pub struct Config {
                    pub window: Window,
                    #[serde(default)]
                    pub list: Vec<Window>,
                    #[serde(default)]
                    pub opt: Option<Window>,
                }

                #[serde(rename = "Win")]
                pub struct Window {
                    pub w: u32,
                }

                #[serde(rename = "Mk")]
                pub struct Marker;
                "#,
            )
            .unwrap();
        let root = analyzer
            .get_type_info("crate::Config")
            .expect("Config")
            .clone();
        let errors = |content: &str| {
            validate_ron_with_analyzer(content, None, &root, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| d.message)
                .collect::<Vec<_>>()
        };
        let empty: Vec<String> = Vec::new();

        assert_eq!(errors("Cfg(window: Win(w: 1))"), empty);
        assert_eq!(
            errors("Cfg(window: Win(w: 1), list: [Win(w: 2)], opt: Win(w: 3))"),
            empty
        );
        assert_eq!(errors("Cfg(window: Win(w: 1), opt: Some(w: 3))"), empty);
        assert_eq!(errors("(window: (w: 1))"), empty);
        assert_eq!(
            errors("Cfg(window: Window(w: 1))"),
            ["Type mismatch: expected Win, got Window"]
        );
        assert_eq!(
            errors("Cfg(window: Win(w: 1), list: [Window(w: 2)])"),
            ["Type mismatch: expected Win, got Window"]
        );
        assert_eq!(
            errors("Cfg(window: Win(w: 1), opt: Window(w: 2))"),
            ["Type mismatch: expected Win, got Window"]
        );
        assert_eq!(
            errors("Config(window: Win(w: 1))"),
            ["Type mismatch: expected Cfg, got Config"]
        );
        // Another struct's serde name is a type the workspace defines.
        assert_eq!(
            errors("Cfg(window: Mk)"),
            ["Type mismatch: expected Win, got Mk"]
        );
        // And a bare name is checked against the serde name too.
        assert_eq!(
            errors("Cfg(window: Win)"),
            ["Struct 'Win' must be written with parentheses: Win(...)"]
        );
    }

    /// The other half of the shape check above: a variant that declares any
    /// field must be written with its parentheses. `ron` answers a bare
    /// `storage: S3` for `S3(String)` with "Expected opening `(`", and does the
    /// same for a struct variant whose fields all have defaults or are skipped,
    /// so none of those may pass as the unit spelling. Checked wherever an enum
    /// value sits: the root's field, a `Vec` element, a map value, `Some(..)`.
    #[cfg(feature = "analyze")]
    #[test]
    fn test_data_variant_written_as_bare_name() {
        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "crate",
                r#"
                pub struct Config {
                    pub storage: Storage,
                    #[serde(default)]
                    pub list: Vec<Storage>,
                    #[serde(default)]
                    pub map: HashMap<String, Storage>,
                    #[serde(default)]
                    pub opt: Option<Storage>,
                }

                pub enum Storage {
                    Memory,
                    S3(String),
                    Disk { path: String, sync: bool },
                    Tuned { #[serde(default)] level: u32 },
                    Hidden { #[serde(skip)] cache: u32 },
                    Braced {},
                    Parened(),
                }
                "#,
            )
            .unwrap();
        let root = analyzer
            .get_type_info("crate::Config")
            .expect("Config")
            .clone();

        let shape_errors = |content: &str| {
            validate_ron_with_analyzer(content, None, &root, &analyzer)
                .into_iter()
                .filter(|d| d.message.contains("must be written with parentheses"))
                .map(|d| (d.range.start.line, d.range.start.character))
                .collect::<Vec<_>>()
        };

        // A variant declared with an empty `{}` or `()` is no unit variant
        // either: `ron` wants `Braced()` and refuses the bare name, so it used
        // to pass where it fails to load, and `Braced()` to be reported.
        for variant in ["S3", "Disk", "Tuned", "Hidden", "Braced", "Parened"] {
            let content = format!("Config(\n    storage: {variant},\n)");
            assert_eq!(
                shape_errors(&content),
                vec![(1, 13)],
                "'{content}' is refused by ron and should be reported on the name"
            );
        }

        let nested = "Config(\n    storage: Memory,\n    list: [Memory, S3],\n    map: {\"a\": Disk},\n    opt: Some(Tuned),\n)";
        assert_eq!(shape_errors(nested), vec![(2, 19), (3, 15), (4, 14)]);

        // The spellings ron accepts raise nothing.
        for content in [
            "Config(\n    storage: Memory,\n)",
            "Config(\n    storage: S3(\"bucket\"),\n)",
            "Config(\n    storage: Disk(path: \"/x\", sync: true),\n)",
            "Config(\n    storage: Tuned(),\n)",
            "Config(\n    storage: Hidden(),\n)",
            "Config(\n    storage: Braced(),\n)",
            "Config(\n    storage: Parened(),\n    list: [Braced(), Parened()],\n)",
        ] {
            let diagnostics = validate_ron_with_analyzer(content, None, &root, &analyzer);
            assert!(
                !diagnostics
                    .iter()
                    .any(|d| d.severity == Some(DiagnosticSeverity::ERROR)),
                "'{content}' is valid and should raise nothing. Got: {diagnostics:?}"
            );
        }
    }

    #[test]
    fn test_serde_rename_all_fields() {
        let analyzer = RustAnalyzer::new();
        let type_info = TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "max_connections".to_string(),
                    type_name: "u32".to_string(),
                    ..Default::default()
                },
                FieldInfo {
                    name: "debug_mode".to_string(),
                    type_name: "bool".to_string(),
                    has_default: true,
                    ..Default::default()
                },
            ]),
            rename_all: Some("camelCase".to_string()),
            ..Default::default()
        };

        // The serialized (camelCase) name is what serde expects
        let content = "(maxConnections: 5)";
        let diagnostics = validate_ron_with_analyzer(content, None, &type_info, &analyzer);
        assert!(
            !diagnostics
                .iter()
                .any(|d| d.severity == Some(DiagnosticSeverity::ERROR)),
            "camelCase name should be accepted. Got: {:?}",
            diagnostics
        );

        // serde does not accept the Rust name once rename_all applies: it is
        // an unknown key, and `ron::from_str` fails on this document with
        // "missing field maxConnections". So the name is reported, pointed at
        // the spelling serde wants, and the field it meant to supply is still
        // missing.
        let content = "(max_connections: 5)";
        let diagnostics = validate_ron_with_analyzer(content, None, &type_info, &analyzer);
        let messages: Vec<&str> = diagnostics.iter().map(|d| d.message.as_str()).collect();
        assert!(
            messages.contains(&"Unknown field 'max_connections' (did you mean 'maxConnections'?)"),
            "Rust name of a renamed field should be unknown. Got: {:?}",
            messages
        );
        assert!(
            messages.contains(&"Required fields: maxConnections"),
            "Rust name of a renamed field should not supply it. Got: {:?}",
            messages
        );

        // A missing required field is reported under its serialized name
        let content = "(debugMode: true)";
        let diagnostics = validate_ron_with_analyzer(content, None, &type_info, &analyzer);
        assert!(
            diagnostics
                .iter()
                .any(|d| d.message.contains("maxConnections")),
            "Missing field should use serialized name. Got: {:?}",
            diagnostics
        );
    }

    #[test]
    fn test_serde_field_rename() {
        let analyzer = RustAnalyzer::new();
        let type_info = TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "config_kind".to_string(),
                type_name: "String".to_string(),
                rename: Some("kind".to_string()),
                ..Default::default()
            }]),
            ..Default::default()
        };

        let content = r#"(kind: "full")"#;
        let diagnostics = validate_ron_with_analyzer(content, None, &type_info, &analyzer);
        assert!(
            !diagnostics
                .iter()
                .any(|d| d.severity == Some(DiagnosticSeverity::ERROR)),
            "Renamed field should be accepted. Got: {:?}",
            diagnostics
        );

        // An explicit rename retires the Rust name, as serde does
        let content = r#"(config_kind: "full")"#;
        let diagnostics = validate_ron_with_analyzer(content, None, &type_info, &analyzer);
        let messages: Vec<&str> = diagnostics.iter().map(|d| d.message.as_str()).collect();
        assert!(
            messages
                .iter()
                .any(|m| m.starts_with("Unknown field 'config_kind'")),
            "Rust name of a renamed field should be unknown. Got: {:?}",
            messages
        );
        assert!(
            messages.contains(&"Required fields: kind"),
            "Rust name of a renamed field should not supply it. Got: {:?}",
            messages
        );

        let content = r#"(totally_unknown: "full")"#;
        let diagnostics = validate_ron_with_analyzer(content, None, &type_info, &analyzer);
        assert!(
            diagnostics
                .iter()
                .any(|d| d.message.contains("Unknown field 'totally_unknown'")),
            "Unknown field should still error. Got: {:?}",
            diagnostics
        );
    }

    #[test]
    fn test_serde_skip_and_flatten() {
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "Extra".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "verbose".to_string(),
                type_name: "bool".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        });

        let type_info = TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "name".to_string(),
                    type_name: "String".to_string(),
                    ..Default::default()
                },
                FieldInfo {
                    name: "runtime_state".to_string(),
                    type_name: "String".to_string(),
                    skip: true,
                    ..Default::default()
                },
                FieldInfo {
                    name: "extra".to_string(),
                    type_name: "Extra".to_string(),
                    flatten: true,
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };

        // Flattened fields are accepted at the top level; skipped fields are
        // not required and not accepted
        let content = r#"(name: "app", verbose: true)"#;
        let diagnostics = validate_ron_with_analyzer(content, None, &type_info, &analyzer);
        assert!(
            !diagnostics
                .iter()
                .any(|d| d.severity == Some(DiagnosticSeverity::ERROR)),
            "Flattened field should be accepted. Got: {:?}",
            diagnostics
        );

        // Missing the flattened required field is an error
        let content = r#"(name: "app")"#;
        let diagnostics = validate_ron_with_analyzer(content, None, &type_info, &analyzer);
        assert!(
            diagnostics.iter().any(|d| d.message.contains("verbose")),
            "Missing flattened field should error. Got: {:?}",
            diagnostics
        );

        // A skipped field in the file is unknown to serde
        let content = r#"(name: "app", verbose: true, runtime_state: "x")"#;
        let diagnostics = validate_ron_with_analyzer(content, None, &type_info, &analyzer);
        assert!(
            diagnostics
                .iter()
                .any(|d| d.message.contains("Unknown field 'runtime_state'")),
            "Skipped field should be unknown. Got: {:?}",
            diagnostics
        );
    }

    /// A struct or struct variant that reads no field by name — declared with
    /// empty braces, or with every field skipped — still has no field by any
    /// name a document writes in it. Each one used to pass unreported, since
    /// there were no fields to walk, where next to a single field the struct
    /// does read the very same name came back as `unknown-field`.
    #[cfg(feature = "analyze")]
    #[test]
    fn test_unknown_field_in_struct_that_reads_no_field() {
        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "crate",
                r#"
                #[derive(Deserialize)]
                pub struct Config {
                    #[serde(default)]
                    pub empty: Option<Empty>,
                    #[serde(default)]
                    pub skipped: Option<Skipped>,
                    #[serde(default)]
                    pub mode: Option<Mode>,
                }

                #[derive(Deserialize)]
                pub struct Empty {}

                #[derive(Deserialize)]
                pub struct Skipped {
                    #[serde(skip)]
                    pub cache: u8,
                }

                #[derive(Deserialize)]
                pub enum Mode {
                    Idle {},
                    Busy {
                        #[serde(skip)]
                        cache: u8,
                    },
                }
                "#,
            )
            .unwrap();
        let root = analyzer.get_type_info("crate::Config").expect("Config");
        let unknown = |content: &str| {
            validate_ron_with_analyzer(content, None, root, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| (d.code, d.message))
                .collect::<Vec<_>>()
        };
        let unknown_field = |name: &str, place: &str| {
            vec![(
                code(codes::UNKNOWN_FIELD),
                format!("Unknown field '{name}'{place}"),
            )]
        };

        assert_eq!(unknown("(empty: Empty(x: 1))"), unknown_field("x", ""));
        assert_eq!(unknown("(empty: Some(x: 1))"), unknown_field("x", ""));
        assert_eq!(
            unknown("(skipped: Some(cache: 1))"),
            unknown_field("cache", "")
        );
        assert_eq!(
            unknown("(mode: Some(Idle(x: 1)))"),
            unknown_field("x", " in variant 'Idle'")
        );
        assert_eq!(
            unknown("(mode: Some(Busy(cache: 1)))"),
            unknown_field("cache", " in variant 'Busy'")
        );

        // Written empty, each is what serde reads.
        for clean in [
            "(empty: Empty())",
            "(empty: Some())",
            "(empty: ())",
            "(skipped: Some())",
            "(mode: Some(Idle()))",
            "(mode: Some(Busy()))",
        ] {
            assert_eq!(unknown(clean), Vec::new(), "{clean}");
        }
    }

    #[test]
    fn test_serde_unresolved_flatten_allows_unknown_fields() {
        let analyzer = RustAnalyzer::new();
        let type_info = TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "extra".to_string(),
                type_name: "HashMap<String, String>".to_string(),
                flatten: true,
                ..Default::default()
            }]),
            ..Default::default()
        };

        // Flattening into a map means serde accepts arbitrary keys
        let content = r#"(anything: "goes", here: "too")"#;
        let diagnostics = validate_ron_with_analyzer(content, None, &type_info, &analyzer);
        assert!(
            !diagnostics
                .iter()
                .any(|d| d.message.contains("Unknown field")),
            "Unresolved flatten should suppress unknown-field errors. Got: {:?}",
            diagnostics
        );
    }

    /// A crate that doesn't import its standard-library types names them by
    /// their module path, and the analyzer records that spelling. Every type
    /// check here matched the bare name only, so a correct document came back
    /// with `type-mismatch` on its arrays, maps and `Some(..)`s,
    /// `unknown-type` on its strings, and the `Option` field reported as a
    /// `missing-required-field`.
    #[test]
    fn test_qualified_std_field_types_accept_a_correct_document() {
        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };

        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "crate::config::Server".to_string(),
            kind: TypeKind::Struct(vec![field("host", "String")]),
            ..Default::default()
        });
        let type_info = TypeInfo {
            name: "Root".to_string(),
            kind: TypeKind::Struct(vec![
                field("labels", "std::collections::HashMap<String, String>"),
                field("enabled", "std::collections::HashSet<String>"),
                field("timeout", "std::option::Option<u64>"),
                field("hosts", "std::vec::Vec<String>"),
                field("server", "std::boxed::Box<Server>"),
                field("name", "std::string::String"),
            ]),
            ..Default::default()
        };

        let content = concat!(
            "Root(\n",
            "    labels: {\"a\": \"b\"},\n",
            "    enabled: [\"f\"],\n",
            "    timeout: Some(5),\n",
            "    hosts: [\"h\"],\n",
            "    server: Server(host: \"h\"),\n",
            "    name: \"n\",\n",
            ")",
        );
        let errors: Vec<_> = validate_ron_with_analyzer(content, None, &type_info, &analyzer)
            .into_iter()
            .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
            .collect();
        assert!(errors.is_empty(), "Got: {errors:?}");

        // The `Option` field is optional, so leaving it out is not an error
        // either.
        let content = concat!(
            "Root(\n",
            "    labels: {},\n",
            "    enabled: [],\n",
            "    hosts: [],\n",
            "    server: Server(host: \"h\"),\n",
            "    name: \"n\",\n",
            ")",
        );
        let errors: Vec<_> = validate_ron_with_analyzer(content, None, &type_info, &analyzer)
            .into_iter()
            .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
            .collect();
        assert!(errors.is_empty(), "Got: {errors:?}");
    }

    /// The qualified spelling must not make a mismatch go unreported either:
    /// unqualifying the name is only meant to put the check back on the
    /// footing the bare spelling is on.
    #[test]
    fn test_qualified_std_field_types_still_report_a_mismatch() {
        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };
        let type_info = TypeInfo {
            name: "Root".to_string(),
            kind: TypeKind::Struct(vec![
                field("hosts", "std::vec::Vec<String>"),
                field("name", "std::string::String"),
            ]),
            ..Default::default()
        };
        let analyzer = RustAnalyzer::new();

        let content = "Root(\n    hosts: [1],\n    name: 7,\n)";
        let messages: Vec<_> = validate_ron_with_analyzer(content, None, &type_info, &analyzer)
            .into_iter()
            .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
            .map(|d| (d.code, d.message))
            .collect();

        assert_eq!(
            messages,
            vec![
                (
                    code(codes::TYPE_MISMATCH),
                    "Type mismatch: expected String, got number".to_string()
                ),
                (
                    code(codes::TYPE_MISMATCH),
                    "Type mismatch: expected String, got number".to_string()
                ),
            ]
        );
    }

    /// `ron` reads a bare name into `()`, which made an unquoted string or a
    /// misspelled bool come back as "got ()" — naming parentheses the document
    /// never wrote. The name itself is reported instead, with a hint at the
    /// usual fix.
    #[test]
    fn test_bare_name_for_a_primitive_names_what_was_written() {
        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };
        let type_info = TypeInfo {
            name: "Root".to_string(),
            kind: TypeKind::Struct(vec![
                field("host", "String"),
                field("path", "PathBuf"),
                field("debug", "bool"),
                field("port", "u16"),
                field("names", "Vec<String>"),
                field("label", "Option<String>"),
            ]),
            ..Default::default()
        };
        let analyzer = RustAnalyzer::new();

        let content = concat!(
            "Root(\n",
            "    host: localhost,\n",
            "    path: etc,\n",
            "    debug: tru,\n",
            "    port: Production,\n",
            "    names: [a],\n",
            "    label: Some(b),\n",
            ")",
        );
        let messages: Vec<_> = validate_ron_with_analyzer(content, None, &type_info, &analyzer)
            .into_iter()
            .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
            .map(|d| d.message)
            .collect();

        assert_eq!(
            messages,
            vec![
                "Type mismatch: expected String, got 'localhost' (strings are written in quotes: \"localhost\")",
                "Type mismatch: expected PathBuf, got 'etc' (strings are written in quotes: \"etc\")",
                "Type mismatch: expected bool, got 'tru' (did you mean 'true'?)",
                "Type mismatch: expected u16, got 'Production'",
                "Type mismatch: expected String, got 'a' (strings are written in quotes: \"a\")",
                "Type mismatch: expected String, got 'b' (strings are written in quotes: \"b\")",
            ]
        );
    }

    /// serde refuses a field given twice whichever of its names each
    /// occurrence uses — `ron` reports ``duplicate field named `port` `` for
    /// `(old_port: 1, port: 2)` — so a name and its alias, or two aliases of
    /// one field, are a duplicate just as the same name twice is.
    #[test]
    fn test_duplicate_field_through_alias() {
        let analyzer = RustAnalyzer::new();
        let type_info = TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "port".to_string(),
                    type_name: "u16".to_string(),
                    aliases: vec!["old_port".to_string(), "listen".to_string()],
                    ..Default::default()
                },
                FieldInfo {
                    name: "host".to_string(),
                    type_name: "String".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        let duplicates = |content: &str| -> Vec<(u32, String)> {
            validate_ron_with_analyzer(content, None, &type_info, &analyzer)
                .into_iter()
                .filter(|d| d.code == Some(NumberOrString::String(codes::DUPLICATE_FIELD.into())))
                .map(|d| (d.range.start.character, d.message))
                .collect()
        };

        assert_eq!(
            duplicates(r#"(old_port: 1, host: "h", port: 2)"#),
            vec![(
                25,
                "Duplicate field 'port': 'old_port' already sets it".to_string()
            )]
        );
        assert_eq!(
            duplicates(r#"(listen: 1, old_port: 2, host: "h")"#),
            vec![(
                12,
                "Duplicate field 'old_port': 'listen' already sets it".to_string()
            )]
        );
        assert_eq!(
            duplicates(r#"(port: 1, port: 2, host: "h")"#),
            vec![(10, "Duplicate field 'port'".to_string())]
        );
        // Two different fields, one of them under its alias, are no duplicate.
        assert_eq!(duplicates(r#"(old_port: 1, host: "h")"#), vec![]);
    }

    /// The document root and a nested field value share one struct validator,
    /// so the same struct written in either position must raise the same errors.
    #[test]
    fn test_root_and_nested_struct_validation_agree() {
        let inner = TypeInfo {
            name: "Inner".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "kept".to_string(),
                    type_name: "u32".to_string(),
                    ..Default::default()
                },
                FieldInfo {
                    name: "other".to_string(),
                    type_name: "String".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        let outer = TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "inner".to_string(),
                type_name: "Inner".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        };

        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(inner.clone());
        analyzer.add_type(outer.clone());

        // An unknown field, a field whose value has the wrong primitive type, a
        // duplicated field, and a missing required field ('other')
        let as_root = "(\n    bogus: 1,\n    kept: \"x\",\n    kept: 2,\n)";
        let as_nested =
            "(\n    inner: (\n        bogus: 1,\n        kept: \"x\",\n        kept: 2,\n    ),\n)";

        let error_codes = |diagnostics: Vec<Diagnostic>| {
            let mut codes: Vec<String> = diagnostics
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .filter_map(|d| match d.code {
                    Some(NumberOrString::String(c)) => Some(c),
                    _ => None,
                })
                .collect();
            codes.sort();
            codes.dedup();
            codes
        };

        let root_codes = error_codes(validate_ron_with_analyzer(as_root, None, &inner, &analyzer));
        let nested_codes = error_codes(validate_ron_with_analyzer(
            as_nested, None, &outer, &analyzer,
        ));

        assert_eq!(
            root_codes,
            vec![
                codes::DUPLICATE_FIELD,
                codes::MISSING_REQUIRED_FIELD,
                codes::TYPE_MISMATCH,
                codes::UNKNOWN_FIELD
            ]
        );
        assert_eq!(
            nested_codes, root_codes,
            "nested struct validation diverged from the root"
        );
    }

    /// A value of the wrong primitive type is an error wherever it appears, not
    /// just directly under the document root.
    #[test]
    fn test_type_mismatch_reported_at_every_depth() {
        let leaf = TypeInfo {
            name: "Leaf".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "port".to_string(),
                type_name: "u16".to_string(),
                has_default: true,
                ..Default::default()
            }]),
            has_default: true,
            ..Default::default()
        };
        let middle = TypeInfo {
            name: "Middle".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "leaf".to_string(),
                    type_name: "Leaf".to_string(),
                    has_default: true,
                    ..Default::default()
                },
                FieldInfo {
                    name: "leaves".to_string(),
                    type_name: "Vec<Leaf>".to_string(),
                    has_default: true,
                    ..Default::default()
                },
                FieldInfo {
                    name: "maybe_leaf".to_string(),
                    type_name: "Option<Leaf>".to_string(),
                    has_default: true,
                    ..Default::default()
                },
            ]),
            has_default: true,
            ..Default::default()
        };
        let root = TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "middle".to_string(),
                type_name: "Middle".to_string(),
                has_default: true,
                ..Default::default()
            }]),
            has_default: true,
            ..Default::default()
        };

        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(leaf);
        analyzer.add_type(middle);

        // `port` is a u16, so a string is wrong at every one of these depths
        let bad = [
            "(middle: (leaf: (port: \"80\")))",
            "(middle: (leaves: [(port: \"80\")]))",
            "(middle: (maybe_leaf: Some(port: \"80\")))",
        ];
        for content in bad {
            let diagnostics = validate_ron_with_analyzer(content, None, &root, &analyzer);
            assert!(
                diagnostics.iter().any(|d| {
                    d.code == Some(NumberOrString::String(codes::TYPE_MISMATCH.to_string()))
                        && d.message.contains("expected u16, got string")
                }),
                "'{}' should report a type mismatch. Got: {:?}",
                content,
                diagnostics
            );
        }

        // ...and the matching well-typed documents must stay quiet
        let good = [
            "(middle: (leaf: (port: 80)))",
            "(middle: (leaves: [(port: 80), Leaf(port: 81)]))",
            "(middle: (maybe_leaf: Some(port: 80)))",
            "(middle: (maybe_leaf: None))",
            "(middle: Middle(leaf: Leaf(port: 80), leaves: [], maybe_leaf: None))",
        ];
        for content in good {
            let diagnostics = validate_ron_with_analyzer(content, None, &root, &analyzer);
            assert!(
                !diagnostics
                    .iter()
                    .any(|d| d.severity == Some(DiagnosticSeverity::ERROR)),
                "'{}' is valid and should raise nothing. Got: {:?}",
                content,
                diagnostics
            );
        }
    }

    /// A wrapper is seen through however deeply it nests: the struct at the
    /// bottom of an `Option<Vec<T>>`, a `Vec<Option<T>>`, a `Vec<Vec<T>>`, a
    /// `Vec<HashMap<K, T>>` or a `Box<Option<T>>` is checked field by field like
    /// any other. Only a wrapper directly around a custom type used to be
    /// recursed into, so every one of these misspelled fields passed silently
    /// and then failed to load.
    #[test]
    fn test_nested_wrappers_are_seen_through_to_the_struct_inside() {
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "Listener".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "port".to_string(),
                type_name: "u16".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        });
        let errors = |type_name: &str, value: &str| -> Vec<String> {
            let root = TypeInfo {
                name: "Config".to_string(),
                kind: TypeKind::Struct(vec![FieldInfo {
                    name: "x".to_string(),
                    type_name: type_name.to_string(),
                    ..Default::default()
                }]),
                ..Default::default()
            };
            validate_ron_with_analyzer(&format!("Config(x: {value})"), None, &root, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| d.message)
                .collect()
        };

        for (type_name, bad, good) in [
            (
                "Option<Vec<Listener>>",
                "Some([(prt: 1)])",
                "Some([(port: 1)])",
            ),
            (
                "Vec<Option<Listener>>",
                "[Some(prt: 1)]",
                "[Some(port: 1), (port: 2), None]",
            ),
            ("Vec<Vec<Listener>>", "[[(prt: 1)]]", "[[(port: 1)], []]"),
            (
                "Vec<HashMap<String,Listener>>",
                r#"[{"a": (prt: 1)}]"#,
                r#"[{"a": (port: 1)}]"#,
            ),
            ("Box<Option<Listener>>", "Some(prt: 1)", "Some(port: 1)"),
        ] {
            let found = errors(type_name, bad);
            assert!(
                found.iter().any(|m| m.contains("Unknown field 'prt'")),
                "{bad} for {type_name} should report the misspelled field, got {found:?}"
            );
            assert_eq!(
                errors(type_name, good),
                Vec::<String>::new(),
                "{good} for {type_name}"
            );
        }
    }

    /// The keys and values of a `HashMap`/`BTreeMap` field are checked against
    /// the types the map declares, each where it is written. They used to be
    /// waved through by the surface check, which only asks whether the value
    /// is a map: a misspelled field inside a map value, or a string where the
    /// map holds integers, raised nothing in the editor and then failed to load.
    #[test]
    fn test_map_entries_are_checked_against_the_declared_types() {
        let listener = TypeInfo {
            name: "Listener".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "port".to_string(),
                type_name: "u16".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let root = TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "listeners".to_string(),
                    type_name: "std::collections::HashMap<String, Listener>".to_string(),
                    has_default: true,
                    ..Default::default()
                },
                FieldInfo {
                    name: "limits".to_string(),
                    type_name: "BTreeMap<u8, u16>".to_string(),
                    has_default: true,
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(listener);
        let errors = |content: &str| -> Vec<(String, u32)> {
            validate_ron_with_analyzer(content, None, &root, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| (d.message, d.range.start.line))
                .collect()
        };

        // A named and an unnamed struct value alike are validated as the
        // map's value type: unknown fields, missing ones, and their values.
        let found = errors(
            "Config(\n    listeners: {\n        \"a\": Listener(prt: 1),\n        \"b\": (port: \"x\"),\n    },\n)",
        );
        assert!(
            found
                .iter()
                .any(|(m, line)| m.contains("Unknown field 'prt'") && *line == 2),
            "Got: {found:?}"
        );
        assert!(
            found
                .iter()
                .any(|(m, line)| m.contains("Required fields: port") && *line == 2),
            "Got: {found:?}"
        );
        assert!(
            found
                .iter()
                .any(|(m, line)| m.contains("expected u16, got string") && *line == 3),
            "Got: {found:?}"
        );

        // Primitive keys and values are checked too.
        let found = errors("Config(limits: {1: 2, \"x\": 3, 4: 70000})");
        assert!(
            found
                .iter()
                .any(|(m, _)| m.contains("expected u8, got string")),
            "Got: {found:?}"
        );
        assert!(
            found
                .iter()
                .any(|(m, _)| m.contains("70000 is out of range for u16")),
            "Got: {found:?}"
        );

        // A value that isn't a map at all is still the surface check's to
        // report...
        let found = errors("Config(limits: [1])");
        assert!(
            found
                .iter()
                .any(|(m, _)| m.contains("expected BTreeMap<u8,u16>, got array")),
            "Got: {found:?}"
        );

        // ...and well-typed maps, empty or not, raise nothing.
        for content in [
            "Config(listeners: {}, limits: {})",
            "Config(listeners: {\"a\": Listener(port: 1), \"b\": (port: 2)}, limits: {1: 2})",
        ] {
            assert_eq!(errors(content), Vec::new(), "{content}");
        }
    }

    /// A map is written in braces, and `ron` refuses the struct spelling for
    /// one at the parenthesis ("Expected opening `{`"). `ron::Value` reads
    /// `(a: 1)` and `{a: 1}` into the same `Map`, so the surface check took the
    /// struct spelling for the map the field wants: `env: (PATH: "/bin")`
    /// raised nothing in the editor and then failed to load.
    #[test]
    fn test_struct_written_for_a_map_is_reported() {
        const NOT_A_STRUCT: &str = "is written as a map, in braces, not as a struct";

        for (type_name, literal) in [
            ("HashMap<String, u8>", "(a: 1)"),
            ("HashMap<u16, String>", r#"(a: "http")"#),
            // A name in front of the parentheses changes nothing.
            ("BTreeMap<String, u8>", "Map(a: 1)"),
            ("HashMap<String, u8>", "HashMap(a: 1)"),
            // Reported once, on the value: `ron` never reads what is inside,
            // so nothing in there is held to the map's key or value type.
            ("HashMap<String, u8>", r#"(a: "not a u8", b: 70000)"#),
            // A wrapper around the map is seen through to it.
            ("Option<HashMap<String, u8>>", "Some((a: 1))"),
            ("Option<HashMap<String, u8>>", "(a: 1)"),
            ("Box<BTreeMap<String, u8>>", "(a: 1)"),
            ("Vec<BTreeMap<String, u8>>", r#"[{"a": 1}, (b: 2)]"#),
            ("HashMap<String, HashMap<String, u8>>", r#"{"a": (b: 2)}"#),
        ] {
            let errors = numeric_errors(type_name, literal);
            assert!(
                errors.len() == 1 && errors[0].contains(NOT_A_STRUCT),
                "{literal} in {type_name} should report only {NOT_A_STRUCT:?}, got {errors:?}"
            );
        }
        assert_eq!(
            numeric_errors("std::collections::HashMap<String, u8>", "(a: 1)"),
            vec![format!("Type mismatch: HashMap<String,u8> {NOT_A_STRUCT}")]
        );

        // It is reported where the value is written, not on the field's line.
        let content = "Cfg(\n    n: [\n        {\"a\": 1},\n        (b: 2),\n    ],\n)";
        let found: Vec<_> = validate_ron_with_analyzer(
            content,
            None,
            &single_field_type("Vec<HashMap<String, u8>>"),
            &RustAnalyzer::new(),
        )
        .into_iter()
        .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
        .map(|d| (d.range.start.line, d.range.start.character))
        .collect();
        assert_eq!(found, vec![(3, 8)]);

        // Every other value that is no map keeps the wording it had.
        for (type_name, literal, expected) in [
            ("HashMap<String, u8>", "()", "got ()"),
            ("HashMap<String, u8>", r#"("a", 1)"#, "got tuple"),
            ("HashMap<String, u8>", r#"Some({"a": 1})"#, "got Some(...)"),
            ("HashMap<String, u8>", "5", "got number"),
        ] {
            let errors = numeric_errors(type_name, literal);
            assert!(
                errors.len() == 1 && errors[0].contains(expected),
                "{literal} in {type_name} should report only {expected:?}, got {errors:?}"
            );
        }

        // And a map in braces is still a map, whatever its keys look like.
        for (type_name, literal) in [
            ("HashMap<String, u8>", "{}"),
            ("HashMap<String, u8>", r#"{"a": 1}"#),
            ("Option<HashMap<String, u8>>", r#"Some({"a": 1})"#),
            ("Vec<BTreeMap<String, u8>>", r#"[{"a": 1}, {}]"#),
        ] {
            assert_eq!(
                numeric_errors(type_name, literal),
                Vec::<String>::new(),
                "{literal} in {type_name}"
            );
        }
    }

    /// Every element of a `Vec<CustomType>` is checked against the element
    /// type, and an element that isn't even the right kind of value is reported
    /// where it is written — the array's own shape, meanwhile, is still checked
    /// against the field's type.
    #[test]
    fn test_vec_element_shape_is_checked_per_element() {
        let leaf = TypeInfo {
            name: "Leaf".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "port".to_string(),
                type_name: "u16".to_string(),
                has_default: true,
                ..Default::default()
            }]),
            has_default: true,
            ..Default::default()
        };
        let root = TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "leaves".to_string(),
                type_name: "Vec<Leaf>".to_string(),
                has_default: true,
                ..Default::default()
            }]),
            has_default: true,
            ..Default::default()
        };
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(leaf);

        // Line 3 holds the one element that is not a struct at all.
        let content = "(\n    leaves: [\n        (port: 80),\n        42,\n    ],\n)";
        let diagnostics = validate_ron_with_analyzer(content, None, &root, &analyzer);
        let mismatches: Vec<_> = diagnostics
            .iter()
            .filter(|d| d.code == Some(NumberOrString::String(codes::TYPE_MISMATCH.to_string())))
            .collect();
        assert_eq!(
            mismatches.len(),
            1,
            "only the bad element is a mismatch. Got: {:?}",
            diagnostics
        );
        assert!(
            mismatches[0].message.contains("expected Leaf, got integer"),
            "Got: {:?}",
            mismatches[0]
        );
        assert_eq!(
            mismatches[0].range.start.line, 3,
            "reported at the element, not at the array. Got: {:?}",
            mismatches[0]
        );

        // The array itself still has to be an array.
        let diagnostics = validate_ron_with_analyzer("(leaves: 42)", None, &root, &analyzer);
        assert!(
            diagnostics.iter().any(|d| {
                d.code == Some(NumberOrString::String(codes::TYPE_MISMATCH.to_string()))
                    && d.message.contains("expected Vec<Leaf>, got number")
            }),
            "a non-array where a Vec belongs is a mismatch. Got: {:?}",
            diagnostics
        );

        // ...and a well-typed array raises nothing.
        let diagnostics = validate_ron_with_analyzer(
            "(leaves: [(port: 80), Leaf(port: 81)])",
            None,
            &root,
            &analyzer,
        );
        assert!(
            !diagnostics
                .iter()
                .any(|d| d.severity == Some(DiagnosticSeverity::ERROR)),
            "Got: {:?}",
            diagnostics
        );
    }

    #[test]
    fn test_serde_renamed_enum_variant() {
        let analyzer = RustAnalyzer::new();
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
            rename_all: Some("snake_case".to_string()),
            ..Default::default()
        };

        // rename_all applies to the first variant, explicit rename to the second
        for content in ["fast_mode", "legacy"] {
            let diagnostics = validate_ron_with_analyzer(content, None, &type_info, &analyzer);
            assert!(
                !diagnostics
                    .iter()
                    .any(|d| d.severity == Some(DiagnosticSeverity::ERROR)),
                "'{}' should be a valid variant. Got: {:?}",
                content,
                diagnostics
            );
        }

        let diagnostics = validate_ron_with_analyzer("bogus_mode", None, &type_info, &analyzer);
        assert!(
            diagnostics
                .iter()
                .any(|d| d.message.contains("Unknown variant 'bogus_mode'")),
            "Unknown variant should still error. Got: {:?}",
            diagnostics
        );

        // serde matches a variant by its serialized name and nothing else, so
        // `ron` refuses the Rust name of a renamed variant ("no such enum
        // variant") and so does the server, pointing at the name serde wants.
        for (content, wanted) in [
            ("FastMode", "fast_mode"),
            ("FAST_MODE", "fast_mode"),
            ("OldMode", "legacy"),
        ] {
            let errors: Vec<_> = validate_ron_with_analyzer(content, None, &type_info, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .collect();
            assert_eq!(errors.len(), 1, "'{content}': {errors:?}");
            assert_eq!(
                errors[0].code,
                Some(NumberOrString::String(codes::UNKNOWN_VARIANT.to_string())),
                "'{content}': {errors:?}"
            );
            if content != "OldMode" {
                // `OldMode` is too far from `legacy` for a "did you mean".
                assert!(
                    errors[0]
                        .message
                        .ends_with(&format!("(did you mean '{wanted}'?)")),
                    "'{content}': {errors:?}"
                );
            }
        }
    }

    /// A variant written in another case than its declaration, on an enum
    /// with no serde renames at all: `production` for `Production`. serde
    /// compares variant names exactly, so `ron` refuses the document, and the
    /// server used to accept it through a case-insensitive fallback. Reported
    /// as an unknown variant whose "did you mean" names the right spelling —
    /// which is also what the *Change to* quick-fix writes.
    #[test]
    fn test_variant_in_another_case_is_unknown() {
        let analyzer = RustAnalyzer::new();
        let type_info = TypeInfo {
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

        let errors = |content: &str| -> Vec<Diagnostic> {
            validate_ron_with_analyzer(content, None, &type_info, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .collect()
        };

        assert!(
            errors("Production").is_empty(),
            "{:?}",
            errors("Production")
        );
        for content in ["production", "PRODUCTION", "development"] {
            let found = errors(content);
            assert_eq!(found.len(), 1, "'{content}': {found:?}");
            assert_eq!(
                found[0].code,
                Some(NumberOrString::String(codes::UNKNOWN_VARIANT.to_string())),
                "'{content}': {found:?}"
            );
            let wanted = if content == "development" {
                "Development"
            } else {
                "Production"
            };
            assert_eq!(
                found[0].data,
                Some(LSPAny::String(wanted.to_string())),
                "'{content}' should suggest '{wanted}': {found:?}"
            );
        }
    }

    /// `ron` reads `true` and `false` as names wherever it wants one, so they
    /// are how a variant or a field renamed to either is written. They were
    /// `expected Toggle, got bool` on a document the application loads, and a
    /// field named so broke the struct around it.
    #[cfg(feature = "analyze")]
    #[test]
    fn test_true_and_false_name_a_variant_or_a_field() {
        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "crate",
                r#"
                #[derive(Deserialize)]
                #[serde(default)]
                pub struct Config {
                    pub color: Toggle,
                    pub colors: Vec<Toggle>,
                    pub spare: Option<Toggle>,
                    pub by_name: HashMap<Toggle, bool>,
                    pub keys: Keys,
                    pub level: Level,
                    pub plain: Plain,
                    pub data: Data,
                    pub tagged: Tagged,
                    pub untagged: Untagged,
                }
                #[derive(Deserialize)]
                #[serde(rename_all = "lowercase")]
                pub enum Toggle { True, False, Auto }
                #[derive(Deserialize)]
                #[serde(default)]
                pub struct Keys { #[serde(rename = "true")] pub yes: u8 }
                #[derive(Deserialize)]
                pub enum Level { Low, #[serde(other)] Unknown }
                #[derive(Deserialize)]
                pub enum Plain { On, Off }
                #[derive(Deserialize)]
                #[serde(rename_all = "lowercase")]
                pub enum Data { True(u8) }
                #[derive(Deserialize)]
                #[serde(tag = "kind", rename_all = "lowercase")]
                pub enum Tagged { True }
                #[derive(Deserialize)]
                #[serde(untagged)]
                pub enum Untagged { Flag(bool) }
                "#,
            )
            .unwrap();
        let root = analyzer.get_type_info("crate::Config").unwrap().clone();
        let errors = |content: &str| -> Vec<String> {
            validate_ron_with_analyzer(content, None, &root, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| d.message)
                .collect()
        };

        for content in [
            "(color: true)",
            "(colors: [true, false, auto], spare: Some(false))",
            "(spare: true, by_name: {true: false, auto: true})",
            "(keys: (true: 1))",
            "(keys: (true /* why */ : 1), color: false)",
            "(level: true)",
            "(untagged: true)",
        ] {
            assert_eq!(errors(content), Vec::<String>::new(), "for {content}");
        }

        for (content, expected) in [
            ("(plain: true)", "Type mismatch: expected Plain, got bool"),
            ("(data: true)", "Type mismatch: expected Data, got bool"),
            ("(tagged: true)", "Type mismatch: expected Tagged, got bool"),
            ("(false: 1)", "Unknown field 'false'"),
            ("(keys: (true: 1, true: 2))", "Duplicate field 'true'"),
            (
                "(keys: (true: \"a\"))",
                "Type mismatch: expected u8, got string",
            ),
        ] {
            assert_eq!(errors(content), [expected], "for {content}");
        }
    }

    /// serde reads a variant under any `#[serde(alias)]` it has, and has no
    /// variant at all where one is skipped. The enum is declared once for serde
    /// and once for the analyzer, and each document gets an error here exactly
    /// when `ron` refuses it.
    #[cfg(feature = "analyze")]
    #[test]
    fn test_aliased_and_skipped_variants_are_read_as_serde_does() {
        macro_rules! declare {
            ($($item:item)*) => {
                $(#[derive(serde::Deserialize)] #[allow(dead_code)] $item)*
                const SOURCE: &str = stringify!($($item)*);
            };
        }
        declare! {
            struct Config { store: Store, #[serde(default)] level: Option<Level> }
            #[serde(rename_all = "lowercase")]
            enum Store {
                #[serde(alias = "Mem", alias = "in-memory")]
                Memory,
                #[serde(alias = "Disk")]
                File { path: String },
                #[serde(alias = "Remote")]
                Net(Host),
                #[serde(skip)]
                Open(std::time::Instant),
                #[serde(skip_deserializing)]
                Closed,
                #[serde(skip_serializing)]
                Legacy,
            }
            struct Host { name: String }
            enum Level { Low, #[serde(skip)] Hidden, #[serde(other)] Unknown }
        }
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_source_with_prefix("crate", SOURCE).unwrap();
        let root = analyzer.get_type_info("crate::Config").unwrap().clone();

        for (content, loads) in [
            ("(store: memory)", true),
            ("(store: Mem)", true),
            ("(store: r#in-memory)", true),
            ("(store: Mem())", false),
            ("(store: Memory)", false),
            ("(store: Disk(path: \"a\"))", true),
            ("(store: Disk(path: 1))", false),
            ("(store: Disk())", false),
            ("(store: Disk)", false),
            ("(store: Remote(name: \"a\"))", true),
            ("(store: Remote(name: 1))", false),
            ("(store: open(1))", false),
            ("(store: closed)", false),
            ("(store: legacy)", true),
            // Not the skipped variant: any undeclared name is `Unknown`.
            ("(store: Mem, level: Hidden)", true),
        ] {
            assert_eq!(
                crate::ron_options().from_str::<Config>(content).is_ok(),
                loads,
                "ron on {content}"
            );
            let errors: Vec<_> = validate_ron_with_analyzer(content, None, &root, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .collect();
            assert_eq!(errors.is_empty(), loads, "for {content}: {errors:?}");
        }
    }

    /// A `#[serde(transparent)]` struct is written as the value of the one field
    /// serde reads, whatever that field is called and whatever is skipped next
    /// to it. The struct check demanded `(value: 10)` for a `Limit`, which
    /// `ron` refuses, and refused the `10` it wants. Inside a `Some(..)` or a
    /// newtype variant it is no newtype struct either: `ron` isn't told of it,
    /// so the parentheses are unwrapped into what it holds. Each document gets
    /// an error here exactly when `ron` refuses it.
    #[cfg(feature = "analyze")]
    #[test]
    fn test_transparent_structs_are_read_as_serde_does() {
        macro_rules! declare {
            ($($item:item)*) => {
                $(#[derive(serde::Deserialize)] #[allow(dead_code)] $item)*
                const SOURCE: &str = stringify!($($item)*);
            };
        }
        declare! {
            #[serde(default)]
            #[derive(Default)]
            struct Config {
                limit: Option<Limit>,
                limits: Vec<Limit>,
                name: Option<Name>,
                id: Option<Id>,
                server: Option<Main>,
                newtype: Option<Plain>,
                pair: Option<Pair>,
                maybe: Option<Maybe>,
                mode: Option<Mode>,
                text: Option<Text>,
                chain: Option<Chain>,
                all: Option<All>,
            }
            #[serde(transparent)]
            struct Limit { value: u32 }
            #[serde(transparent)]
            struct Name { #[serde(skip)] seen: bool, #[serde(default)] hits: u8, name: String }
            #[serde(transparent)]
            struct Id(u64, std::marker::PhantomData<u8>);
            struct Server { host: String }
            #[serde(transparent)]
            struct Main { server: Server }
            struct Plain(Server);
            #[serde(transparent)]
            struct Pair { both: (u8, bool) }
            #[serde(transparent)]
            struct Maybe { server: Option<Server> }
            enum Mode { Fast, Lim(Limit), Run(Main), Two(Pair), Opt(Maybe) }
            #[serde(transparent)]
            struct Text { #[serde(deserialize_with = "from_text")] n: u32 }
            #[serde(transparent)]
            struct Chain { next: Option<Box<Chain>> }
            struct All { maybe: Maybe, boxed: Box<Option<u8>>, limit: Limit }
        }
        fn from_text<'de, D: serde::Deserializer<'de>>(from: D) -> Result<u32, D::Error> {
            let text = <String as serde::Deserialize>::deserialize(from)?;
            text.parse().map_err(serde::de::Error::custom)
        }
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_source_with_prefix("crate", SOURCE).unwrap();
        let root = analyzer.get_type_info("crate::Config").unwrap().clone();

        for (content, loads) in [
            ("(limit: 10)", true),
            ("(limit: Some(10))", true),
            ("(limit: (value: 10))", false),
            ("(limit: Limit(value: 10))", false),
            ("(limit: Some(value: 10))", false),
            ("(limit: -1)", false),
            ("(limits: [1, 2])", true),
            ("(limits: [(value: 1)])", false),
            ("(name: \"a\")", true),
            ("(name: (name: \"a\"))", false),
            ("(id: 5)", true),
            ("(id: (5, ()))", false),
            ("(server: (host: \"a\"))", true),
            ("(server: Server(host: \"a\"))", true),
            ("(server: Main(host: \"a\"))", false),
            ("(server: Some(host: \"a\"))", true),
            ("(server: Some((host: \"a\")))", false),
            ("(server: ())", false),
            // A newtype struct is unwrapped in place of the `Some`'s contents.
            ("(newtype: Some(host: \"a\"))", false),
            ("(newtype: Some((host: \"a\")))", true),
            ("(pair: (1, true))", true),
            ("(pair: Some(1, true))", true),
            ("(pair: Some((1, true)))", false),
            ("(maybe: None)", true),
            ("(maybe: Some(None))", true),
            ("(maybe: Some(Some(host: \"a\")))", true),
            ("(maybe: Some(Some(host: 1)))", false),
            ("(mode: Lim(5))", true),
            ("(mode: Lim(value: 5))", false),
            ("(mode: Run(host: \"a\"))", true),
            ("(mode: Run((host: \"a\")))", false),
            ("(mode: Two(1, true))", true),
            ("(mode: Opt(None))", true),
            ("(mode: Opt(Some(host: \"a\")))", true),
            ("(mode: Opt(host: \"a\"))", true),
            ("(text: \"5\")", true),
            ("(text: Some(\"5\"))", true),
            ("(chain: None)", true),
            ("(chain: Some(None))", true),
            // serde reads a missing field as `None` through either wrapper.
            ("(all: (limit: 1))", true),
            ("(all: (maybe: None, boxed: 1))", false),
        ] {
            assert_eq!(
                crate::ron_options().from_str::<Config>(content).is_ok(),
                loads,
                "ron on {content}"
            );
            let errors: Vec<_> = validate_ron_with_analyzer(content, None, &root, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .collect();
            assert_eq!(errors.is_empty(), loads, "for {content}: {errors:?}");
        }
    }

    /// A root type may be transparent as well, and one holding itself through
    /// nothing a document writes is followed a bounded number of times.
    #[cfg(feature = "analyze")]
    #[test]
    fn test_transparent_root_and_self_referential_structs() {
        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "crate",
                "#[serde(transparent)] pub struct Servers { list: Vec<Server> }
                 pub struct Server { port: u16, next: Option<Loop> }
                 #[serde(transparent)] pub struct Loop { next: Box<Loop> }",
            )
            .unwrap();
        let root = analyzer.get_type_info("Servers").unwrap().clone();
        let errors = |content: &str| -> Vec<String> {
            validate_ron_with_analyzer(content, None, &root, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| d.message)
                .collect()
        };
        assert!(errors("[(port: 1)]").is_empty());
        assert_eq!(
            errors("[(port: \"a\")]"),
            ["Type mismatch: expected u16, got string"]
        );
        assert_eq!(
            errors("(list: [])"),
            ["Type mismatch: expected Vec<crate::Server>, got map/struct"]
        );
        assert!(errors("[(port: 1, next: Some(1)), (port: 1, next: 1)]").is_empty());
    }

    /// An enum with a `#[serde(other)]` variant takes any name it doesn't
    /// declare as that variant, so `ron` loads `level: Medium` as `Unknown`
    /// — as a field's value, a `Vec`'s element and a map's key alike. A name
    /// read that way is a unit variant all the same, and `Medium(1)` is
    /// still refused at the parenthesis. An enum without one is unchanged.
    #[test]
    fn test_serde_other_variant_takes_undeclared_names() {
        let level = |other: bool| TypeInfo {
            name: "Level".to_string(),
            kind: TypeKind::Enum(vec![
                EnumVariant {
                    name: "Low".to_string(),
                    ..Default::default()
                },
                EnumVariant {
                    name: "Unknown".to_string(),
                    other,
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        let config = TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "level".to_string(),
                    type_name: "Level".to_string(),
                    ..Default::default()
                },
                FieldInfo {
                    name: "levels".to_string(),
                    type_name: "Vec<Level>".to_string(),
                    ..Default::default()
                },
                FieldInfo {
                    name: "weights".to_string(),
                    type_name: "HashMap<Level, u8>".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        let errors = |other: bool, content: &str| -> Vec<Diagnostic> {
            let mut analyzer = RustAnalyzer::new();
            analyzer.add_type(level(other));
            analyzer.add_type(config.clone());
            validate_ron_with_analyzer(content, None, &config, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .collect()
        };

        let undeclared = "Config(level: Medium, levels: [Low, High], weights: {Whatever: 1})";
        assert!(
            errors(true, undeclared).is_empty(),
            "{:?}",
            errors(true, undeclared)
        );
        let without_other = errors(false, undeclared);
        assert_eq!(without_other.len(), 3, "{without_other:?}");
        assert!(
            without_other
                .iter()
                .all(|d| d.code == Some(NumberOrString::String(codes::UNKNOWN_VARIANT.to_string()))),
            "{without_other:?}"
        );

        for value in ["Medium()", "Medium(1)", "Medium(x: 1)"] {
            let content = format!("Config(level: {value}, levels: [], weights: {{}})");
            let found = errors(true, &content);
            assert_eq!(found.len(), 1, "'{value}': {found:?}");
            assert_eq!(
                found[0].code,
                Some(NumberOrString::String(codes::TYPE_MISMATCH.to_string())),
                "'{value}': {found:?}"
            );
            assert!(
                found[0]
                    .message
                    .contains("read as the unit variant 'Unknown'"),
                "'{value}': {found:?}"
            );
        }
    }

    /// A raw string is a string. The grammar used to lex `r"h"` on to the last
    /// quote on its line, swallowing every field after it there, so a document
    /// `ron` accepts was told those fields were missing; and a raw string
    /// spanning lines didn't lex at all.
    #[test]
    fn test_raw_string_values_are_strings() {
        let analyzer = RustAnalyzer::new();
        let type_info = TypeInfo {
            name: "Db".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "host".to_string(),
                    type_name: "String".to_string(),
                    ..Default::default()
                },
                FieldInfo {
                    name: "user".to_string(),
                    type_name: "String".to_string(),
                    ..Default::default()
                },
                FieldInfo {
                    name: "port".to_string(),
                    type_name: "u16".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };

        for content in [
            r#"Db(host: r"h", user: "u", port: 1)"#,
            r##"Db(host: r#"say "hi""#, user: "u", port: 1)"##,
            r##"Db(host: r#"a\"#, user: r"b", port: 1)"##,
            "Db(\n    host: r#\"line one\nline \"two\"\"#,\n    user: \"u\", port: 1,\n)",
        ] {
            ron::from_str::<ron::Value>(content).expect("valid RON");
            let errors: Vec<_> = validate_ron_with_analyzer(content, None, &type_info, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .collect();
            assert!(
                errors.is_empty(),
                "{content}: expected no errors, got {errors:?}"
            );
        }

        // ...and the fields after one are still checked.
        let content = r#"Db(host: r"h", user: "u", port: "x")"#;
        let diagnostics = validate_ron_with_analyzer(content, None, &type_info, &analyzer);
        assert!(
            diagnostics
                .iter()
                .any(|d| d.message.contains("expected u16, got string")),
            "got {diagnostics:?}"
        );
    }

    #[test]
    fn test_unknown_field_suggests_closest() {
        let analyzer = RustAnalyzer::new();
        let type_info = TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "ephemeral".to_string(),
                    type_name: "bool".to_string(),
                    ..Default::default()
                },
                FieldInfo {
                    name: "timeout".to_string(),
                    type_name: "u32".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };

        // A typo in a known field should be reported with a suggestion.
        let content = "(\n    ephemerl: true,\n)";
        let diagnostics = validate_ron_with_analyzer(content, None, &type_info, &analyzer);
        assert!(
            diagnostics.iter().any(|d| d
                .message
                .contains("Unknown field 'ephemerl' (did you mean 'ephemeral'?)")),
            "Should suggest 'ephemeral'. Got: {:?}",
            diagnostics
        );

        // A field bearing no resemblance to any known field gets no suggestion.
        let content = "(\n    hostname: true,\n)";
        let diagnostics = validate_ron_with_analyzer(content, None, &type_info, &analyzer);
        assert!(
            diagnostics
                .iter()
                .any(|d| d.message == "Unknown field 'hostname'"),
            "Unrelated field should have no suggestion. Got: {:?}",
            diagnostics
        );
    }

    /// A variant whose fields serde renames — by its own `rename_all` or the
    /// enum's `rename_all_fields` — takes them under the renamed spelling and
    /// no other, as `ron` does: `Fast(maxRetries: 3)` loads, and
    /// `Fast(max_retries: 3)` fails with "missing field `maxRetries`".
    #[test]
    fn test_variant_fields_take_the_variant_rename_all_spelling() {
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "Mode".to_string(),
            kind: TypeKind::Enum(vec![EnumVariant {
                name: "Fast".to_string(),
                fields: vec![FieldInfo {
                    name: "max_retries".to_string(),
                    type_name: "u32".to_string(),
                    ..Default::default()
                }],
                rename_all: Some("camelCase".to_string()),
                ..Default::default()
            }]),
            ..Default::default()
        });
        let config = TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "mode".to_string(),
                type_name: "Mode".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let errors = |content: &str| -> Vec<String> {
            validate_ron_with_analyzer(content, None, &config, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| d.message)
                .collect()
        };

        assert_eq!(
            errors("Config(mode: Fast(maxRetries: 3))"),
            Vec::<String>::new()
        );
        assert_eq!(
            errors("Config(mode: Fast(max_retries: 3))"),
            [
                "Unknown field 'max_retries' in variant 'Fast' (did you mean 'maxRetries'?)",
                "Required fields in variant 'Fast': maxRetries",
            ]
        );
    }

    /// A struct variant spells out named fields exactly the way a struct value
    /// does, so it goes through the same validator: its field values are
    /// type-checked, recursed into, and reported at their own position — not at
    /// the top of the file — wherever in the document the variant appears.
    #[test]
    fn test_variant_fields_validated_like_struct_fields() {
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "Leaf".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "port".to_string(),
                type_name: "u16".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Mode".to_string(),
            kind: TypeKind::Enum(vec![EnumVariant {
                name: "Tuned".to_string(),
                fields: vec![
                    FieldInfo {
                        name: "retries".to_string(),
                        type_name: "u32".to_string(),
                        ..Default::default()
                    },
                    FieldInfo {
                        name: "inner".to_string(),
                        type_name: "Leaf".to_string(),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }]),
            ..Default::default()
        });
        let mode = analyzer.get_type_info("Mode").unwrap().clone();
        let config = TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "mode".to_string(),
                type_name: "Mode".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        };

        // The same variant as the document root, and as a nested field value.
        let as_root = (
            "Tuned(\n    retries: \"x\",\n    inner: (port: \"80\"),\n)",
            &mode,
            1,
        );
        let as_nested = (
            "Config(\n    mode: Tuned(\n        retries: \"x\",\n        inner: (port: \"80\"),\n    ),\n)",
            &config,
            2,
        );

        for (content, root_type, retries_line) in [as_root, as_nested] {
            let diagnostics = validate_ron_with_analyzer(content, None, root_type, &analyzer);

            let retries = diagnostics
                .iter()
                .find(|d| d.message.contains("expected u32, got string"))
                .unwrap_or_else(|| {
                    panic!("a variant field's own type must be checked. Got: {diagnostics:?}")
                });
            assert_eq!(
                retries.range.start.line, retries_line,
                "the mismatch belongs on the offending line, not the top of the file"
            );

            assert!(
                diagnostics
                    .iter()
                    .any(|d| d.message.contains("expected u16, got string")),
                "a struct nested inside a variant field must be validated too. Got: {diagnostics:?}"
            );
        }

        // A required field the variant is missing is reported at the variant's
        // own name, and names the variant it belongs to.
        let diagnostics = validate_ron_with_analyzer(
            "Config(\n    mode: Tuned(retries: 1),\n)",
            None,
            &config,
            &analyzer,
        );
        let missing_code = code(codes::MISSING_REQUIRED_FIELD);
        let missing = diagnostics
            .iter()
            .find(|d| d.code == missing_code)
            .unwrap_or_else(|| panic!("a missing variant field must error. Got: {diagnostics:?}"));
        assert_eq!(missing.message, "Required fields in variant 'Tuned': inner");
        assert_eq!(missing.range.start, Position::new(1, 10));

        // ...and the complete variant raises nothing, at either depth.
        for content in [
            "Config(\n    mode: Tuned(retries: 1, inner: (port: 80)),\n)",
            "Config(\n    mode: Tuned(retries: 1, inner: Leaf(port: 80)),\n)",
        ] {
            let diagnostics = validate_ron_with_analyzer(content, None, &config, &analyzer);
            assert!(
                !diagnostics
                    .iter()
                    .any(|d| d.severity == Some(DiagnosticSeverity::ERROR)),
                "'{content}' is valid and should raise nothing. Got: {diagnostics:?}"
            );
        }
    }

    /// End to end from Rust source: a field read through `#[serde(with)]` or
    /// `#[serde(deserialize_with)]` is written the way that function reads it,
    /// which the type it returns says nothing about. `humantime_serde` on a
    /// `Duration` is how most configuration files come to hold `"30s"`, and
    /// every such field came back `expected Duration, got string` on a file
    /// the application loads — or `unknown-type`, for a timestamp out of a
    /// crate the build script never read.
    #[cfg(feature = "analyze")]
    #[test]
    fn test_custom_deserialized_field_is_not_held_to_its_declared_type() {
        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "crate",
                r#"
                #[derive(Deserialize)]
                pub struct Config {
                    #[serde(with = "humantime_serde")]
                    pub timeout: Duration,
                    #[serde(deserialize_with = "level_from_name")]
                    pub level: u8,
                    #[serde(with = "time::serde::rfc3339")]
                    pub started: OffsetDateTime,
                    #[serde(default, deserialize_with = "optional_secs")]
                    pub linger: Option<Duration>,
                    pub port: u16,
                    pub grace: Grace,
                    pub retry: Retry,
                }

                #[derive(Deserialize)]
                pub struct Grace(#[serde(with = "humantime_serde")] pub Duration);

                #[derive(Deserialize)]
                pub enum Retry {
                    Never,
                    After(#[serde(with = "humantime_serde")] Duration, u8),
                    Every {
                        #[serde(with = "humantime_serde")]
                        interval: Duration,
                    },
                }
                "#,
            )
            .unwrap();
        let root = analyzer.get_type_info("crate::Config").expect("Config");

        let errors = |content: &str| {
            validate_ron_with_analyzer(content, None, root, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| d.message)
                .collect::<Vec<_>>()
        };
        let document = |port: &str, grace: &str, retry: &str| {
            format!(
                "Config(\n    timeout: \"30s\",\n    level: \"debug\",\n    \
                 started: \"2026-01-01T00:00:00Z\",\n    port: {port},\n    \
                 grace: {grace},\n    retry: {retry},\n)"
            )
        };

        // Every spelling here is one the declared type would refuse.
        // `Grace` is a newtype, written as the value it holds alone.
        for retry in ["After(\"1s\", 3)", "Every(interval: \"1s\")", "Never"] {
            let content = document("80", "\"5s\"", retry);
            assert_eq!(errors(&content), Vec::<String>::new(), "{content}");
        }
        let content = "Config(timeout: 30, level: Debug, started: 0, linger: 5, port: 80, \
                       grace: 5, retry: Never)";
        assert_eq!(errors(content), Vec::<String>::new());

        // What sits next to such a field is checked as before: a plain field,
        // the position after it, how many positions there are, and the
        // newtype's name, which no function of the consumer's gets to read.
        assert_eq!(
            errors(&document("\"80\"", "\"5s\"", "After(\"1s\", 300)")),
            vec![
                "Type mismatch: expected u16, got string".to_string(),
                "Type mismatch: 300 is out of range for u8".to_string(),
            ]
        );
        assert_eq!(
            errors(&document("80", "Grace(\"5s\")", "After(\"1s\")")),
            vec![
                "Type mismatch: Grace is written as the value it holds alone, without Grace(..)"
                    .to_string(),
                "Type mismatch: expected 2 elements for variant 'After', got 1".to_string(),
            ]
        );
    }

    /// End to end from Rust source: a *variant* read through `#[serde(with)]`
    /// or `#[serde(deserialize_with)]` hands its whole content to the function,
    /// as a newtype variant does, whatever fields it declares — so a
    /// `Pair(u8, u8)` parsed from a string is written `Pair("1,2")`, and even a
    /// unit variant takes parentheses. Each of these came back as the wrong
    /// arity, the wrong shape or a unit variant with data, on a file `ron` loads.
    #[cfg(feature = "analyze")]
    #[test]
    fn test_custom_deserialized_variant_is_not_held_to_its_fields() {
        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "crate",
                r#"
                #[derive(Deserialize)]
                pub struct Config { pub op: Op }

                #[derive(Deserialize)]
                pub enum Op {
                    #[serde(deserialize_with = "parse_u32")]
                    Parsed(u32),
                    #[serde(deserialize_with = "parse_pair")]
                    Pair(u8, u8),
                    #[serde(with = "point")]
                    Point { x: u8, y: u8 },
                    #[serde(deserialize_with = "any_string")]
                    Nothing,
                    #[serde(deserialize_with = "external")]
                    External(OffsetDateTime),
                    Plain(u32),
                }
                "#,
            )
            .unwrap();
        let root = analyzer.get_type_info("crate::Config").expect("Config");

        let errors = |op: &str| {
            let content = format!("Config(op: {op})");
            validate_ron_with_analyzer(&content, None, root, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| d.message)
                .collect::<Vec<_>>()
        };

        for op in [
            "Parsed(\"5\")",
            "Pair(\"1,2\")",
            "Point(\"1,2\")",
            "Nothing(\"x\")",
            "External(\"2026-01-01T00:00:00Z\")",
        ] {
            assert_eq!(errors(op), Vec::<String>::new(), "{op}");
        }
        // Its declared field types need no registering: nothing is held to them.
        assert_eq!(analyzer.validate_field_types(), Vec::new());

        // `ron` still wants the parentheses the function's value goes in, and
        // a variant without the attribute is checked as before.
        assert_eq!(
            errors("Nothing"),
            vec![
                "Variant 'Nothing' carries data and must be written with parentheses: Nothing(...)"
                    .to_string()
            ]
        );
        assert_eq!(
            errors("Plain(\"5\")"),
            vec!["Type mismatch: expected u32, got string".to_string()]
        );
    }

    /// End to end from Rust source: a type with a `Deserialize` of its own is
    /// written the way that code reads it, which its declaration says nothing
    /// about. A byte size parsed from `"10k"` is the usual one, and every
    /// value written for it came back `expected Size, got string` on a file
    /// the application loads — as a field, and inside every wrapper,
    /// collection and variant that holds one.
    #[cfg(feature = "analyze")]
    #[test]
    fn test_custom_deserialized_type_is_not_held_to_its_declaration() {
        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "crate",
                r#"
                pub struct Size { pub bytes: u64 }
                impl<'de> Deserialize<'de> for Size {
                    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                        String::deserialize(d)?.parse().map_err(D::Error::custom)
                    }
                }

                #[derive(Deserialize)]
                #[serde(try_from = "String")]
                pub struct Pattern { regex: Regex }

                #[derive(Deserialize_repr)]
                #[repr(u8)]
                pub enum Priority { Low = 1, High = 2 }

                #[derive(Deserialize)]
                pub enum Limit {
                    Unlimited,
                    Upto(Size),
                    Between { low: Size, high: Size },
                }

                #[derive(Deserialize)]
                pub struct Config {
                    pub size: Size,
                    pub pattern: Pattern,
                    pub priority: Priority,
                    pub limit: Limit,
                    pub port: u16,
                    #[serde(default)]
                    pub cache: Option<Size>,
                    #[serde(default)]
                    pub quotas: HashMap<String, Size>,
                    #[serde(default)]
                    pub steps: Vec<(Size, u8)>,
                }
                "#,
            )
            .unwrap();
        let root = analyzer.get_type_info("crate::Config").expect("Config");

        let errors = |content: &str| {
            validate_ron_with_analyzer(content, None, root, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| d.message)
                .collect::<Vec<_>>()
        };
        let document = |limit: &str, port: &str, rest: &str| {
            format!(
                "Config(\n    size: \"10k\",\n    pattern: \"^a+$\",\n    priority: 2,\n    \
                 limit: {limit},\n    port: {port},\n    {rest}\n)"
            )
        };

        // Every spelling of a `Size` here is one its declaration would refuse.
        for limit in [
            "Upto(\"1k\")",
            "Between(low: \"1k\", high: \"2k\")",
            "Unlimited",
        ] {
            let content = document(limit, "80", "");
            assert_eq!(errors(&content), Vec::<String>::new(), "{content}");
        }
        for rest in [
            "cache: Some(\"1k\"),",
            "quotas: {\"a\": \"1k\", \"b\": 2048},",
            "steps: [(\"1k\", 1), (Size(bytes: 2), 2)],",
        ] {
            let content = document("Unlimited", "80", rest);
            assert_eq!(errors(&content), Vec::<String>::new(), "{content}");
        }
        // Whatever is written in a newtype variant's parentheses is that
        // code's to read as well: `unwrap_variant_newtypes` hands it all of
        // them, so it may take named fields or several values from there.
        for limit in ["Upto(octets: 1024)", "Upto(\"1k\", \"2k\")"] {
            let content = document(limit, "80", "");
            assert_eq!(errors(&content), Vec::<String>::new(), "{content}");
        }

        // What sits next to such a value is checked as before: a plain field,
        // the key and the position beside one.
        assert_eq!(
            errors(&document("Upto(\"1k\")", "\"80\"", "")),
            vec!["Type mismatch: expected u16, got string".to_string()]
        );
        assert_eq!(
            errors(&document(
                "Between(low: \"1k\")",
                "80",
                "quotas: {1: \"1k\"}, steps: [(\"1k\", 300)],"
            )),
            vec![
                "Required fields in variant 'Between': high".to_string(),
                "Type mismatch: expected String, got number".to_string(),
                "Type mismatch: 300 is out of range for u8".to_string(),
            ]
        );
    }

    /// End to end from Rust source: a `ron::Value` or `serde_json::Value`
    /// field is where a configuration keeps free-form data, and it reads
    /// whatever is written for it. Neither is a type the build script can
    /// register, and every one used to come back `unknown-type` — at each
    /// value, in each position — on a document the application loads.
    /// `ron::Map` takes any map, and only a map.
    #[cfg(feature = "analyze")]
    #[test]
    fn test_any_value_types_take_whatever_is_written() {
        #[derive(serde::Deserialize)]
        #[allow(dead_code)]
        struct Config {
            extra: ron::Value,
            meta: std::collections::HashMap<String, ron::Value>,
            json: Option<serde_json::Value>,
            list: Vec<ron::Value>,
            pair: (u8, ron::Value),
            plugin: Plugin,
            keyed: std::collections::HashMap<ron::Value, u8>,
            #[serde(default)]
            map: ron::Map,
        }
        #[derive(serde::Deserialize)]
        #[allow(dead_code)]
        enum Plugin {
            Raw(ron::Value),
            Named {
                settings: serde_json::Value,
                port: u16,
            },
        }

        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "crate",
                r#"
                use ron::Value;
                use serde_json::value::Value as Json;

                #[derive(Deserialize)]
                pub struct Config {
                    pub extra: ron::Value,
                    pub meta: HashMap<String, Value>,
                    pub json: Option<Json>,
                    pub list: Vec<ron::value::Value>,
                    pub pair: (u8, ron::Value),
                    pub plugin: Plugin,
                    pub keyed: HashMap<ron::Value, u8>,
                    #[serde(default)]
                    pub map: ron::Map,
                }

                #[derive(Deserialize)]
                pub enum Plugin {
                    Raw(ron::Value),
                    Named { settings: serde_json::Value, port: u16 },
                }
                "#,
            )
            .unwrap();
        let root = analyzer.get_type_info("crate::Config").expect("Config");

        let errors = |content: &str| {
            validate_ron_with_analyzer(content, None, root, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| d.message)
                .collect::<Vec<_>>()
        };
        let document = |pair: &str, plugin: &str, map: &str| {
            format!(
                "Config(\n    extra: Named(x: [1, \"a\"], y: {{1: ()}}),\n    \
                 meta: {{\"a\": Foo(1), \"b\": \"s\", \"c\": None}},\n    \
                 json: Some({{\"k\": [true, 1.5]}}),\n    list: [1, \"two\", (a: 3), Bare],\n    \
                 pair: {pair},\n    plugin: {plugin},\n    \
                 keyed: {{(1, 2): 3, \"k\": 4}},\n    map: {map},\n)"
            )
        };

        // Every one of these `ron` loads, and so does the server.
        for content in [
            document("(1, [true])", "Raw(Anything(1))", "{}"),
            document(
                "(1, ())",
                "Named(settings: (a: 1), port: 3)",
                "{\"q\": 1, 2: [3]}",
            ),
        ] {
            ron::from_str::<Config>(&content).unwrap_or_else(|e| panic!("{content}: {e}"));
            assert_eq!(errors(&content), Vec::<String>::new(), "{content}");
        }

        // What sits next to such a value is checked as before, and a
        // `ron::Map` is held to the braces `ron` requires of it.
        for (content, expected) in [
            (
                document("(300, 1)", "Named(settings: 1, port: \"x\")", "{}"),
                vec![
                    "Type mismatch: 300 is out of range for u8",
                    "Type mismatch: expected u16, got string",
                ],
            ),
            (
                document("(1, 1)", "Raw(1)", "(a: 1)"),
                vec![
                    "Type mismatch: BTreeMap<ron::Value,ron::Value> is written as a map, \
                     in braces, not as a struct",
                ],
            ),
            (
                document("(1, 1)", "Raw(1)", "[1]"),
                vec!["Type mismatch: expected BTreeMap<ron::Value,ron::Value>, got array"],
            ),
        ] {
            assert!(ron::from_str::<Config>(&content).is_err(), "{content}");
            assert_eq!(errors(&content), expected, "{content}");
        }
    }

    /// An `Option` field is filled in with `None` when the document leaves it
    /// out — by serde, when serde reads the field. One handed to a
    /// `deserialize_with` function is a "missing field" error like any other
    /// unless it carries a `#[serde(default)]` as well, so leaving it out is
    /// reported.
    #[cfg(feature = "analyze")]
    #[test]
    fn test_custom_deserialized_option_is_required_without_a_default() {
        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "crate",
                r#"
                #[derive(Deserialize)]
                pub struct Config {
                    pub plain: Option<u8>,
                    #[serde(deserialize_with = "optional_secs")]
                    pub required: Option<Duration>,
                    #[serde(default, with = "humantime_serde")]
                    pub defaulted: Option<Duration>,
                }
                "#,
            )
            .unwrap();
        let root = analyzer.get_type_info("crate::Config").expect("Config");

        let errors = |content: &str| {
            validate_ron_with_analyzer(content, None, root, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| d.message)
                .collect::<Vec<_>>()
        };

        assert_eq!(errors("Config()"), vec!["Required fields: required"]);
        assert_eq!(errors("Config(required: \"5s\")"), Vec::<String>::new());
    }

    /// End to end from Rust source: `#[derive(Default)]` on a config struct must
    /// not suppress the missing-field diagnostic. `#[derive(Debug, Clone,
    /// Default, Serialize, Deserialize)]` is the standard shape of a config
    /// type — the README's own example and this repository's example types both
    /// use it — so folding the derive into "has a default" meant
    /// `missing-required-field` never fired for anybody, while serde went on
    /// refusing to deserialize the file.
    #[cfg(feature = "analyze")]
    #[test]
    fn test_derive_default_still_requires_fields() {
        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "crate",
                r#"
                #[derive(Debug, Clone, Default, Serialize, Deserialize)]
                pub struct AppConfig {
                    #[serde(default)]
                    pub debug: bool,
                    pub port: u16,
                    pub server: ServerConfig,
                }

                #[derive(Debug, Clone, Default, Serialize, Deserialize)]
                pub struct ServerConfig {
                    pub host: String,
                    #[serde(default)]
                    pub mode: String,
                }

                #[derive(Debug, Clone, Default, Serialize, Deserialize)]
                #[serde(default)]
                pub struct Tunables {
                    pub retries: u32,
                }
                "#,
            )
            .unwrap();

        let root = analyzer
            .get_type_info("crate::AppConfig")
            .expect("AppConfig")
            .clone();

        // `port` is absent at the root and `host` is absent in the nested
        // struct. Both are required, at both depths.
        let missing = |content: &'static str| {
            validate_ron_with_analyzer(content, None, &root, &analyzer)
                .into_iter()
                .filter(|d| d.code == code(codes::MISSING_REQUIRED_FIELD))
                .map(|d| d.message)
                .collect::<Vec<_>>()
        };

        let no_port = "AppConfig(\n    debug: true,\n    server: ServerConfig(host: \"x\"),\n)";
        let no_host = "AppConfig(\n    port: 80,\n    server: ServerConfig(mode: \"fast\"),\n)";
        let complete = "AppConfig(\n    port: 80,\n    server: ServerConfig(host: \"x\"),\n)";

        assert_eq!(
            missing(no_port),
            vec!["Required fields: port".to_string()],
            "a root struct that merely derives Default still requires its fields"
        );
        assert_eq!(
            missing(no_host),
            vec!["Required fields: host".to_string()],
            "a nested struct that merely derives Default still requires its fields"
        );

        // The fully specified document is still clean.
        assert!(missing(complete).is_empty());

        // A container `#[serde(default)]` does still excuse everything.
        let tunables = analyzer.get_type_info("crate::Tunables").expect("Tunables");
        assert!(
            validate_ron_with_analyzer("Tunables()", None, tunables, &analyzer)
                .iter()
                .all(|d| d.code != code(codes::MISSING_REQUIRED_FIELD)),
            "container #[serde(default)] still makes every field optional"
        );
    }

    /// A tuple variant's payload is matched to its positional fields in order
    /// and checked against their declared types, like any other value.
    #[test]
    fn test_tuple_variant_payload_type_checked() {
        let analyzer = RustAnalyzer::new();
        let type_info = TypeInfo {
            name: "Value".to_string(),
            kind: TypeKind::Enum(vec![EnumVariant {
                name: "Pair".to_string(),
                fields: vec![
                    FieldInfo {
                        name: "0".to_string(),
                        type_name: "i32".to_string(),
                        ..Default::default()
                    },
                    FieldInfo {
                        name: "1".to_string(),
                        type_name: "String".to_string(),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }]),
            ..Default::default()
        };

        let diagnostics =
            validate_ron_with_analyzer(r#"Pair(1, "a")"#, None, &type_info, &analyzer);
        assert!(
            !diagnostics
                .iter()
                .any(|d| d.severity == Some(DiagnosticSeverity::ERROR)),
            "a well-typed payload should raise nothing. Got: {diagnostics:?}"
        );

        // The second element is declared String, so a number is wrong — and the
        // error belongs at that element, not at the start of the variant.
        let diagnostics = validate_ron_with_analyzer("Pair(1, 2)", None, &type_info, &analyzer);
        let mismatch = diagnostics
            .iter()
            .find(|d| d.message.contains("expected String, got number"))
            .unwrap_or_else(|| {
                panic!("a tuple variant's payload must be checked. Got: {diagnostics:?}")
            });
        assert_eq!(mismatch.range.start, Position::new(0, 8));
    }

    /// A tuple struct's value and a tuple variant's payload are held to the
    /// number of positions they declare and to each position's type, wherever
    /// they sit: `ron` refuses every one of the documents below that this
    /// reports, and loads every one it doesn't. Until this was checked, only a
    /// tuple *variant*'s element types were, and `route: ("a")`,
    /// `routes: [("a", "b")]` or `shape: Rect(1)` passed as clean.
    #[test]
    fn test_tuple_struct_and_variant_arity_and_elements() {
        let mut analyzer = RustAnalyzer::new();
        let positional = |types: &[&str], has_default: bool| -> Vec<FieldInfo> {
            types
                .iter()
                .enumerate()
                .map(|(i, t)| FieldInfo {
                    name: i.to_string(),
                    type_name: t.to_string(),
                    has_default,
                    ..Default::default()
                })
                .collect()
        };
        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            has_default: true,
            ..Default::default()
        };
        analyzer.add_type(TypeInfo {
            name: "crate::Route".to_string(),
            kind: TypeKind::Struct(positional(&["String", "u32"], false)),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "crate::Port".to_string(),
            kind: TypeKind::Struct(positional(&["u16"], false)),
            ..Default::default()
        });
        // `#[serde(default)]` on the container: serde fills in what is left out.
        analyzer.add_type(TypeInfo {
            name: "crate::Pad".to_string(),
            kind: TypeKind::Struct(positional(&["u8", "u8"], false)),
            has_default: true,
            ..Default::default()
        });
        // `#[serde(default)]` on the second position only.
        let mut trailing = positional(&["u8", "u8"], false);
        trailing[1].has_default = true;
        analyzer.add_type(TypeInfo {
            name: "crate::Trailing".to_string(),
            kind: TypeKind::Struct(trailing),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "crate::Shape".to_string(),
            kind: TypeKind::Enum(vec![EnumVariant {
                name: "Rect".to_string(),
                fields: positional(&["u32", "u32"], false),
                ..Default::default()
            }]),
            ..Default::default()
        });
        let root = TypeInfo {
            name: "crate::R".to_string(),
            kind: TypeKind::Struct(vec![
                field("route", "Route"),
                field("routes", "HashMap<String, Route>"),
                field("list", "Vec<Route>"),
                field("port", "Option<Port>"),
                field("pad", "Pad"),
                field("trailing", "Trailing"),
                field("shape", "Shape"),
            ]),
            ..Default::default()
        };
        let errors = |content: &str| -> Vec<(Position, String)> {
            validate_ron_with_analyzer(content, None, &root, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| (d.range.start, d.message))
                .collect()
        };

        for content in [
            r#"R(route: Route("a", 1), list: [("a", 1)], routes: {"k": ("a", 2)})"#,
            r#"R(route: ("a", 1,), port: Some(80), shape: Rect(1, 2))"#,
            "R(pad: Pad(), trailing: Trailing(1))",
            "R(pad: (1, 2), trailing: (1, 2))",
        ] {
            assert_eq!(errors(content), Vec::new(), "{content}");
        }

        let mismatch =
            |column, tail: &str| vec![(Position::new(0, column), format!("Type mismatch: {tail}"))];
        let cases = [
            (
                r#"R(route: ("a", "b"))"#,
                mismatch(15, "expected u32, got string"),
            ),
            (
                r#"R(route: Route("a"))"#,
                mismatch(9, "expected 2 elements for Route, got 1"),
            ),
            (
                r#"R(route: ("a", 1, 2))"#,
                mismatch(9, "expected 2 elements for Route, got 3"),
            ),
            (
                "R(route: ())",
                mismatch(9, "expected 2 elements for Route, got 0"),
            ),
            (
                r#"R(list: [("a", "b")])"#,
                mismatch(15, "expected u32, got string"),
            ),
            (
                r#"R(routes: {"k": Route()})"#,
                mismatch(16, "expected 2 elements for Route, got 0"),
            ),
            (
                "R(port: Some())",
                mismatch(8, "expected 1 element for Some, got 0"),
            ),
            (
                r#"R(port: Some("x"))"#,
                mismatch(13, "expected u16, got string"),
            ),
            (
                "R(pad: (1, 2, 3))",
                mismatch(7, "expected at most 2 elements for Pad, got 3"),
            ),
            (
                "R(trailing: Trailing())",
                mismatch(12, "expected 1 to 2 elements for Trailing, got 0"),
            ),
            (
                "R(shape: Rect(1))",
                mismatch(9, "expected 2 elements for variant 'Rect', got 1"),
            ),
            (
                "R(shape: Rect(1, 2, 3))",
                mismatch(9, "expected 2 elements for variant 'Rect', got 3"),
            ),
            (
                "R(route: Route(a: 1, b: 2))",
                mismatch(
                    9,
                    "Route is written with its values in order, not with named fields",
                ),
            ),
        ];
        for (content, expected) in cases {
            assert_eq!(errors(content), expected, "{content}");
        }

        // A newtype *struct* is written as the `u16` it holds, under
        // `unwrap_newtypes`: `ron` refuses it with its name in front.
        assert_eq!(
            errors("R(port: Some(Port(80)))"),
            mismatch(
                13,
                "Port is written as the value it holds alone, without Port(..)"
            )
        );
        assert_eq!(
            errors("R(port: Some(a: 1))"),
            mismatch(
                8,
                "Some is written with its value alone, not with named fields"
            )
        );
    }

    /// `unwrap_variant_newtypes`, which every document is read with, has a
    /// newtype variant that holds a struct written with that struct's fields,
    /// `V(a: 1)` for what would otherwise be `V(Inner(a: 1))`. Those fields
    /// used to be waved through unchecked whatever the variant held, so
    /// `Sleep(secs: 5)` for a `Sleep(u64)` and `V(b: 1)` for an `Inner { a }`
    /// both came back clean and then failed to load. Each case agrees with
    /// `ron` 0.12.
    #[test]
    fn test_newtype_variant_written_with_named_fields() {
        let mut analyzer = RustAnalyzer::new();
        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };
        let newtype = |name: &str, type_name: &str| EnumVariant {
            name: name.to_string(),
            fields: vec![field("0", type_name)],
            ..Default::default()
        };
        analyzer.add_type(TypeInfo {
            name: "crate::Inner".to_string(),
            kind: TypeKind::Struct(vec![field("a", "u8")]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "crate::Step".to_string(),
            kind: TypeKind::Enum(vec![
                newtype("Sleep", "u64"),
                newtype("Run", "Inner"),
                newtype("Boxed", "Box<Inner>"),
                newtype("Maybe", "Option<Inner>"),
                // Only the outermost name loses its module path when it is
                // normalized; the `Box` inside has to be seen through as well.
                newtype("Qualified", "Option<std::boxed::Box<Inner>>"),
                newtype("Opaque", "Unregistered"),
            ]),
            ..Default::default()
        });
        let root = TypeInfo {
            name: "crate::R".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                has_default: true,
                ..field("step", "Step")
            }]),
            ..Default::default()
        };
        let errors = |content: &str| -> Vec<(Position, String)> {
            validate_ron_with_analyzer(content, None, &root, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| (d.range.start, d.message))
                .collect()
        };

        for content in [
            "R(step: Run(a: 1))",
            "R(step: Boxed(a: 1))",
            "R(step: Maybe(a: 1))",
            "R(step: Qualified(a: 1))",
            // Nothing to hold the fields to, so nothing is reported.
            "R(step: Opaque(x: 1))",
        ] {
            assert_eq!(errors(content), Vec::new(), "{content}");
        }

        assert_eq!(
            errors("R(step: Sleep(secs: 5))"),
            vec![(
                Position::new(0, 8),
                "Type mismatch: variant 'Sleep' is written with its value alone, not with named fields"
                    .to_string()
            )]
        );
        // The unwrapped fields are the struct's, and held to it.
        assert_eq!(
            errors("R(step: Run(b: 1))"),
            vec![
                (Position::new(0, 12), "Unknown field 'b'".to_string()),
                (Position::new(0, 8), "Required fields: a".to_string()),
            ]
        );
        assert_eq!(
            errors("R(step: Boxed(a: 300))"),
            vec![(
                Position::new(0, 17),
                "Type mismatch: 300 is out of range for u8".to_string()
            )]
        );
        assert_eq!(
            errors("R(step: Qualified(b: 1))"),
            vec![
                (Position::new(0, 18), "Unknown field 'b'".to_string()),
                (Position::new(0, 8), "Required fields: a".to_string()),
            ]
        );
    }

    #[test]
    fn test_unknown_variant_suggests_closest() {
        let analyzer = RustAnalyzer::new();
        let type_info = TypeInfo {
            name: "Mode".to_string(),
            kind: TypeKind::Enum(vec![
                EnumVariant {
                    name: "Ephemeral".to_string(),
                    ..Default::default()
                },
                EnumVariant {
                    name: "Persistent".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };

        let diagnostics = validate_ron_with_analyzer("Ephemerl", None, &type_info, &analyzer);
        assert!(
            diagnostics
                .iter()
                .any(|d| d.message.contains("(did you mean 'Ephemeral'?)")),
            "Should suggest 'Ephemeral'. Got: {:?}",
            diagnostics
        );
    }

    /// A diagnostic's range is a column in UTF-16 code units, which is what an
    /// editor slices the line with. Reporting tree-sitter's byte column instead
    /// put the squiggle one column right for every extra byte earlier on the
    /// line, so a document with an accented or emoji string value underlined
    /// the wrong text.
    #[test]
    fn test_diagnostic_columns_are_utf16() {
        let analyzer = RustAnalyzer::new();
        let type_info = TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "host".to_string(),
                    type_name: "String".to_string(),
                    has_default: true,
                    ..Default::default()
                },
                FieldInfo {
                    name: "port".to_string(),
                    type_name: "u16".to_string(),
                    has_default: true,
                    ..Default::default()
                },
            ]),
            has_default: true,
            ..Default::default()
        };

        // `ü` is two bytes; `🚀` is four bytes and two UTF-16 code units.
        for host in ["x", "münchen", "🚀"] {
            let content = format!("Config(host: \"{host}\", bogus: 1, port: 80)");
            let diagnostics = validate_ron_with_analyzer(&content, None, &type_info, &analyzer);

            let unknown = diagnostics
                .iter()
                .find(|d| d.code == code(codes::UNKNOWN_FIELD))
                .unwrap_or_else(|| panic!("'bogus' must be reported. Got: {diagnostics:?}"));

            // Slice the line the way a client does: by UTF-16 code units.
            let units: Vec<u16> = content.encode_utf16().collect();
            let start = unknown.range.start.character as usize;
            let end = unknown.range.end.character as usize;
            let under = String::from_utf16(&units[start..end]).unwrap();
            assert_eq!(
                under, "bogus",
                "the squiggle must cover the offending field"
            );
        }
    }

    /// The same for a type mismatch, whose range is clipped to the value's
    /// first line.
    #[test]
    fn test_type_mismatch_columns_are_utf16() {
        let analyzer = RustAnalyzer::new();
        let type_info = TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "host".to_string(),
                    type_name: "String".to_string(),
                    has_default: true,
                    ..Default::default()
                },
                FieldInfo {
                    name: "port".to_string(),
                    type_name: "u16".to_string(),
                    has_default: true,
                    ..Default::default()
                },
            ]),
            has_default: true,
            ..Default::default()
        };

        let content = "Config(host: \"🚀\", port: \"nope\")";
        let diagnostics = validate_ron_with_analyzer(content, None, &type_info, &analyzer);
        let mismatch = diagnostics
            .iter()
            .find(|d| d.code == code(codes::TYPE_MISMATCH))
            .unwrap_or_else(|| panic!("the port value must be reported. Got: {diagnostics:?}"));

        let units: Vec<u16> = content.encode_utf16().collect();
        let under = String::from_utf16(
            &units[mismatch.range.start.character as usize..mismatch.range.end.character as usize],
        )
        .unwrap();
        assert_eq!(under, "\"nope\"");
    }

    /// `Config(mode: Mode, server: Server)`, with a second struct `Other` that
    /// happens to have the same field as `Server`, and a third, `Route`, that
    /// shares none of them — so that a value naming the wrong type can be
    /// tested both where its fields would pass as `Server`'s and where they
    /// would not.
    fn named_value_fixture() -> (TypeInfo, RustAnalyzer) {
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "Mode".to_string(),
            kind: TypeKind::Enum(vec![
                EnumVariant {
                    name: "Ephemeral".to_string(),
                    ..Default::default()
                },
                EnumVariant {
                    name: "Persistent".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        });
        for name in ["Server", "Other"] {
            analyzer.add_type(TypeInfo {
                name: name.to_string(),
                kind: TypeKind::Struct(vec![FieldInfo {
                    name: "host".to_string(),
                    type_name: "String".to_string(),
                    ..Default::default()
                }]),
                ..Default::default()
            });
        }
        analyzer.add_type(TypeInfo {
            name: "Route".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "backend".to_string(),
                type_name: "String".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        });
        let config = TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "mode".to_string(),
                    type_name: "Mode".to_string(),
                    ..Default::default()
                },
                FieldInfo {
                    name: "server".to_string(),
                    type_name: "Server".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        (config, analyzer)
    }

    /// The type-mismatch messages for a document, in order.
    fn type_mismatches(content: &str) -> Vec<String> {
        let (config, analyzer) = named_value_fixture();
        validate_ron_with_analyzer(content, None, &config, &analyzer)
            .into_iter()
            .filter(|d| d.code == code(codes::TYPE_MISMATCH))
            .map(|d| d.message)
            .collect()
    }

    /// A struct value is held to the name it writes *before* its fields are
    /// walked, the way an enum value is held to the variant it names. `ron`
    /// refuses `Route(..)` written for a `Server` field without reading a field
    /// (`ExpectedDifferentStructName`), so the fields inside are `Route`'s, not
    /// `Server`'s gone wrong. Walking them as `Server`'s used to report an
    /// unknown `backend` and a missing `host` — and, since the name check only
    /// ran once the walk had found nothing, never the mistake actually made.
    /// The same cascade hid an unregistered name entirely: `Bogus(backend: "x")`
    /// came back as one unknown field.
    ///
    /// The check reaches every nested struct value by the one path they share:
    /// a field's value, an element of a `Vec`, the contents of a `Some(..)`.
    #[test]
    fn test_wrong_struct_name_is_reported_instead_of_its_fields() {
        let (_, analyzer) = named_value_fixture();
        let config = TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "server".to_string(),
                    type_name: "Server".to_string(),
                    ..Default::default()
                },
                FieldInfo {
                    name: "servers".to_string(),
                    type_name: "Vec<Server>".to_string(),
                    ..Default::default()
                },
                FieldInfo {
                    name: "fallback".to_string(),
                    type_name: "Option<Server>".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };

        for (content, expected) in [
            (
                r#"Config(server: Route(backend: "x"), servers: [], fallback: None)"#,
                "Type mismatch: expected Server, got Route",
            ),
            (
                r#"Config(server: Bogus(backend: "x"), servers: [], fallback: None)"#,
                "Type mismatch: unknown type 'Bogus'",
            ),
            (
                r#"Config(server: Server(host: "a"), servers: [Server(host: "b"), Route(backend: "x")], fallback: None)"#,
                "Type mismatch: expected Server, got Route",
            ),
            (
                r#"Config(server: Server(host: "a"), servers: [], fallback: Route(backend: "x"))"#,
                "Type mismatch: expected Server, got Route",
            ),
        ] {
            let diagnostics: Vec<Diagnostic> =
                validate_ron_with_analyzer(content, None, &config, &analyzer)
                    .into_iter()
                    .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                    .collect();
            let messages: Vec<&str> = diagnostics.iter().map(|d| d.message.as_str()).collect();
            assert_eq!(messages, vec![expected], "for {content}");
            assert_eq!(
                diagnostics[0].code,
                code(codes::TYPE_MISMATCH),
                "for {content}"
            );
            let offset = |pos| super::super::ts_utils::position_to_byte_offset(content, pos);
            let under =
                &content[offset(diagnostics[0].range.start)..offset(diagnostics[0].range.end)];
            assert!(
                under.starts_with("Route(") || under.starts_with("Bogus("),
                "reported on the misnamed value, not its fields. Got {under:?} for {content}"
            );
        }

        // A value that names the right type, or none, still has its fields
        // walked — that is where the name check hands over, not what it
        // replaces.
        for content in [
            r#"Config(server: Server(hots: "x"), servers: [], fallback: None)"#,
            r#"Config(server: (hots: "x"), servers: [], fallback: None)"#,
            r#"Config(server: Server(host: "a"), servers: [(hots: "x")], fallback: None)"#,
        ] {
            let diagnostics = validate_ron_with_analyzer(content, None, &config, &analyzer);
            let found: Vec<_> = diagnostics
                .iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| d.code.clone())
                .collect();
            assert_eq!(
                found,
                vec![
                    code(codes::UNKNOWN_FIELD),
                    code(codes::MISSING_REQUIRED_FIELD)
                ],
                "for {content}. Got: {diagnostics:?}"
            );
        }
    }

    /// What a value *names* is checked against the type the field is declared
    /// as. Each of these spellings is wrong in a different way and the message
    /// has to name which: a struct value naming a type that doesn't exist is a
    /// different mistake from one naming a type that does, and a literal where
    /// a struct or an enum belongs is reported by what the literal is.
    #[test]
    fn test_named_type_is_checked_against_the_declared_type() {
        for (content, expected) in [
            // A literal where an enum belongs names no variant at all, and is
            // reported by what it is, the way one where a struct belongs is.
            (
                r#"Config(mode: 42, server: Server(host: "x"))"#,
                "Type mismatch: expected Mode, got integer",
            ),
            // A struct value naming a type that is registered, but not the one
            // the field is declared as.
            (
                r#"Config(mode: Ephemeral, server: Other(host: "x"))"#,
                "Type mismatch: expected Server, got Other",
            ),
            // A struct value naming a type nothing in the workspace defines.
            (
                r#"Config(mode: Ephemeral, server: Bogus(host: "x"))"#,
                "Type mismatch: unknown type 'Bogus'",
            ),
            // A literal where a struct belongs, reported by what it is.
            (
                r#"Config(mode: Ephemeral, server: 7)"#,
                "Type mismatch: expected Server, got integer",
            ),
            (
                r#"Config(mode: Ephemeral, server: "x")"#,
                "Type mismatch: expected Server, got string",
            ),
            (
                r#"Config(mode: Ephemeral, server: true)"#,
                "Type mismatch: expected Server, got bool",
            ),
        ] {
            assert_eq!(
                type_mismatches(content),
                vec![expected.to_string()],
                "for {content}"
            );
        }
    }

    /// An enum value is always written with its variant's name, which `ron`
    /// reads first ("Expected identifier"). `()`, a tuple and an unnamed
    /// struct name no variant, and all three passed as clean. A struct takes
    /// the unnamed spellings, so its values are left as they were.
    #[test]
    fn test_unnamed_value_for_an_enum_is_a_mismatch() {
        let (config, analyzer) = named_value_fixture();
        let errors = |content: &str, root: &TypeInfo| -> Vec<String> {
            validate_ron_with_analyzer(content, None, root, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| d.message)
                .collect()
        };

        for (value, found) in [
            ("()", "()"),
            ("(Ephemeral, Persistent)", "tuple"),
            (r#"(host: "h")"#, "unnamed struct"),
        ] {
            let content = format!(r#"Config(mode: {value}, server: Server(host: "h"))"#);
            assert_eq!(
                errors(&content, &config),
                vec![format!("Type mismatch: expected Mode, got {found}")],
                "for {content}"
            );
        }

        let mode = analyzer.get_type_info("Mode").unwrap();
        assert_eq!(
            errors("()", mode),
            vec!["Type mismatch: expected Mode, got ()".to_string()]
        );

        // A struct is still written `(..)`, and `()` for it is only missing
        // its fields.
        assert!(errors(r#"Config(mode: Ephemeral, server: (host: "h"))"#, &config).is_empty());
        assert_eq!(
            errors("Config(mode: Ephemeral, server: ())", &config),
            vec!["Required fields: host".to_string()]
        );
    }

    /// Only an externally tagged enum, serde's default, is written with its
    /// variant's name in front. An internally tagged one is written
    /// `(kind: "Postgres", host: "h")`, an adjacently tagged one
    /// `(t: Num, c: 5)` and an untagged one as the variant's content alone,
    /// all of which `ron` reads. They were reported as `expected .., got
    /// unnamed struct` (or tuple, or `()`) on a document the application loads.
    #[cfg(feature = "analyze")]
    #[test]
    fn test_unnamed_value_for_a_tagged_or_untagged_enum_is_not_a_mismatch() {
        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "crate",
                r#"
                pub struct Config {
                    pub backend: Backend,
                    pub adj: Adj,
                    pub any: Any,
                    pub plain: Plain,
                }

                #[derive(Deserialize)]
                #[serde(tag = "kind")]
                pub enum Backend {
                    Postgres { host: String },
                    Memory,
                }

                #[derive(Deserialize)]
                #[serde(tag = "t", content = "c")]
                pub enum Adj {
                    Num(u32),
                    Pair { a: u32 },
                }

                #[derive(Deserialize)]
                #[serde(untagged)]
                pub enum Any {
                    Unit,
                    Two(u32, u32),
                    Named { a: u32 },
                }

                pub enum Plain {
                    On,
                    Off,
                }
                "#,
            )
            .unwrap();
        let root = analyzer.get_type_info("crate::Config").unwrap().clone();
        let errors = |content: &str| -> Vec<String> {
            validate_ron_with_analyzer(content, None, &root, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| d.message)
                .collect()
        };

        for (backend, adj, any) in [
            (
                r#"(kind: "Postgres", host: "h")"#,
                "(t: Num, c: 5)",
                "(1, 2)",
            ),
            (r#"(kind: "Memory")"#, "(t: Pair, c: (a: 1))", "(a: 1)"),
            (r#"(kind: "Memory")"#, "(t: Num, c: 5)", "()"),
        ] {
            let content = format!("Config(backend: {backend}, adj: {adj}, any: {any}, plain: On)");
            assert_eq!(errors(&content), Vec::<String>::new(), "for {content}");
        }

        // The enum without either attribute is still held to its variant name.
        assert_eq!(
            errors(r#"Config(backend: (kind: "Memory"), adj: (t: Num, c: 5), any: (), plain: ())"#),
            vec!["Type mismatch: expected Plain, got ()".to_string()]
        );
    }

    /// An untagged enum is written as a variant's content alone, so a literal,
    /// an array or a map can be just what serde reads — `8080` for a
    /// `Number(u16)`, `[1, 2]` for a `Pair(u32, u32)` — and a tagged one reads
    /// its tag from a map as well as from an unnamed struct. Each was reported
    /// as `expected .., got integer` (or array, or map) on a document the
    /// application loads, wherever the enum sat: a field, a `Vec`'s element,
    /// an `Option`.
    #[cfg(feature = "analyze")]
    #[test]
    fn test_literal_or_map_for_an_untagged_enum_is_not_a_mismatch() {
        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "crate",
                r#"
                pub struct Config {
                    pub port: Port,
                    pub ports: Vec<Port>,
                    pub spare: Option<Port>,
                    pub backend: Backend,
                }

                #[derive(Deserialize)]
                #[serde(untagged)]
                pub enum Port {
                    Number(u16),
                    Name(String),
                    Pair(u32, u32),
                    Named { a: u32 },
                }

                #[derive(Deserialize)]
                #[serde(tag = "kind")]
                pub enum Backend {
                    Postgres { host: String },
                    Memory,
                }
                "#,
            )
            .unwrap();
        let root = analyzer.get_type_info("crate::Config").unwrap().clone();
        let errors = |content: &str| -> Vec<String> {
            validate_ron_with_analyzer(content, None, &root, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| d.message)
                .collect()
        };

        for (port, ports, spare, backend) in [
            ("8080", r#"["http", 1]"#, "Some(1)", r#"{"kind": "Memory"}"#),
            (
                r#""http""#,
                "[[1, 2]]",
                r#"Some({"a": 1})"#,
                r#"(kind: "Memory")"#,
            ),
            (
                "[1, 2]",
                r#"[{"a": 1}]"#,
                "None",
                r#"{"kind": "Postgres", "host": "h"}"#,
            ),
        ] {
            let content =
                format!("Config(port: {port}, ports: {ports}, spare: {spare}, backend: {backend})");
            assert_eq!(errors(&content), Vec::<String>::new(), "for {content}");
        }

        // A tagged enum still needs the struct or map that carries its tag.
        assert_eq!(
            errors(r#"Config(port: 1, ports: [], spare: None, backend: "Memory")"#),
            vec!["Type mismatch: expected Backend, got string".to_string()]
        );
        assert_eq!(
            errors(r#"Config(port: 1, ports: [], spare: None, backend: [1])"#),
            vec!["Type mismatch: expected Backend, got array".to_string()]
        );
    }

    /// What a value written for a struct or an enum *is* comes from the parse
    /// tree, in the one place every such value goes through. It used to be
    /// worked out again from the value's text, by a check that also asked
    /// what the declared type's name looked like, so each of these was missed
    /// or misreported: a literal `str::parse` doesn't read, a type declared
    /// through a path (which is every `super::Mode` the analyzer resolves),
    /// an enum at the root, a bare name of another type, and a type of the
    /// workspace's own that shares its name with one of std's.
    #[test]
    fn test_value_for_a_struct_or_enum_is_judged_from_the_parse_tree() {
        let mismatches = |content: &str, root: &TypeInfo, analyzer: &RustAnalyzer| -> Vec<String> {
            validate_ron_with_analyzer(content, None, root, analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| d.message)
                .collect()
        };

        // Every spelling of a literal, for a struct and for an enum alike.
        let (config, analyzer) = named_value_fixture();
        for (value, kind) in [
            ("0x10", "integer"),
            ("1_000", "integer"),
            ("5u8", "integer"),
            ("1.5f32", "float"),
            (r#"r"x""#, "string"),
            ("true", "bool"),
        ] {
            for (content, expected) in [
                (
                    format!(r#"Config(mode: {value}, server: Server(host: "h"))"#),
                    "Mode",
                ),
                (
                    format!("Config(mode: Ephemeral, server: {value})"),
                    "Server",
                ),
                (value.to_string(), "Config"),
            ] {
                assert_eq!(
                    mismatches(&content, &config, &analyzer),
                    vec![format!("Type mismatch: expected {expected}, got {kind}")],
                    "for {content}"
                );
            }
        }

        // A bare name is held to the struct's own, as `Name(..)` is.
        for (value, expected) in [
            ("Other", "Type mismatch: expected Server, got Other"),
            ("Mode", "Type mismatch: expected Server, got Mode"),
            ("localhost", "Type mismatch: expected Server, got localhost"),
            ("Bogus", "Type mismatch: unknown type 'Bogus'"),
        ] {
            let content = format!("Config(mode: Ephemeral, server: {value})");
            assert_eq!(
                mismatches(&content, &config, &analyzer),
                vec![expected.to_string()],
                "for {content}"
            );
        }

        // An enum at the root is no different from one in a field.
        let mode = analyzer.get_type_info("Mode").unwrap();
        for (content, expected) in [
            ("7", vec!["Type mismatch: expected Mode, got integer"]),
            (
                "[Ephemeral]",
                vec!["Type mismatch: expected Mode, got array"],
            ),
            ("Ephemeral", vec![]),
        ] {
            assert_eq!(
                mismatches(content, mode, &analyzer),
                expected,
                "for {content}"
            );
        }

        // Nor does it matter how the field's declaration spells the type, or
        // that std has a type of the same name: `IpAddr` here is the
        // workspace's enum, not the address `ron` reads from a string.
        let mut analyzer = RustAnalyzer::new();
        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };
        for name in ["crate::net::Server", "crate::net::Route"] {
            analyzer.add_type(TypeInfo {
                name: name.to_string(),
                kind: TypeKind::Struct(vec![field("port", "u16")]),
                ..Default::default()
            });
        }
        analyzer.add_type(TypeInfo {
            name: "crate::net::IpAddr".to_string(),
            kind: TypeKind::Enum(vec![EnumVariant {
                name: "V4".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        });
        for (type_name, value, expected) in [
            (
                "crate::net::Server",
                "Route(port: 1)",
                vec!["Type mismatch: expected Server, got Route"],
            ),
            (
                "crate::net::Server",
                "7",
                vec!["Type mismatch: expected Server, got integer"],
            ),
            ("crate::net::Server", "Server(port: 1)", vec![]),
            ("IpAddr", "V4", vec![]),
            ("Option<IpAddr>", "Some(V4)", vec![]),
            (
                "IpAddr",
                r#""127.0.0.1""#,
                vec!["Type mismatch: expected IpAddr, got string"],
            ),
        ] {
            let content = format!("Cfg(n: {value})");
            assert_eq!(
                mismatches(&content, &single_field_type(type_name), &analyzer),
                expected,
                "{value} for {type_name}"
            );
        }
    }

    /// The root value gets the same check as every nested one: `ron` refuses a
    /// document whose root names a struct other than the root type
    /// (`ExpectedDifferentStructName`), or that is a literal where the struct
    /// belongs (`ExpectedNamedStructLike`), before it reads a single field.
    /// The server used to validate such a root's fields as though they were
    /// the root type's and otherwise report nothing, so `Other(host: "x")` for
    /// a root type `Config` came back as an unknown `host` plus the two fields
    /// `Config` wants — three reports, none of them the mistake made — and
    /// `Other(mode: Ephemeral, server: Server(host: "x"))` came back clean,
    /// and was then rejected by the application.
    #[test]
    fn test_root_value_is_checked_against_the_root_type() {
        for (content, expected) in [
            // A registered type that isn't the root type, with the root type's
            // own fields inside: nothing else is wrong with the document.
            (
                r#"Other(mode: Ephemeral, server: Server(host: "x"))"#,
                "Type mismatch: expected Config, got Other",
            ),
            // A type nothing in the workspace defines.
            (
                r#"Bogus(mode: Ephemeral, server: Server(host: "x"))"#,
                "Type mismatch: unknown type 'Bogus'",
            ),
            // A literal where the struct belongs.
            ("7", "Type mismatch: expected Config, got integer"),
            (r#""x""#, "Type mismatch: expected Config, got string"),
        ] {
            let (config, analyzer) = named_value_fixture();
            let diagnostics = validate_ron_with_analyzer(content, None, &config, &analyzer);
            let messages: Vec<&str> = diagnostics.iter().map(|d| d.message.as_str()).collect();
            assert_eq!(messages, vec![expected], "for {content}");
            assert_eq!(
                diagnostics[0].code,
                code(codes::TYPE_MISMATCH),
                "for {content}"
            );
            assert_eq!(
                diagnostics[0].range.start,
                Position::new(0, 0),
                "reported on the root value, for {content}"
            );
        }
    }

    /// The fields of a root value that names the wrong type are not the root
    /// type's fields gone wrong, so they are not reported as such: the one
    /// diagnostic is the name, and `ron` stops there too.
    #[test]
    fn test_wrong_root_type_name_does_not_cascade_into_its_fields() {
        let (config, analyzer) = named_value_fixture();
        let diagnostics =
            validate_ron_with_analyzer(r#"Other(host: "x")"#, None, &config, &analyzer);
        let messages: Vec<&str> = diagnostics.iter().map(|d| d.message.as_str()).collect();
        assert_eq!(
            messages,
            vec!["Type mismatch: expected Config, got Other"],
            "no unknown-field or missing-required-field under the wrong type"
        );
    }

    /// What keeps the check quiet on a correct document: the root type's own
    /// name, under a registered module path as a build script registers it;
    /// RON's unnamed syntax, which names nothing; and the extension header,
    /// which comes before the root value without being it.
    #[test]
    fn test_root_value_naming_the_root_type_is_not_reported() {
        let (mut config, analyzer) = named_value_fixture();
        config.name = "crate::config::Config".to_string();
        for content in [
            r#"Config(mode: Ephemeral, server: Server(host: "x"))"#,
            r#"(mode: Ephemeral, server: Server(host: "x"))"#,
            "#![enable(implicit_some)]\nConfig(mode: Ephemeral, server: Server(host: \"x\"))",
            "// the root type\nConfig(mode: Ephemeral, server: Server(host: \"x\"))",
        ] {
            let diagnostics = validate_ron_with_analyzer(content, None, &config, &analyzer);
            let errors: Vec<&Diagnostic> = diagnostics
                .iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .collect();
            assert!(errors.is_empty(), "for {content}: {errors:?}");
        }
    }

    /// Every error carries one of the codes [`codes`] declares, which is the
    /// whole point of having them: an editor filters on the code rather than on
    /// the message. An error published without one, or under a code nobody
    /// documents, is invisible to that filter.
    #[test]
    fn test_every_error_carries_a_documented_code() {
        let documented = [
            codes::SYNTAX_ERROR,
            codes::UNKNOWN_FIELD,
            codes::DUPLICATE_FIELD,
            codes::MISSING_REQUIRED_FIELD,
            codes::UNKNOWN_VARIANT,
            codes::UNKNOWN_TYPE,
            codes::TYPE_MISMATCH,
        ];

        for content in [
            // Doesn't parse as RON at all.
            "Config(mode: ",
            // An unknown field, a name no variant of `Mode` answers to, and a
            // value naming a struct other than the declared one.
            r#"Config(bogus: 1, mode: Nope, server: Other(host: "x"))"#,
            // The same field twice, and a nested struct missing its own field.
            r#"Config(mode: Ephemeral, mode: Ephemeral, server: ())"#,
        ] {
            let (config, analyzer) = named_value_fixture();
            let diagnostics = validate_ron_with_analyzer(content, None, &config, &analyzer);
            assert!(!diagnostics.is_empty(), "nothing reported for {content}");

            for diagnostic in &diagnostics {
                if diagnostic.severity != Some(DiagnosticSeverity::ERROR) {
                    continue;
                }
                let Some(NumberOrString::String(found)) = &diagnostic.code else {
                    panic!("an error with no code: {diagnostic:?} for {content}");
                };
                assert!(
                    documented.contains(&found.as_str()),
                    "undocumented code {found:?} for {content}"
                );
            }
        }
    }

    /// The informational type hints are the one thing published without a code,
    /// so their severity is all a client has to tell them apart by — which is
    /// exactly what `Backend::publish_diagnostics` filters on when they are
    /// switched off.
    #[test]
    fn test_informational_hint_is_identified_by_severity_alone() {
        let (config, analyzer) = named_value_fixture();
        let diagnostics = validate_ron_with_analyzer(
            r#"Config(mode: Ephemeral, server: (host: "x"))"#,
            None,
            &config,
            &analyzer,
        );

        let hints: Vec<&Diagnostic> = diagnostics
            .iter()
            .filter(|d| d.severity == Some(DiagnosticSeverity::INFORMATION))
            .collect();
        assert_eq!(
            hints.len(),
            1,
            "the root field whose value names nothing is annotated. Got: {diagnostics:?}"
        );
        assert_eq!(hints[0].message, "server: Server");
        assert_eq!(hints[0].code, None, "Got: {:?}", hints[0]);
    }

    /// RON lets a struct value omit its type name, which leaves nothing to
    /// disagree with the declared type — at the root and nested alike.
    #[test]
    fn test_unnamed_value_never_mismatches_its_declared_type() {
        for content in [
            r#"Config(mode: Ephemeral, server: (host: "x"))"#,
            r#"(mode: Ephemeral, server: (host: "x"))"#,
        ] {
            assert_eq!(
                type_mismatches(content),
                Vec::<String>::new(),
                "for {content}"
            );
        }
    }

    /// An unnamed struct with nothing in it is written `()`, which the grammar
    /// hands back as a `unit` token rather than as an empty `struct`. serde
    /// reads it as the struct the position declares and refuses it when that
    /// struct has a field with no default — `ron::from_str` answers
    /// `MissingStructField` — so the fields it leaves out have to be reported
    /// like any other struct's. Letting the node kind decide meant `()` was
    /// the one way to write a struct that the server never looked inside,
    /// which is exactly the spelling someone reaches for to mean "defaults
    /// here".
    #[test]
    fn test_empty_unnamed_struct_still_requires_fields() {
        let missing = |content: &'static str| {
            let (config, analyzer) = named_value_fixture();
            validate_ron_with_analyzer(content, None, &config, &analyzer)
                .into_iter()
                .filter(|d| d.code == code(codes::MISSING_REQUIRED_FIELD))
                .map(|d| (d.message, d.range.start))
                .collect::<Vec<_>>()
        };

        // Nested: `Server` still wants its `host`.
        assert_eq!(
            missing("Config(\n    mode: Ephemeral,\n    server: (),\n)"),
            vec![("Required fields: host".to_string(), Position::new(2, 12))],
            "`()` written for a struct supplies none of its fields"
        );

        // The whole document: the root type's own fields are all absent, and
        // the report lands at the value's first character, there being no
        // struct name to put it on.
        assert_eq!(
            missing("()"),
            vec![(
                "Required fields: mode, server".to_string(),
                Position::new(0, 0)
            )],
            "a document that is only `()` is missing every root field"
        );

        // Nothing is invented for a struct whose fields all have defaults.
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "Tunables".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "retries".to_string(),
                type_name: "u32".to_string(),
                ..Default::default()
            }]),
            has_default: true,
            ..Default::default()
        });
        let tunables = analyzer
            .get_type_info("Tunables")
            .expect("Tunables")
            .clone();
        assert!(
            validate_ron_with_analyzer("()", None, &tunables, &analyzer).is_empty(),
            "`()` is a complete value for a struct that needs nothing"
        );
    }

    /// A struct missing a field is underlined on its name, and one written
    /// without a name on its opening parenthesis — all of `()` when that is
    /// the whole value. Never on nothing: a zero-width range doesn't render in
    /// most editors, so the error would be in the list but not on the page.
    #[test]
    fn test_missing_required_field_range_is_not_empty() {
        let range_of = |content: &'static str| {
            let (config, analyzer) = named_value_fixture();
            let ranges: Vec<_> = validate_ron_with_analyzer(content, None, &config, &analyzer)
                .into_iter()
                .filter(|d| d.code == code(codes::MISSING_REQUIRED_FIELD))
                .map(|d| d.range)
                .collect();
            assert_eq!(ranges.len(), 1, "one missing-field report for {content:?}");
            ranges[0]
        };
        let range =
            |line, start, end| Range::new(Position::new(line, start), Position::new(line, end));

        // Named: the name, as before.
        assert_eq!(
            range_of("Config(mode: Ephemeral, server: Server())"),
            range(0, 32, 38)
        );
        // Unnamed with fields: the opening parenthesis.
        assert_eq!(
            range_of("Config(mode: Ephemeral, server: (bogus: 1))"),
            range(0, 32, 33)
        );
        // Unnamed and spread over lines: still just the parenthesis.
        assert_eq!(
            range_of("Config(\n    mode: Ephemeral,\n    server: (\n        bogus: 1,\n    ),\n)"),
            range(2, 12, 13)
        );
        // `()`, nested and as the whole document.
        assert_eq!(
            range_of("Config(mode: Ephemeral, server: ())"),
            range(0, 32, 34)
        );
        assert_eq!(range_of("()"), range(0, 0, 2));
    }

    /// An element of a `Vec<T>` is a value in its own right, so `()` written as
    /// one is checked against `T` the way a field's value is checked against
    /// the type the field declares.
    #[test]
    fn test_empty_unnamed_struct_in_vec_element_requires_fields() {
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "Server".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "host".to_string(),
                type_name: "String".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        });
        let config = TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "servers".to_string(),
                type_name: "Vec<Server>".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        };

        let content = r#"Config(servers: [(host: "x"), ()])"#;
        let missing: Vec<_> = validate_ron_with_analyzer(content, None, &config, &analyzer)
            .into_iter()
            .filter(|d| d.code == code(codes::MISSING_REQUIRED_FIELD))
            .map(|d| (d.message, d.range.start))
            .collect();

        assert_eq!(
            missing,
            vec![("Required fields: host".to_string(), Position::new(0, 30))],
            "the empty element is reported where it is written, the complete one not at all"
        );
    }

    /// A real age ciphertext of `hunter2` to a throwaway X25519 key, which is
    /// no passphrase.
    const X25519_FIXTURE: &str = "\
YWdlLWVuY3J5cHRpb24ub3JnL3YxCi0+IFgyNTUxOSAxY1NIeUJUcmZTV1d2c2hJ\
b2tLdEdzekpRankrWUxVby9leFBEL280aVNNCk1oc1JHa1dkWHhsUlhtKy9XOTEv\
TkVnK3NadVV4KzBqTzJ0UzVYR0xSYWMKLT4gfjpoZlM2Ry8tZ3JlYXNlCldJeVR5\
Wm1zdHljNndlcGtTdXYxbmdVSXNSSEdnY0VqU3duYlFHUHRpVmsKLS0tIGVnYTU0\
MjMzYS9ieXpRdTRQampWUzdZanJYc1BoZWMzcmZmcE1BcDBuQlkKWG+e0+vSNz5j\
fBnNXu8s8S6j2kLDdwBJtDmoUaWE2/PoOHUyskPh";

    /// `Encrypted("...")`, holding `hunter2` encrypted with a passphrase.
    fn encrypted_secret() -> String {
        crate::secret::encrypt(r#"Plaintext("hunter2")"#, "passphrase").unwrap()
    }

    /// Every diagnostic for `Cfg(n: <literal>)` where `n` is declared as
    /// `type_name`, as `(code, severity, message)`.
    fn secret_diagnostics(
        type_name: &str,
        literal: &str,
    ) -> Vec<(String, DiagnosticSeverity, String)> {
        let analyzer = RustAnalyzer::new();
        let type_info = single_field_type(type_name);
        let content = format!("Cfg(n: {literal})");
        validate_ron_with_analyzer(&content, None, &type_info, &analyzer)
            .into_iter()
            .filter(|d| d.severity != Some(DiagnosticSeverity::INFORMATION))
            .map(|d| {
                let code = match d.code {
                    Some(NumberOrString::String(code)) => code,
                    _ => String::new(),
                };
                (code, d.severity.unwrap(), d.message)
            })
            .collect()
    }

    /// `Secret<T>` is roniker's own and never registered, so a field declared
    /// as one drew `unknown-type`. An encrypted one is accepted whatever `T`
    /// is, under any path the crate names it by.
    #[test]
    fn test_encrypted_secret_is_accepted() {
        let encrypted = encrypted_secret();
        for type_name in [
            "Secret",
            "Secret<String>",
            "Secret<u16>",
            "roniker::Secret<String>",
            "roniker::secret::Secret<u16>",
            "Option<Secret<String>>",
            "Vec<Secret<String>>",
        ] {
            let literal = match type_name {
                "Option<Secret<String>>" => format!("Some({encrypted})"),
                "Vec<Secret<String>>" => format!("[{encrypted}, {encrypted}]"),
                _ => encrypted.clone(),
            };
            let found = secret_diagnostics(type_name, &literal);
            assert!(found.is_empty(), "{literal} for {type_name} got {found:?}");
        }
    }

    /// A secret starts out in plaintext, which the application reads as it is,
    /// and is in plaintext whenever the application's `edit` has it open.
    #[test]
    fn test_plaintext_secret_is_accepted() {
        for (type_name, literal) in [
            ("Secret", r#"Plaintext("hunter2")"#),
            ("Secret<String>", r#"Plaintext(r"hunter2")"#),
            ("Secret<String>", r#"Plaintext("")"#),
            ("Secret<u16>", r#"Plaintext("8080")"#),
            ("Option<Secret<String>>", r#"Some(Plaintext("hunter2"))"#),
            ("Vec<Secret<String>>", r#"[Plaintext("a")]"#),
        ] {
            let found = secret_diagnostics(type_name, literal);
            assert!(found.is_empty(), "{literal} for {type_name} got {found:?}");
        }
    }

    /// The application parses a plaintext into `T` with `FromStr`, so one
    /// that doesn't parse never loads. Once encrypted that can't be told, so
    /// it is reported while it is in plaintext, without quoting it.
    #[test]
    fn test_plaintext_secret_that_does_not_parse_is_a_type_mismatch() {
        for (type_name, plaintext) in [
            ("Secret<u16>", "hunter2"),
            ("Secret<u16>", ""),
            ("Secret<u16>", "70000"),
            ("roniker::Secret<u16>", "0x50"),
            ("Secret<std::num::NonZeroU8>", "0"),
            ("Secret<NonZero<u32>>", "0"),
            ("Secret<bool>", "yes"),
            ("Secret<char>", "ab"),
            ("Secret<f64>", "one"),
            ("Secret<std::net::IpAddr>", "10.0.0.1:80"),
            ("Option<Secret<SocketAddr>>", "10.0.0.1"),
        ] {
            let literal = format!("Plaintext({plaintext:?})");
            let found = secret_diagnostics(type_name, &literal);
            assert!(
                matches!(
                    found.as_slice(),
                    [(code, DiagnosticSeverity::ERROR, message)]
                        if code == codes::TYPE_MISMATCH
                            && message.contains("the plaintext is not a valid")
                            && (plaintext.is_empty() || !message.contains(plaintext))
                ),
                "{literal} for {type_name} should be one type mismatch, got {found:?}"
            );
        }

        // What `FromStr` reads, which is not what `ron` reads for a field of
        // the type: a sign, `inf`, an unescaped string.
        for (type_name, literal) in [
            ("Secret<u16>", r#"Plaintext("+80")"#),
            ("Secret<u16>", r#"Plaintext("\u{38}0")"#),
            ("Secret<f32>", r#"Plaintext("inf")"#),
            ("Secret<std::net::SocketAddr>", r#"Plaintext(r"[::1]:80")"#),
            // A `T` the server knows no `FromStr` of is not judged at all.
            ("Secret<Url>", r#"Plaintext("not a url")"#),
        ] {
            let found = secret_diagnostics(type_name, literal);
            assert!(found.is_empty(), "{literal} for {type_name} got {found:?}");
        }
    }

    /// The string in an `Encrypted` that isn't an age file encrypted with a
    /// passphrase never decrypts, whatever the passphrase.
    #[test]
    fn test_malformed_secret_is_a_type_mismatch() {
        let encrypted = encrypted_secret();
        for (literal, expected) in [
            (r#"Encrypted("not base64!")"#.to_string(), "not base64"),
            (r#"Encrypted("")"#.to_string(), "invalid Secret<String>: "),
            // Base64, but of something else.
            (
                r#"Encrypted("aGVsbG8gd29ybGQ=")"#.to_string(),
                "invalid Secret<String>: ",
            ),
            // An age header and nothing after it.
            (
                r#"Encrypted("YWdlLWVuY3J5cHRpb24ub3JnL3YxCg==")"#.to_string(),
                "invalid Secret<String>: ",
            ),
            // Cut short inside the header.
            (
                format!("Encrypted(\"{}\")", &encrypted[11..51]),
                "invalid Secret<String>: ",
            ),
            (
                format!("Encrypted(\"{X25519_FIXTURE}\")"),
                "not encrypted with a passphrase",
            ),
        ] {
            let found = secret_diagnostics("Secret<String>", &literal);
            assert!(
                matches!(
                    found.as_slice(),
                    [(code, DiagnosticSeverity::ERROR, message)]
                        if code == codes::TYPE_MISMATCH && message.contains(expected)
                ),
                "{literal} should be a type-mismatch containing {expected:?}, got {found:?}"
            );
        }
    }

    /// Anything but `Plaintext` or `Encrypted` around one string is no secret
    /// at all, and is reported without quoting what may well be one.
    #[test]
    fn test_secret_of_the_wrong_shape_is_a_type_mismatch() {
        for (literal, expected) in [
            (r#""hunter2""#, "expected Secret<String>, got string"),
            ("8080", "expected Secret<String>, got integer"),
            ("true", "expected Secret<String>, got boolean"),
            ("[1, 2]", "expected Secret<String>, got array"),
            ("{\"a\": 1}", "expected Secret<String>, got map"),
            ("()", "expected Secret<String>, got ()"),
            ("Plaintext", "got 'Plaintext'"),
            (r#"Password("x")"#, "expected Secret<String>, got Password"),
            (
                r#"Secret("hunter2")"#,
                "expected Secret<String>, got Secret",
            ),
            (
                r#"Plaintext("a", "b")"#,
                "expected 1 element for Plaintext, got 2",
            ),
            ("Encrypted()", "expected 1 element for Encrypted, got 0"),
            (r#"Plaintext(value: "x")"#, "not named fields"),
            ("Plaintext(8080)", "as a string, got integer"),
            ("Plaintext(hunter2)", "as a string, got a name"),
            (r#"Plaintext(b"hunter2")"#, "as a string, got byte string"),
            (r#"Encrypted(br"x")"#, "as a string, got byte string"),
        ] {
            let found = secret_diagnostics("Secret<String>", literal);
            assert!(
                matches!(
                    found.as_slice(),
                    [(code, DiagnosticSeverity::ERROR, message)]
                        if code == codes::TYPE_MISMATCH
                            && message.contains(expected)
                            && !message.contains("hunter2")
                            && !message.contains("8080")
                ),
                "{literal} should be a type-mismatch containing {expected:?}, got {found:?}"
            );
        }
    }

    /// A byte string, `b"..."` or `br"..."`, is read only where serde asks for
    /// bytes. The grammar knows no byte strings and is shown each one as an
    /// ordinary string, so these hold the checks to what `ron` itself says.
    #[test]
    fn test_byte_string_fits_only_bytes() {
        #[derive(serde::Deserialize)]
        struct Borrowed<'a> {
            #[allow(dead_code)]
            n: &'a [u8],
        }
        let ron_reads = |type_name: &str, literal: &str| {
            let content = format!("(n: {literal})");
            match type_name {
                "String" => ron::from_str::<SingleField<String>>(&content).is_ok(),
                "Vec<u8>" => ron::from_str::<SingleField<Vec<u8>>>(&content).is_ok(),
                "u32" => ron::from_str::<SingleField<u32>>(&content).is_ok(),
                "Option<String>" => ron::from_str::<SingleField<Option<String>>>(&content).is_ok(),
                "&'a [u8]" => ron::from_str::<Borrowed>(&content).is_ok(),
                _ => unreachable!(),
            }
        };
        for (type_name, literal, expected) in [
            (
                "String",
                r#"b"ab""#,
                Some("expected String, got byte string"),
            ),
            (
                "String",
                r##"br#"a"b"#"##,
                Some("expected String, got byte string"),
            ),
            (
                "Vec<u8>",
                r#"b"ab\x00""#,
                Some("expected Vec<u8>, got byte string"),
            ),
            ("u32", r#"b"1""#, Some("expected u32, got byte string")),
            ("Option<String>", r#"Some(b"ab")"#, Some("got byte string")),
            ("&'a [u8]", r#"b"ab""#, None),
            ("&'a [u8]", r#"br"a\b""#, None),
            ("String", r#""b""#, None),
        ] {
            assert_eq!(
                ron_reads(type_name, literal),
                expected.is_none(),
                "ron on {literal} for {type_name}"
            );
            let found = secret_diagnostics(type_name, literal);
            match expected {
                None => assert!(found.is_empty(), "{literal} for {type_name}: {found:?}"),
                Some(expected) => assert!(
                    matches!(
                        found.as_slice(),
                        [(code, DiagnosticSeverity::ERROR, message)]
                            if code == codes::TYPE_MISMATCH && message.contains(expected)
                    ),
                    "{literal} for {type_name} should be a type-mismatch containing \
                     {expected:?}, got {found:?}"
                ),
            }
        }

        // A struct or an enum is no more written as one.
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "Inner".to_string(),
            kind: TypeKind::Struct(Vec::new()),
            ..Default::default()
        });
        let type_info = single_field_type("Inner");
        let messages: Vec<_> =
            validate_ron_with_analyzer(r#"Cfg(n: b"x")"#, None, &type_info, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| d.message)
                .collect();
        assert_eq!(messages, ["Type mismatch: expected Inner, got byte string"]);

        // And a field read through a function of the consumer's own, the way
        // `serde_bytes` reads one, is not checked at all.
        let type_info = TypeInfo {
            name: "Cfg".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "n".to_string(),
                type_name: "Vec<u8>".to_string(),
                deserialize_with: true,
                ..Default::default()
            }]),
            ..Default::default()
        };
        let found: Vec<_> =
            validate_ron_with_analyzer(r#"Cfg(n: b"x")"#, None, &type_info, &analyzer)
                .into_iter()
                .filter(|d| d.severity != Some(DiagnosticSeverity::INFORMATION))
                .collect();
        assert!(found.is_empty(), "{found:?}");
    }

    /// A borrowed `&str` or `&[u8]` points into the document, so `ron` lends
    /// it only a literal written there byte for byte. One with an escape in it
    /// fails to load ("Expected a borrowed string but found the string ...
    /// instead"), and the editor used to show it clean.
    #[test]
    fn test_borrowed_text_holds_no_escape() {
        #[derive(serde::Deserialize)]
        struct Str<'a> {
            #[allow(dead_code)]
            n: &'a str,
        }
        #[derive(serde::Deserialize)]
        struct Bytes<'a> {
            #[allow(dead_code)]
            n: &'a [u8],
        }
        #[derive(serde::Deserialize)]
        struct Strs<'a> {
            #[allow(dead_code)]
            #[serde(borrow)]
            n: Option<Vec<&'a str>>,
        }
        for (type_name, literal, expected) in [
            ("&'a str", r#""plain""#, None),
            ("&'a str", "\"two\nlines\"", None),
            ("&'a str", r#"r"a\nb""#, None),
            ("&'a str", r##"r#"a"b"#"##, None),
            ("&'a str", r#""a\nb""#, Some("&str borrows")),
            ("&'a str", r#""\u{41}""#, Some("&str borrows")),
            ("&'a [u8]", r#"b"ab""#, None),
            ("&'a [u8]", r#"br"a\x00""#, None),
            ("&'a [u8]", r#"b"a\x00""#, Some("&[u8] borrows")),
            ("Option<Vec<&'a str>>", r#"Some(["a", "b"])"#, None),
            (
                "Option<Vec<&'a str>>",
                r#"Some(["a", "\"b\""])"#,
                Some("&str borrows"),
            ),
            // An owned string decodes its escapes into a buffer of its own.
            ("String", r#""a\nb""#, None),
        ] {
            let content = format!("(n: {literal})");
            let ron_reads = match type_name {
                "&'a str" => ron::from_str::<Str>(&content).is_ok(),
                "&'a [u8]" => ron::from_str::<Bytes>(&content).is_ok(),
                "Option<Vec<&'a str>>" => ron::from_str::<Strs>(&content).is_ok(),
                _ => ron::from_str::<SingleField<String>>(&content).is_ok(),
            };
            assert_eq!(
                ron_reads,
                expected.is_none(),
                "ron on {literal} for {type_name}"
            );
            let errors = numeric_errors(type_name, literal);
            match expected {
                None => assert!(errors.is_empty(), "{literal} for {type_name}: {errors:?}"),
                Some(expected) => assert!(
                    matches!(errors.as_slice(), [message] if message.contains(expected)),
                    "{literal} for {type_name} should report {expected:?}, got {errors:?}"
                ),
            }
        }
    }

    #[derive(serde::Deserialize)]
    struct SingleField<T> {
        #[allow(dead_code)]
        n: T,
    }

    /// A `Secret` the workspace defines itself keeps its own meaning.
    #[test]
    fn test_own_secret_type_is_not_roniker_s() {
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "Secret".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "key".to_string(),
                type_name: "String".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        });
        let type_info = single_field_type("Secret");
        let errors: Vec<_> =
            validate_ron_with_analyzer(r#"Cfg(n: Secret(key: "x"))"#, None, &type_info, &analyzer)
                .into_iter()
                .filter(|d| d.severity != Some(DiagnosticSeverity::INFORMATION))
                .collect();
        assert!(errors.is_empty(), "{errors:?}");
    }

    /// Every document is read with `unwrap_newtypes`, `implicit_some` and
    /// `unwrap_variant_newtypes` on (see [`crate::ron_options`]), and the
    /// server has to agree with `ron` about each spelling those allow and
    /// refuse: a newtype struct is the value it holds, and a struct, a tuple
    /// or a unit in a newtype variant's or a `Some`'s parentheses goes there
    /// without parentheses of its own. The types are the real ones, read by
    /// the analyzer from the same tokens.
    #[cfg(feature = "analyze")]
    #[test]
    fn test_default_extensions_agree_with_ron() {
        macro_rules! both {
            ($($item:item)*) => {
                mod types {
                    #![allow(dead_code)]
                    use serde::Deserialize;
                    $($item)*
                }
                const SOURCE: &str = stringify!($($item)*);
            };
        }
        both! {
            #[derive(Deserialize)]
            pub struct Port(u16);
            #[derive(Deserialize)]
            pub struct Inner { a: u8 }
            #[derive(Deserialize)]
            pub struct Wrap(Inner);
            #[derive(Deserialize)]
            pub struct Pair(u8, u8);
            #[derive(Deserialize)]
            pub struct Unit;
            #[derive(Deserialize)]
            pub enum Mode { Fast, Slow }
            #[derive(Deserialize)]
            pub enum Step {
                Run(Inner),
                Sleep(u64),
                Pr(Pair),
                Tup((u8, u8)),
                Maybe(Option<Inner>),
                Boxed(Box<Inner>),
                Wrapped(Wrap),
                Mark(Unit),
                Nothing(()),
                Speed(Mode),
                At(Port),
                Two(u8, u8),
            }
            #[derive(Deserialize)]
            pub struct Config {
                port: Option<Port>,
                inner: Option<Inner>,
                wrap: Option<Wrap>,
                pair: Option<Pair>,
                tup: Option<(u8, u8)>,
                unit: Option<()>,
                mark: Option<Unit>,
                step: Option<Step>,
                ports: Option<Vec<Port>>,
                nested: Option<Option<Inner>>,
                mode: Option<Mode>,
                timeout: Option<std::time::Duration>,
            }
        }

        let mut analyzer = RustAnalyzer::new();
        analyzer.add_source_with_prefix("crate", SOURCE).unwrap();
        let root = analyzer.get_type_info("crate::Config").expect("Config");

        for (field, value) in [
            ("port", "8080"),
            ("port", "Some(8080)"),
            ("port", "None"),
            ("port", "Port(8080)"),
            ("port", "Some(Port(8080))"),
            ("port", "\"x\""),
            ("inner", "(a: 1)"),
            ("inner", "Inner(a: 1)"),
            ("inner", "Some(a: 1)"),
            ("inner", "Some(a: 1,)"),
            ("inner", "Some((a: 1))"),
            ("inner", "Some(Inner(a: 1))"),
            ("inner", "Some()"),
            ("inner", "Some(b: 1)"),
            ("inner", "Some(1)"),
            ("wrap", "(a: 1)"),
            ("wrap", "Inner(a: 1)"),
            ("wrap", "Some((a: 1))"),
            ("wrap", "Some(Inner(a: 1))"),
            ("wrap", "Some(a: 1)"),
            ("wrap", "Wrap(a: 1)"),
            ("wrap", "Wrap(Inner(a: 1))"),
            ("pair", "(1, 2)"),
            ("pair", "Pair(1, 2)"),
            ("pair", "Some(1, 2)"),
            ("pair", "Some((1, 2))"),
            ("pair", "Some(Pair(1, 2))"),
            ("pair", "Some(1)"),
            ("tup", "(1, 2)"),
            ("tup", "Some(1, 2)"),
            ("tup", "Some((1, 2))"),
            ("unit", "()"),
            ("unit", "Some()"),
            ("unit", "Some(())"),
            ("mark", "Unit"),
            ("mark", "()"),
            ("mark", "Some()"),
            ("mark", "Some(Unit)"),
            ("step", "Run(a: 1)"),
            ("step", "Run(Inner(a: 1))"),
            ("step", "Run((a: 1))"),
            ("step", "Run()"),
            ("step", "Sleep(5)"),
            ("step", "Sleep(secs: 5)"),
            ("step", "Pr(1, 2)"),
            ("step", "Pr(Pair(1, 2))"),
            ("step", "Pr((1, 2))"),
            ("step", "Pr(1)"),
            ("step", "Tup(1, 2)"),
            ("step", "Tup((1, 2))"),
            ("step", "Maybe(a: 1)"),
            ("step", "Maybe(None)"),
            ("step", "Maybe(Some(a: 1))"),
            ("step", "Maybe(Some((a: 1)))"),
            ("step", "Maybe(Inner(a: 1))"),
            ("step", "Boxed(a: 1)"),
            ("step", "Boxed(Inner(a: 1))"),
            ("step", "Wrapped(Inner(a: 1))"),
            ("step", "Wrapped((a: 1))"),
            ("step", "Wrapped(a: 1)"),
            ("step", "Mark()"),
            ("step", "Mark(Unit)"),
            ("step", "Nothing()"),
            ("step", "Nothing(())"),
            ("step", "Speed(Fast)"),
            ("step", "At(5)"),
            ("step", "At(Port(5))"),
            ("step", "Two(1, 2)"),
            ("step", "Some(Run(a: 1))"),
            ("ports", "[1, 2]"),
            ("ports", "Some([1, 2])"),
            ("ports", "[Port(1)]"),
            ("nested", "Some(Some(a: 1))"),
            ("nested", "Some(a: 1)"),
            ("nested", "(a: 1)"),
            ("nested", "Some(None)"),
            ("mode", "Fast"),
            ("mode", "Some(Fast)"),
            ("timeout", "Some(secs: 1, nanos: 0)"),
            ("timeout", "(secs: 1, nanos: 0)"),
            ("timeout", "Some((secs: 1, nanos: 0))"),
            ("timeout", "Some(secs: 1)"),
            ("timeout", "Some(secs: -1, nanos: 0)"),
            ("timeout", "Duration(secs: 1, nanos: 0)"),
            ("timeout", "Timeout(secs: 1, nanos: 0)"),
            ("timeout", "Duration"),
            ("timeout", "()"),
            ("timeout", "(1, 0)"),
            ("timeout", "[1, 0]"),
            ("timeout", "{\"secs\": 1, \"nanos\": 0}"),
            ("timeout", "(secs: 1.5, nanos: 0)"),
            ("timeout", "(secs: 1, nanos: 4294967295)"),
            ("timeout", "(secs: 1, nanos: 4294967296)"),
            ("timeout", "(secs: 1, nanos: 0, nanos: 0)"),
            ("timeout", "(secs: 1, nanos: 0, millis: 0)"),
        ] {
            let content = format!("Config({field}: {value})");
            let loads = crate::ron_options()
                .from_str::<types::Config>(&content)
                .map(|_| ())
                .map_err(|e| e.to_string());
            let errors: Vec<String> = validate_ron_with_analyzer(&content, None, root, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| d.message)
                .collect();
            assert_eq!(
                errors.is_empty(),
                loads.is_ok(),
                "{content}: ron says {loads:?}, the server says {errors:?}"
            );
        }
    }

    /// A newtype struct that holds itself through nothing a document writes
    /// used to be walked around for the same value until the stack ran out,
    /// which took the whole server down. Each `Some(..)` is still a level of
    /// the value, and what sits next to the newtype is still checked.
    #[cfg(feature = "analyze")]
    #[test]
    fn test_newtype_holding_itself_terminates() {
        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "crate",
                "pub struct Chain(Option<Box<Chain>>);
                 pub struct A(Box<B>);
                 pub struct B(Option<A>);
                 pub struct Endless(Box<Endless>);
                 pub struct Nested(Vec<Nested>);
                 pub struct Config {
                     #[serde(default)] chain: Chain,
                     #[serde(default)] mutual: A,
                     #[serde(default)] endless: Endless,
                     #[serde(default)] nested: Nested,
                     #[serde(default)] port: u16,
                 }",
            )
            .unwrap();
        let errors = |root: &str, content: &str| -> Vec<String> {
            let root = analyzer.get_type_info(root).unwrap();
            validate_ron_with_analyzer(content, None, root, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| d.message)
                .collect()
        };

        for value in ["None", "Some(None)", "5", "[]", "Some(5)", "Some(Some([]))"] {
            for field in ["chain", "mutual", "endless"] {
                let content = format!("Config({field}: {value}, port: \"x\")");
                let found = errors("Config", &content);
                assert_eq!(found.len(), 1, "{content}: {found:?}");
                assert!(found[0].contains("expected u16"), "{content}: {found:?}");
            }
            assert_eq!(errors("Chain", value), Vec::<String>::new(), "{value}");
        }
        // The newtype's own name is still a mistake, at any depth.
        for value in ["Chain(None)", "Some(Chain(None))"] {
            assert_eq!(errors("Chain", value).len(), 1, "{value}");
        }
        // A collection in the cycle takes something from the document, so the
        // value is checked all the way down.
        assert_eq!(errors("Nested", "[[], [[]]]"), Vec::<String>::new());
        assert_eq!(errors("Nested", "[[], [5]]").len(), 1);
    }

    /// An `#![enable(..)]` header listing one of the extensions every document
    /// is read with anyway gets a hint, tagged unnecessary. One turning on
    /// `explicit_struct_names` is an error: `ron` would honor it and refuse
    /// every struct written without its name, which the server never checks
    /// for.
    #[test]
    fn test_extension_header_is_judged_against_the_defaults() {
        use tower_lsp_server::ls_types::DiagnosticTag;

        let config = two_field_config();
        let analyzer = RustAnalyzer::new();
        let header =
            |content: &str| -> Vec<(u32, DiagnosticSeverity, String, String)> {
                validate_ron_with_analyzer(content, None, &config, &analyzer)
                .into_iter()
                .filter(|d| {
                    matches!(
                        &d.code,
                        Some(NumberOrString::String(c))
                            if c == codes::REDUNDANT_EXTENSION || c == codes::UNSUPPORTED_EXTENSION
                    )
                })
                .map(|d| {
                    let Some(NumberOrString::String(code)) = d.code else {
                        unreachable!()
                    };
                    (d.range.start.character, d.severity.unwrap(), code, d.message)
                })
                .collect()
            };

        let content = "#![enable(implicit_some, unwrap_newtypes)]\n\
                       #![enable(unwrap_variant_newtypes)]\nConfig(host: \"h\", port: 1)";
        let hints = header(content);
        assert_eq!(
            hints
                .iter()
                .map(|(column, severity, code, _)| (*column, *severity, code.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (10, DiagnosticSeverity::HINT, codes::REDUNDANT_EXTENSION),
                (25, DiagnosticSeverity::HINT, codes::REDUNDANT_EXTENSION),
                (10, DiagnosticSeverity::HINT, codes::REDUNDANT_EXTENSION),
            ]
        );
        assert_eq!(
            hints[0].3,
            "'implicit_some' is always enabled, so it doesn't need to be listed here"
        );
        let diagnostic = validate_ron_with_analyzer(content, None, &config, &analyzer)
            .into_iter()
            .find(|d| d.severity == Some(DiagnosticSeverity::HINT))
            .unwrap();
        assert_eq!(diagnostic.tags, Some(vec![DiagnosticTag::UNNECESSARY]));

        assert_eq!(
            header("#![enable(explicit_struct_names)]\n(host: \"h\", port: 1)"),
            vec![(
                10,
                DiagnosticSeverity::ERROR,
                codes::UNSUPPORTED_EXTENSION.to_string(),
                "'explicit_struct_names' is not supported: struct names are always optional \
                 in this file"
                    .to_string()
            )]
        );

        // Reported whether or not the rest of the document parses yet.
        assert_eq!(
            header("#![enable(implicit_some)]\nConfig(host: ")
                .into_iter()
                .map(|(_, _, code, _)| code)
                .collect::<Vec<_>>(),
            vec![codes::REDUNDANT_EXTENSION]
        );
        // And nothing at all without a header.
        assert_eq!(header("Config(host: \"h\", port: 1)"), Vec::new());
    }

    /// Parentheses around nothing but space, `( )`, and around a single value,
    /// `(5)`, are read as `ron` reads them: a struct with no field written or a
    /// unit, and a tuple of one. The grammar knows neither, and the field
    /// holding one was reported missing while the value went unchecked; see
    /// <https://git.cilki.net/cilki/roniker/issues/130>.
    #[cfg(feature = "analyze")]
    #[test]
    fn test_empty_and_single_value_parentheses() {
        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "crate",
                r#"
                pub struct Config {
                    pub name: String,
                    #[serde(default)] pub server: Server,
                    #[serde(default)] pub log: Log,
                    #[serde(default)] pub port: Port,
                    #[serde(default)] pub one: (u16,),
                    #[serde(default)] pub arr: [u16; 1],
                    #[serde(default)] pub pair: (u16, u16),
                    #[serde(default)] pub pairs: Vec<(u16, u16)>,
                    #[serde(default)] pub mode: Mode,
                    #[serde(default)] pub unit: (),
                    #[serde(default)] pub list: Vec<u16>,
                }
                pub struct Server { pub host: String }
                #[serde(default)] pub struct Log { pub level: u8 }
                pub struct Port(u16);
                pub enum Mode { Fast, Slow }
                "#,
            )
            .unwrap();
        let config = analyzer.get_type_info("crate::Config").unwrap();
        let errors = |content: &str| -> Vec<(String, String)> {
            validate_ron_with_analyzer(content, None, config, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .map(|d| {
                    let Range { start, end } = d.range;
                    let lines: Vec<&str> = content.split('\n').collect();
                    let at = lines[start.line as usize]
                        .get(start.character as usize..)
                        .and_then(|rest| match start.line == end.line {
                            true => rest.get(..(end.character - start.character) as usize),
                            false => Some(rest),
                        });
                    (at.unwrap().to_string(), d.message)
                })
                .collect()
        };

        for value in [
            "log: ( )",
            "log: (\n)",
            "log: ( /* none */ )",
            "unit: ( )",
            "one: (5)",
            "one: (5,)",
            "one: ( /* c */ 5 )",
            "arr: (5)",
        ] {
            assert_eq!(errors(&format!("(name: \"n\", {value})")), [], "{value}");
        }
        for (value, at, message) in [
            ("server: ( )", "(", "Required fields: host"),
            (
                "server: (5)",
                "(5)",
                "Type mismatch: Server is written with named fields, not with values in order",
            ),
            (
                "port: (80)",
                "(80)",
                "Type mismatch: expected u16, got tuple",
            ),
            (
                "one: (\"x\")",
                "\"x\"",
                "Type mismatch: expected u16, got string",
            ),
            (
                "pair: (5)",
                "(5)",
                "Type mismatch: expected 2 elements for (u16, u16), got 1",
            ),
            (
                "pairs: [(1, 2), (5)]",
                "(5)",
                "Type mismatch: expected 2 elements for (u16,u16), got 1",
            ),
            (
                "mode: (Fast)",
                "(Fast)",
                "Type mismatch: expected Mode, got tuple",
            ),
            ("mode: ( )", "( )", "Type mismatch: expected Mode, got ()"),
            (
                "list: (5)",
                "(5)",
                "Type mismatch: Vec<u16> is written as an array, not a tuple",
            ),
        ] {
            // The fields on either side are still checked, and none is missing.
            assert_eq!(
                errors(&format!("(name: 1, {value}, nme: 2)")),
                [
                    ("1", "Type mismatch: expected String, got number"),
                    (at, message),
                    ("nme", "Unknown field 'nme' (did you mean 'name'?)"),
                ]
                .map(|(at, message)| (at.to_string(), message.to_string())),
                "{value}"
            );
        }
        assert_eq!(
            errors("( )"),
            [("(".to_string(), "Required fields: name".to_string())]
        );
    }
}
