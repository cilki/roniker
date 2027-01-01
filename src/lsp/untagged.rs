//! Values of a `#[serde(untagged)]` enum, which a document writes as what one of
//! its variants holds, without the variant's name: `8080` or `"http"` for an
//! `enum Port { Number(u16), Name(String) }`.
//!
//! `ron` never learns which type such a value is for. serde has it read
//! whatever is written there into a buffer, and then tries the variants on the
//! buffer in turn. What fits is serde's to say from there on, and it is not
//! what `ron` takes elsewhere: a name in front of a struct's parentheses is
//! refused, a bare `http` is a string, `[1, 2]` and `(1, 2)` are the same.
//! So a value is buffered here the way serde does it, and the buffer, not the
//! parse tree, is held to the types.
use super::diagnostics::{IntegerValue, from_str_accepts, required_positions};
use super::navigation::{registered_or_std_record, written_through};
use super::type_utils::{
    MAX_WRAPPER_DEPTH, TRANSPARENT_WRAPPERS, array_element_type, extract_inner_type, fixed_array,
    map_entry_types, missing_required_fields, normalize_type, short_name, tuple_element_types,
    wrapped_type,
};
use crate::rust_analyzer::{
    EnumVariant, FieldInfo, RustAnalyzer, StdShape, TypeInfo, TypeKind, integer_bounds,
    is_any_value, matching_field, std_type,
};
use serde::Deserialize;
use serde::de::{Deserializer, Error, MapAccess, SeqAccess, Visitor};

/// What serde buffers a value as.
#[derive(Debug, PartialEq)]
enum Content {
    Bool,
    Integer(i128),
    Float,
    Char,
    /// A string, and the bare name of a unit variant.
    Str(String),
    Bytes,
    /// `()`, and what is in the parentheses of a `Fast()`.
    Unit,
    None,
    Some(Box<Content>),
    /// `[..]` and a tuple alike.
    Seq(Vec<Content>),
    /// `{..}`, a struct without a name, and as its only entry a value with one:
    /// `Slow(1)` is `{"Slow": 1}`.
    Map(Vec<(Content, Content)>),
}

impl<'de> Deserialize<'de> for Content {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ContentVisitor;

        impl<'de> Visitor<'de> for ContentVisitor {
            type Value = Content;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("any value")
            }
            fn visit_bool<E: Error>(self, _: bool) -> Result<Content, E> {
                Ok(Content::Bool)
            }
            fn visit_i64<E: Error>(self, value: i64) -> Result<Content, E> {
                Ok(Content::Integer(value.into()))
            }
            fn visit_u64<E: Error>(self, value: u64) -> Result<Content, E> {
                Ok(Content::Integer(value.into()))
            }
            fn visit_f64<E: Error>(self, _: f64) -> Result<Content, E> {
                Ok(Content::Float)
            }
            fn visit_char<E: Error>(self, _: char) -> Result<Content, E> {
                Ok(Content::Char)
            }
            fn visit_str<E: Error>(self, value: &str) -> Result<Content, E> {
                Ok(Content::Str(value.to_string()))
            }
            fn visit_bytes<E: Error>(self, _: &[u8]) -> Result<Content, E> {
                Ok(Content::Bytes)
            }
            fn visit_unit<E: Error>(self) -> Result<Content, E> {
                Ok(Content::Unit)
            }
            fn visit_none<E: Error>(self) -> Result<Content, E> {
                Ok(Content::None)
            }
            fn visit_some<D: Deserializer<'de>>(self, held: D) -> Result<Content, D::Error> {
                Content::deserialize(held).map(|held| Content::Some(Box::new(held)))
            }
            fn visit_newtype_struct<D: Deserializer<'de>>(
                self,
                held: D,
            ) -> Result<Content, D::Error> {
                Content::deserialize(held)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Content, A::Error> {
                let mut values = Vec::new();
                while let Some(value) = seq.next_element()? {
                    values.push(value);
                }
                Ok(Content::Seq(values))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Content, A::Error> {
                let mut entries = Vec::new();
                while let Some(entry) = map.next_entry()? {
                    entries.push(entry);
                }
                Ok(Content::Map(entries))
            }
        }

        deserializer.deserialize_any(ContentVisitor)
    }
}

