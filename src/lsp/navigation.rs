//! Navigation through nested RON type contexts.
use super::tree_sitter_parser::{Step, TypeContext};
use super::type_utils::{
    NewtypePayload, TRANSPARENT_WRAPPERS, array_element_type, extract_inner_type, map_entry_types,
    newtype_payload, normalize_type, single_value_wrapped_type, tuple_element_types, wrapped_type,
};
use crate::rust_analyzer::{FieldInfo, RustAnalyzer, TypeInfo};

/// Navigate through nested type contexts to find the innermost type.
/// The first context is the document's root value, which the caller has
/// already resolved into `start`; navigation begins from the second context.
///
/// Every answer is one of the analyzer's own registered types, borrowed from
/// it rather than copied: a type carries every field's name, type and docs,
/// and a request used to copy all of that once per nesting level it stepped
/// through.
pub fn navigate_type_contexts<'a>(
    analyzer: &'a RustAnalyzer,
    start: Option<&'a TypeInfo>,
    contexts: &[TypeContext],
) -> Option<&'a TypeInfo> {
    contexts.iter().skip(1).try_fold(start?, |info, context| {
        step_type_context(analyzer, info, context)
    })
}

/// Resolve one step of the nesting path: the type of the struct value that
/// `context` describes, nested directly inside `info`.
///
/// Callers that already know the enclosing struct's type — a walk down the
/// document, say — can step with this instead of navigating the whole path from
/// the root again.
pub fn step_type_context<'a>(
    analyzer: &'a RustAnalyzer,
    info: &TypeInfo,
    context: &TypeContext,
) -> Option<&'a TypeInfo> {
    let field = context.field_name.as_deref();
    match (&context.type_name, field) {
        (Some(type_name), _) => {
            let named = step_by_type_name(analyzer, info, type_name, field)?;
            // A newtype variant holding a struct is written with that struct's
            // fields in the variant's own parentheses (`unwrap_variant_newtypes`):
            // the fields inside `Run(..)` are those of the `Inner` it holds.
            // Not when it holds an `Option` written out, `Opt(Some(..))`.
            let held = named
                .find_variant(type_name)
                .and_then(|v| v.newtype_field())
                .filter(|_| !context.holds_option);
            match held {
                Some(held) => match newtype_payload(&held.type_name, analyzer) {
                    NewtypePayload::Struct(inner) => Some(inner),
                    _ => Some(named),
                },
                None => Some(named),
            }
        }
        // The value omitted its struct name, so there is no name to look the
        // type up by. The field it is written for declares it — in the
        // position it is written in, when it is in one.
        (None, Some(field)) => positional_value_type(
            analyzer,
            &analyzer.field_written_as(info, field)?.type_name,
            &context.positions,
        ),
        // Written for no field, it is in a position of `info` itself: a tuple
        // struct's, or that of the tuple variant the value around it names.
        (None, None) => {
            let (Step::Position(first), rest) = context.positions.split_first()? else {
                return None;
            };
            let variant = context
                .payload_of
                .as_deref()
                .and_then(|name| info.find_variant(name));
            // A newtype variant holding a tuple or a tuple struct is written
            // with its values in the variant's own parentheses, `Pr(1, (..))`:
            // the positions are those of what it holds. Anything else it holds
            // is the one value written there, `Opt(Some(..))`.
            if let Some(held) = variant.and_then(|v| v.newtype_field()) {
                let positions = match newtype_payload(&held.type_name, analyzer) {
                    NewtypePayload::Tuple { .. } => &context.positions[..],
                    _ => rest,
                };
                return positional_value_type(analyzer, &held.type_name, positions);
            }
            let fields = match variant {
                Some(variant) => &variant.fields,
                None => info.fields()?,
            };
            let position = first.to_string();
            let declared = fields.iter().find(|field| field.name == position)?;
            positional_value_type(analyzer, &declared.type_name, rest)
        }
    }
}

