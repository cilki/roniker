//! Shared helpers for working with Rust type names extracted by the analyzer.
use crate::rust_analyzer::{EnumVariant, FieldInfo, RustAnalyzer, TypeInfo, split_top_level};
use std::borrow::Cow;

/// Get the last path segment of a fully-qualified type name.
/// For example: `crate::models::User` -> `User`
pub fn short_name(path: &str) -> &str {
    path.rsplit("::").next().unwrap_or(path)
}

/// Normalize a type name for comparison by removing all spaces, so that
/// `Vec < Post >` and `Vec<Post>` are treated the same, and by dropping the
/// module path in front of a standard-library name, so that
/// `std::collections::HashMap<String, u32>` is treated the same as
/// `HashMap<String, u32>`. Depending on the source formatting the analyzer
/// extracts types with inconsistent internal spacing, and it records whatever
/// path the source spelled, so this is applied before any prefix/suffix or
/// set-membership checks.
///
/// This is the same normalization [`crate::rust_analyzer::RustAnalyzer::get_type_info`]
/// applies to a lookup key, so the two cannot disagree about what a type name
/// means.
pub fn normalize_type(type_name: &str) -> Cow<'_, str> {
    crate::rust_analyzer::normalize_type_name(type_name)
}

/// Extract the inner type from a generic type when it starts with the given
/// wrapper prefix. For example: `extract_inner_type("Vec<User>", "Vec<")` -> `Some("User")`
pub fn extract_inner_type<'a>(type_str: &'a str, wrapper: &str) -> Option<&'a str> {
    if type_str.starts_with(wrapper) && type_str.ends_with('>') {
        Some(&type_str[wrapper.len()..type_str.len() - 1])
    } else {
        None
    }
}

/// Whether `text` is a plain RON identifier — a letter or `_`, then letters,
/// digits and `_` — the way a field, a variant or a struct name is written
/// without the `r#` prefix.
pub fn is_identifier(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(|c| c.is_alphabetic() || c == '_')
        && chars.all(|c| c.is_alphanumeric() || c == '_')
}

/// `name` the way RON writes it as a field, variant or struct name: as it is
/// when it is a plain identifier, and as a raw identifier (`r#max-retries`)
/// otherwise — the only way RON can spell a serde name such as a kebab-case
/// rename. Anything that writes a serde name into the document goes through
/// here; `ron` refuses the bare `max-retries`.
pub fn ron_identifier(name: &str) -> Cow<'_, str> {
    if is_identifier(name) {
        Cow::Borrowed(name)
    } else {
        Cow::Owned(format!("r#{name}"))
    }
}

/// Standard-library wrappers a value is written straight through: the document
/// spells out the wrapped value and nothing else, so each of these asks of a
/// value exactly what the type it wraps would.
///
/// `Option<T>` is not one of them: `Some(..)` and `None` are spellings of its
/// own. Neither is `NonZero<T>`, which is written as the integer but is not
/// *any* integer — [`crate::rust_analyzer::std_type`] answers for both its
/// spellings, so that the value offered for one is the value offered for the
/// other.
///
/// `Wrapping<T>`, `Saturating<T>` and `Reverse<T>` are newtypes, but serde
/// deserializes each from the bare `T` rather than as a newtype struct, so
/// `ron` refuses `Wrapping(1)` and reads `1`. `Saturating`'s visitor would
/// clamp an integer out of range, but `ron` parses the literal as the
/// primitive it was asked for first and refuses `300` for a `Saturating<u8>`
/// just as it does for a `u8`.
pub const TRANSPARENT_WRAPPERS: [&str; 11] = [
    "Box<",
    "Rc<",
    "Arc<",
    "Cow<",
    "Cell<",
    "RefCell<",
    "Mutex<",
    "RwLock<",
    "Wrapping<",
    "Saturating<",
    "Reverse<",
];

/// Standard-library collections RON writes as an array of their elements: the
/// sequences and the sets alike. `ron` reads a `HashSet<u16>` exactly the way
/// it reads a `Vec<u16>` — brackets, and every element a `u16` — so each of
/// these asks of a value exactly what a `Vec<T>` would.
pub const ARRAY_WRAPPERS: [&str; 6] = [
    "Vec<",
    "VecDeque<",
    "LinkedList<",
    "BinaryHeap<",
    "HashSet<",
    "BTreeSet<",
];

/// The element type of a value RON writes as an array, `[a, b]`, when `clean`
/// — an already-normalized type name — is one: one of the [`ARRAY_WRAPPERS`],
/// or a slice `[T]`. serde reads a slice only through a pointer that owns it
/// (`Box<[T]>`, and `Rc<[T]>`/`Arc<[T]>` under its `rc` feature), and reads it
/// exactly the way it reads a `Vec<T>`: `bs: [1, 2]`, never the `(1, 2)` of a
/// fixed-size array `[T; N]`, which is no array in this sense.
///
/// A `HashSet<T, S>` with a hasher of its own holds `T`s all the same: only the
/// first type argument says anything about the document.
pub fn array_element_type(clean: &str) -> Option<&str> {
    let collection = wrapped_type(clean, &ARRAY_WRAPPERS)
        .and_then(|arguments| split_top_level(arguments, ',').0.first().copied());
    collection.or_else(|| {
        let inner = clean.strip_prefix('[')?.strip_suffix(']')?;
        // A `;` outside any nested brackets is the length of a `[T; N]`; one
        // inside them belongs to the element, as in a slice of arrays
        // `[[u8;2]]`.
        let is_slice = !inner.is_empty() && split_top_level(inner, ';').0.len() == 1;
        is_slice.then_some(inner)
    })
}