/// `text`, a RON value, as serde buffers it for an untagged enum, or `None` when
/// it can't.
///
/// The buffer is serde's own, filled by the `Deserialize` it derives for an
/// untagged enum: `ron` reads a value differently for it than for anything
/// else that takes any value, a `ron::Value` say.
fn buffered(text: &str) -> Option<Content> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Buffered {
        Value(Content),
    }

    let Buffered::Value(content) = crate::ron_options().from_str(text).ok()?;
    Some(content)
}

/// Whether serde finds a variant of the untagged enum `info` for `text`, the
/// value a document writes for it.
///
/// A type whose spelling can't be known — see
/// [`NewtypePayload::Unknown`](super::type_utils::NewtypePayload::Unknown) —
/// fits whatever is written.
pub fn fits_untagged(text: &str, info: &TypeInfo, analyzer: &RustAnalyzer) -> bool {
    buffered(text).is_some_and(|content| fits_type(&content, info, analyzer, 0))
}

/// [`fits_untagged`] for the value in `parentheses`, those of a newtype variant
/// or a `Some(..)`, where a struct or a tuple may go without its own.
pub fn fits_untagged_payload(parentheses: &str, info: &TypeInfo, analyzer: &RustAnalyzer) -> bool {
    match buffered(&format!("Some{parentheses}")) {
        Some(Content::Some(held)) => fits_type(&held, info, analyzer, 0),
        _ => false,
    }
}

/// Whether serde reads `content` as a `type_name`.
///
/// `hops` is how many types `content` has been handed through since it was
/// taken out of another: a type that holds itself and nothing else would hand
/// it on forever.
fn fits(content: &Content, type_name: &str, analyzer: &RustAnalyzer, hops: usize) -> bool {
    if hops == MAX_WRAPPER_DEPTH {
        return true;
    }
    let clean = normalize_type(type_name);
    let clean = clean.as_ref();
    let all_fit = |values: &[Content], element: &str| {
        values.iter().all(|value| fits(value, element, analyzer, 0))
    };

    if is_any_value(clean) {
        return true;
    }
    if let Some(element) = array_element_type(clean) {
        return matches!(content, Content::Seq(values) if all_fit(values, element));
    }
    if let Some(inner) = extract_inner_type(clean, "Option<") {
        return match content {
            Content::None | Content::Unit => true,
            Content::Some(held) => fits(held, inner, analyzer, 0),
            _ => fits(content, inner, analyzer, hops + 1),
        };
    }
    if let Some(inner) = wrapped_type(clean, &TRANSPARENT_WRAPPERS) {
        return fits(content, inner, analyzer, hops + 1);
    }
    if let Some(elements) = tuple_element_types(clean) {
        return match content {
            Content::Unit => elements.is_empty(),
            Content::Seq(values) => {
                values.len() == elements.len()
                    && values
                        .iter()
                        .zip(elements)
                        .all(|(value, element)| fits(value, element, analyzer, 0))
            }
            _ => false,
        };
    }
    if let Some((element, _)) = fixed_array(clean) {
        return matches!(content, Content::Seq(values) if all_fit(values, element));
    }
    if let Some((key_type, value_type)) = map_entry_types(clean) {
        return matches!(content, Content::Map(entries) if entries.iter().all(|(key, value)| {
            fits(key, key_type, analyzer, 0) && fits(value, value_type, analyzer, 0)
        }));
    }
    if let Some(info) = registered_or_std_record(analyzer, clean) {
        return fits_type(content, info, analyzer, hops);
    }
    if let Some(bounds) = integer_bounds(clean) {
        return matches!(content, Content::Integer(value)
            if IntegerValue::Signed(*value).within(bounds));
    }
    match clean {
        "bool" => matches!(content, Content::Bool),
        "f32" | "f64" => matches!(content, Content::Float | Content::Integer(_)),
        "char" => match content {
            Content::Char => true,
            Content::Str(text) => text.chars().count() == 1,
            _ => false,
        },
        _ if std_type(clean).is_some_and(|std| std.shape == StdShape::Text) => match content {
            Content::Str(text) => from_str_accepts(clean, text) != Some(false),
            // Read as UTF-8, by those that are no address.
            Content::Bytes => true,
            _ => false,
        },
        _ => true,
    }
}