/// The type a struct value belongs to that is written in `positions` of a
/// value declared as `type_name`, one step deeper per entry: `Inner` for
/// position `[0]` of a `(Inner, u8)`, or of an `Option<Vec<(Inner, u8)>>`, or
/// of a tuple struct `Pair(Inner, u8)`, and `Key` for the map key of a
/// `HashMap<Key, u8>`. With no positions it is the value's own type, as for
/// [`field_value_type`].
///
/// An unnamed struct value written in a position used to resolve to nothing
/// when no field was around it — the `(secs: 1, |)` of `Rate(5, (secs: 1, |))`
/// — and to the field's whole type when one was, so completion, hover and
/// go-to-definition found nothing inside either, or the wrong type's fields.
fn positional_value_type<'a>(
    analyzer: &'a RustAnalyzer,
    type_name: &str,
    positions: &[Step],
) -> Option<&'a TypeInfo> {
    let mut current = normalize_type(type_name).into_owned();
    for &step in positions {
        current = match step {
            Step::Position(position) => position_type(analyzer, &current, position)?,
            Step::MapKey => map_types(analyzer, &current)?.0,
            Step::MapValue => map_types(analyzer, &current)?.1,
        };
    }
    value_type_by(&current, |name| struct_value_type(analyzer, name))
}

/// The declared types of the key and the value of an entry in the map a value
/// of `type_name` is written as, both normalized, seen through the wrappers a
/// map sits in — an `Option`, a `Box`, a `Vec`'s elements, a newtype struct —
/// but not through another map's values, which a step of their own accounts
/// for: a map nested in another's values is described by its own types, not
/// the outer map's.
pub fn map_types(analyzer: &RustAnalyzer, type_name: &str) -> Option<(String, String)> {
    let mut current = normalize_type(type_name).into_owned();
    for _ in 0..MAX_WRAPPER_DEPTH {
        if let Some((key, value)) = map_entry_types(&current) {
            return Some((
                normalize_type(key).into_owned(),
                normalize_type(value).into_owned(),
            ));
        }
        // A newtype struct is written as the map it holds (`unwrap_newtypes`).
        if let Some(held) = newtype_held(analyzer, &current) {
            current = normalize_type(held).into_owned();
            continue;
        }
        // Normalized again, as in `position_type`: the
        // `std::collections::HashMap<..>` of an `Option<std::..>` keeps its
        // module path until it is stepped into.
        let inner = single_value_wrapped_type(&current).or_else(|| array_element_type(&current))?;
        current = normalize_type(inner).into_owned();
    }
    None
}

/// The type the one field of `clean` is declared as, when `clean` — an already
/// normalized type name — is a registered newtype struct, which
/// `unwrap_newtypes` has a document write as the value it holds and nothing
/// else.
fn newtype_held<'a>(analyzer: &'a RustAnalyzer, clean: &str) -> Option<&'a str> {
    let held = analyzer.get_type_info(clean)?.newtype_field()?;
    Some(&held.type_name)
}

/// The type a value declared as `type_name` is written as, normalized, once
/// everything a document writes straight through is removed from around it:
/// the [`TRANSPARENT_WRAPPERS`] and the registered newtype structs
/// (`unwrap_newtypes`). A `Box<Tags>`, for a `struct Tags(Vec<Tag>)`, is
/// written as a `Vec<Tag>`.
///
/// With `through_option`, an `Option` is one more of them: `implicit_some`
/// has an `Option<Vec<Tag>>` written as the bare `[..]` as readily as
/// `Some([..])`. That is for a value that isn't `None` or a `Some(..)`, the
/// `Option`'s own spellings.
///
/// [`TRANSPARENT_WRAPPERS`]: super::type_utils::TRANSPARENT_WRAPPERS
pub fn written_through(type_name: &str, analyzer: &RustAnalyzer, through_option: bool) -> String {
    let mut current = normalize_type(type_name).into_owned();
    for _ in 0..MAX_WRAPPER_DEPTH {
        let inner = newtype_held(analyzer, &current)
            .or_else(|| wrapped_type(&current, &TRANSPARENT_WRAPPERS))
            .or_else(|| extract_inner_type(&current, "Option<").filter(|_| through_option));
        match inner {
            Some(inner) => current = normalize_type(inner).into_owned(),
            None => break,
        }
    }
    current
}