/// Whether an already-normalized type name starts with one of `wrappers` —
/// i.e. is that standard-library generic, rather than a user-defined type
/// whose name merely begins the same way (`Options`, `Vector3`).
pub fn is_wrapped_by(clean: &str, wrappers: &[&str]) -> bool {
    wrappers.iter().any(|wrapper| clean.starts_with(wrapper))
}

/// The type argument of an already-normalized type name that is one of
/// `wrappers`: `Server` for `Box<Server>` against [`TRANSPARENT_WRAPPERS`].
pub fn wrapped_type<'a>(clean: &'a str, wrappers: &[&str]) -> Option<&'a str> {
    wrappers
        .iter()
        .find_map(|wrapper| extract_inner_type(clean, wrapper))
}

/// Deepest a chain of types each holding the next is followed. No declared
/// type nests further than this by hand, and the bound ends the walk of a
/// struct that holds itself.
pub const MAX_WRAPPER_DEPTH: usize = 16;

/// The type a value of `clean`, an already-normalized type name, is read as by
/// serde itself, without `ron` being told of anything around it: what one of
/// the [`TRANSPARENT_WRAPPERS`] or a `#[serde(transparent)]` struct holds.
///
/// A newtype struct is written as what it holds as well, but by `ron`'s
/// `unwrap_newtypes`, and the two differ inside a `Some(..)` or a newtype
/// variant: `ron` unwraps one layer there, which a newtype struct uses up
/// (`Some((a: 1))`) and a transparent one doesn't (`Some(a: 1)`).
pub fn transparently_held<'a>(clean: &'a str, analyzer: &'a RustAnalyzer) -> Option<&'a str> {
    wrapped_type(clean, &TRANSPARENT_WRAPPERS).or_else(|| {
        let info = analyzer.get_type_info(clean)?;
        let held = info.newtype_field().filter(|_| info.transparent)?;
        Some(&held.type_name)
    })
}

/// The type an `Option<T>` or one of the [`TRANSPARENT_WRAPPERS`] holds, when
/// `clean` is one: the wrappers around a single value a document writes.
pub fn single_value_wrapped_type(clean: &str) -> Option<&str> {
    extract_inner_type(clean, "Option<").or_else(|| wrapped_type(clean, &TRANSPARENT_WRAPPERS))
}