/// [`fits`] for the type `info`.
fn fits_type(content: &Content, info: &TypeInfo, analyzer: &RustAnalyzer, hops: usize) -> bool {
    if info.custom_deserialize {
        return true;
    }
    if let Some(held) = info.newtype_field() {
        return fits_field(content, held, analyzer, hops + 1);
    }
    let variants = match &info.kind {
        TypeKind::Struct(_) if info.unit => return matches!(content, Content::Unit),
        // Which fields a flattened one takes is not always known.
        TypeKind::Struct(fields) if fields.iter().any(|field| field.flatten) => {
            return matches!(content, Content::Map(_));
        }
        TypeKind::Struct(_) => {
            let fields = analyzer.effective_fields(info);
            return fits_fields(content, &fields, info.has_default, analyzer);
        }
        TypeKind::Enum(variants) => variants,
    };
    if info.untagged {
        return variants
            .iter()
            .any(|variant| fits_content_of(content, variant, analyzer, hops));
    }
    // How a tagged enum is laid out is not modeled.
    if info.not_externally_tagged {
        return true;
    }

    let (name, held) = match content {
        Content::Str(name) => (name, None),
        Content::Map(entries) => match entries.as_slice() {
            [(Content::Str(name), held)] => (name, Some(held)),
            _ => return false,
        },
        _ => return false,
    };
    let Some(variant) = info.variant_read_as(name) else {
        return false;
    };
    match held {
        _ if variant.is_unit() => matches!(held, None | Some(Content::Unit)),
        None => false,
        Some(held) => match variant.newtype_field() {
            Some(field) => fits_field(held, field, analyzer, 0),
            None => fits_fields(
                held,
                &variant.effective_fields(),
                info.has_default,
                analyzer,
            ),
        },
    }
}

/// Whether serde reads `content` as what `variant`, one of an untagged enum's,
/// holds.
fn fits_content_of(
    content: &Content,
    variant: &EnumVariant,
    analyzer: &RustAnalyzer,
    hops: usize,
) -> bool {
    if variant.is_unit() {
        return matches!(content, Content::Unit | Content::None);
    }
    if let Some(held) = variant.newtype_field() {
        return fits_field(content, held, analyzer, hops + 1);
    }
    // Unlike a struct, a struct variant isn't read from its values in order.
    let named = variant.fields.iter().any(|field| !field.is_positional());
    if named && !matches!(content, Content::Map(_)) {
        return false;
    }
    variant.fields.iter().any(|field| field.flatten)
        || fits_fields(content, &variant.effective_fields(), false, analyzer)
}

fn fits_field(content: &Content, field: &FieldInfo, analyzer: &RustAnalyzer, hops: usize) -> bool {
    field.deserialize_with || fits(content, &field.type_name, analyzer, hops)
}