/// The declared type of `position` in a value of `clean`, an already
/// normalized type name: an element of a tuple or a fixed-size array, or a
/// field of a registered tuple struct, seen through the wrappers a value of
/// that type sits in — an `Option`, a `Box`, a `Vec`'s elements, a map's
/// values.
pub fn position_type(analyzer: &RustAnalyzer, clean: &str, position: usize) -> Option<String> {
    let mut current = clean.to_string();
    for _ in 0..MAX_WRAPPER_DEPTH {
        if let Some(elements) = tuple_element_types(&current) {
            return Some(normalize_type(elements.get(position)?).into_owned());
        }
        if let Some(info) = analyzer.get_type_info(&current) {
            // A newtype struct is written as what it holds (`unwrap_newtypes`),
            // so its positions are that value's.
            if let Some(held) = info.newtype_field() {
                current = normalize_type(&held.type_name).into_owned();
                continue;
            }
            let position = position.to_string();
            let field = info.fields()?.iter().find(|field| field.name == position)?;
            return Some(normalize_type(&field.type_name).into_owned());
        }
        // Normalized again: only the outermost name lost its module path, so
        // the `std::collections::HashMap<..>` of an `Option<std::..>` still has
        // its own.
        let inner = single_value_wrapped_type(&current)
            .or_else(|| array_element_type(&current))
            .or_else(|| map_entry_types(&current).map(|(_, value)| value))?;
        current = normalize_type(inner).into_owned();
    }
    None
}

/// Resolve the type of a struct value written with `name` and nested in
/// `info`.
///
/// The field the value is written for declares it, when `name` is what a value
/// of that field's type is written with (see [`written_for`]): the
/// `Custom(..)` of `b: Custom(..)` is a variant of `b`'s enum whatever
/// `Custom` another field's enum has, and the `Prod(..)` of `mode: Prod(..)`
/// one of `mode`'s even with a struct named `Prod` in the workspace. A value
/// written for no field is one of the values of a tuple struct or a tuple
/// variant — `Not(Flag(..))` — and the document doesn't say which, so every
/// positional field of `info` is asked, an enum's being those of its variants.
///
/// A name those don't account for is looked up as a type in its own right,
/// and failing that guessed at from everything else `info` declares.
fn step_by_type_name<'a>(
    analyzer: &'a RustAnalyzer,
    info: &TypeInfo,
    name: &str,
    field: Option<&str>,
) -> Option<&'a TypeInfo> {
    let declared = match field {
        Some(field) => written_for(analyzer, analyzer.field_written_as(info, field), name),
        None => {
            let positional = info.all_fields().filter(|field| field.is_positional());
            written_for(analyzer, positional, name)
        }
    };
    declared
        .or_else(|| analyzer.get_written_type(name))
        .or_else(|| written_for(analyzer, info.all_fields(), name))
        // Last, since nothing the workspace defines may be shadowed by it.
        .or_else(|| std_record_type(name))
}

/// The first type one of `fields` declares that a value written with `name`
/// is a value of: an enum with a variant of that name, or the struct of that
/// name.
fn written_for<'a, 'f>(
    analyzer: &'a RustAnalyzer,
    fields: impl IntoIterator<Item = &'f FieldInfo>,
    name: &str,
) -> Option<&'a TypeInfo> {
    fields
        .into_iter()
        .filter_map(|field| field_value_type(analyzer, field))
        .find(|declared| declared.find_variant(name).is_some() || declared.written_name() == name)
}

/// The type a struct value written for `field` belongs to, through whatever
/// wrappers the field's type is declared with — see [`value_type`].
fn field_value_type<'a>(analyzer: &'a RustAnalyzer, field: &FieldInfo) -> Option<&'a TypeInfo> {
    value_type_by(&field.type_name, |name| struct_value_type(analyzer, name))
}

/// The type whose fields a struct value written for a field declared as
/// `type_name` (already normalized, wrappers removed) is made of: a registered
/// type, or failing that one of the standard-library types `ron` reads as a
/// struct of their own — see [`std_record_type`].
fn struct_value_type<'a>(analyzer: &'a RustAnalyzer, type_name: &str) -> Option<&'a TypeInfo> {
    analyzer
        .get_type_info(type_name)
        .or_else(|| std_record_type(type_name))
}