/// How the parentheses of a newtype variant (`Run(..)` for a `Run(Inner)`)
/// or of an explicit `Some(..)` are filled in under `unwrap_variant_newtypes`,
/// which [`crate::ron_options`] always turns on, judged from the type they
/// hold — see [`newtype_payload`].
///
/// `ron` reads a struct, a tuple or a unit held there with no parentheses of
/// its own: `Run(a: 1)`, never `Run(Inner(a: 1))` or `Run((a: 1))`, and
/// `Some(1, 2)` for an `Option<(u8, u8)>`, never `Some((1, 2))`. Anything else
/// goes in as the value it is.
pub enum NewtypePayload<'a> {
    /// A struct with named fields, written as those fields: `Some(a: 1)`.
    /// One the analyzer registered, or a standard-library type `ron` reads as
    /// a struct of its own (`Some(secs: 1, nanos: 0)` for a `Duration`).
    Struct(&'a TypeInfo),
    /// A tuple, a fixed-size array or a tuple struct, written as its values in
    /// order: `Some(1, 2)`.
    Tuple {
        /// The type, as a diagnostic names it.
        name: String,
        /// One per position, named by its index.
        fields: Vec<FieldInfo>,
        /// A container-level `#[serde(default)]` on a tuple struct, which lets
        /// positions be left off the end.
        has_default: bool,
    },
    /// `()` or a unit struct, written as nothing at all: `Some()`. Carries the
    /// type's name.
    Unit(String),
    /// Anything else, written as the one value it is: `Some(5)`, `Run(Fast)`,
    /// `Run([1, 2])`. A newtype struct is one of these: `ron` reads what it
    /// holds as though it stood anywhere else, `Run(8080)` for a `Run(Port)`.
    Value,
    /// An enum carrying `#[serde(untagged)]`, written as what one of its
    /// variants holds: with or without parentheses of its own, when that is a
    /// struct or a tuple.
    Untagged(&'a TypeInfo),
    /// A type whose spelling can't be told: one the analyzer never
    /// registered, one with a `Deserialize` of its own, a `ron::Value`, an
    /// array whose positions [`tuple_element_types`] can't list.
    Unknown,
}

/// How the parentheses of a newtype variant or an explicit `Some(..)` that
/// hold a value of `type_name` are filled in — see [`NewtypePayload`].
///
/// `ron` sees through an `Option` and through what is [`transparently_held`] on
/// the way: an `O(Option<Inner>)` is written `O(a: 1)` as readily as a
/// `Run(Inner)`. Where the value written is itself `None` or `Some(..)`, that
/// is the `Option`'s own spelling, which the caller has to look for first.
pub fn newtype_payload<'a>(type_name: &str, analyzer: &'a RustAnalyzer) -> NewtypePayload<'a> {
    let mut clean = normalize_type(type_name).into_owned();
    let mut depth = 0;
    while let Some(inner) =
        extract_inner_type(&clean, "Option<").or_else(|| transparently_held(&clean, analyzer))
    {
        depth += 1;
        if depth == MAX_WRAPPER_DEPTH {
            return NewtypePayload::Unknown;
        }
        // A transparent struct whose field a function of the consumer's reads.
        if analyzer
            .get_type_info(&clean)
            .and_then(TypeInfo::newtype_field)
            .is_some_and(|held| held.deserialize_with)
        {
            return NewtypePayload::Unknown;
        }
        // A type argument keeps the module path the source wrote it with.
        clean = normalize_type(inner).into_owned();
    }
    if crate::rust_analyzer::is_any_value(&clean) {
        return NewtypePayload::Unknown;
    }
    if let Some(elements) = tuple_element_types(&clean) {
        if elements.is_empty() {
            return NewtypePayload::Unit(clean);
        }
        let fields = elements
            .iter()
            .enumerate()
            .map(|(index, element)| FieldInfo {
                name: index.to_string(),
                type_name: element.to_string(),
                ..Default::default()
            })
            .collect();
        return NewtypePayload::Tuple {
            name: clean,
            fields,
            has_default: false,
        };
    }
    // As many values as the array is long, which is not known here.
    if fixed_array(&clean).is_some() {
        return NewtypePayload::Unknown;
    }
    if let Some(info) = super::navigation::registered_or_std_record(analyzer, &clean) {
        if info.custom_deserialize {
            return NewtypePayload::Unknown;
        }
        let Some(fields) = info.fields() else {
            return match info.untagged {
                true => NewtypePayload::Untagged(info),
                false => NewtypePayload::Value,
            };
        };
        if info.unit {
            return NewtypePayload::Unit(info.written_name().to_string());
        }
        if info.newtype_field().is_some() {
            return NewtypePayload::Value;
        }
        let fields: Vec<FieldInfo> = fields.iter().filter(|f| !f.skip).cloned().collect();
        if !fields.is_empty() && fields.iter().all(FieldInfo::is_positional) {
            return NewtypePayload::Tuple {
                name: info.written_name().to_string(),
                fields,
                has_default: info.has_default,
            };
        }
        return NewtypePayload::Struct(info);
    }
    if is_custom_type(&clean) {
        return NewtypePayload::Unknown;
    }
    NewtypePayload::Value
}

/// The fields written in a value's parentheses, as `(serialized_name, field)`
/// pairs, and whether a container-level `#[serde(default)]` lets any of them be
/// left out.
pub type WrittenFields<'a> = (Cow<'a, [(String, FieldInfo)]>, bool);

/// What is written in the parentheses of `variant`, a variant of the enum
/// `info`.
///
/// A newtype variant holding a struct, a tuple or a unit is written with what
/// it holds straight in its parentheses (`unwrap_variant_newtypes`, see
/// [`NewtypePayload`]): `Run(a: 1)` takes the struct's named fields,
/// `Pair(1, 2)` the tuple's positions, and `Mark()` nothing, each under the
/// held type's own default. Any other variant takes its own fields.
pub fn variant_written_fields<'a>(
    info: &TypeInfo,
    variant: &EnumVariant,
    analyzer: &'a RustAnalyzer,
) -> WrittenFields<'a> {
    let own = || (Cow::Owned(variant.effective_fields()), info.has_default);
    let Some(held) = variant.newtype_field() else {
        return own();
    };
    match newtype_payload(&held.type_name, analyzer) {
        NewtypePayload::Struct(inner) => (analyzer.effective_fields(inner), inner.has_default),
        NewtypePayload::Tuple {
            fields,
            has_default,
            ..
        } => (
            fields.into_iter().map(|f| (f.name.clone(), f)).collect(),
            has_default,
        ),
        NewtypePayload::Unit(_) => (Cow::Owned(Vec::new()), false),
        NewtypePayload::Value | NewtypePayload::Untagged(_) | NewtypePayload::Unknown => own(),
    }
}

/// Whether a value declared as `type_name` is an `Option` once everything it
/// is [`transparently_held`] in is seen through: whether `None` and `Some(..)`
/// are spellings of it.
pub fn is_option_through_wrappers(type_name: &str, analyzer: &RustAnalyzer) -> bool {
    let outermost = normalize_type(type_name).into_owned();
    std::iter::successors(Some(outermost), |clean| {
        Some(normalize_type(transparently_held(clean, analyzer)?).into_owned())
    })
    .take(MAX_WRAPPER_DEPTH)
    .any(|clean| clean.starts_with("Option<"))
}