/// Whether serde reads `content` as the `fields` of a struct or a variant,
/// named or in order.
fn fits_fields(
    content: &Content,
    fields: &[(String, FieldInfo)],
    has_default: bool,
    analyzer: &RustAnalyzer,
) -> bool {
    match content {
        Content::Seq(values) => {
            let required = required_positions(fields.iter().map(|(_, field)| field), has_default);
            (required..=fields.len()).contains(&values.len())
                && values
                    .iter()
                    .zip(fields)
                    .all(|(value, (_, field))| fits_field(value, field, analyzer, 0))
        }
        Content::Map(entries) if !fields.iter().any(|(_, field)| field.is_positional()) => {
            let mut written: Vec<&FieldInfo> = Vec::new();
            let mut names = Vec::new();
            for (key, value) in entries {
                // serde skips a field it doesn't know.
                let Content::Str(name) = key else { continue };
                let Some(field) = matching_field(fields, name) else {
                    continue;
                };
                if written.iter().any(|earlier| std::ptr::eq(*earlier, field))
                    || !fits_field(value, field, analyzer, 0)
                {
                    return false;
                }
                written.push(field);
                names.push(name.as_str());
            }
            has_default
                || missing_required_fields(fields, analyzer, |name| names.contains(&name))
                    .is_empty()
        }
        _ => false,
    }
}

/// What a value of the untagged enum `info` is written as, for a message:
/// `u16, String or (host: String, port: u16)`.
pub fn spelled_out(info: &TypeInfo, analyzer: &RustAnalyzer) -> String {
    let TypeKind::Enum(variants) = &info.kind else {
        return String::new();
    };
    // Without the module paths, which only get in the way of reading it.
    let type_of = |field: &FieldInfo| match analyzer.get_type_info(&field.type_name) {
        Some(info) => info.written_name().to_string(),
        None => normalize_type(&field.type_name)
            .split_inclusive(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | ':'))
            .map(short_name)
            .collect(),
    };
    let mut spellings: Vec<String> = Vec::new();
    for variant in variants {
        let spelling = match variant.newtype_field() {
            Some(held) => type_of(held),
            None => {
                let fields = variant.effective_fields();
                let fields = fields.iter().map(|(name, field)| {
                    if field.is_positional() {
                        return type_of(field);
                    }
                    format!("{name}: {}", type_of(field))
                });
                format!("({})", fields.collect::<Vec<_>>().join(", "))
            }
        };
        if !spellings.contains(&spelling) {
            spellings.push(spelling);
        }
    }
    match spellings.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
        _ => spellings.concat(),
    }
}

/// The variants whose contents a value of the untagged enum `info` is written
/// as, each with the enum it is one of: of a variant that holds another
/// untagged enum, they are that one's.
pub fn untagged_variants<'a>(
    info: &'a TypeInfo,
    analyzer: &'a RustAnalyzer,
) -> Vec<(&'a TypeInfo, &'a EnumVariant)> {
    fn collect<'a>(
        info: &'a TypeInfo,
        analyzer: &'a RustAnalyzer,
        seen: &mut Vec<&'a str>,
        found: &mut Vec<(&'a TypeInfo, &'a EnumVariant)>,
    ) {
        let TypeKind::Enum(variants) = &info.kind else {
            return;
        };
        if seen.contains(&info.name.as_str()) {
            return;
        }
        seen.push(&info.name);
        for variant in variants {
            let held = variant
                .newtype_field()
                .and_then(|held| value_written_for(&held.type_name, analyzer));
            match held {
                Some(held) if held.untagged => collect(held, analyzer, seen, found),
                _ => found.push((info, variant)),
            }
        }
    }

    let mut found = Vec::new();
    collect(info, analyzer, &mut Vec::new(), &mut found);
    found
}

/// The enum held by a variant of the untagged enum `info` that has a variant
/// `name`: what a `Fast(..)` written for `info` is a value of.
pub fn enum_held_by<'a>(
    info: &'a TypeInfo,
    name: &str,
    analyzer: &'a RustAnalyzer,
) -> Option<&'a TypeInfo> {
    untagged_variants(info, analyzer)
        .into_iter()
        .filter_map(|(_, variant)| variant.newtype_field())
        .filter_map(|held| value_written_for(&held.type_name, analyzer))
        .find(|held| held.find_variant(name).is_some())
}