/// The fields of a standard-library type that `ron` reads as a struct of its
/// own, `Duration` as `(secs: 0, nanos: 0)` and `SystemTime` as
/// `(secs_since_epoch: 0, nanos_since_epoch: 0)`, or `None` for any other
/// name.
///
/// Nothing in `std` is ever registered with the analyzer, so a value of either
/// had no type to resolve to. A cursor inside `timeout: (|)` was completed as
/// the field's value and offered the whole `(secs: 0, nanos: 0)` again — into
/// parentheses already written, making `((secs: 0, nanos: 0))` — and one inside
/// `timeout: (secs: 1, |)` was offered nothing, not even the `nanos` that is
/// still missing. These describe the two to the features that look a struct
/// value's fields up: completion and hover. Validating a value is left to
/// deserializing it into the real type, as before.
///
/// A type of the consumer's own that shares the name is still found first, by
/// [`struct_value_type`].
pub fn std_record_type(type_name: &str) -> Option<&'static TypeInfo> {
    use crate::rust_analyzer::TypeKind;
    use std::sync::LazyLock;

    fn record(name: &str, docs: &str, fields: [(&str, &str, &str); 2]) -> TypeInfo {
        TypeInfo {
            name: name.to_string(),
            docs: Some(docs.to_string()),
            kind: TypeKind::Struct(
                fields
                    .into_iter()
                    .map(|(name, type_name, docs)| FieldInfo {
                        name: name.to_string(),
                        type_name: type_name.to_string(),
                        docs: Some(docs.to_string()),
                        ..Default::default()
                    })
                    .collect(),
            ),
            ..Default::default()
        }
    }

    static DURATION: LazyLock<TypeInfo> = LazyLock::new(|| {
        record(
            "Duration",
            "`std::time::Duration`, as serde writes it.",
            [
                ("secs", "u64", "Whole seconds."),
                (
                    "nanos",
                    "u32",
                    "Nanoseconds past `secs`, below one billion.",
                ),
            ],
        )
    });
    static SYSTEM_TIME: LazyLock<TypeInfo> = LazyLock::new(|| {
        record(
            "SystemTime",
            "`std::time::SystemTime`, as serde writes it.",
            [
                (
                    "secs_since_epoch",
                    "u64",
                    "Whole seconds since the Unix epoch.",
                ),
                (
                    "nanos_since_epoch",
                    "u32",
                    "Nanoseconds past `secs_since_epoch`, below one billion.",
                ),
            ],
        )
    });

    match type_name {
        "Duration" => Some(&DURATION),
        "SystemTime" => Some(&SYSTEM_TIME),
        _ => None,
    }
}

/// Deepest a chain of wrappers is followed by [`value_type`]. No declared type
/// nests further than this by hand, and the bound keeps a malformed name from
/// costing more than a few lookups.
const MAX_WRAPPER_DEPTH: usize = 16;

/// The registered type a struct or enum value written for a field declared as
/// `type_name` belongs to, seeing through every wrapper on the way down — the
/// way diagnostics recurse into a field's value.
///
/// A value of `Option<Box<Inner>>` is written `(a: 1)`, an element of
/// `Vec<Backend>` is written `Local(root: "/")`, and a value of
/// `HashMap<String, Limits>` is written `{"a": (max: 1)}`: what sits inside is
/// a value of `Inner`, `Backend` and `Limits` respectively. Stripping a single
/// generic layer stopped at `Box<Inner>`, and a map's `String,Limits` named no
/// type at all, so hover, completion and go-to-definition found nothing there.
pub fn value_type<'a>(analyzer: &'a RustAnalyzer, type_name: &str) -> Option<&'a TypeInfo> {
    value_type_by(type_name, |name| analyzer.get_type_info(name))
}