/// Whether an already-normalized type name is one of Rust's numeric
/// primitives, which RON writes as a bare number literal.
pub fn is_number_type(clean: &str) -> bool {
    matches!(
        clean,
        "i8" | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "isize"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "usize"
            | "f32"
            | "f64"
    )
}

/// Check if a type is a user-defined struct or enum — i.e. something the
/// analyzer should resolve and validate against. A thin wrapper over
/// [`crate::rust_analyzer::is_custom_type`], which spells out what that
/// amounts to, that normalizes the name first — so `type_name` may be passed
/// raw or pre-normalized.
pub fn is_custom_type(type_name: &str) -> bool {
    crate::rust_analyzer::is_custom_type(&normalize_type(type_name))
}

/// Largest number of positions [`tuple_element_types`] will enumerate. An
/// array longer than this is not a value anybody writes out by hand, and
/// enumerating `[u8; 1048576]` position by position would cost more than the
/// checking it enables is worth.
const MAX_TUPLE_ARITY: usize = 256;

/// The declared type of each element of the RON tuple `clean` is written as,
/// when `clean` — an already-normalized type name — names something RON spells
/// that way.
///
/// RON writes a Rust tuple and a fixed-size array alike as a parenthesized
/// tuple: a `(String, u16)` field is written `("a", 2)` and a `[u32; 3]` field
/// `(1, 2, 3)`. Brackets belong to the sequence types — `Vec`, slices, sets —
/// whose length the value decides rather than the type (see
/// [`array_element_type`]), and `ron` refuses them for either of these.
///
/// `None` for anything else, which includes a slice `[T]` and the composites
/// with no fixed list of positions to return: an array whose length the
/// analyzer couldn't tell, and one longer than [`MAX_TUPLE_ARITY`]. Those are
/// written as a tuple all the same: see [`fixed_array`].
pub fn tuple_element_types(clean: &str) -> Option<Vec<&str>> {
    if let Some(inner) = clean.strip_prefix('(').and_then(|r| r.strip_suffix(')')) {
        // `()` is the unit type: a tuple of no elements at all.
        if inner.is_empty() {
            return Some(Vec::new());
        }
        // A one-element tuple keeps the trailing comma Rust needs to tell
        // `(T,)` from a parenthesized `T`, which leaves an empty last part.
        return Some(
            split_top_level(inner, ',')
                .0
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect(),
        );
    }

    let (element, length) = fixed_array(clean)?;
    match length.parse::<usize>() {
        Ok(length) if length <= MAX_TUPLE_ARITY => Some(vec![element; length]),
        _ => None,
    }
}

/// The element type and the length, as it is spelled, of a fixed-size array:
/// `("u8", "3")` for `[u8;3]`, and `("u8", "N*2")` for a `[u8;N*2]`, whose
/// length is only known to the compiler. `None` for anything else, a slice
/// included.
pub fn fixed_array(clean: &str) -> Option<(&str, &str)> {
    let inner = clean.strip_prefix('[')?.strip_suffix(']')?;
    match split_top_level(inner, ';').0.as_slice() {
        [element, length] => Some((element, length)),
        _ => None,
    }
}

/// The declared type of each value written in the parentheses of a value of
/// `clean`, an already-normalized type name: the elements of a tuple or a
/// fixed-size array ([`tuple_element_types`]), or the fields of a registered
/// tuple struct, without the `skip`ped ones, which take no position in the
/// document. `None` for anything else, a newtype struct included, which is
/// written as the value it holds.
pub fn position_types<'a>(clean: &'a str, analyzer: &'a RustAnalyzer) -> Option<Vec<&'a str>> {
    tuple_element_types(clean).or_else(|| {
        let info = analyzer.get_type_info(clean)?;
        let fields = info
            .fields()
            .filter(|_| info.is_positional() && info.newtype_field().is_none())?;
        let written = fields.iter().filter(|field| !field.skip);
        Some(written.map(|field| field.type_name.as_str()).collect())
    })
}

/// Standard-library maps, which RON writes as `{key: value, ...}`.
pub const MAP_WRAPPERS: [&str; 2] = ["HashMap<", "BTreeMap<"];

/// The declared key and value types of a map, when `clean` — an
/// already-normalized type name — is one of the [`MAP_WRAPPERS`]: `("String",
/// "Listener")` for `HashMap<String,Listener>`.
///
/// `None` for anything else, including a map whose arguments don't split into
/// exactly a key and a value (a `HashMap<K, V, S>` with a custom hasher keeps
/// its first two).
pub fn map_entry_types(clean: &str) -> Option<(&str, &str)> {
    let inner = wrapped_type(clean, &MAP_WRAPPERS)?;
    match split_top_level(inner, ',').0.as_slice() {
        [key, value, ..] if !key.is_empty() && !value.is_empty() => Some((key, value)),
        _ => None,
    }
}