/// The type a value written for a `type_name` is one of, when that is a struct
/// or an enum: what an `Option`, a `Box` or a newtype struct holds.
fn value_written_for<'a>(type_name: &str, analyzer: &'a RustAnalyzer) -> Option<&'a TypeInfo> {
    registered_or_std_record(analyzer, &written_through(type_name, analyzer, true))
}

/// A way to write a value of an untagged enum as named fields: a struct
/// variant's own, or those of the struct a newtype variant holds.
pub struct NamedFields<'a> {
    /// The type whose fields they are.
    pub owner: &'a TypeInfo,
    /// The variant they are the own fields of.
    pub variant: Option<&'a EnumVariant>,
    pub fields: Vec<(String, FieldInfo)>,
}

/// Every way to write a value of the untagged enum `info` as named fields of
/// which `written` are some, the one that leaves the fewest required fields
/// out first.
pub fn named_fields<'a>(
    info: &'a TypeInfo,
    written: &[&str],
    analyzer: &'a RustAnalyzer,
) -> Vec<NamedFields<'a>> {
    let mut found: Vec<_> = untagged_variants(info, analyzer)
        .into_iter()
        .filter_map(|(info, variant)| match variant.newtype_field() {
            Some(held) if held.deserialize_with => None,
            Some(held) => {
                let owner = value_written_for(&held.type_name, analyzer)?;
                owner.fields()?;
                Some(NamedFields {
                    owner,
                    variant: None,
                    fields: analyzer.effective_fields(owner).into_owned(),
                })
            }
            None => Some(NamedFields {
                owner: info,
                variant: Some(variant),
                fields: variant.effective_fields(),
            }),
        })
        .filter(|named| {
            !named.fields.iter().any(|(_, field)| field.is_positional())
                && written
                    .iter()
                    .all(|name| matching_field(&named.fields, name).is_some())
        })
        .collect();
    found.sort_by_cached_key(|named| match named.owner.has_default {
        true => 0,
        false => {
            missing_required_fields(&named.fields, analyzer, |name| written.contains(&name)).len()
        }
    });
    found
}

// The types are read from Rust source, as a build script reads them.
#[cfg(all(test, feature = "analyze"))]
mod tests {
    use super::super::{code_actions, completion, diagnostics, ts_utils};
    use super::*;
    use std::collections::HashMap;
    use tower_lsp_server::ls_types::*;