/// [`value_type`], with the type a struct value's fields belong to looked up
/// by `lookup` rather than in the analyzer alone.
fn value_type_by<'a>(
    type_name: &str,
    lookup: impl Fn(&str) -> Option<&'a TypeInfo>,
) -> Option<&'a TypeInfo> {
    let mut current = normalize_type(type_name).into_owned();
    for _ in 0..MAX_WRAPPER_DEPTH {
        if let Some(info) = lookup(&current) {
            // A newtype struct is written as what it holds (`unwrap_newtypes`):
            // the `(a: 1)` of a field declared `Wrap(Inner)` is an `Inner`.
            match info.newtype_field() {
                Some(held) => {
                    current = normalize_type(&held.type_name).into_owned();
                    continue;
                }
                None => return Some(info),
            }
        }
        let inner = single_value_wrapped_type(&current)
            .or_else(|| array_element_type(&current))
            .or_else(|| map_entry_types(&current).map(|(_, value)| value))?;
        // The type arguments keep the module paths the source wrote, which
        // only the outermost name is stripped of: an
        // `Option<std::collections::HashMap<String, Server>>` holds a map that
        // is recognised as one only once it is normalized in turn.
        current = normalize_type(inner).into_owned();
    }
    None
}

// The types are read from Rust source, as a build script reads them.
#[cfg(all(test, feature = "analyze"))]
mod tests {
    use super::super::tree_sitter_parser::find_type_context_at_position;
    use super::super::ts_utils;
    use super::*;
    use tower_lsp_server::ls_types::Position;

    const SOURCE: &str = r#"
        pub struct Config {
            log: LogTarget,
            caches: Vec<Cache>,
            mode: Mode,
            prod: Prod,
            filter: Filter,
            rule: Rule,
            pair: Pair,
            tup: (Prod, u8),
            pairs: Option<Vec<Pair>>,
            by_region: HashMap<Region, Prod>,
            nested: HashMap<String, Option<BTreeMap<Region, Vec<Prod>>>>,
            keyed: Vec<HashMap<(u8, Region), u8>>,
            boxed: Box<[HashMap<Region, Prod>]>,
            by_name: Option<std::collections::HashMap<String, Option<Prod>>>,
            rules: Vec<std::boxed::Box<(u8, Prod)>>,
            regions: Option<std::collections::BTreeMap<Region, u8>>,
            maybe: Option<Prod>,
            maybe_pair: Option<Pair>,
            step: Step,
            wrapped: Wrapped,
        }
        pub enum Step { Run(Prod), Pr(Pair), Opt(Option<Box<Prod>>), Held(Wrapped) }
        pub struct Wrapped(Prod);
        pub enum Rule { Rate(u32, Option<Prod>), Two(Prod, Region), Nested(u8, (u8, Prod)) }
        pub struct Pair(pub u8, pub Prod);
        pub struct Region { name: String }
        pub enum LogTarget { File { path: String }, Stderr }
        pub enum Cache { File { dir: String }, Memory }
        pub enum Mode { Prod { retries: u8 }, Dev }
        pub struct Prod { region: String }
        pub enum Filter {
            Not(Box<Filter>),
            Tag { name: String },
            From { log: LogTarget, cache: Cache },
            Cached(Cache),
        }
    "#;

    /// The type owning the fields at the `|` of `document`, a one-line
    /// `Config`.
    fn owner_at(document: &str) -> Option<String> {
        let mut analyzer = RustAnalyzer::with_root_type("Config");
        analyzer.add_source_with_prefix("crate", SOURCE).unwrap();

        let cursor = document.find('|').expect("a `|` marks the cursor");
        let content = document.replacen('|', "", 1);
        let tree = ts_utils::parse(&content);
        let contexts =
            find_type_context_at_position(&tree, &content, Position::new(0, cursor as u32));
        navigate_type_contexts(&analyzer, analyzer.root_type_info(), &contexts)
            .map(|info| info.name.clone())
    }

