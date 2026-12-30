use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;

/// Strip the spaces out of a type name so that `Vec < Post >` and `Vec<Post>`
/// compare equal. Type names reach the analyzer through
/// `quote!(#ty).to_string()`, which tokenizes with spaces around `::` and `<>`,
/// while cache keys are stored space-free.
///
/// Borrows when there is nothing to strip, which is the overwhelmingly common
/// case: a type name is normalized several times per value in a document, and
/// allocating a copy of each one was a measurable share of the time spent
/// validating a large file.
pub(crate) fn strip_type_whitespace(type_name: &str) -> Cow<'_, str> {
    match type_name.contains(' ') {
        true => Cow::Owned(type_name.replace(' ', "")),
        false => Cow::Borrowed(type_name),
    }
}

/// Drop the lifetime arguments out of a type name, which is never part of what
/// a RON document writes: `&'a str` is written exactly like a `&str` and
/// `Cow<'static, str>` like the `str` it borrows.
///
/// Applied before [`strip_type_whitespace`], not after: the space is the only
/// thing keeping the lifetime apart from the type that follows it, and
/// `& 'a str` stripped of its spaces first is the unsplittable `&'astr`. A
/// lifetime that is the first of several generic arguments takes the comma
/// behind it with it, so `Cow<'a, str>` reduces to `Cow<str>` and goes through
/// the same wrapper handling as a `Box<str>`.
///
/// Borrows unless the name actually holds a lifetime, which almost none do: a
/// configuration type is owned data.
pub(crate) fn strip_lifetimes(type_name: &str) -> Cow<'_, str> {
    if !type_name.contains('\'') {
        return Cow::Borrowed(type_name);
    }

    let mut out = String::with_capacity(type_name.len());
    let mut rest = type_name;
    while let Some(quote) = rest.find('\'') {
        out.push_str(&rest[..quote]);
        let after = &rest[quote + 1..];
        // The lifetime's name, then whatever separates it from the next
        // argument: a comma belongs to the lifetime being dropped, since the
        // argument list is one item shorter without it.
        let name_end = after
            .find(|c: char| !c.is_alphanumeric() && c != '_')
            .unwrap_or(after.len());
        rest = after[name_end..].trim_start();
        rest = rest.strip_prefix(',').unwrap_or(rest);
        // An argument list that held nothing but lifetimes goes with them:
        // the `Extra<'a>` a borrowing struct is declared as names the `Extra`
        // the analyzer registered, and `Extra<>` names nothing.
        if let Some(closed) = rest.strip_prefix('>')
            && let Some(open) = out.trim_end().strip_suffix('<')
        {
            out.truncate(open.trim_end().len());
            rest = closed;
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// Standard-library generics the rest of the crate special-cases by name —
/// `Option<T>` makes a field optional, `Vec<T>` is written as an array, a
/// `HashMap` as a map, and so on. Every one of those checks matches the bare
/// spelling, by equality or by a `Name<` prefix.
pub(crate) const STD_GENERIC_NAMES: [&str; 22] = [
    "Option",
    "Vec",
    "VecDeque",
    "LinkedList",
    "BinaryHeap",
    "HashMap",
    "BTreeMap",
    "HashSet",
    "BTreeSet",
    "Result",
    "Box",
    "Rc",
    "Arc",
    "Cow",
    "Cell",
    "RefCell",
    "Mutex",
    "RwLock",
    "Wrapping",
    "Saturating",
    "Reverse",
    "NonZero",
];

/// The RON value a standard-library type that takes no generic arguments is
/// written as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StdShape {
    /// A quoted string: a `String`, a path, an address.
    Text,
    /// An integer literal, bounded the way the primitive behind it is.
    Integer,
    /// A struct, or for an `OsString` an enum, which the LSP describes itself
    /// since the analyzer has no definition of it.
    Record,
    /// roniker's own `Secret<T>`: `Plaintext("...")` or `Encrypted("...")`,
    /// whatever `T` is.
    Secret,
}

/// A standard-library type that takes no generic arguments and that the
/// analyzer will therefore never register, since it is not defined in the
/// workspace it reads.
///
/// Both fields are read by the `lsp` half alone. Without that feature the only
/// question asked of one of these is whether the name is a std type at all, so
/// what it is written as goes unread.
#[cfg_attr(not(feature = "lsp"), allow(dead_code))]
#[derive(Debug, Clone, Copy)]
pub(crate) struct StdType {
    /// What RON writes it as.
    pub shape: StdShape,
    /// A value of that shape `ron` accepts, for the quick-fix that fills a
    /// required field of this type in. `""` is a `PathBuf` but not an
    /// `IpAddr`, so each type names its own rather than sharing one per shape.
    pub placeholder: &'static str,
}

/// The standard-library type `clean` — an already-normalized name — refers to,
/// or `None` when the name is not one of them.
///
/// Every check in the crate that asks whether a type is user-defined is really
/// asking whether the analyzer should have registered it, and the answer for
/// these is no: they are std types with no generic arguments to give them away
/// (unlike [`STD_GENERIC_NAMES`]) and no bracket to mark them as a composite.
/// Without this they were all read as user-defined, so a field declared as one
/// drew `unknown-type` on whatever value was written for it, the value drew
/// `type-mismatch` under the LSP's own idea of what the type accepts, and the
/// quick-fix for a missing one inserted `PathBuf()`.
pub(crate) fn std_type(clean: &str) -> Option<StdType> {
    let (shape, placeholder) = match clean {
        // The string primitives are [`is_primitive`] too, but they are written
        // exactly like a path is, so this is the one table every check of
        // "is this written as a quoted string" reads.
        "String" | "str" | "&str" | "PathBuf" | "Path" => (StdShape::Text, "\"\""),
        "IpAddr" | "Ipv4Addr" => (StdShape::Text, "\"0.0.0.0\""),
        "Ipv6Addr" => (StdShape::Text, "\"::\""),
        "SocketAddr" | "SocketAddrV4" => (StdShape::Text, "\"0.0.0.0:0\""),
        "SocketAddrV6" => (StdShape::Text, "\"[::]:0\""),
        // The `NonZero` family, under either spelling, and whose own
        // placeholder cannot be the `0` the integer primitives get. The one
        // generic name here, since `NonZero<u32>` is written as the integer
        // rather than as anything of its own.
        _ if clean.starts_with("NonZero") && integer_bounds(clean).is_some() => {
            (StdShape::Integer, "1")
        }
        // Serde's representation of these two, which is stable and is the only
        // spelling `ron` reads them from.
        "Duration" => (StdShape::Record, "(secs: 0, nanos: 0)"),
        "SystemTime" => (
            StdShape::Record,
            "(secs_since_epoch: 0, nanos_since_epoch: 0)",
        ),
        // Not a string, unlike a path: serde keeps what isn't Unicode by
        // writing the platform's own units, under a variant naming the
        // platform. It reads only the variant of the one it runs on.
        "OsString" | "OsStr" => (
            StdShape::Record,
            match cfg!(windows) {
                true => "Windows([])",
                false => "Unix([])",
            },
        ),
        // Not `std`'s but roniker's, and just as absent from the workspace the
        // analyzer reads. The document holds a string whatever `T` the
        // plaintext parses into, so the argument says nothing about how it is
        // written. The placeholder is the plaintext to be encrypted.
        _ if is_secret_type(clean) => (StdShape::Secret, "Plaintext(\"\")"),
        _ => return None,
    };
    Some(StdType { shape, placeholder })
}

/// Whether an already-normalized type name is roniker's `Secret`, with its
/// default type argument or another.
fn is_secret_type(clean: &str) -> bool {
    clean == "Secret"
        || clean
            .strip_prefix("Secret<")
            .is_some_and(|rest| rest.ends_with('>'))
}

/// The inclusive range of integers the named Rust integer type accepts, or
/// `None` when `type_name` is not an integer type.
///
/// `isize`/`usize` are sized after the host, which is the machine the
/// configured application is built on in practice.
///
/// A `NonZero<T>` is ranged as its `T`, except that the unsigned ones start at
/// one: `ron` refuses a `0` for them outright ("Expected a nonzero u32"). A
/// zero in a *signed* `NonZero` is refused just the same but sits in the middle
/// of the range rather than at an end, so a range cannot say so and it goes
/// unreported — a missed error rather than a false one.
pub(crate) fn integer_bounds(type_name: &str) -> Option<IntegerBounds> {
    if let Some(tail) = type_name.strip_prefix("NonZero") {
        // `NonZeroU32` and `NonZero<u32>` are the one type under the two
        // spellings Rust accepts, and a document writes both as the integer.
        let primitive = match tail.strip_prefix('<').and_then(|r| r.strip_suffix('>')) {
            Some(argument) => Cow::Borrowed(argument),
            None => Cow::Owned(tail.to_ascii_lowercase()),
        };
        let IntegerBounds { min, max } = integer_bounds(&primitive)?;
        // Only an unsigned range has the zero at its edge to raise.
        let min = if min == 0 { 1 } else { min };
        return Some(IntegerBounds { min, max });
    }
    let (min, max) = match type_name {
        "i8" => (i8::MIN as i128, i8::MAX as u128),
        "i16" => (i16::MIN as i128, i16::MAX as u128),
        "i32" => (i32::MIN as i128, i32::MAX as u128),
        "i64" => (i64::MIN as i128, i64::MAX as u128),
        "i128" => (i128::MIN, i128::MAX as u128),
        "isize" => (isize::MIN as i128, isize::MAX as u128),
        "u8" => (0, u8::MAX as u128),
        "u16" => (0, u16::MAX as u128),
        "u32" => (0, u32::MAX as u128),
        "u64" => (0, u64::MAX as u128),
        "u128" => (0, u128::MAX),
        "usize" => (0, usize::MAX as u128),
        _ => return None,
    };
    Some(IntegerBounds { min, max })
}

/// The inclusive range of an integer type, as [`integer_bounds`] gives it.
///
/// The two ends are of different types because no one Rust integer spans
/// every type's range: the bottom of an `i128` is below anything a `u128`
/// holds, and the top of a `u128` is above anything an `i128` does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IntegerBounds {
    pub min: i128,
    pub max: u128,
}

/// Whether `head` names a standard-library type, and so one whose module path
/// [`unqualify_std_type`] drops.
fn is_std_type_name(head: &str) -> bool {
    STD_GENERIC_NAMES.contains(&head) || std_type(head).is_some()
}