    /// Declares each type for serde, and its source for the analyzer.
    macro_rules! declare {
        ($($item:item)*) => {
            $(#[derive(serde::Deserialize)] #[allow(dead_code)] $item)*
            const SOURCE: &str = stringify!($($item)*);
        };
    }
    declare! {
        struct Config {
            #[serde(default)] port: Vec<Port>,
            #[serde(default)] spare: Vec<Option<Port>>,
            #[serde(default)] backend: Vec<Backend>,
            #[serde(default)] maybe: Vec<Option<Backend>>,
            #[serde(default)] run: Vec<Run>,
            #[serde(default)] modes: Vec<Modes>,
            #[serde(default)] odd: Vec<Odd>,
            #[serde(default)] json: Vec<Json>,
            #[serde(default)] all: Option<All>,
            #[serde(default)] only: Option<Backend>,
        }
        #[serde(untagged)]
        enum Port {
            /// By number.
            Number(u16),
            Name(String),
        }
        #[serde(untagged, rename_all_fields = "kebab-case")]
        enum Backend {
            Tcp { host_name: String, #[serde(alias = "p")] port: Option<Port> },
            Unix { path: std::path::PathBuf },
            Server(Server),
        }
        struct Server { host: String, mode: Mode }
        enum Run { In(Backend), At(Port) }
        enum Mode { Fast, Slow(u8), Custom { level: u8 }, Held(Box<Server>) }
        #[serde(untagged)]
        enum Modes { One(Mode), Many(Vec<Mode>) }
        struct Pair(u8, bool);
        struct Marker;
        #[serde(untagged)]
        enum Odd {
            Nothing,
            Two(u8, u8),
            Pair(Pair),
            Triple([char; 3]),
            Ip(Box<std::net::IpAddr>),
            Letter(Option<char>),
            Wait(std::time::Duration),
            ByMode(HashMap<Key, f32>),
        }
        #[derive(PartialEq, Eq, Hash)]
        enum Key { A, B }
        #[serde(untagged)]
        enum Json { Null, Bool(bool), Num(f64), List(Vec<Json>), Map(HashMap<String, Json>), }
        struct All { port: Port, backend: Backend, modes: Modes, odd: Odd, whole: Whole }
        #[serde(untagged)]
        enum Whole { All { server: Server, pair: Pair, marker: Marker, size: Option<u8> } }
    }

    fn analyzer() -> RustAnalyzer {
        let mut analyzer = RustAnalyzer::with_root_type("Config");
        analyzer.add_source_with_prefix("crate", SOURCE).unwrap();
        analyzer
    }

    fn errors(content: &str, analyzer: &RustAnalyzer) -> Vec<String> {
        let root = analyzer.root_type_info().unwrap();
        diagnostics::validate_ron_with_analyzer(content, None, root, analyzer)
            .into_iter()
            .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
            .map(|d| d.message)
            .collect()
    }

    /// Every one of these values, written for every one of these types, gets an
    /// error exactly when the application fails to load it.
    #[test]
    fn test_untagged_values_are_read_as_serde_does() {
        let analyzer = analyzer();
        let fields = [
            "port", "spare", "backend", "maybe", "run", "modes", "odd", "json",
        ];
        let values = [
            "80",
            "80000",
            "-1",
            "1.5",
            "true",
            "'a'",
            "\"a\"",
            "\"http\"",
            "\"1.2.3.4\"",
            "http",
            "inf",
            "5u8",
            "0x10",
            "99999999999999999999999",
            "()",
            "None",
            "Some()",
            "Some(5)",
            "Some(\"a\")",
            "Some(None)",
            "[]",
            "[1, 2]",
            "[1, true]",
            "[\"a\"]",
            "[Fast, Slow(1)]",
            "[Slow(300)]",
            "[1, [true], ()]",
            "(1, 2)",
            "(1, true)",
            "(1, 2, 3)",
            "('a', 'b', 'c')",
            "(secs: 1, nanos: 0)",
            "(secs: 1)",
            "{}",
            "{\"a\": 1}",
            "{A: 1}",
            "{C: 1}",
            "{\"host-name\": \"h\"}",
            "(r#host-name: \"h\")",
            "(host_name: \"h\")",
            "(r#host-name: \"h\", port: 1)",
            "(r#host-name: \"h\", p: \"x\")",
            "(r#host-name: \"h\", p: 1, port: 1)",
            "(r#host-name: \"h\", port: true)",
            "(path: \"p\")",
            "(path: \"p\", other: 1)",
            "(path: 1)",
            "[\"p\"]",
            "(host: \"h\", mode: Fast)",
            "(host: \"h\", mode: Custom(level: 1))",
            "(host: \"h\", mode: Custom(level: true))",
            "(host: \"h\", mode: Quick)",
            "[\"h\", Fast]",
            "Server(host: \"h\", mode: Fast)",
            "Tcp(r#host-name: \"h\")",
            "Number(80)",
            "Fast",
            "\"Fast\"",
            "Fast()",
            "Slow",
            "Slow(1)",
            "Slow(1, 2)",
            "{\"Slow\": 1}",
            "Custom(level: 1)",
            "Custom(1)",
            "Held(host: \"h\", mode: Fast)",
            "Held((host: \"h\", mode: Fast))",
            "Held(Server(host: \"h\", mode: Fast))",
            "Some(path: \"p\")",
            "Some((path: \"p\"))",
            "Some(pth: \"p\")",
            "Some(Unix(path: \"p\"))",
            "In(path: \"p\")",
            "In((path: \"p\"))",
            "In(pth: \"p\")",
            "In()",
            "In(Unix(path: \"p\"))",
            "At(80)",
            "At(-1)",
            "At(\"http\")",
            "Nothing",
            "Pair(1, true)",
        ];
        for field in fields {
            for value in values {
                let content = format!("({field}: [{value}])");
                let loaded = crate::ron_options().from_str::<Config>(&content);
                let errors = errors(&content, &analyzer);
                assert_eq!(
                    errors.is_empty(),
                    loaded.is_ok(),
                    "for {content}: {errors:?}, {:?}",
                    loaded.err()
                );
            }
        }
    }

    /// serde recurses without end on such a type. The server must not.
    #[test]
    fn test_untagged_enum_that_holds_itself() {
        let mut analyzer = RustAnalyzer::with_root_type("Again");
        let source = "#[serde(untagged)] pub enum Again { Same(Box<Again>), Num(u8) }";
        analyzer.add_source_with_prefix("crate", source).unwrap();
        assert_eq!(errors("true", &analyzer), Vec::<String>::new());
        let root = analyzer.root_type_info().unwrap();
        assert_eq!(untagged_variants(root, &analyzer).len(), 1);
    }

    #[test]
    fn test_untagged_mismatch_says_what_is_written() {
        let analyzer = analyzer();
        for (content, expected) in [
            ("(port: [true])", "expected Port, written as u16 or String"),
            (
                "(port: [Number(80)])",
                "expected Port, written as u16 or String, without Number in front",
            ),
            (
                "(maybe: [Some(pth: \"p\")])",
                "expected Backend, written as (host-name: String, port: Option<Port>), \
                 (path: PathBuf) or Server",
            ),
            (
                "(backend: [Server(host: \"h\", mode: Fast)])",
                "expected Backend, written as (host-name: String, port: Option<Port>), \
                 (path: PathBuf) or Server, without Server in front",
            ),
            (
                "(modes: [1])",
                "expected Modes, written as Mode or Vec<Mode>",
            ),
        ] {
            let expected = format!("Type mismatch: {expected}");
            assert_eq!(errors(content, &analyzer), [expected], "for {content}");
        }
    }

    /// What is offered at the `|` of `marked`, a document of the type `root`, as
    /// the text inserted.
    fn offered_in(root: &str, marked: &str) -> Vec<String> {
        let analyzer = analyzer();
        let cursor = marked.find('|').unwrap();
        let content = marked.replacen('|', "", 1);
        let position = Position::new(0, cursor as u32);
        let (content, position) =
            completion::with_gaps_filled(&content, position).unwrap_or((content, position));
        let tree = ts_utils::parse(&content);
        let root = analyzer.get_type_info(root).unwrap();
        completion::generate_completions_for_type(&tree, &content, position, root, &analyzer)
            .into_iter()
            .map(|item| item.insert_text.unwrap())
            .collect()
    }

    /// Completion offered `Number(..)`, `Tcp(..)` and `Server(..)`, every one of
    /// which serde refuses.
    #[test]
    fn test_untagged_completion_offers_what_the_variants_hold() {
        let tcp = "(\n    r#host-name: ${1},\n    port: ${2},\n)";
        let unix = "(\n    path: ${1},\n)";
        let server = "(\n    host: ${1},\n    mode: ${2},\n)";
        let modes = [
            "Fast",
            "Slow(${1})",
            "Custom(\n    level: ${1},\n)",
            "Held(\n    host: ${1},\n    mode: ${2},\n)",
        ];
        for (marked, expected) in [
            ("(port: [|])", vec!["0", "\"$0\""]),
            ("(spare: [Some(|)])", vec!["0", "\"$0\""]),
            (
                "(only: |)",
                vec![
                    &format!("Some({tcp})"),
                    &format!("Some({unix})"),
                    &format!("Some({server})"),
                    "None",
                ],
            ),
            ("(backend: [|])", vec![tcp, unix, server]),
            ("(modes: [|])", [&modes[..], &["[]", "[$0]"]].concat()),
            ("(modes: [[|]])", modes.to_vec()),
            (
                "(json: [[|]])",
                vec!["()", "true", "false", "0", "[]", "[$0]", "{}", "{$0}"],
            ),
            // A name in front is none the value takes.
            ("(port: [Num|(1)])", vec![]),
            // The fields of any variant that has all of those written.
            (
                "(backend: [(|)])",
                vec!["r#host-name: ", "port: ", "path: ", "host: ", "mode: "],
            ),
            ("(backend: [(port: 1, |)])", vec!["r#host-name: "]),
            ("(backend: [(host: \"h\", |)])", vec!["mode: "]),
            ("(maybe: [Some(host: \"h\", |)])", vec!["mode: "]),
            ("(run: [In(host: \"h\", |)])", vec!["mode: "]),
            ("(modes: [Custom(|)])", vec!["level: "]),
            // Their values, and those of a tuple's positions.
            ("(backend: [(host: \"h\", mode: |)])", modes.to_vec()),
            ("(odd: [(1, |)])", vec!["0"]),
            ("(all: (whole: (server: |)))", vec![server]),
        ] {
            assert_eq!(offered_in("Config", marked), expected, "at {marked}");
        }
        // As the document's root value.
        assert_eq!(offered_in("Backend", "|"), [tcp, unix, server]);
        assert_eq!(offered_in("Backend", "(host: \"h\", |)"), ["mode: "]);
        assert_eq!(offered_in("Modes", "[|]"), modes);
    }

    /// The code actions on `content`, with the cursor at `cursor`, as titles and
    /// the documents they make of it.
    fn actions(content: &str, cursor: usize) -> Vec<(String, String)> {
        let analyzer = analyzer();
        let tree = ts_utils::parse(content);
        let url: Uri = "file:///config.ron".parse().unwrap();
        let position = Position::new(0, cursor as u32);
        code_actions::generate_code_actions(
            &tree,
            content,
            analyzer.root_type_info().unwrap(),
            &url,
            &analyzer,
            Range::new(position, position),
            &[],
        )
        .into_iter()
        .map(|action| {
            let CodeActionOrCommand::CodeAction(action) = action else {
                panic!("no edit in {action:?}");
            };
            let mut edits = action.edit.unwrap().changes.unwrap().remove(&url).unwrap();
            edits.sort_by_key(|edit| std::cmp::Reverse(edit.range.start));
            let mut edited = content.to_string();
            for edit in edits {
                let start = edit.range.start.character as usize;
                edited.replace_range(start..edit.range.end.character as usize, &edit.new_text);
            }
            (action.title, edited)
        })
        .collect()
    }

    /// *Add N required fields* filled an untagged enum in as `Number(0)`, which
    /// serde refuses. What it writes is written out in full, as no diagnostic
    /// would list what is still missing.
    #[test]
    fn test_untagged_placeholder_is_read_back() {
        let content = "(all: ())";
        let actions = actions(content, 7);
        let (_, edited) = actions
            .iter()
            .find(|(title, _)| title == "Add 5 required fields to all")
            .unwrap_or_else(|| panic!("{actions:?}"));
        assert_eq!(
            edited,
            "(all: (port: 0, backend: (r#host-name: \"\"), modes: Fast, odd: (), \
             whole: (server: (host: \"\", mode: Fast), pair: (0, false), marker: ())))"
        );
        crate::ron_options().from_str::<Config>(edited).unwrap();
        assert_eq!(errors(edited, &analyzer()), Vec::<String>::new());
    }

    /// *Make field type explicit* put the enum's name in front, which breaks the
    /// document.
    #[test]
    fn test_no_name_is_put_in_front_of_an_untagged_value() {
        let titles: Vec<_> = actions("(only: (path: \"p\"))", 1)
            .into_iter()
            .map(|(title, _)| title)
            .filter(|title| title.starts_with("Make"))
            .collect();
        assert_eq!(titles, ["Make struct name explicit: Config"]);
    }
}