    /// A named value belongs to the type its own field declares. It was looked
    /// up by its name alone, among all the fields of the value around it and
    /// then among every registered type, so the first field whose enum had a
    /// variant of that name claimed it — and a struct of that name claimed it
    /// from any enum. Completion then offered `path` inside `caches: [File(`
    /// and `region` inside `mode: Prod(`, and hover had nothing to say about
    /// the `dir` and the `retries` that belong there.
    #[test]
    fn test_named_value_resolves_through_the_field_it_is_written_for() {
        for (document, expected) in [
            // Two fields whose enums both have a `File`.
            ("Config(log: File(|))", "crate::LogTarget"),
            ("Config(caches: [File(|)])", "crate::Cache"),
            // A variant sharing its name with a struct of the workspace.
            ("Config(mode: Prod(|))", "crate::Mode"),
            ("Config(prod: Prod(|))", "crate::Prod"),
            // The fields of a struct variant are fields like any other.
            ("Config(filter: From(log: File(|)))", "crate::LogTarget"),
            ("Config(filter: From(cache: File(|)))", "crate::Cache"),
        ] {
            assert_eq!(owner_at(document).as_deref(), Some(expected), "{document}");
        }
    }

    /// A value of a tuple variant is written for no field, and is resolved
    /// from the positional fields of the enum it sits in. Only a struct's
    /// fields used to be searched, never a variant's, so nothing inside a
    /// variant nested in another resolved at all: no completion, no hover and
    /// no definition anywhere in the `Tag(..)` of `Not(Tag(..))`.
    #[test]
    fn test_named_value_in_a_tuple_variant_resolves() {
        for (document, expected) in [
            ("Config(filter: Not(Tag(|)))", "crate::Filter"),
            ("Config(filter: Not(Not(Tag(name: |))))", "crate::Filter"),
            // `Cached` declares the position, not the `log` of `From`.
            ("Config(filter: Cached(File(|)))", "crate::Cache"),
            ("Config(filter: Not(Cached(File(|))))", "crate::Cache"),
        ] {
            assert_eq!(owner_at(document).as_deref(), Some(expected), "{document}");
        }
    }

    /// An unnamed value written in a position is a value of the type that
    /// position declares: of the tuple variant named around it, of a tuple
    /// struct, or of a tuple, however deep. With no field around it, it
    /// resolved to nothing; with one, to the field's whole type, so the
    /// `(region: ..)` of `pair: (1, (region: ..))` was taken for a `Pair`.
    #[test]
    fn test_unnamed_value_in_a_position_resolves_to_the_position_type() {
        for (document, expected) in [
            ("Config(rule: Rate(1, (region: |)))", "crate::Prod"),
            (
                "Config(rule: Two((region: \"a\"), (name: |)))",
                "crate::Region",
            ),
            (
                "Config(rule: Two((region: |), (name: \"b\")))",
                "crate::Prod",
            ),
            ("Config(rule: Nested(1, (2, (region: |))))", "crate::Prod"),
            ("Config(pair: Pair(1, (region: |)))", "crate::Prod"),
            ("Config(pair: (1, (region: |)))", "crate::Prod"),
            ("Config(tup: ((region: |), 2))", "crate::Prod"),
            ("Config(pairs: Some([(1, (region: |))]))", "crate::Prod"),
            // A field's own unnamed value is unchanged.
            ("Config(prod: (region: |))", "crate::Prod"),
        ] {
            assert_eq!(owner_at(document).as_deref(), Some(expected), "{document}");
        }
    }

    /// An unnamed value written as a map key is a value of the map's key type.
    /// A map entry added no step, so a key was taken for one of the map's
    /// values: the `(name: ..)` key of `by_region` resolved to `Prod`, whose
    /// fields completion then offered and rename changed.
    #[test]
    fn test_unnamed_value_in_a_map_key_resolves_to_the_key_type() {
        for (document, expected) in [
            (
                "Config(by_region: {(name: |): (region: \"a\")})",
                "crate::Region",
            ),
            (
                "Config(by_region: {(name: \"a\"): (region: |)})",
                "crate::Prod",
            ),
            // A map in another map's values, behind an `Option`.
            (
                "Config(nested: {\"a\": Some({(name: |): []})})",
                "crate::Region",
            ),
            (
                "Config(nested: {\"a\": Some({(name: \"b\"): [(region: |)]})})",
                "crate::Prod",
            ),
            // A position of a key, in a `Vec` of maps.
            ("Config(keyed: [{(1, (name: |)): 2}])", "crate::Region"),
            // A boxed slice of maps, which serde reads like a `Vec`.
            (
                "Config(boxed: [{(name: |): (region: \"a\")}])",
                "crate::Region",
            ),
        ] {
            assert_eq!(owner_at(document).as_deref(), Some(expected), "{document}");
        }
    }