/// Whether an already-normalized type name uses one of [`STD_GENERIC_NAMES`]
/// as a generic.
///
/// A wrapper counts anywhere it appears, not only at the start, so composite
/// types that merely embed one — e.g. the tuple `(u8, Vec<Config>)` — are
/// treated the same regardless of which wrapper they contain. Previously only
/// the map/set wrappers were matched this way, so a tuple embedding a `Vec` or
/// `Box` was misclassified as a custom type and drew a spurious "Unknown type"
/// diagnostic while the same tuple embedding a `HashMap` did not.
///
/// A name only counts when it is actually used as a generic, i.e. immediately
/// followed by `<` — a struct named `Options` is not an `Option`. Driven by
/// where the `<`s are rather than by the wrapper list: a wrapper can only
/// appear immediately in front of one, so a name holding no `<` at all is
/// settled by a single scan for it. Asking the question once per wrapper
/// instead meant a substring search per name — each building its own searcher
/// — over every type name the validator classified, and most of those are a
/// bare `Config` with no `<` anywhere in them.
pub(crate) fn is_std_generic(clean: &str) -> bool {
    let mut from = 0;
    while let Some(offset) = clean[from..].find('<') {
        let before = &clean[..from + offset];
        if STD_GENERIC_NAMES.iter().any(|name| before.ends_with(name)) {
            return true;
        }
        from += offset + 1;
    }
    false
}

/// Whether an already-normalized type name is a Rust primitive — one of the
/// scalars, or a string, which the type checks match by its bare spelling too.
///
/// A `match` rather than a scan of an array: the compiler turns it into a
/// switch on the name's length and a handful of comparisons, where the array
/// compared the name against every entry in turn.
pub(crate) fn is_primitive(clean: &str) -> bool {
    matches!(
        clean,
        "bool"
            | "i8"
            | "i16"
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
            | "char"
            | "String"
            | "&str"
            | "str"
    )
}

/// Whether an already-normalized type name is a standard-library *composite*:
/// a tuple `(A, B)`, an array or slice `[T; N]`/`[T]`, a reference `&T`, or the
/// unit `()`.
///
/// None of these is a name the analyzer could ever have registered, and none of
/// them is spelled with a `<`, so [`is_std_generic`] does not recognise them —
/// unless the composite happens to embed a generic wrapper, which is the one
/// spelling [`is_std_generic`] already caught.
fn is_std_composite(clean: &str) -> bool {
    clean.starts_with(['(', '[', '&'])
}

/// Whether an already-normalized type name denotes a user-defined struct or
/// enum — i.e. something the analyzer should have registered and that a value
/// can be resolved and validated against. That is exactly the names that are
/// none of a primitive ([`is_primitive`]), a standard-library generic
/// ([`is_std_generic`]), a standard-library composite ([`is_std_composite`]) or
/// one of the standard-library types that take no generic arguments at all
/// ([`std_type`]).
///
/// This is the whole of what distinguishes "the build script forgot a source
/// file" from "the name was never the build script's to see", so the LSP's
/// diagnostics and [`RustAnalyzer::validate_field_types`] answer it from here
/// rather than each carrying its own notion of a standard-library name.
///
/// The name is normalized once by the caller and asked of every classifier
/// rather than once each: every value in a document is classified, several
/// times over, and normalizing the same name four times to answer the one
/// question is work nobody reads.
pub(crate) fn is_custom_type(clean: &str) -> bool {
    !is_primitive(clean)
        && !is_std_generic(clean)
        && !is_std_composite(clean)
        && std_type(clean).is_none()
        && !is_any_value(clean)
}

/// Whether an already-normalized type name is a self-describing value type —
/// `ron::Value` or `serde_json::Value` — which deserializes whatever the
/// document writes for it, and so a type no value can mismatch.
///
/// A configuration holds one wherever it takes free-form data (plugin
/// settings, metadata passed through), and it lives in a crate the build
/// script can't register: such a field used to get `unknown-type`, at the
/// declaration and at every value written for it, on a document the
/// application loads.
///
/// The name is matched as the analyzer records it, which is the path the
/// source spells or a `use` item imports (`use ron::Value;` is read as
/// `ron::Value`). A bare `Value` brought in by a glob import is left alone,
/// since it is as likely to be a type of the consumer's own.
pub(crate) fn is_any_value(clean: &str) -> bool {
    matches!(
        clean,
        "ron::Value" | "ron::value::Value" | "serde_json::Value" | "serde_json::value::Value"
    )
}

/// What `ron::Map` is read as: a map whose keys and values are each any value,
/// which is what it deserializes. Unlike a `ron::Value`, it takes only a map,
/// written in braces, so it is checked like the `BTreeMap` it wraps.
const RON_MAP: &str = "BTreeMap<ron::Value,ron::Value>";

/// Drop the module path in front of a standard-library type name, so that the
/// `std::collections::HashMap<String, u32>` a crate that doesn't import the
/// type writes is recognised as the map it is.
///
/// The analyzer records a field's type exactly as the source spells it, and
/// `std::`-qualified names used to fall through every one of the checks in
/// [`is_std_type_name`] as if they named a user-defined type: a correct document
/// came back with `type-mismatch` on its arrays and `Some(..)`s,
/// `unknown-type` on its strings, an `Option` field reported as required, and
/// an "add missing fields" quick-fix that inserted `HashMap<String,u32>()`.
///
/// Anything else keeps its path: a user-defined `crate::config::Server` is
/// resolved against the registered types by that path, and only its final
/// segment going missing would make two types in different modules
/// indistinguishable.
fn unqualify_std_type(type_name: &str) -> &str {
    // Only the path in front of the outermost name is a candidate. The generic
    // arguments keep theirs and are unqualified when they are visited in turn.
    let head = &type_name[..type_name.find('<').unwrap_or(type_name.len())];

    // A name with no `:` in it carries no path to drop, which is almost every
    // name there is. One scan for the colon settles those, where the character
    // walk below costs a Unicode class lookup per character and the substring
    // search after it builds a searcher — and a type name is normalized
    // several times per value in a document.
    if !head.contains(':') {
        return type_name;
    }

    // A composite type — a tuple, a reference, an array — has no single head to
    // unqualify, and `rfind` below would otherwise cut it in half.
    if !head
        .chars()
        .all(|c| c.is_alphanumeric() || c == '_' || c == ':')
    {
        return type_name;
    }

    let Some(offset) = head.rfind("::") else {
        return type_name;
    };
    match is_std_type_name(&head[offset + 2..]) {
        true => &type_name[offset + 2..],
        false => type_name,
    }
}

/// Reduce a type name to the spelling the crate's type checks are written
/// against: no lifetime arguments ([`strip_lifetimes`]), no whitespace
/// ([`strip_type_whitespace`]) and no module path in front of a
/// standard-library name ([`unqualify_std_type`]). `ron::Map` is spelled as
/// the map it is ([`RON_MAP`]).
pub(crate) fn normalize_type_name(type_name: &str) -> Cow<'_, str> {
    let name = match strip_lifetimes(type_name) {
        Cow::Borrowed(name) => unqualify_whitespace(name),
        // A name holding a lifetime has already been copied, and there are few
        // enough of those that reusing the copy is not worth threading the two
        // strips together.
        Cow::Owned(name) => Cow::Owned(unqualify_whitespace(&name).into_owned()),
    };
    match name.as_ref() {
        "ron::Map" | "ron::value::Map" => Cow::Borrowed(RON_MAP),
        _ => name,
    }
}

/// [`normalize_type_name`] past the lifetime strip.
fn unqualify_whitespace(type_name: &str) -> Cow<'_, str> {
    match strip_type_whitespace(type_name) {
        Cow::Borrowed(clean) => Cow::Borrowed(unqualify_std_type(clean)),
        // The whitespace strip already allocated, so reuse that string unless
        // the path strip actually shortens it.
        Cow::Owned(clean) => match unqualify_std_type(&clean) {
            unqualified if unqualified.len() == clean.len() => Cow::Owned(clean),
            unqualified => Cow::Owned(unqualified.to_string()),
        },
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FieldInfo {
    pub name: String,
    pub type_name: String,
    pub docs: Option<String>,
    pub line: Option<usize>,
    pub column: Option<usize>,
    pub has_default: bool,
    /// `#[serde(rename = "...")]` on the field
    #[serde(default)]
    pub rename: Option<String>,
    /// `#[serde(alias = "...")]` names on the field. Serde accepts each of these
    /// (in addition to the serialized name) when deserializing, so they must not
    /// be flagged as unknown fields.
    #[serde(default)]
    pub aliases: Vec<String>,
    /// `#[serde(skip)]` or `#[serde(skip_deserializing)]` on the field
    #[serde(default)]
    pub skip: bool,
    /// `#[serde(flatten)]` on the field
    #[serde(default)]
    pub flatten: bool,
    /// `#[serde(with = "...")]` or `#[serde(deserialize_with = "...")]` on the
    /// field: its value is read by a function of the consumer's own, so
    /// `type_name` is what the application ends up holding and says nothing
    /// about how the document writes it. A `Duration` read through
    /// `humantime_serde` is written `"30s"`.
    #[serde(default)]
    pub deserialize_with: bool,
    /// The `#[garde(...)]` rules on the field, which its value has to satisfy
    /// beyond fitting its type.
    #[serde(default)]
    pub rules: Vec<Rule>,
    /// The rules declared inside the field's type don't apply to its value:
    /// garde only descends into a field marked `#[garde(dive)]`, and this one
    /// has other `garde` attributes, or none under `allow_unvalidated`.
    #[serde(default)]
    pub skips_nested_rules: bool,
}

impl FieldInfo {
    pub fn is_optional(&self) -> bool {
        if self.has_default {
            return true;
        }
        // serde fills a missing `Option<T>` in with `None` only when it reads
        // the field itself. One it hands to a `deserialize_with` function is
        // a "missing field" error like any other, unless it has a default.
        if self.deserialize_with {
            return false;
        }
        // Normalize first: type names from `quote!` are tokenized with spaces
        // (e.g. "Option < String >"), and a crate that doesn't import the type
        // spells it `std::option::Option<String>`. Borrowing when there is
        // nothing to strip matters here: every struct value in a document asks
        // this of every field its type declares, and copying the type name to
        // answer it was an allocation per field per value.
        normalize_type_name(&self.type_name).starts_with("Option<")
    }

    /// Whether this field is positional rather than named — i.e. a field of a
    /// tuple or newtype struct/variant, whose name is its index (`"0"`, `"1"`,
    /// ...) instead of a real identifier. Named-field validation does not apply
    /// to these.
    pub fn is_positional(&self) -> bool {
        self.name.parse::<usize>().is_ok()
    }

    /// The name serde expects for this field, honoring `#[serde(rename)]`
    /// and the container's `#[serde(rename_all)]` convention.
    ///
    /// Borrows unless a `rename_all` convention actually has to be applied.
    /// Matching a RON field name against a type's fields asks this of every
    /// candidate, so a type with a dozen fields answered a single lookup with a
    /// dozen throwaway copies of its own field names.
    pub fn serialized_name(&self, container_rename_all: Option<&str>) -> Cow<'_, str> {
        if let Some(rename) = &self.rename {
            return Cow::Borrowed(rename);
        }
        match container_rename_all {
            Some(convention) => Cow::Owned(rename_all_field(&self.name, convention)),
            None => Cow::Borrowed(&self.name),
        }
    }

    /// Whether serde would accept `name` for this field when deserializing:
    /// its serialized name (honoring rename/rename_all) or any
    /// `#[serde(alias = "...")]`.
    ///
    /// The Rust name is not among them once a rename applies: serde's derived
    /// deserializer matches only the serialized name and the aliases, so a key
    /// that spells a renamed field the way the Rust source does is an unknown
    /// field. It supplies nothing — a required field is then missing, and an
    /// optional one silently keeps its default.
    pub fn accepts_name(&self, name: &str, container_rename_all: Option<&str>) -> bool {
        self.serialized_name(container_rename_all) == name || self.answers_to_alias(name)
    }

    /// Whether `name` is one of this field's `#[serde(alias = "...")]` names.
    pub fn answers_to_alias(&self, name: &str) -> bool {
        self.aliases.iter().any(|a| a == name)
    }
}