/// Largest absolute edit distance we ever treat as a plausible typo. Real
/// misspellings are almost always one or two edits away; beyond that the
/// "match" is a different word, so suggesting it is just noise.
const MAX_EDIT_DISTANCE: usize = 2;

/// Optimal String Alignment distance between two strings, compared
/// case-insensitively. This is Levenshtein extended so that an adjacent
/// transposition (a very common typo, e.g. `prot` for `port`) costs one edit
/// instead of two. Used to power "did you mean?" suggestions.
fn edit_distance(a: &str, b: &str) -> usize {
    let a: String = a.chars().flat_map(char::to_lowercase).collect();
    let b: String = b.chars().flat_map(char::to_lowercase).collect();
    strsim::osa_distance(&a, &b)
}

/// Find the candidate most similar to `target` for a "did you mean?" hint.
///
/// Returns the closest candidate whose edit distance is small enough to be a
/// plausible typo. To keep suggestions from becoming noise, the match must be
/// genuinely close: at most [`MAX_EDIT_DISTANCE`] edits, no more than a third
/// of the longer name's length, and strictly less than `target`'s length so an
/// entirely different word is never suggested. The bounds mean very short names
/// (≤2 chars) only match exactly. Returns `None` when nothing is close enough
/// or `candidates` is empty; ties break to the first occurrence.
pub fn closest_name<'a>(
    target: &str,
    candidates: impl IntoIterator<Item = &'a str>,
) -> Option<&'a str> {
    let target_len = target.chars().count();
    let mut best: Option<(&str, usize)> = None;

    for candidate in candidates {
        let dist = edit_distance(target, candidate);
        let longer = target_len.max(candidate.chars().count());
        let threshold = (longer / 3).min(MAX_EDIT_DISTANCE);

        if dist <= threshold
            && dist < target_len
            && best.is_none_or(|(_, best_dist)| dist < best_dist)
        {
            best = Some((candidate, dist));
        }
    }

    best.map(|(name, _)| name)
}

/// The fields the RON doesn't supply. Takes `(serialized_name, field)` pairs
/// (see `TypeInfo::effective_fields` / `EnumVariant::effective_fields`); a
/// field counts as present under any name serde would accept for it — its
/// serialized name or any `#[serde(alias = "...")]`. Missing the aliases here
/// would report a field as absent even though the unknown-field check just
/// accepted the alias that supplies it. The Rust name of a renamed field is not
/// one of them: serde rejects it, so it supplies nothing.
///
/// This is the one rule the diagnostics, the field-name completion and the
/// missing-field quick-fixes all decide presence by, so none of them can
/// re-offer or re-demand a field another one considers written. Its
/// counterpart for a single name is [`matching_field`](crate::rust_analyzer::matching_field).
pub fn missing_fields(
    fields: &[(String, FieldInfo)],
    is_present: impl Fn(&str) -> bool,
) -> impl Iterator<Item = &(String, FieldInfo)> {
    fields
        .iter()
        .filter(move |(name, f)| !is_present(name) && !f.aliases.iter().any(|a| is_present(a)))
}