    /// A name its own field doesn't account for still resolves, as before: to
    /// the type it names, and failing that to an enum of the value around it
    /// with such a variant — which is what keeps completion answering inside a
    /// value whose field name is still misspelled.
    #[test]
    fn test_named_value_its_field_does_not_declare_falls_back_to_the_name() {
        for (document, expected) in [
            ("Config(log: Prod(|))", Some("crate::Prod")),
            ("Config(mdoe: Dev(|))", Some("crate::Mode")),
            ("Config(prod: Stderr(|))", Some("crate::LogTarget")),
            ("Config(log: Bogus(|))", None),
        ] {
            assert_eq!(owner_at(document).as_deref(), expected, "{document}");
        }
    }

    /// What `unwrap_variant_newtypes` writes straight in the parentheses of a
    /// newtype variant or a `Some` — a struct's fields, a tuple struct's
    /// values — belongs to the type held there, and a newtype struct is
    /// written as the value it holds (`unwrap_newtypes`). Each resolved to the
    /// wrong type or to none, so completion, hover and go-to-definition had
    /// nothing to say inside them.
    #[test]
    fn test_value_written_without_its_own_parentheses_resolves() {
        for document in [
            "Config(maybe: Some(region: |))",
            "Config(step: Run(region: |))",
            "Config(step: Opt(region: |))",
            "Config(step: Opt(Some(region: |)))",
            "Config(step: Pr(1, (region: |)))",
            "Config(maybe_pair: Some(1, (region: |)))",
            "Config(wrapped: (region: |))",
            "Config(step: Held((region: |)))",
            "Config(rule: Rate(1, Some(region: |)))",
        ] {
            assert_eq!(
                owner_at(document).as_deref(),
                Some("crate::Prod"),
                "{document}"
            );
        }
    }

    /// A newtype struct holding itself through nothing a document writes — a
    /// `Chain(Option<Box<Chain>>)` — is followed a bounded number of times,
    /// not forever.
    #[test]
    fn test_written_through_a_self_referential_newtype_terminates() {
        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "crate",
                "pub struct Chain(Option<Box<Chain>>); pub struct Tags(Vec<String>);",
            )
            .unwrap();
        // Whichever link the walk stops on, it stops.
        assert!(written_through("Chain", &analyzer, true).contains("Chain"));
        assert_eq!(
            written_through("Chain", &analyzer, false),
            "Option<Box<crate::Chain>>"
        );

        assert_eq!(
            written_through("Box<Tags>", &analyzer, false),
            "Vec<String>"
        );
        assert_eq!(
            written_through("Option<std::boxed::Box<Tags>>", &analyzer, false),
            "Option<std::boxed::Box<Tags>>"
        );
        assert_eq!(
            written_through("Option<std::boxed::Box<Tags>>", &analyzer, true),
            "Vec<String>"
        );
    }

    /// Only the outermost name of a declared type loses its module path when
    /// it is normalized, and each wrapper seen through used to be followed as
    /// written, so the `std::collections::HashMap<..>` inside an `Option` was
    /// taken for a type of the consumer's own. A struct value in it resolved
    /// to nothing: no completion and no hover there, though the validator,
    /// which normalizes each level again, checked it fine.
    #[test]
    fn test_value_inside_a_path_qualified_wrapper_resolves() {
        for document in [
            "Config(by_name: Some({\"a\": Some((region: |))}))",
            "Config(by_name: Some({\"a\": (region: |)}))",
            "Config(rules: [(1, (region: |))])",
        ] {
            assert_eq!(
                owner_at(document).as_deref(),
                Some("crate::Prod"),
                "{document}"
            );
        }
        assert_eq!(
            owner_at("Config(regions: Some({(name: |): 1}))").as_deref(),
            Some("crate::Region")
        );
    }
}