/// The field of `fields` that serde would fill from a RON field named
/// `field_name`: the one whose serialized name — as the *containing* type
/// spells it, which for a flattened field is not what the field's own container
/// would produce — matches, or that has the name as an alias. The counterpart
/// of the LSP's `missing_fields`: a name this matches is one that counts as present
/// there, so the diagnostics and the quick-fixes cannot disagree about which
/// field a document's name supplies.
pub fn matching_field<'a>(
    fields: &'a [(String, FieldInfo)],
    field_name: &str,
) -> Option<&'a FieldInfo> {
    fields
        .iter()
        .find(|(name, f)| *name == field_name || f.answers_to_alias(field_name))
        .map(|(_, f)| f)
}

/// Apply a serde `rename_all` convention to a field name.
/// Mirrors serde's conversions, which assume snake_case Rust field names.
///
/// The hyphenated conventions are converted faithfully, but the resulting name
/// is not a bare RON identifier and the LSP cannot currently round-trip it —
/// see the README's "Serde attributes" section.
pub fn rename_all_field(name: &str, convention: &str) -> String {
    match convention {
        "lowercase" | "snake_case" => name.to_string(),
        "UPPERCASE" | "SCREAMING_SNAKE_CASE" => name.to_ascii_uppercase(),
        "PascalCase" => name.split('_').map(capitalize).collect(),
        "camelCase" => {
            let pascal = rename_all_field(name, "PascalCase");
            uncapitalize(&pascal)
        }
        "kebab-case" => name.replace('_', "-"),
        "SCREAMING-KEBAB-CASE" => name.to_ascii_uppercase().replace('_', "-"),
        _ => name.to_string(),
    }
}