/// The [`missing_fields`] that must be present in the RON: not `Option<T>`, no
/// default.
///
/// serde reads a missing field as `None` through whatever an `Option` is
/// [`transparently_held`] in, so a `Box<Option<T>>` is not required either.
pub fn missing_required_fields(
    fields: &[(String, FieldInfo)],
    analyzer: &RustAnalyzer,
    is_present: impl Fn(&str) -> bool,
) -> Vec<(String, FieldInfo)> {
    let reads_as_none =
        |f: &FieldInfo| !f.deserialize_with && is_option_through_wrappers(&f.type_name, analyzer);
    missing_fields(fields, is_present)
        .filter(|(_, f)| !f.is_optional() && !reads_as_none(f))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_short_name() {
        assert_eq!(short_name("crate::models::User"), "User");
        assert_eq!(short_name("User"), "User");
    }

    #[test]
    fn test_extract_inner_type() {
        assert_eq!(extract_inner_type("Vec<User>", "Vec<"), Some("User"));
        assert_eq!(
            extract_inner_type("Option<Vec<i32>>", "Option<"),
            Some("Vec<i32>")
        );
        assert_eq!(extract_inner_type("Vec<User>", "Option<"), None);
        assert_eq!(extract_inner_type("User", "Vec<"), None);
    }

    /// A crate that doesn't import a standard-library type names it by its
    /// module path, and the analyzer records that spelling verbatim. Every
    /// type check in the LSP matches the bare name, so the path has to come
    /// off first or the type falls through as a user-defined one.
    #[test]
    fn test_normalize_type_unqualifies_std_names() {
        assert_eq!(
            normalize_type("std::collections::HashMap<String, u32>"),
            "HashMap<String,u32>"
        );
        assert_eq!(normalize_type("std::option::Option<u64>"), "Option<u64>");
        assert_eq!(normalize_type("std::vec::Vec<String>"), "Vec<String>");
        assert_eq!(normalize_type("std::string::String"), "String");
        assert_eq!(normalize_type("core::option::Option<u8>"), "Option<u8>");
        assert_eq!(normalize_type("alloc::boxed::Box<Server>"), "Box<Server>");
        // `use std::collections;` leaves only the one segment in front.
        assert_eq!(normalize_type("collections::BTreeSet<u8>"), "BTreeSet<u8>");

        // Only the outermost name's path is dropped; a user-defined generic
        // argument keeps the path that resolves it.
        assert_eq!(
            normalize_type("std::vec::Vec<crate::config::Server>"),
            "Vec<crate::config::Server>"
        );
    }

    /// A user-defined type keeps its path: that is what distinguishes two
    /// types registered under the same final segment from different modules.
    #[test]
    fn test_normalize_type_keeps_other_paths() {
        assert_eq!(
            normalize_type("crate::config::Server"),
            "crate::config::Server"
        );
        assert_eq!(normalize_type("config::Server"), "config::Server");
        // A composite type has no single name in front to unqualify, and must
        // not be cut at its last `::` either.
        assert_eq!(
            normalize_type("(u8, std::collections::HashMap<String, u32>)"),
            "(u8,std::collections::HashMap<String,u32>)"
        );
    }

    /// A standard-library type with no generic arguments is not something the
    /// analyzer could have registered, so reading it as user-defined meant a
    /// field declared as one drew `unknown-type` on whatever value was written
    /// for it, however correct that value was.
    #[test]
    fn test_is_custom_type_excludes_std_types() {
        for name in [
            "PathBuf",
            "std::path::PathBuf",
            "SocketAddr",
            "Ipv4Addr",
            "NonZeroU32",
            "Duration",
            // The generics that were missing from the wrapper list.
            "VecDeque<String>",
            "LinkedList<u8>",
            "BinaryHeap<u8>",
            "Cow<'static, str>",
            "Mutex<Config>",
            "NonZero<u32>",
            // ... and through a wrapper, or embedded in a composite.
            "Option<PathBuf>",
            "Vec<SocketAddr>",
            "(PathBuf, u16)",
            "&'a str",
        ] {
            assert!(!is_custom_type(name), "{name} is not a user-defined type");
        }

        // A user-defined type whose name merely resembles one stays custom.
        for name in ["Server", "Durations", "NonZeroThing", "MyPathBuf"] {
            assert!(is_custom_type(name), "{name} is a user-defined type");
        }
    }

    /// The standard-library wrapper lists are what the validator, the
    /// completion generator and the quick-fix all read a wrapped value
    /// through, so each entry has to be spelled the way
    /// [`extract_inner_type`] expects: the name and its opening `<`.
    #[test]
    fn test_wrapper_lists_unwrap_their_inner_type() {
        for wrapper in TRANSPARENT_WRAPPERS.iter().chain(&ARRAY_WRAPPERS) {
            let declared = format!("{wrapper}Server>");
            assert_eq!(
                extract_inner_type(&declared, wrapper),
                Some("Server"),
                "{wrapper}"
            );
        }

        // Every one of them is also a name the path strip and the generic
        // classifier know, or a qualified spelling would fall through as a
        // user-defined type again.
        for wrapper in TRANSPARENT_WRAPPERS.iter().chain(&ARRAY_WRAPPERS) {
            let name = wrapper.trim_end_matches('<');
            assert!(
                crate::rust_analyzer::STD_GENERIC_NAMES.contains(&name),
                "{name} is missing from STD_GENERIC_NAMES"
            );
        }
    }

    #[test]
    fn test_is_identifier() {
        assert!(is_identifier("name"));
        assert!(is_identifier("_private"));
        assert!(is_identifier("field2"));
        assert!(!is_identifier(""));
        assert!(!is_identifier("2fast"));
        assert!(!is_identifier("has space"));
        assert!(!is_identifier("has-dash"));
    }

    /// The classifiers normalize internally, so a qualified std type lands on
    /// the same side of each of them as the bare spelling does.
    #[test]
    fn test_qualified_std_types_are_classified_as_std() {
        assert!(!is_custom_type("std::string::String"));
        assert!(!is_custom_type("std::collections::HashMap<String, u32>"));
        assert!(!is_custom_type("std::option::Option<u64>"));
        assert!(is_custom_type("crate::config::Server"));
    }

    /// [`crate::rust_analyzer::is_std_generic`] takes a name the way
    /// [`is_custom_type`] hands it over, so the tests normalize first.
    fn is_std_generic_type(type_name: &str) -> bool {
        crate::rust_analyzer::is_std_generic(&normalize_type(type_name))
    }

    #[test]
    fn test_is_std_generic_type() {
        // Plain wrappers, including whitespace variants.
        assert!(is_std_generic_type("Option<Post>"));
        assert!(is_std_generic_type("Vec < Post >"));
        assert!(is_std_generic_type("HashMap<String, u32>"));
        assert!(is_std_generic_type("Box<Config>"));

        // Embedded in a composite type is matched consistently for every
        // wrapper, not just the map/set family.
        assert!(is_std_generic_type("(u8, Vec<Config>)"));
        assert!(is_std_generic_type("(u8, Box<Config>)"));
        assert!(is_std_generic_type("(u8, HashMap<String, u32>)"));

        // A struct/enum named similarly to a wrapper is not a std generic: the
        // trailing `<` is required.
        assert!(!is_std_generic_type("Options"));
        assert!(!is_std_generic_type("Post"));
    }

    /// A wrapper only counts immediately in front of a `<`, and every `<` in
    /// the name is a candidate rather than just the first — a wrapper nested
    /// inside a user-defined generic, or sitting after one, counts the same.
    #[test]
    fn test_is_std_generic_type_scans_every_generic() {
        assert!(is_std_generic_type("MyWrapper<Vec<u8>>"));
        assert!(is_std_generic_type("(MyGeneric<u8>,Arc<Config>)"));

        // A wrapper's name with no `<` behind it is just a name.
        assert!(!is_std_generic_type("Vec"));
        assert!(!is_std_generic_type("Option"));
        // ... and a generic that is nobody's wrapper stays custom.
        assert!(!is_std_generic_type("MyGeneric<u8>"));
        assert!(is_custom_type("MyGeneric<u8>"));
    }

    /// A name that merely *ends* with a wrapper's name counts as that wrapper:
    /// `MyVec<T>` reads as a `Vec`. That is what matching the substring `Vec<`
    /// has always done, and either way such a type resolves to nothing, so the
    /// behaviour is pinned here rather than quietly changed.
    #[test]
    fn test_is_std_generic_type_matches_a_name_ending_in_a_wrapper() {
        assert!(is_std_generic_type("MyVec<u8>"));
        assert!(!is_custom_type("MyVec<u8>"));
    }

    /// A composite type keeps its qualified names — the character walk in
    /// `unqualify_std_type` is what decides that, and the cheaper check for a
    /// colon that now runs in front of it must not reach a different answer.
    #[test]
    fn test_normalize_type_keeps_a_composite_holding_a_qualified_name() {
        assert_eq!(
            normalize_type("(u8, std::string::String)"),
            "(u8,std::string::String)"
        );
        assert_eq!(
            normalize_type("&std::string::String"),
            "&std::string::String"
        );
    }

    #[test]
    fn test_is_custom_type() {
        assert!(is_custom_type("Post"));
        assert!(!is_custom_type("bool"));
        assert!(!is_custom_type("Vec<Post>"));
        // A tuple embedding a std wrapper is not a resolvable custom type.
        assert!(!is_custom_type("(u8, Vec<Config>)"));
    }

    /// A tuple, an array, a slice and a reference are standard-library
    /// composites: the analyzer never registers one, and none of them is
    /// spelled with a `<` for [`crate::rust_analyzer::is_std_generic`] to
    /// catch. They used to be classified as user-defined types, which meant
    /// resolving them against the registered types, failing, and reporting
    /// `unknown-type` on every field declared as one — however correct the
    /// value written for it.
    #[test]
    fn test_is_custom_type_excludes_std_composites() {
        assert!(!is_custom_type("(String, u16)"));
        assert!(!is_custom_type("[u32; 3]"));
        assert!(!is_custom_type("[u8]"));
        assert!(!is_custom_type("&[u8]"));
        assert!(!is_custom_type("()"));
        // A name that merely *contains* one is still a type of its own.
        assert!(is_custom_type("Pair"));
    }

    /// RON writes a Rust tuple and a fixed-size array alike as a parenthesized
    /// tuple, so both reduce to the same thing here: a fixed list of
    /// positions, each with a declared type. The names are already normalized,
    /// which is how [`is_custom_type`] hands them over.
    #[test]
    fn test_tuple_element_types() {
        assert_eq!(
            tuple_element_types("(String,u16)"),
            Some(vec!["String", "u16"])
        );
        assert_eq!(
            tuple_element_types("[u32;3]"),
            Some(vec!["u32", "u32", "u32"])
        );
        // The unit type is a tuple of no elements.
        assert_eq!(tuple_element_types("()"), Some(Vec::new()));
        // A one-element tuple keeps the comma Rust needs to tell `(T,)` from a
        // parenthesized `T`, which must not count as a second position.
        assert_eq!(tuple_element_types("(u8,)"), Some(vec!["u8"]));
        // The commas inside a nested type belong to it, not to the tuple.
        assert_eq!(
            tuple_element_types("(Vec<(u8,u8)>,HashMap<String,u8>)"),
            Some(vec!["Vec<(u8,u8)>", "HashMap<String,u8>"])
        );

        // Not written as a tuple at all.
        assert_eq!(tuple_element_types("Vec<u8>"), None);
        assert_eq!(tuple_element_types("u8"), None);
        assert_eq!(tuple_element_types("Server"), None);
        // A sequence whose length the value decides, not the type, has no
        // fixed list of positions — nor has one the name doesn't spell out.
        assert_eq!(tuple_element_types("[u8]"), None);
        assert_eq!(tuple_element_types("[u8;LEN]"), None);
        // Nor one too long to be worth enumerating.
        assert_eq!(tuple_element_types("[u8;257]"), None);
        assert_eq!(tuple_element_types("[u8;256]").map(|e| e.len()), Some(256));
    }

    /// A fixed-size array is told by its shape, whether or not its length is a
    /// number.
    #[test]
    fn test_fixed_array() {
        assert_eq!(fixed_array("[u8;3]"), Some(("u8", "3")));
        assert_eq!(fixed_array("[[u8;2];N*2]"), Some(("[u8;2]", "N*2")));
        assert_eq!(fixed_array("[[u8;2]]"), None);
        assert_eq!(fixed_array("[u8]"), None);
        assert_eq!(fixed_array("(u8,[u8;2])"), None);
    }

    /// The sequence types and a slice are written as an array; a fixed-size
    /// array, whatever its length, is not.
    #[test]
    fn test_array_element_type() {
        assert_eq!(array_element_type("Vec<u8>"), Some("u8"));
        assert_eq!(array_element_type("BTreeSet<String>"), Some("String"));
        assert_eq!(array_element_type("[u8]"), Some("u8"));
        // The `;` of an element that is itself a fixed-size array is the
        // element's.
        assert_eq!(array_element_type("[[u8;2]]"), Some("[u8;2]"));
        assert_eq!(array_element_type("[(u8,[u8;2])]"), Some("(u8,[u8;2])"));

        assert_eq!(array_element_type("[u8;3]"), None);
        assert_eq!(array_element_type("[u8;LEN]"), None);
        assert_eq!(array_element_type("[[u8;2];3]"), None);
        assert_eq!(array_element_type("(u8,u8)"), None);
        assert_eq!(array_element_type("Box<[u8]>"), None);
    }

    #[test]
    fn test_map_entry_types() {
        assert_eq!(
            map_entry_types("HashMap<String,Listener>"),
            Some(("String", "Listener"))
        );
        assert_eq!(
            map_entry_types("BTreeMap<u8,Vec<(u8,u8)>>"),
            Some(("u8", "Vec<(u8,u8)>"))
        );
        // A custom hasher is not part of what the document writes.
        assert_eq!(
            map_entry_types("HashMap<String,u8,RandomState>"),
            Some(("String", "u8"))
        );
        assert_eq!(map_entry_types("HashSet<String>"), None);
        assert_eq!(map_entry_types("Vec<u8>"), None);
        assert_eq!(map_entry_types("MyHashMap<String,u8>"), None);
    }

    #[test]
    fn test_edit_distance() {
        assert_eq!(edit_distance("name", "name"), 0);
        assert_eq!(edit_distance("nam", "name"), 1);
        assert_eq!(edit_distance("Name", "name"), 0); // case-insensitive
        assert_eq!(edit_distance("", "abc"), 3);
        assert_eq!(edit_distance("kitten", "sitting"), 3);
    }

    #[test]
    fn test_closest_name_suggests_typo() {
        let fields = ["ephemeral", "database", "timeout"];
        assert_eq!(closest_name("ephemerl", fields), Some("ephemeral"));
        assert_eq!(closest_name("databse", fields), Some("database"));
        // Case-only difference is still a match.
        assert_eq!(closest_name("Timeout", fields), Some("timeout"));
    }

    #[test]
    fn test_closest_name_rejects_unrelated() {
        let fields = ["ephemeral", "database", "timeout"];
        // Nothing close enough to be a plausible typo.
        assert_eq!(closest_name("hostname", fields), None);
        // A completely different short word should not match a short candidate.
        assert_eq!(closest_name("id", ["ip"]), None);
        // No candidates.
        assert_eq!(closest_name("anything", std::iter::empty()), None);
        // Three edits on a long name: within the old length/3 bound but past
        // the absolute cap, so it is no longer treated as a plausible typo.
        assert_eq!(closest_name("abcdefXYZj", ["abcdefghij"]), None);
    }

    #[test]
    fn test_missing_required_fields_accepts_alias() {
        let field = FieldInfo {
            name: "debug_mode".to_string(),
            type_name: "bool".to_string(),
            aliases: vec!["verbose".to_string()],
            ..Default::default()
        };
        // The container renames to camelCase, so the serialized name is
        // "debugMode" — but serde also accepts the alias.
        let fields = [("debugMode".to_string(), field)];
        let analyzer = RustAnalyzer::new();

        assert!(
            missing_required_fields(&fields, &analyzer, |n| n == "verbose").is_empty(),
            "a field supplied under its alias is present"
        );
        assert!(
            missing_required_fields(&fields, &analyzer, |n| n == "debugMode").is_empty(),
            "a field supplied under its serialized name is present"
        );
        assert_eq!(
            missing_required_fields(&fields, &analyzer, |n| n == "debug_mode").len(),
            1,
            "serde rejects a renamed field's Rust name, so it supplies nothing"
        );
        assert_eq!(
            missing_required_fields(&fields, &analyzer, |_| false).len(),
            1,
            "a field supplied under no name at all is missing"
        );
    }

    #[test]
    fn test_closest_name_picks_nearest() {
        // "prot" is one edit from "port" but two from "protocol"; pick the nearest.
        assert_eq!(closest_name("prot", ["port", "protocol"]), Some("port"));
    }
}