/// Apply a serde `rename_all` convention to an enum variant name.
/// Mirrors serde's conversions, which assume PascalCase Rust variant names.
///
/// The hyphenated conventions are converted faithfully, but the resulting name
/// is not a bare RON identifier and the LSP cannot currently round-trip it —
/// see the README's "Serde attributes" section.
pub fn rename_all_variant(name: &str, convention: &str) -> String {
    match convention {
        "lowercase" => name.to_ascii_lowercase(),
        "UPPERCASE" => name.to_ascii_uppercase(),
        "PascalCase" => name.to_string(),
        "camelCase" => uncapitalize(name),
        "snake_case" => pascal_to_snake(name),
        "SCREAMING_SNAKE_CASE" => pascal_to_snake(name).to_ascii_uppercase(),
        "kebab-case" => pascal_to_snake(name).replace('_', "-"),
        "SCREAMING-KEBAB-CASE" => pascal_to_snake(name).to_ascii_uppercase().replace('_', "-"),
        _ => name.to_string(),
    }
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn uncapitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_lowercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn pascal_to_snake(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for (i, ch) in name.chars().enumerate() {
        if ch.is_uppercase() && i > 0 {
            out.push('_');
        }
        out.extend(ch.to_lowercase());
    }
    out
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EnumVariant {
    pub name: String,
    pub fields: Vec<FieldInfo>,
    pub docs: Option<String>,
    pub line: Option<usize>,
    pub column: Option<usize>,
    /// `#[serde(rename = "...")]` on the variant
    #[serde(default)]
    pub rename: Option<String>,
    /// `#[serde(alias = "...")]` names also accepted for this variant
    #[serde(default)]
    pub aliases: Vec<String>,
    /// `#[serde(other)]` on the variant: serde reads every variant name the
    /// enum doesn't declare as this one, so `level: Medium` loads as
    /// `Unknown` for an enum ending in `#[serde(other)] Unknown`. serde only
    /// allows it on a unit variant.
    #[serde(default)]
    pub other: bool,
    /// The `rename_all` convention serde renames this variant's fields by:
    /// the variant's own `#[serde(rename_all = "...")]`, or else the enum's
    /// `#[serde(rename_all_fields = "...")]`. The enum's own `rename_all`
    /// renames its variants, not their fields, so it plays no part here.
    #[serde(default)]
    pub rename_all: Option<String>,
    /// A variant declared with a field list, in braces or in parentheses,
    /// rather than as a bare name. That only tells anything apart for a list
    /// left empty, `Nothing {}` or `Tup()`: it has no fields, like a unit
    /// variant, but RON writes it the other way round — `Nothing()`, which
    /// `ron` refuses for a unit variant, and never the bare `Nothing`, which
    /// `ron` refuses for this one. A variant registered by hand with no fields
    /// is a unit variant unless this is set. See [`Self::is_unit`].
    #[serde(default)]
    pub parenthesized: bool,
}

impl EnumVariant {
    /// A unit variant, which RON writes as its bare name and nothing else: no
    /// fields, and not declared with an empty `{}` or `()` for them.
    pub fn is_unit(&self) -> bool {
        self.fields.is_empty() && !self.parenthesized
    }

    /// The fields serde accepts for this variant as `(serialized_name, field)`
    /// pairs, with `skip` fields excluded, each named the way serde reads it:
    /// its own `rename`, else the variant's `rename_all` convention applied
    /// to its Rust name.
    pub fn effective_fields(&self) -> Vec<(String, FieldInfo)> {
        self.fields
            .iter()
            .filter(|f| !f.skip)
            .map(|f| {
                let name = f.serialized_name(self.rename_all.as_deref());
                (name.into_owned(), f.clone())
            })
            .collect()
    }

    /// The field of this variant that serde fills from a document's field
    /// written `name` — see [`RustAnalyzer::field_written_as`].
    pub fn field_written_as(&self, name: &str) -> Option<&FieldInfo> {
        self.fields
            .iter()
            .find(|f| !f.skip && f.accepts_name(name, self.rename_all.as_deref()))
    }

    /// The name serde expects for this variant, honoring `#[serde(rename)]`
    /// and the enum's `#[serde(rename_all)]` convention. Borrows unless a
    /// `rename_all` convention actually has to be applied.
    pub fn serialized_name(&self, container_rename_all: Option<&str>) -> Cow<'_, str> {
        if let Some(rename) = &self.rename {
            return Cow::Borrowed(rename);
        }
        match container_rename_all {
            Some(convention) => Cow::Owned(rename_all_variant(&self.name, convention)),
            None => Cow::Borrowed(&self.name),
        }
    }

    /// Whether a document naming `name` is naming this variant: its serialized
    /// name, honoring `rename`/`rename_all`, or one of its
    /// `#[serde(alias = "...")]` names, spelled exactly.
    ///
    /// Those are the only names serde's derived deserializer matches a variant
    /// by, and `ron` refuses anything else with "no such enum variant" — the
    /// Rust name once a rename applies, and any other capitalization of either
    /// (`production` for a `Production`). Accepting those here reported a
    /// document the application cannot load as clean. Every `rename_all`
    /// convention serde accepts is applied by [`rename_all_variant`], and serde
    /// rejects any other at compile time, so there is no convention left for
    /// a looser match to cover for. This is the one place that decides the
    /// question, so every feature answers it the same way.
    pub fn accepts_name(&self, name: &str, container_rename_all: Option<&str>) -> bool {
        self.serialized_name(container_rename_all) == name
            || self.aliases.iter().any(|alias| alias == name)
    }

    /// The one field of a newtype variant, `Run(Inner)`: a variant declaring
    /// exactly one positional field, which serde reads as a newtype variant
    /// rather than a tuple one. Under `unwrap_variant_newtypes` what it holds
    /// is written straight into the variant's own parentheses — `Run(a: 1)`
    /// for an `Inner { a }` — see [`crate::ron_options`].
    pub fn newtype_field(&self) -> Option<&FieldInfo> {
        match self.fields.as_slice() {
            [only] if only.is_positional() => Some(only),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum TypeKind {
    Struct(Vec<FieldInfo>),
    Enum(Vec<EnumVariant>),
}

impl Default for TypeKind {
    fn default() -> Self {
        TypeKind::Struct(Vec::new())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TypeInfo {
    pub name: String,
    pub kind: TypeKind,
    pub docs: Option<String>,
    pub source_file: Option<PathBuf>,
    pub line: Option<usize>,
    pub column: Option<usize>,
    /// Container-level `#[serde(default)]`: serde fills in every absent field,
    /// so none of them are required. A bare `#[derive(Default)]` does not set
    /// this — it has no bearing on what serde will accept.
    pub has_default: bool,
    /// `#[serde(rename_all = "...")]` on the container (e.g. "camelCase")
    #[serde(default)]
    pub rename_all: Option<String>,
    /// A unit struct, `struct Marker;`. RON writes one as its bare name
    /// (`Marker`) or as `()`, and `ron` refuses `Marker()`; every other struct
    /// is the other way round, with `Name(..)` or `(..)` and never a bare
    /// `Name`. Both have no fields to tell them apart by, so this does.
    #[serde(default)]
    pub unit: bool,
    /// `#[serde(rename = "...")]` on the container. For a struct this is the
    /// name `ron` expects in front of its parentheses — `Win(..)` for a
    /// `Window` renamed `Win`, which refuses `Window(..)` — see
    /// [`Self::written_name`]. An enum's own name is never written, so on one
    /// it changes nothing.
    #[serde(default)]
    pub rename: Option<String>,
    /// An enum carrying `#[serde(tag = "...")]` (with or without `content`) or
    /// `#[serde(untagged)]`. Its value doesn't open with the variant's name:
    /// `(kind: "Postgres", host: "h")`, `(t: Num, c: 5)` or the variant's
    /// content alone, so a value in parentheses that names no variant may be
    /// exactly what serde reads. How such a value is laid out is not modeled
    /// yet (see <https://git.cilki.net/cilki/roniker/issues/72>); this only
    /// keeps it from being reported as the wrong shape.
    #[serde(default)]
    pub not_externally_tagged: bool,
    /// An enum carrying `#[serde(untagged)]`, which sets
    /// [`Self::not_externally_tagged`] as well. Its value is a variant's
    /// content alone — `8080`, `"http"`, `[1, 2]`, `{"a": 1}` — so no shape of
    /// value is wrong for it as such, where a `tag`ged enum still needs the
    /// struct or map that carries its tag.
    #[serde(default)]
    pub untagged: bool,
    /// The type isn't read by the `Deserialize` serde derives from its
    /// declaration: it implements the trait by hand, is converted from another
    /// type (`#[serde(from = "...")]`, `#[serde(try_from = "...")]`), or
    /// derives a `Deserialize` of another shape (serde_repr's
    /// `Deserialize_repr`, serde_with's `DeserializeFromStr`). What a document
    /// writes for it is that code's business — a `Size` parsed from `"10k"`, a
    /// `#[repr(u8)]` enum read from `1` — and the fields or variants it
    /// declares say nothing about it, so no value written for one is held to
    /// them.
    #[serde(default)]
    pub custom_deserialize: bool,
    /// The type and const parameters of a generic struct or enum, in order,
    /// which its fields are declared with: the `T` of a
    /// `struct Limits<T> { min: T, max: T }`. A field declared `Limits<u32>` is
    /// read as a type of its own with the arguments in their place, which
    /// [`RustAnalyzer::get_type_info`] finds under that name.
    #[serde(default)]
    pub generics: Vec<GenericParam>,
}

/// A type or const parameter of a generic type. Lifetimes are not listed: a
/// document says nothing about them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenericParam {
    pub name: String,
    /// What it stands for where a use leaves it out, `struct Limits<T = u32>`.
    #[serde(default)]
    pub default: Option<String>,
}

impl TypeInfo {
    /// The name a document writes in front of a value of this struct: its
    /// container `rename` if it has one, otherwise the last segment of its
    /// path (`crate::config::Server` is written `Server(..)`).
    pub fn written_name(&self) -> &str {
        self.rename.as_deref().unwrap_or_else(|| {
            let path = self.declared_path();
            path.rsplit("::").next().unwrap_or(path)
        })
    }

    /// The path the type is declared under: its name, without the arguments
    /// that tell one use of a generic type (`crate::Limits<u32>`) from another.
    pub(crate) fn declared_path(&self) -> &str {
        self.name.split('<').next().unwrap_or(&self.name)
    }

    pub fn fields(&self) -> Option<&Vec<FieldInfo>> {
        match &self.kind {
            TypeKind::Struct(fields) => Some(fields),
            TypeKind::Enum(_) => None,
        }
    }

    /// Whether this is a tuple struct or a newtype struct: one with fields, all
    /// of them positional, whose value is written as theirs in order, or as the
    /// one held, rather than with named fields.
    #[cfg(feature = "lsp")]
    pub(crate) fn is_positional(&self) -> bool {
        self.fields()
            .is_some_and(|fields| !fields.is_empty() && fields.iter().all(FieldInfo::is_positional))
    }

    /// The one field of a newtype struct, `struct Port(u16)`: a struct
    /// declaring exactly one positional field, which serde reads as a newtype.
    /// Under `unwrap_newtypes` a document writes it as that field's value and
    /// nothing else — `8080`, never `Port(8080)` — see [`crate::ron_options`].
    ///
    /// `None` for any other type, and for one with a `Deserialize` of its own,
    /// whose declaration says nothing about how it is written.
    pub fn newtype_field(&self) -> Option<&FieldInfo> {
        if self.unit || self.custom_deserialize {
            return None;
        }
        match self.fields()?.as_slice() {
            [only] if only.is_positional() => Some(only),
            _ => None,
        }
    }

    /// Every field the type declares: a struct's own, or those of each of an
    /// enum's variants in turn.
    pub(crate) fn all_fields(&self) -> impl Iterator<Item = &FieldInfo> {
        let (fields, variants) = match &self.kind {
            TypeKind::Struct(fields) => (fields.as_slice(), &[][..]),
            TypeKind::Enum(variants) => (&[][..], variants.as_slice()),
        };
        fields.iter().chain(variants.iter().flat_map(|v| &v.fields))
    }

    pub fn find_field(&self, field_name: &str) -> Option<&FieldInfo> {
        self.all_fields().find(|f| f.name == field_name)
    }

    /// Find the variant that a document naming `variant_name` is referring to,
    /// honoring serde's `rename`/`rename_all` and `alias` — see
    /// [`EnumVariant::accepts_name`] for exactly which names are accepted.
    /// `None` for a struct.
    pub fn find_variant(&self, variant_name: &str) -> Option<&EnumVariant> {
        let TypeKind::Enum(variants) = &self.kind else {
            return None;
        };
        let rename_all = self.rename_all.as_deref();
        variants
            .iter()
            .find(|v| v.accepts_name(variant_name, rename_all))
    }

    /// The variant serde deserializes a document naming `variant_name` into:
    /// the one [`Self::find_variant`] finds, or failing that the enum's
    /// `#[serde(other)]` variant, which takes every name nothing else does.
    /// `None` for a struct, and for a name no variant takes.
    pub fn variant_read_as(&self, variant_name: &str) -> Option<&EnumVariant> {
        self.find_variant(variant_name)
            .or_else(|| match &self.kind {
                TypeKind::Enum(variants) => variants.iter().find(|v| v.other),
                TypeKind::Struct(_) => None,
            })
    }

    /// The fields serde accepts for this struct: `skip` fields are excluded,
    /// `flatten` fields are expanded into the flattened type's fields
    /// (recursively, depth-limited), and names are serialized names.
    pub fn effective_fields(&self, analyzer: &RustAnalyzer) -> Vec<(String, FieldInfo)> {
        self.effective_fields_depth(analyzer, 8)
    }

    fn effective_fields_depth(
        &self,
        analyzer: &RustAnalyzer,
        depth: usize,
    ) -> Vec<(String, FieldInfo)> {
        let mut out = Vec::new();
        let Some(fields) = self.fields() else {
            return out;
        };
        for field in fields {
            if field.skip {
                continue;
            }
            if field.flatten {
                if depth > 0
                    && let Some(inner) = analyzer.get_type_info(&field.type_name)
                {
                    let mut inner = inner.effective_fields_depth(analyzer, depth - 1);
                    if field.skips_nested_rules {
                        for (_, field) in &mut inner {
                            field.rules.clear();
                            field.skips_nested_rules = true;
                        }
                    }
                    out.extend(inner);
                }
                continue;
            }
            let serialized = field.serialized_name(self.rename_all.as_deref());
            out.push((serialized.into_owned(), field.clone()));
        }
        out
    }

    /// Whether this struct has a `flatten` field whose target type cannot be
    /// resolved (e.g. a HashMap). Serde then accepts arbitrary extra keys, so
    /// unknown-field checks should be suppressed.
    pub fn has_unresolved_flatten(&self, analyzer: &RustAnalyzer) -> bool {
        self.fields().is_some_and(|fields| {
            fields
                .iter()
                .any(|f| f.flatten && analyzer.get_type_info(&f.type_name).is_none())
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RustAnalyzer {
    pub root_type: Option<String>,
    type_cache: HashMap<String, TypeInfo>,
    type_aliases: HashMap<String, String>,
    /// What the `use` items of the analyzed modules bring into each, to follow
    /// a type named through a re-export to the path it is registered under.
    /// Never serialized: the declared types are rewritten as files are added.
    #[cfg(feature = "analyze")]
    #[serde(skip)]
    imports: analyze::Imports,
    /// Index from every `::`-delimited tail of a registered type path to that
    /// path, so that resolving the bare name a field declaration uses
    /// (`ServerConfig`) against the fully-qualified key the build script
    /// registered (`crate::config::ServerConfig`) is a hash lookup instead of a
    /// scan of every registered type. Built on first use and dropped whenever
    /// the cache changes; never serialized, since it is derivable.
    #[serde(skip)]
    path_tails: OnceLock<HashMap<String, String>>,
    /// [`TypeInfo::effective_fields`] for every registered type, so that the
    /// diagnostics walk does not re-derive — and re-allocate — a type's field
    /// list once per value written against it. A document holding a thousand
    /// elements of the same struct asked for the same answer a thousand times,
    /// each one a fresh copy of every field's name, type and docs. Built on
    /// first use and dropped whenever the cache changes, exactly like
    /// `path_tails`; never serialized, since it is derivable.
    #[serde(skip)]
    effective_fields: OnceLock<HashMap<String, Vec<(String, FieldInfo)>>>,
    /// The generic types as the registered types use them, each with its
    /// arguments in place of its parameters: see [`Self::instances`]. Built on
    /// first use and dropped whenever the cache changes, like `path_tails`.
    #[serde(skip)]
    instances: OnceLock<HashMap<String, TypeInfo>>,
}

impl Default for RustAnalyzer {
    fn default() -> Self {
        Self::new()
    }
}

impl RustAnalyzer {
    /// Create a new RustAnalyzer without a root type.
    pub fn new() -> Self {
        Self {
            root_type: None,
            type_cache: HashMap::new(),
            type_aliases: HashMap::new(),
            #[cfg(feature = "analyze")]
            imports: Default::default(),
            path_tails: OnceLock::new(),
            effective_fields: OnceLock::new(),
            instances: OnceLock::new(),
        }
    }

    /// Create a new RustAnalyzer with the given root type path (e.g., "crate::models::Config")
    pub fn with_root_type(root_type: impl Into<String>) -> Self {
        Self {
            root_type: Some(root_type.into()),
            ..Self::new()
        }
    }

    /// Get the TypeInfo for the root type, if one is set.
    pub fn root_type_info(&self) -> Option<&TypeInfo> {
        let root = self.root_type.as_deref()?;
        self.get_type_info(root)
            .or_else(|| self.get_type_info(&self.aliased_root_type()?))
    }

    /// What the root type stands for when it is an alias, as in
    /// `type Configuration = Settings<Production>`.
    fn aliased_root_type(&self) -> Option<String> {
        let root = self.root_type.as_deref()?;
        expand_type_aliases(root, &self.type_aliases, ALIAS_EXPANSION_DEPTH)
    }

    /// Register a type directly with the analyzer.
    ///
    /// This is useful when you have pre-constructed TypeInfo objects.
    ///
    /// Any registered type alias the type's fields are declared through is
    /// replaced by what it stands for; see [`Self::add_type_alias`].
    pub fn add_type(&mut self, mut type_info: TypeInfo) {
        expand_field_aliases(&mut type_info, &self.type_aliases);
        self.type_cache.insert(type_info.name.clone(), type_info);
        self.invalidate_derived();
    }

    /// Register a type alias.
    ///
    /// A field declared through the alias is then read as the type it stands
    /// for, wherever in the declared type the alias appears (`Port`,
    /// `Option<Port>`, `Vec<Port>`). That holds for the types registered before
    /// the alias as well as after it, so the order a build script adds its
    /// files in doesn't matter. A field names an alias the way it names a type,
    /// so the alias resolves under any `::`-delimited tail of its path.
    ///
    /// A generic alias is registered with its type and const parameters after
    /// its name, as `add_type_alias("crate::Pair<T>", "(T, T)")` for
    /// `type Pair<T> = (T, T)`, and a field declared `Pair<u8>` then reads as
    /// `(u8, u8)`. Lifetime parameters are left out of the list.
    ///
    /// # Arguments
    /// * `alias` - The alias name (e.g., "crate::MyAlias", "crate::Pair<T>")
    /// * `target` - The target type (e.g., "crate::SomeType")
    pub fn add_type_alias(&mut self, alias: &str, target: &str) {
        self.type_aliases
            .insert(alias.to_string(), target.to_string());

        // Types registered before this alias were expanded without it.
        // Expansion is idempotent, so redoing it for every type is enough.
        let mut types = std::mem::take(&mut self.type_cache);
        for type_info in types.values_mut() {
            expand_field_aliases(type_info, &self.type_aliases);
        }
        self.type_cache = types;
        self.invalidate_derived();
    }

    /// Remove a type from the analyzer.
    ///
    /// # Returns
    /// The removed TypeInfo if it existed
    pub fn remove_type(&mut self, type_path: &str) -> Option<TypeInfo> {
        self.invalidate_derived();
        self.type_cache.remove(type_path)
    }

    /// Clear all types and aliases from the analyzer.
    pub fn clear(&mut self) {
        self.type_cache.clear();
        self.type_aliases.clear();
        #[cfg(feature = "analyze")]
        self.imports.clear();
        self.invalidate_derived();
    }

    /// Drop everything derived from the registered types, so that the next
    /// lookup rebuilds it. Every path that changes `type_cache` has to come
    /// through here, or an index outlives the types it was built from and
    /// keeps answering for them.
    fn invalidate_derived(&mut self) {
        self.path_tails.take();
        self.effective_fields.take();
        self.instances.take();
    }

    /// Every `::`-delimited tail of every registered type path, mapped to the
    /// path it came from: `crate::config::Server` contributes `config::Server`
    /// and `Server`. The full path itself is left out, since an exact lookup
    /// finds that without help.
    ///
    /// When two types share a tail, the one whose full path sorts first wins,
    /// as with [`lookup_alias`] and [`Self::get_written_type`]. Taking
    /// whichever the `HashMap` iterated first made the answer depend on its
    /// random seed, so a server resolved a field's `Options` to one module's
    /// struct on one launch and to the other's on the next.
    fn path_tails(&self) -> &HashMap<String, String> {
        self.path_tails.get_or_init(|| {
            let mut tails: HashMap<String, String> = HashMap::new();
            for key in self.type_cache.keys() {
                for (offset, separator) in key.match_indices("::") {
                    tails
                        .entry(key[offset + separator.len()..].to_string())
                        .and_modify(|winner| {
                            if key < winner {
                                winner.clone_from(key);
                            }
                        })
                        .or_insert_with(|| key.clone());
                }
            }
            tails
        })
    }

    /// The fields serde accepts for `type_info`, answered from a memo when the
    /// type is one of the registered ones — which, in the walks over a
    /// document, it always is.
    ///
    /// [`TypeInfo::effective_fields`] has to copy the field list it returns,
    /// and the same type is asked for its fields once per value written
    /// against it: a document with a long array of one struct paid for a fresh
    /// copy of that struct's whole field list per element. The memo makes that
    /// one copy for the whole document instead.
    pub fn effective_fields(&self, type_info: &TypeInfo) -> Cow<'_, [(String, FieldInfo)]> {
        match self.effective_fields_index().get(&type_info.name) {
            Some(fields) => Cow::Borrowed(fields),
            // A type that was never registered has no entry; it is still
            // reachable, e.g. a root type handed straight to the validator.
            None => Cow::Owned(type_info.effective_fields(self)),
        }
    }

    /// The field of `info` that serde fills from a document's field written
    /// `name`: the one [`Self::effective_fields`] lists under that name or one
    /// of its aliases — or, for an enum, the field of that name in any of its
    /// variants, none of which is ever flattened or renamed by the enum.
    ///
    /// This is the one rule every feature looks a written field up by, the
    /// same the diagnostics judge a document by. Completion, hover,
    /// go-to-definition, the code actions and the navigation into a value
    /// each used their own: the Rust name, or the serde name with no
    /// `flatten` expanded and no `skip` left out. So a flattened field's value
    /// was offered every type in the workspace, hovering a renamed field found
    /// nothing, and a skipped one was completed as though serde would read it.
    pub fn field_written_as<'a>(&'a self, info: &'a TypeInfo, name: &str) -> Option<&'a FieldInfo> {
        match &info.kind {
            TypeKind::Enum(variants) => variants.iter().find_map(|v| v.field_written_as(name)),
            TypeKind::Struct(fields) => match self.effective_fields(info) {
                Cow::Borrowed(effective) => matching_field(effective, name),
                // A type that was never registered — a std record — has its
                // fields looked up in place, which would otherwise mean a
                // reference into a copy.
                Cow::Owned(_) => fields.iter().find(|f| {
                    !f.skip && !f.flatten && f.accepts_name(name, info.rename_all.as_deref())
                }),
            },
        }
    }

    /// [`TypeInfo::effective_fields`] for every registered type, keyed by the
    /// path it is registered under. Derived once and dropped by
    /// [`Self::invalidate_derived`], like [`Self::path_tails`].
    fn effective_fields_index(&self) -> &HashMap<String, Vec<(String, FieldInfo)>> {
        self.effective_fields.get_or_init(|| {
            self.type_cache
                .values()
                .chain(self.instances().values())
                .map(|info| (info.name.clone(), info.effective_fields(self)))
                .collect()
        })
    }

    /// Every use the registered types and the root type make of a generic
    /// type, keyed by the way it is written (`Limits<u32>`) and by its full
    /// name (`crate::config::Limits<u32>`).
    ///
    /// The rest of the crate reads a type by its name, and `Limits<u32>` was
    /// the name of nothing: every value written for a field declared that way
    /// was an `unknown-type`, and what was inside it went unchecked. With each
    /// use a type like any other, nothing else has to know about parameters.
    fn instances(&self) -> &HashMap<String, TypeInfo> {
        self.instances.get_or_init(|| {
            let mut instances = HashMap::new();
            if self.type_cache.values().all(|t| t.generics.is_empty()) {
                return instances;
            }
            // The fields of a generic type itself say nothing until it is
            // used: a `Vec<Limits<T>>` is one of whatever `T` then is.
            for info in self.type_cache.values().filter(|t| t.generics.is_empty()) {
                for field in info.all_fields() {
                    self.instantiate_in(&field.type_name, INSTANCE_DEPTH, &mut instances);
                }
            }
            for root in [self.root_type.clone(), self.aliased_root_type()] {
                self.instantiate_in(&root.unwrap_or_default(), INSTANCE_DEPTH, &mut instances);
            }
            instances
        })
    }

    /// Adds to `instances` every use of a generic type in `type_name`, and
    /// those its own fields make in turn, `depth` types deep.
    fn instantiate_in(
        &self,
        type_name: &str,
        depth: usize,
        instances: &mut HashMap<String, TypeInfo>,
    ) {
        if depth == 0 {
            return;
        }
        // The spelling a use is looked up by, at whatever depth in the type.
        let clean = normalize_type_name(type_name);
        let mut uses = Vec::new();
        replace_paths(&clean, |path, after| {
            let generic = self
                .registered_type(path)
                .filter(|info| !info.generics.is_empty())?;
            let (arguments, past) = generic_arguments(after).unwrap_or((Vec::new(), after));
            let written = &after[..after.len() - past.len()];
            uses.push((format!("{path}{written}"), generic, arguments));
            // Left as written, so that the arguments are gone through too.
            None
        });
        for (key, generic, arguments) in uses {
            if instances.contains_key(&key) {
                continue;
            }
            let Some(instance) = generic.instantiated(arguments) else {
                continue;
            };
            instances.insert(key, instance.clone());
            instances.insert(instance.name.clone(), instance.clone());
            for field in instance.all_fields() {
                self.instantiate_in(&field.type_name, depth - 1, instances);
            }
        }
    }

    /// The type registered under `type_path`, or a `::`-delimited tail of its
    /// path, or that a type alias of that name stands for. A use of a generic
    /// type, `Limits<u32>`, is found the way a registered type's field spells
    /// it or by its full name, with its arguments in place of its parameters.
    pub fn get_type_info(&self, type_path: &str) -> Option<&TypeInfo> {
        let clean = normalize_type_name(type_path);
        match self.registered_type(&clean) {
            Some(info) if info.generics.is_empty() => Some(info),
            // A generic type named without arguments may have defaults for
            // them all, and is a use of it like any other.
            registered => self.instances().get(clean.as_ref()).or(registered),
        }
    }

    /// The type registered under the already-normalized `lookup`, a generic
    /// one as it is declared.
    fn registered_type(&self, lookup: &str) -> Option<&TypeInfo> {
        // Resolve type aliases first
        let resolved_type = self
            .type_aliases
            .get(lookup)
            .map(|s| s.as_str())
            .unwrap_or(lookup);

        // Check cache with exact match
        if let Some(info) = self.type_cache.get(resolved_type) {
            return Some(info);
        }
        // Also try the original (normalized) type path
        if let Some(info) = self.type_cache.get(lookup) {
            return Some(info);
        }

        // If not found by exact match, try finding by simple name
        // e.g., "PostType" should match "crate::models::PostType"
        let tails = self.path_tails();
        tails
            .get(resolved_type)
            .or_else(|| tails.get(lookup))
            .and_then(|key| self.type_cache.get(key))
    }

    /// The struct a document means by the name it writes in front of a value,
    /// `name` in `name(..)`: one whose container `#[serde(rename)]` is `name`,
    /// failing that whatever [`Self::get_type_info`] finds under it.
    ///
    /// That is the lookup for a name read *from the document*. A renamed
    /// struct is written under its serde name, which no path the build script
    /// registered ends with, so the `In(..)` written for a `struct Inner`
    /// renamed `In` would otherwise resolve to nothing.
    pub fn get_written_type(&self, name: &str) -> Option<&TypeInfo> {
        self.type_cache
            .values()
            .filter(|info| info.rename.as_deref() == Some(name))
            // Two structs renamed alike are ambiguous; pick one deterministically.
            .min_by(|a, b| a.name.cmp(&b.name))
            .or_else(|| self.get_type_info(name))
    }

    /// Get all types registered with the analyzer
    pub fn get_all_types(&self) -> Vec<&TypeInfo> {
        self.type_cache.values().collect()
    }

    /// Get the number of types registered with the analyzer
    pub fn type_count(&self) -> usize {
        self.type_cache.len()
    }

    /// Check if a type exists in the analyzer
    pub fn has_type(&self, type_path: &str) -> bool {
        self.get_type_info(type_path).is_some()
    }

    /// Validate that all field types referenced in registered types are known.
    ///
    /// This checks that every struct field and enum variant field references
    /// a type that is either:
    /// - A primitive type (bool, i32, String, etc.)
    /// - A standard library generic (Option, Vec, HashMap, etc.)
    /// - A type registered with this analyzer
    ///
    /// A field read through `#[serde(with = "...")]` or
    /// `#[serde(deserialize_with = "...")]` is not asked: its value is never
    /// held to its declared type, so the type has no need to be known. Nor
    /// are the fields of a type with a `Deserialize` of its own
    /// ([`TypeInfo::custom_deserialize`]), which no document writes. A generic
    /// type is asked about as it is used, its parameters being no types.
    ///
    /// # Returns
    /// A list of (type_name, field_name, unknown_type) tuples for any unknown types found.
    pub fn validate_field_types(&self) -> Vec<(String, String, String)> {
        let mut errors = Vec::new();

        // An instance is listed under the way it is written as well.
        let instances = self.instances().iter();
        let instances = instances.filter_map(|(key, info)| (*key == info.name).then_some(info));
        for type_info in self.type_cache.values().chain(instances) {
            if type_info.custom_deserialize || !type_info.generics.is_empty() {
                continue;
            }
            for field in type_info.all_fields() {
                if field.deserialize_with {
                    continue;
                }
                if let Some(unknown) = self.check_field_type_known(&field.type_name) {
                    errors.push((type_info.name.clone(), field.name.clone(), unknown));
                }
            }
        }

        errors
    }

    /// Check if a field type is known, returning the unknown type name if not.
    fn check_field_type_known(&self, type_name: &str) -> Option<String> {
        let clean = normalize_type_name(type_name);

        // A wrapper whose argument a document writes out is only as known as
        // that argument, so the question is asked of the type inside. Ahead of
        // the classification below, which would settle the wrapper itself as a
        // standard-library generic and never look in.
        let wrapped = ["Option<", "Vec<", "Box<", "Rc<", "Arc<"]
            .iter()
            .find_map(|w| clean.strip_prefix(w).and_then(|r| r.strip_suffix('>')));
        if let Some(inner) = wrapped {
            return self.check_field_type_known(inner);
        }

        // Anything the crate doesn't read as a user-defined type — a primitive,
        // a standard-library generic we don't recurse into, a composite, or a
        // `PathBuf`-like type with no generic arguments — is not defined in the
        // workspace this analyzer reads, so its absence from the cache says
        // nothing about the build script.
        if !is_custom_type(&clean) {
            return None;
        }

        match self.get_type_info(&clean) {
            Some(_) => None,
            None => Some(clean.into_owned()),
        }
    }
}

/// How many aliases deep [`expand_type_aliases`] follows one alias into
/// another. Rust rejects a cyclic alias, so this only bounds a cycle handed
/// to [`RustAnalyzer::add_type_alias`] by hand.
const ALIAS_EXPANSION_DEPTH: usize = 8;

/// How many generic types deep [`RustAnalyzer::instances`] goes into the fields
/// of one for the uses it makes of others. Rust rejects a type whose fields
/// make ever larger uses of it (`next: Box<Node<(T, T)>>`) once it is
/// deserialized, so this only bounds one that no document is written for.
const INSTANCE_DEPTH: usize = 8;

impl TypeInfo {
    /// This generic type with `arguments` in place of its parameters, the
    /// ones left out filled in from their defaults. `None` when they don't
    /// pair up.
    fn instantiated(&self, mut arguments: Vec<String>) -> Option<Self> {
        if arguments.len() > self.generics.len() {
            return None;
        }
        // A default may name the parameters before it: `<T, U = Vec<T>>`.
        let substitute = |type_name: &str, arguments: &[String]| {
            replace_paths(type_name, |path, after| {
                let index = self.generics.iter().position(|param| param.name == path)?;
                Some((arguments.get(index)?.clone(), after))
            })
            .unwrap_or_else(|| type_name.to_string())
        };
        for param in &self.generics[arguments.len()..] {
            let default = substitute(param.default.as_deref()?, &arguments);
            arguments.push(normalize_type_name(&default).into_owned());
        }
        let mut instance = Self {
            name: format!("{}<{}>", self.name, arguments.join(",")),
            generics: Vec::new(),
            ..self.clone()
        };
        for field in declared_fields_mut(&mut instance) {
            field.type_name = substitute(&field.type_name, &arguments);
        }
        Some(instance)
    }
}

/// Rewrite the declared type of every field of `type_info`, a variant's
/// fields included, with the aliases in `aliases` expanded.
fn expand_field_aliases(type_info: &mut TypeInfo, aliases: &HashMap<String, String>) {
    if aliases.is_empty() {
        return;
    }
    for field in declared_fields_mut(type_info) {
        if let Some(expanded) =
            expand_type_aliases(&field.type_name, aliases, ALIAS_EXPANSION_DEPTH)
        {
            field.type_name = expanded;
        }
    }
}

/// Every field `type_info` declares, a variant's fields included.
fn declared_fields_mut(type_info: &mut TypeInfo) -> Vec<&mut FieldInfo> {
    match &mut type_info.kind {
        TypeKind::Struct(fields) => fields.iter_mut().collect(),
        TypeKind::Enum(variants) => variants.iter_mut().flat_map(|v| &mut v.fields).collect(),
    }
}

/// `type_name` with every path in it that names one of `aliases` replaced by
/// the alias's target, itself expanded; `None` when nothing in it is an alias.
///
/// The rest of the crate reads a declared type by its spelling — `u16`,
/// `Vec<..>`, `Option<..>` or the name of a registered type — so a field
/// declared through an alias was unrecognisable to every one of those checks
/// and got `unknown-type`, while what was written for it went unchecked.
///
/// A path followed by `<` names a generic alias, registered with its
/// parameters (`crate::ByName<V>`): its arguments are substituted for the
/// parameters in the target, so `ByName<u8>` for
/// `type ByName<V> = HashMap<String, V>` reads as `HashMap<String, u8>`. One
/// that matches no generic alias of as many parameters is left as written, and
/// only its arguments are expanded.
fn expand_type_aliases(
    type_name: &str,
    aliases: &HashMap<String, String>,
    depth: usize,
) -> Option<String> {
    if depth == 0 {
        return None;
    }
    replace_paths(type_name, |path, after| {
        let (arguments, past) = generic_arguments(after).unwrap_or((Vec::new(), after));
        let (params, target) = lookup_alias(path, arguments.len(), aliases)?;
        let target = replace_paths(target, |token, after| {
            let index = params.iter().position(|param| *param == token)?;
            Some((arguments[index].clone(), after))
        })
        .unwrap_or_else(|| target.to_string());
        let expanded = expand_type_aliases(&target, aliases, depth - 1).unwrap_or(target);
        Some((expanded, past))
    })
}

/// `type_name` with paths in it replaced, or `None` when none was. `replace`
/// is given each path and what follows it, and answers with what to write in
/// the path's place and where to carry on from, or `None` to leave it.
fn replace_paths<'a>(
    type_name: &'a str,
    mut replace: impl FnMut(&'a str, &'a str) -> Option<(String, &'a str)>,
) -> Option<String> {
    // A module is named after its file, which may hold a `-`:
    // `crate::bin::my-tool::Config`.
    let is_path_char = |c: char| c.is_alphanumeric() || matches!(c, '_' | ':' | '-');

    let mut out = String::with_capacity(type_name.len());
    let mut changed = false;
    let mut rest = type_name;
    while let Some(start) = rest.find(is_path_char) {
        let (before, from_path) = rest.split_at(start);
        let end = from_path
            .find(|c| !is_path_char(c))
            .unwrap_or(from_path.len());
        let (path, after) = from_path.split_at(end);
        out.push_str(before);
        // The `a` of a lifetime `'a` names no type or module.
        let replacement = match before.ends_with('\'') {
            true => None,
            false => replace(path, after),
        };
        match replacement {
            Some((replacement, past)) => {
                changed = true;
                out.push_str(&replacement);
                rest = past;
            }
            None => {
                out.push_str(path);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    changed.then_some(out)
}

/// The generic arguments `after` opens with, lifetimes dropped, and what
/// follows their closing `>`; `None` when it doesn't open with `<`.
fn generic_arguments(after: &str) -> Option<(Vec<String>, &str)> {
    let list = after.trim_start().strip_prefix('<')?;
    let (arguments, rest) = split_top_level(list, ',');
    let arguments = arguments
        .into_iter()
        .map(|argument| strip_lifetimes(argument.trim()).trim().to_string())
        .filter(|argument| !argument.is_empty())
        .collect();
    Some((arguments, rest.strip_prefix('>')?))
}

/// The parts of a list of type names split at each `separator`, leaving alone
/// the ones nested inside a generic argument list, a tuple or an array —
/// `Vec<(u8, u8)>, u16` has two parts, not three. The list ends at the bracket
/// that closes it, when there is one, and what is left from there on comes
/// second.
pub(crate) fn split_top_level(list: &str, separator: char) -> (Vec<&str>, &str) {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    let mut end = list.len();
    for (offset, c) in list.char_indices() {
        match c {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' if depth == 0 => {
                end = offset;
                break;
            }
            '>' | ')' | ']' => depth -= 1,
            _ if c == separator && depth == 0 => {
                parts.push(&list[start..offset]);
                start = offset + c.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(&list[start..end]);
    (parts, &list[end..])
}

/// The parameters and the target of the alias `path` names that takes `arity`
/// type and const parameters: the one registered under exactly that path, or
/// else one whose path ends in it at a `::` boundary, the way a field
/// declaration names a type by a tail of its path. An alias that takes only
/// lifetimes is registered without parameters, and so has an arity of zero.
fn lookup_alias<'a>(
    path: &str,
    arity: usize,
    aliases: &'a HashMap<String, String>,
) -> Option<(Vec<&'a str>, &'a str)> {
    let path = path.trim_start_matches("::");
    if path.is_empty() {
        return None;
    }
    aliases
        .iter()
        .filter_map(|(alias, target)| {
            let generic = alias.strip_suffix('>').and_then(|a| a.split_once('<'));
            let (name, params) = match generic {
                Some((name, params)) => (name, params.split(',').map(str::trim).collect()),
                None => (alias.as_str(), Vec::new()),
            };
            let prefix = name.strip_suffix(path)?;
            let matches = prefix.is_empty() || prefix.ends_with("::");
            (matches && params.len() == arity).then_some((name, params, target.as_str()))
        })
        // Two aliases sharing the tail resolve to the same one every time,
        // rather than to whichever the map iterates first.
        .min_by_key(|(name, _, _)| (*name != path, *name))
        .map(|(_, params, target)| (params, target))
}

mod rules;
pub use rules::{Bound, LengthMode, Rule};

#[cfg(feature = "analyze")]
mod analyze;

#[cfg(test)]
mod tests {
    use super::*;

    fn registered(path: &str) -> RustAnalyzer {
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: path.to_string(),
            ..Default::default()
        });
        analyzer
    }

    /// A field declaration names a type the way the Rust source spells it,
    /// which is rarely the fully-qualified path the build script registered it
    /// under. Any `::`-delimited tail of that path has to resolve.
    #[test]
    fn test_get_type_info_resolves_any_path_tail() {
        let analyzer = registered("crate::deeply::nested::MyStruct");

        for lookup in [
            "crate::deeply::nested::MyStruct",
            "deeply::nested::MyStruct",
            "nested::MyStruct",
            "MyStruct",
            "crate :: deeply :: nested :: MyStruct",
        ] {
            assert_eq!(
                analyzer.get_type_info(lookup).map(|t| t.name.as_str()),
                Some("crate::deeply::nested::MyStruct"),
                "{lookup} should resolve"
            );
        }

        // A tail has to start at a path segment, not in the middle of one.
        assert!(analyzer.get_type_info("Struct").is_none());
        assert!(analyzer.get_type_info("ested::MyStruct").is_none());
    }

    /// Two modules each defining an `Options` leave the bare name ambiguous.
    /// Which one it resolves to must not depend on the order a `HashMap`
    /// happens to iterate in, which changes with its random seed from one
    /// analyzer — and one server launch — to the next. Every fresh analyzer
    /// gets a fresh seed, so building a few dozen of them would catch it.
    #[test]
    fn test_get_type_info_resolves_a_shared_tail_the_same_way_every_time() {
        for _ in 0..32 {
            let mut analyzer = RustAnalyzer::new();
            for path in [
                "crate::config::b::Options",
                "crate::config::a::Options",
                "crate::config::c::Options",
            ] {
                analyzer.add_type(TypeInfo {
                    name: path.to_string(),
                    ..Default::default()
                });
            }

            for lookup in ["Options", "a::Options", "config::a::Options"] {
                assert_eq!(
                    analyzer.get_type_info(lookup).map(|t| t.name.as_str()),
                    Some("crate::config::a::Options"),
                    "{lookup} should resolve to the path that sorts first"
                );
            }
            // A tail only one of them has still finds that one.
            assert_eq!(
                analyzer
                    .get_type_info("c::Options")
                    .map(|t| t.name.as_str()),
                Some("crate::config::c::Options")
            );
        }
    }

    /// A lifetime is never part of what a RON document writes, and leaving it
    /// in the normalized name left the type unrecognisable: `Cow<'static,str>`
    /// matched no wrapper and `&'astr` no primitive, so both were read as
    /// user-defined types the analyzer had failed to register.
    #[test]
    fn test_normalize_type_name_drops_lifetimes() {
        for (spelled, normalized) in [
            ("& 'a str", "&str"),
            ("&'a str", "&str"),
            ("& 'static str", "&str"),
            ("Cow < 'static , str >", "Cow<str>"),
            ("Cow<'a, str>", "Cow<str>"),
            ("std :: borrow :: Cow < 'a , str >", "Cow<str>"),
            ("Cow<'a, Vec<String>>", "Cow<Vec<String>>"),
            // A list of lifetimes alone leaves no list behind.
            ("Vec < Request < 'a > >", "Vec<Request>"),
            ("Extra<'a>", "Extra"),
            ("Extra < 'a , 'b >", "Extra"),
            ("Extra<'a,>", "Extra"),
            ("Option < Extra < 'a > >", "Option<Extra>"),
            ("Extra<'a, T>", "Extra<T>"),
            // A reference to a user-defined type keeps the path that resolves
            // it; only the lifetime goes.
            ("& 'a crate::config::Server", "&crate::config::Server"),
        ] {
            assert_eq!(normalize_type_name(spelled), normalized, "{spelled}");
        }

        // Nothing to drop: the overwhelmingly common case, which must not
        // allocate a copy of the name to say so.
        assert!(matches!(
            normalize_type_name("Vec<String>"),
            Cow::Borrowed("Vec<String>")
        ));
    }

    /// The standard-library types with no generic arguments to give them away.
    /// Each is absent from the analyzer's cache because it is not defined in
    /// the workspace the analyzer read, which is not the same thing as a type
    /// the build script forgot.
    #[test]
    fn test_std_type_covers_the_names_configs_use() {
        for (name, shape) in [
            ("String", StdShape::Text),
            ("&str", StdShape::Text),
            ("PathBuf", StdShape::Text),
            ("SocketAddr", StdShape::Text),
            ("Ipv6Addr", StdShape::Text),
            ("NonZeroU32", StdShape::Integer),
            ("NonZeroIsize", StdShape::Integer),
            ("Duration", StdShape::Record),
            ("SystemTime", StdShape::Record),
            ("OsString", StdShape::Record),
        ] {
            assert_eq!(std_type(name).map(|s| s.shape), Some(shape), "{name}");
        }

        // A user-defined type, a primitive and a std generic are all none of
        // these: the generics are [`STD_GENERIC_NAMES`]' business, and a name
        // that merely starts like one is nobody's.
        for name in ["Server", "u32", "Vec<String>", "NonZeroThing", "Durations"] {
            assert!(std_type(name).is_none(), "{name}");
        }
    }

    /// The module path in front of one of them is dropped like any other std
    /// name's, since a crate that doesn't import the type writes it out.
    #[test]
    fn test_qualified_std_types_are_unqualified() {
        for (spelled, normalized) in [
            ("std::path::PathBuf", "PathBuf"),
            ("std :: net :: SocketAddr", "SocketAddr"),
            ("std::time::Duration", "Duration"),
            ("std::num::NonZeroU32", "NonZeroU32"),
            ("std::collections::VecDeque<String>", "VecDeque<String>"),
            // A user-defined type keeps its path, which is what distinguishes
            // two types registered under the same final segment.
            ("crate::config::Server", "crate::config::Server"),
            // A name whose final segment *is* a std name loses its path like
            // any other std name, as `crate::config::Option` already did.
            // Harmless because [`RustAnalyzer::get_type_info`] resolves any
            // path tail, so a registered `crate::config::Duration` is still
            // found under the bare `Duration` — and every caller that can
            // consult the analyzer asks it before the standard-library table.
            ("crate::config::Duration", "Duration"),
        ] {
            assert_eq!(normalize_type_name(spelled), normalized, "{spelled}");
        }
    }

    /// A `NonZero<T>` is ranged as its `T`, except that `ron` refuses a `0`
    /// for the unsigned ones outright, so one is the bottom of the range.
    #[test]
    fn test_integer_bounds_of_the_nonzero_family() {
        let bounds = |min, max| Some(IntegerBounds { min, max });
        assert_eq!(integer_bounds("NonZeroU8"), bounds(1, u8::MAX as u128));
        assert_eq!(integer_bounds("NonZeroU32"), bounds(1, u32::MAX as u128));
        assert_eq!(integer_bounds("NonZeroU128"), bounds(1, u128::MAX));
        assert_eq!(
            integer_bounds("NonZeroI32"),
            bounds(i32::MIN as i128, i32::MAX as u128)
        );
        assert_eq!(integer_bounds("NonZeroUsize").map(|b| b.min), Some(1));

        // `NonZero<u32>` is the same type under Rust's other spelling for it,
        // and has to be ranged the same way.
        assert_eq!(integer_bounds("NonZero<u32>"), integer_bounds("NonZeroU32"));
        assert_eq!(integer_bounds("NonZero<i32>"), integer_bounds("NonZeroI32"));
        assert_eq!(
            std_type("NonZero<u32>").map(|s| s.placeholder),
            Some("1"),
            "and offered the same value"
        );

        // Not an integer type, and not one of them just for starting with the
        // name.
        assert_eq!(integer_bounds("NonZeroFoo"), None);
        assert_eq!(integer_bounds("NonZero<Foo>"), None);
        assert_eq!(integer_bounds("PathBuf"), None);
    }

    /// [`RustAnalyzer::validate_field_types`] is the build script's own view of
    /// "did I forget a source file?", and it has to agree with the LSP's: a
    /// `PathBuf` field is not a missing source file.
    #[test]
    fn test_validate_field_types_accepts_std_types() {
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "crate::Config".to_string(),
            kind: TypeKind::Struct(
                [
                    "PathBuf",
                    "std::path::PathBuf",
                    "Option<PathBuf>",
                    "Vec<SocketAddr>",
                    "NonZeroU32",
                    "Duration",
                    "VecDeque<String>",
                    "Cow<'static, str>",
                    "&'a str",
                ]
                .iter()
                .enumerate()
                .map(|(i, type_name)| FieldInfo {
                    name: format!("f{i}"),
                    type_name: type_name.to_string(),
                    ..Default::default()
                })
                .collect(),
            ),
            ..Default::default()
        });

        assert_eq!(analyzer.validate_field_types(), Vec::new());
    }

    /// Same again for the composites: a tuple, a fixed-size array, a slice and
    /// a reference are none of them names the analyzer could have registered,
    /// and the LSP has classified them as standard-library types since it
    /// stopped reporting `unknown-type` on the values written for them. The
    /// build script's own check was still reading each as a user-defined type
    /// it had failed to see, so a crate with a `(String, u16)` field was told
    /// it had forgotten a source file it never had.
    #[test]
    fn test_validate_field_types_accepts_std_composites() {
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "crate::Config".to_string(),
            kind: TypeKind::Struct(
                [
                    "(String, u16)",
                    "[u32; 3]",
                    "[u8]",
                    "&[u8]",
                    "()",
                    "&u32",
                    "Option<(String, u16)>",
                    "Vec<[u32; 3]>",
                ]
                .iter()
                .enumerate()
                .map(|(i, type_name)| FieldInfo {
                    name: format!("f{i}"),
                    type_name: type_name.to_string(),
                    ..Default::default()
                })
                .collect(),
            ),
            ..Default::default()
        });

        assert_eq!(analyzer.validate_field_types(), Vec::new());
    }

    /// A field read by the consumer's own function is never held to its
    /// declared type, so a type from a crate the build script cannot read
    /// (`time::OffsetDateTime` behind `time::serde::rfc3339`) is not a source
    /// file it forgot.
    #[test]
    fn test_validate_field_types_skips_a_custom_deserialized_field() {
        let field = |name: &str, deserialize_with| FieldInfo {
            name: name.to_string(),
            type_name: "OffsetDateTime".to_string(),
            deserialize_with,
            ..Default::default()
        };
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "crate::Config".to_string(),
            kind: TypeKind::Struct(vec![field("started", true), field("stopped", false)]),
            ..Default::default()
        });

        assert_eq!(
            analyzer.validate_field_types(),
            vec![(
                "crate::Config".to_string(),
                "stopped".to_string(),
                "OffsetDateTime".to_string()
            )]
        );
    }

    /// Nor are the fields of a type with a `Deserialize` of its own, which no
    /// document writes: the `Regex` inside a pattern parsed from a string is
    /// not a source file the build script forgot.
    #[test]
    fn test_validate_field_types_skips_a_custom_deserialized_type() {
        let pattern = |name: &str, custom_deserialize| TypeInfo {
            name: name.to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "regex".to_string(),
                type_name: "Regex".to_string(),
                ..Default::default()
            }]),
            custom_deserialize,
            ..Default::default()
        };
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(pattern("crate::Pattern", true));
        analyzer.add_type(pattern("crate::Derived", false));

        assert_eq!(
            analyzer.validate_field_types(),
            vec![(
                "crate::Derived".to_string(),
                "regex".to_string(),
                "Regex".to_string()
            )]
        );
    }

    /// `ron::Value`, `serde_json::Value` and `ron::Map` live in crates the
    /// build script can't read, and need no definition: they take any value,
    /// or any map. A `Value` of the consumer's own is still asked about.
    #[test]
    fn test_validate_field_types_knows_the_any_value_types() {
        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "crate::Config".to_string(),
            kind: TypeKind::Struct(vec![
                field("a", "ron::Value"),
                field("b", "Option<ron::value::Value>"),
                field("c", "Vec<serde_json::Value>"),
                field(
                    "d",
                    "std::collections::HashMap<String, serde_json::value::Value>",
                ),
                field("e", "ron::Map"),
                field("f", "Value"),
            ]),
            ..Default::default()
        });

        assert_eq!(
            analyzer.validate_field_types(),
            vec![(
                "crate::Config".to_string(),
                "f".to_string(),
                "Value".to_string()
            )]
        );
    }

    /// The one thing the check is for is still reported, through the wrappers
    /// whose argument a document writes out.
    #[test]
    fn test_validate_field_types_reports_an_unregistered_type() {
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "crate::Config".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "server".to_string(),
                    type_name: "Server".to_string(),
                    ..Default::default()
                },
                FieldInfo {
                    name: "backups".to_string(),
                    type_name: "Vec<Option<Backup>>".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        });

        let unknown = |field: &str, type_name: &str| {
            (
                "crate::Config".to_string(),
                field.to_string(),
                type_name.to_string(),
            )
        };
        assert_eq!(
            analyzer.validate_field_types(),
            vec![unknown("server", "Server"), unknown("backups", "Backup")]
        );
    }

    /// A field declared `std::option::Option<T>` — the spelling a crate that
    /// doesn't rely on the prelude uses — is as optional as a bare
    /// `Option<T>`. Reading only the bare spelling reported it as a
    /// `missing-required-field` on a document serde deserializes happily.
    #[test]
    fn test_is_optional_reads_a_qualified_option() {
        let optional = |type_name: &str| {
            FieldInfo {
                type_name: type_name.to_string(),
                ..Default::default()
            }
            .is_optional()
        };

        assert!(optional("Option<u64>"));
        assert!(optional("std::option::Option<u64>"));
        assert!(optional("core::option::Option<u64>"));
        assert!(optional("std :: option :: Option < u64 >"));

        assert!(!optional("u64"));
        // A user-defined type whose name merely ends in `Option` is not one.
        assert!(!optional("crate::config::MyOption<u64>"));
    }

    /// Unqualifying std names must not cost a registered type its own path:
    /// `crate::config::Box` is a user type that happens to share a final
    /// segment with a std one, and the path is what identifies it.
    #[test]
    fn test_get_type_info_resolves_a_user_type_named_like_a_std_one() {
        let analyzer = registered("crate::config::Box");

        for lookup in ["crate::config::Box", "config::Box", "Box"] {
            assert_eq!(
                analyzer.get_type_info(lookup).map(|t| t.name.as_str()),
                Some("crate::config::Box"),
                "{lookup} should resolve"
            );
        }
    }

    /// Tail lookups are answered from an index built on first use, so every way
    /// of changing the registered types has to invalidate it. Looking a type up
    /// before the change is what makes the stale index observable.
    #[test]
    fn test_get_type_info_sees_changes_after_a_lookup() {
        let mut analyzer = registered("crate::config::First");
        assert!(analyzer.get_type_info("First").is_some());

        analyzer.add_type(TypeInfo {
            name: "crate::config::Second".to_string(),
            ..Default::default()
        });
        assert!(
            analyzer.get_type_info("Second").is_some(),
            "a type added after a lookup is still found by its tail"
        );

        analyzer.remove_type("crate::config::Second");
        assert!(
            analyzer.get_type_info("Second").is_none(),
            "a removed type is not found by its tail"
        );

        analyzer.clear();
        assert!(
            analyzer.get_type_info("First").is_none(),
            "a cleared analyzer resolves nothing"
        );
    }

    /// A type's effective fields are answered from an index built on first
    /// use, so redefining the type has to invalidate it — otherwise the
    /// validator keeps checking documents against the fields the type used to
    /// have. Asking once before the change is what makes a stale index
    /// observable.
    #[test]
    fn test_effective_fields_sees_changes_after_a_lookup() {
        let mut analyzer = RustAnalyzer::new();
        let with_fields = |fields: Vec<&str>| TypeInfo {
            name: "crate::config::Config".to_string(),
            kind: TypeKind::Struct(
                fields
                    .into_iter()
                    .map(|name| FieldInfo {
                        name: name.to_string(),
                        type_name: "bool".to_string(),
                        ..Default::default()
                    })
                    .collect(),
            ),
            ..Default::default()
        };

        analyzer.add_type(with_fields(vec!["host"]));
        let config = analyzer.get_type_info("Config").unwrap().clone();
        assert_eq!(
            analyzer
                .effective_fields(&config)
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            ["host"]
        );

        analyzer.add_type(with_fields(vec!["host", "port"]));
        let config = analyzer.get_type_info("Config").unwrap().clone();
        assert_eq!(
            analyzer
                .effective_fields(&config)
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            ["host", "port"],
            "a redefined type's new fields are what the walk is given"
        );

        // Unregistering the type leaves the index with nothing to say about
        // it, so the answer comes from the `TypeInfo` handed in rather than
        // from a leftover entry under the same name.
        analyzer.remove_type("crate::config::Config");
        assert_eq!(
            analyzer
                .effective_fields(&with_fields(vec!["replacement"]))
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            ["replacement"],
            "a removed type is not answered from the index it used to be in"
        );
    }

    /// A type the analyzer never registered still has to answer for its
    /// fields: the root type can be handed straight to the validator.
    #[test]
    fn test_effective_fields_of_an_unregistered_type() {
        let analyzer = RustAnalyzer::new();
        let config = TypeInfo {
            name: "crate::config::Config".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "host".to_string(),
                type_name: "String".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        };

        assert_eq!(
            analyzer
                .effective_fields(&config)
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            ["host"]
        );
    }

    /// An alias is resolved before the type path is looked up, including when
    /// what it resolves to is only a tail of a registered path.
    #[test]
    fn test_get_type_info_resolves_alias_by_tail() {
        let mut analyzer = registered("crate::config::Target");
        analyzer.add_type_alias("crate::Alias", "Target");

        assert_eq!(
            analyzer
                .get_type_info("crate::Alias")
                .map(|t| t.name.as_str()),
            Some("crate::config::Target")
        );
    }

    /// A generic alias registered with its parameters has a use's arguments
    /// put in their place — by whole path segments only, so a `V` inside
    /// `Vec` stays put — while a use with the wrong number of arguments, or
    /// one naming no alias, is left alone.
    #[test]
    fn test_generic_alias_instantiated_with_its_arguments() {
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type_alias("crate::ByName<V>", "HashMap<String, Vec<V>>");
        analyzer.add_type_alias("crate::Pair<A, B>", "(A, B)");
        analyzer.add_type(TypeInfo {
            name: "crate::Config".to_string(),
            kind: TypeKind::Struct(
                [
                    "ByName<u8>",
                    "Option<crate::ByName<Pair<u8, Vec<(u8, u16)>>>>",
                    "Pair<u8>",
                    "Other<u8>",
                ]
                .into_iter()
                .map(|type_name| FieldInfo {
                    type_name: type_name.to_string(),
                    ..Default::default()
                })
                .collect(),
            ),
            ..Default::default()
        });

        let TypeKind::Struct(fields) = &analyzer.get_type_info("crate::Config").unwrap().kind
        else {
            panic!("struct");
        };
        assert_eq!(
            fields
                .iter()
                .map(|f| f.type_name.as_str())
                .collect::<Vec<_>>(),
            [
                "HashMap<String, Vec<u8>>",
                "Option<HashMap<String, Vec<(u8, Vec<(u8, u16)>)>>>",
                "Pair<u8>",
                "Other<u8>",
            ]
        );
    }

    /// A type whose fields make ever larger uses of it is no type serde can
    /// deserialize, and looking one up has to end all the same.
    #[test]
    fn test_ever_larger_uses_of_a_generic_type_end() {
        let mut analyzer = RustAnalyzer::new();
        let type_with = |name: &str, generics: &[&str], type_name: &str| TypeInfo {
            name: name.to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "next".to_string(),
                type_name: type_name.to_string(),
                ..Default::default()
            }]),
            generics: generics
                .iter()
                .map(|name| GenericParam {
                    name: name.to_string(),
                    default: None,
                })
                .collect(),
            ..Default::default()
        };
        analyzer.add_type(type_with("crate::Node", &["T"], "Box<Node<(T, T)>>"));
        analyzer.add_type(type_with("crate::Config", &[], "Node<u8>"));

        let node = analyzer.get_type_info("Node<u8>").unwrap();
        assert_eq!(node.name, "crate::Node<u8>");
        assert_eq!(node.fields().unwrap()[0].type_name, "Box<Node<(u8, u8)>>");
        // Arguments that don't pair up with the parameters name no use of it.
        assert!(analyzer.get_type_info("Node<u8,u8>").is_none());
    }
}
