//! Resolving the values of a RON document to the types they are written for.
use super::tree_sitter_parser::{is_struct_value, positional_values};
use super::ts_utils;
use super::type_utils::{
    MAX_WRAPPER_DEPTH, NewtypePayload, TRANSPARENT_WRAPPERS, WrittenFields, array_element_type,
    extract_inner_type, is_option_through_wrappers, map_entry_types, newtype_payload,
    normalize_type, position_types, variant_written_fields, wrapped_type,
};
use super::untagged::{enum_held_by, named_fields, untagged_variants};
use crate::rust_analyzer::{EnumVariant, FieldInfo, RustAnalyzer, TypeInfo, TypeKind};
use std::borrow::Cow;
use tree_sitter::{Node, Tree};

/// Where a walk down a document's parse tree has got to, by type: what
/// resolves a position to the type owning the fields there.
///
/// A walk starts at the tree's root with [`Place::root`] and steps from a node
/// to one of its children with [`Place::child`]. Each step costs one lookup,
/// where resolving a node on its own means walking to it from the root.
///
/// Every type is one of the analyzer's own registered types, borrowed from it
/// rather than copied.
#[derive(Clone)]
pub struct Place<'a> {
    pub analyzer: &'a RustAnalyzer,
    /// The type owning the fields here: that of the innermost struct value the
    /// place is in, or in none, that of the document's root value. `None` when
    /// it doesn't resolve.
    pub owner: Option<&'a TypeInfo>,
    /// The variant whose own fields those are, when the owner is an enum.
    variant: Option<&'a EnumVariant>,
    /// The `#[serde(untagged)]` enum the innermost struct value is written for,
    /// when it is one. The fields here are then those of the variant that what
    /// is written comes closest to.
    pub untagged: Option<&'a TypeInfo>,
    /// Whether the place is in the struct value written for an untagged enum,
    /// or in one nested in it, where no struct takes a name in front.
    pub nameless: bool,
    /// Whether the place is in a struct value at all.
    pub in_struct_value: bool,
    /// The type declared for the value here by what it is written in: a field,
    /// a position, a map entry, an array, a `Some(..)`. The last two pass on
    /// the type declared for them when it is none that is written that way, as
    /// what is inside is most likely a value of it.
    declared: Option<Cow<'a, str>>,
}

impl<'a> Place<'a> {
    /// The place of `node`, the root of a document's tree, given the type
    /// `root` of the document's root value.
    pub fn root(analyzer: &'a RustAnalyzer, root: Option<&'a TypeInfo>) -> Self {
        Place {
            analyzer,
            owner: root,
            variant: None,
            untagged: None,
            nameless: false,
            in_struct_value: false,
            declared: root.map(|root| Cow::Borrowed(root.name.as_str())),
        }
    }

    /// The place of `node`, a node of `tree`, given the type `root` of the
    /// document's root value.
    pub fn at(
        analyzer: &'a RustAnalyzer,
        root: Option<&'a TypeInfo>,
        tree: &Tree,
        node: &Node,
        content: &str,
    ) -> Self {
        let mut place = Place::root(analyzer, root);
        for step in ts_utils::ancestor_chain(tree, *node).windows(2) {
            let [node, child] = step else { continue };
            let position = positional_values(node, content)
                .iter()
                .position(|value| value.id() == child.id());
            place = place.child(node, child, content, position);
        }
        place
    }

    /// The place of `child`, one of `node`'s children, given that `self` is
    /// `node`'s own. `position` is where `child` is among
    /// [`positional_values`] of `node`, when it is one of them.
    pub fn child(&self, node: &Node, child: &Node, content: &str, position: Option<usize>) -> Self {
        let declared = match node.kind() {
            "field" => ts_utils::field_name(node, content)
                .and_then(|name| self.field_written_as(name))
                .map(|field| Cow::Borrowed(field.type_name.as_str())),
            "map_entry" => {
                // The key is the entry's first value, whether or not the rest
                // of the entry has been typed yet.
                let mut walk = node.walk();
                let key = node
                    .named_children(&mut walk)
                    .find(|value| !ts_utils::is_comment(value) && !value.is_missing());
                let slot = match key {
                    Some(key) if key.id() == child.id() => Slot::MapKey,
                    _ => Slot::MapValue,
                };
                self.declared_inside(slot).map(Cow::Owned)
            }
            // A tuple struct's or a tuple variant's values, in order.
            "struct" if !ts_utils::is_some(node, content) => {
                self.owner.zip(position).and_then(|(owner, position)| {
                    let (fields, _) = written_fields(owner, node, content, self.analyzer)?;
                    let (_, field) = fields.get(position)?;
                    field
                        .is_positional()
                        .then(|| Cow::Owned(field.type_name.clone()))
                })
            }
            "struct" if !is_struct_value(node, content) => self
                .declared_inside(Slot::Some)
                .and_then(|held| {
                    let index = position.unwrap_or(0);
                    type_in_some(self.analyzer, held, index, Some(child), content)
                })
                .map(Cow::Owned)
                .or_else(|| self.declared.clone()),
            _ => match (ts_utils::value_kind(node, content), position) {
                ("array", _) => self
                    .declared_inside(Slot::Element)
                    .map(Cow::Owned)
                    .or_else(|| self.declared.clone()),
                (_, Some(position)) => self
                    .declared_inside(Slot::Position(position))
                    .map(Cow::Owned),
                (_, None) => self.declared.clone(),
            },
        };
        let place = Place {
            declared,
            ..self.clone()
        };
        if !is_struct_value(child, content) {
            return place;
        }
        let owner = place.struct_type(child, content);
        let untagged = owner.filter(|owner| owner.untagged);
        let (owner, variant) = match untagged {
            Some(info) => {
                let written = Vec::from_iter(ts_utils::struct_field_names(child, content));
                let closest = named_fields(info, &written, self.analyzer)
                    .into_iter()
                    .next();
                closest.map_or((owner, None), |named| (Some(named.owner), named.variant))
            }
            None => (
                owner,
                owner
                    .zip(ts_utils::struct_name(child, content))
                    .and_then(|(owner, name)| owner.find_variant(name)),
            ),
        };
        Place {
            owner,
            variant,
            untagged,
            nameless: place.nameless || untagged.is_some(),
            in_struct_value: true,
            ..place
        }
    }

    /// The type declared for the value in `slot` of the one here.
    fn declared_inside(&self, slot: Slot) -> Option<String> {
        type_inside(self.analyzer, self.declared.as_deref()?, slot)
    }

    /// The field a document names `name` among the fields here.
    pub fn field_written_as(&self, name: &str) -> Option<&'a FieldInfo> {
        match self.variant {
            Some(variant) => variant.field_written_as(name),
            None => self.analyzer.field_written_as(self.owner?, name),
        }
    }

    /// The type a struct or enum value written here is declared as (see
    /// [`value_type`]).
    pub fn value_type(&self) -> Option<&'a TypeInfo> {
        value_type(self.analyzer, self.declared.as_deref()?)
    }

    /// The type owning the fields of the struct value `node`, written here.
    fn struct_type(&self, node: &Node, content: &str) -> Option<&'a TypeInfo> {
        let owner = self.owner?;
        // The document's root value, except for a root type that is a newtype
        // or a tuple struct. That is written as the value it holds or as its
        // values in order, so the struct value may be any number of steps
        // inside the root value, `[(host: "a")]` for a `Servers(Vec<Server>)`,
        // and resolves as it would in a field declared as the root type.
        let is_root = !self.in_struct_value && !owner.is_positional();
        // `Some(a: 1)` names no type: it is the `Option`'s value, as `(a: 1)`
        // would be.
        let name =
            ts_utils::struct_name(node, content).filter(|_| !ts_utils::is_some(node, content));
        let declared = match is_root {
            true => Some(owner),
            false => self.value_type(),
        };
        let Some(name) = name else {
            return declared;
        };
        let declared = declared.map(|declared| {
            enum_held_by(declared, name, self.analyzer)
                .filter(|_| declared.untagged)
                .unwrap_or(declared)
        });
        let named = declared
            .filter(|declared| is_root || is_written_with(declared, name))
            .or_else(|| guess_by_type_name(self.analyzer, owner, name))?;
        // A newtype variant holding a struct is written with that struct's
        // fields in the variant's own parentheses (`unwrap_variant_newtypes`):
        // the fields inside `Run(..)` are those of the `Inner` it holds. Not
        // when it holds an `Option` written out, `Opt(Some(..))`.
        let held = named
            .find_variant(name)
            .and_then(|variant| variant.newtype_field())
            .filter(|held| {
                ts_utils::option_spelled_in(node, content, &held.type_name, self.analyzer).is_none()
            });
        match held.map(|held| newtype_payload(&held.type_name, self.analyzer)) {
            Some(NewtypePayload::Struct(inner) | NewtypePayload::Untagged(inner)) => Some(inner),
            _ => Some(named),
        }
    }
}

/// What is written in the parentheses of `node`, a value of the type `info`: a
/// struct's own fields, or those of the variant `node` names (see
/// [`variant_written_fields`]). `None` when `info` is an enum and `node` names
/// none of its variants.
///
/// An `Option` written out in a newtype variant, `Opt(None)` or
/// `Opt(Some(1, 2))`, is the one value the variant holds, not the fields of
/// what the `Option` does.
pub fn written_fields<'a>(
    info: &TypeInfo,
    node: &Node,
    content: &str,
    analyzer: &'a RustAnalyzer,
) -> Option<WrittenFields<'a>> {
    if let TypeKind::Struct(_) = info.kind {
        return Some((analyzer.effective_fields(info), info.has_default));
    }
    let variant = info.find_variant(ts_utils::struct_name(node, content)?)?;
    let option_written_out = variant.newtype_field().is_some_and(|held| {
        ts_utils::option_spelled_in(node, content, &held.type_name, analyzer).is_some()
    });
    Some(match option_written_out {
        true => (Cow::Owned(variant.effective_fields()), info.has_default),
        false => variant_written_fields(info, variant, analyzer),
    })
}

/// How far [`layers`] sees into a type. Each sees through everything the ones
/// before it do.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Through {
    /// What a document never writes: the [`TRANSPARENT_WRAPPERS`] and the
    /// registered newtype structs (`unwrap_newtypes`).
    Unwritten,
    /// An `Option`, to what it holds.
    Option,
    /// A sequence or a set, to its elements, and a map, to its values.
    Contents,
}

/// `type_name`, then the type it wraps, then the type that one wraps, and so
/// on inwards for as long as `through` sees through what is there: for an
/// `Option<Box<Inner>>`, itself, `Box<Inner>` and `Inner`.
///
/// Each is normalized in turn. The type arguments keep the module paths the
/// source wrote, which only the outermost name is stripped of: an
/// `Option<std::collections::HashMap<String, Server>>` holds a map that is
/// recognised as one only once it is normalized itself.
fn layers(
    analyzer: &RustAnalyzer,
    type_name: &str,
    through: Through,
) -> impl Iterator<Item = String> {
    let outermost = normalize_type(type_name).into_owned();
    std::iter::successors(Some(outermost), move |clean| {
        let inner = newtype_held(analyzer, clean)
            .or_else(|| wrapped_type(clean, &TRANSPARENT_WRAPPERS))
            .or_else(|| extract_inner_type(clean, "Option<").filter(|_| through >= Through::Option))
            .or_else(|| array_element_type(clean).filter(|_| through >= Through::Contents))
            .or_else(|| {
                map_entry_types(clean)
                    .filter(|_| through >= Through::Contents)
                    .map(|(_, value)| value)
            })?;
        Some(normalize_type(inner).into_owned())
    })
    .take(MAX_WRAPPER_DEPTH)
}

/// Where in the container around it a value is written.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Slot {
    /// An element of a sequence or set, written `[...]`.
    Element,
    /// The key of a map entry, written `{key: value}`.
    MapKey,
    /// The value of a map entry.
    MapValue,
    /// The element at this position of a tuple or a fixed-size array, both
    /// written `(a, b, ...)`.
    Position(usize),
    /// In an `Option`'s `Some(...)`. See [`type_in_some`] for what is declared
    /// for each of several values there.
    Some,
}

/// The type declared for the value in `slot` of a value of `type_name`, or
/// `None` when that is not a type written as such a container.
///
/// What a document writes straight through is seen through on the way: a `Box`,
/// a newtype struct (the `[..]` of a `Tags(Vec<Tag>)`) and, for any container
/// but its own `Some(..)`, an `Option`. An untagged enum is written as such a
/// container when one of its variants holds one, and the first that does
/// answers for it.
pub fn type_inside(analyzer: &RustAnalyzer, type_name: &str, slot: Slot) -> Option<String> {
    let clean = written_through(type_name, analyzer, slot != Slot::Some);
    match slot {
        Slot::Element => array_element_type(&clean),
        Slot::MapKey => map_entry_types(&clean).map(|(key, _)| key),
        Slot::MapValue => map_entry_types(&clean).map(|(_, value)| value),
        Slot::Position(index) => {
            position_types(&clean, analyzer).and_then(|positions| positions.get(index).copied())
        }
        Slot::Some => extract_inner_type(&clean, "Option<"),
    }
    .map(str::to_string)
    .or_else(|| {
        let info = analyzer
            .get_type_info(&clean)
            .filter(|info| info.untagged)?;
        untagged_variants(info, analyzer)
            .into_iter()
            .find_map(|(_, variant)| match (variant.newtype_field(), slot) {
                (Some(held), _) => type_inside(analyzer, &held.type_name, slot),
                (None, Slot::Position(index)) => {
                    let mut written = variant.fields.iter().filter(|field| !field.skip);
                    let field = written.nth(index).filter(|field| field.is_positional())?;
                    Some(field.type_name.clone())
                }
                _ => None,
            })
    })
}

/// The type declared for `value`, the one at `index` in a `Some(..)` of an
/// `Option<held>`: `held`, or if that is a tuple, whose values go straight in
/// the `Some` (`unwrap_variant_newtypes`), the type of that position of it.
pub fn type_in_some(
    analyzer: &RustAnalyzer,
    held: String,
    index: usize,
    value: Option<&Node>,
    content: &str,
) -> Option<String> {
    // `Some(Some(..))` is the inner `Option`'s own spelling.
    if value.is_some_and(|value| ts_utils::is_some(value, content))
        && is_option_through_wrappers(&held, analyzer)
    {
        return Some(held);
    }
    match newtype_payload(&held, analyzer) {
        NewtypePayload::Tuple { fields, .. } => Some(fields.get(index)?.type_name.clone()),
        _ => Some(held),
    }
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
    let through = match through_option {
        true => Through::Option,
        false => Through::Unwritten,
    };
    layers(analyzer, type_name, through)
        .last()
        .unwrap_or_default()
}

/// Whether removing everything a document writes straight through from around
/// `type_name`, as [`written_through`] does, never arrives at a type to write:
/// a newtype struct that holds itself, like a `Chain(Option<Box<Chain>>)` seen
/// through its `Option`. Following such a type without taking anything from
/// the document would go round forever.
pub fn holds_itself(type_name: &str, analyzer: &RustAnalyzer, through_option: bool) -> bool {
    let through = match through_option {
        true => Through::Option,
        false => Through::Unwritten,
    };
    layers(analyzer, type_name, through).count() == MAX_WRAPPER_DEPTH
}

/// Guess the type of a struct value written with `name` and nested in `info`,
/// for one that isn't of the type its place declares: the type of that name, and failing that the first one
/// that anything in `info` declares and that has such a variant.
fn guess_by_type_name<'a>(
    analyzer: &'a RustAnalyzer,
    info: &TypeInfo,
    name: &str,
) -> Option<&'a TypeInfo> {
    analyzer
        .get_written_type(name)
        .or_else(|| {
            info.all_fields()
                .filter_map(|field| value_type(analyzer, &field.type_name))
                .find(|declared| is_written_with(declared, name))
        })
        // Last, since nothing the workspace defines may be shadowed by it.
        .or_else(|| std_record_type(name))
}

/// Whether a value of `info` is written with `name` in front of its
/// parentheses: an enum's with that of a variant, a struct's with its own.
fn is_written_with(info: &TypeInfo, name: &str) -> bool {
    info.find_variant(name).is_some() || info.written_name() == name
}

/// The type named `clean`, an already-normalized type name: the one the
/// analyzer registered, or failing that the standard-library type `ron` reads
/// as a struct or an enum — see [`std_record_type`].
pub fn registered_or_std_record<'a>(
    analyzer: &'a RustAnalyzer,
    clean: &str,
) -> Option<&'a TypeInfo> {
    analyzer
        .get_type_info(clean)
        .or_else(|| std_record_type(clean))
}

/// The definition of a standard-library type that `ron` reads as a struct of
/// its own, `Duration` as `(secs: 0, nanos: 0)` and `SystemTime` as
/// `(secs_since_epoch: 0, nanos_since_epoch: 0)`, or as an enum, `OsString` as
/// `Unix([104, 105])`, or `None` for any other name.
///
/// Nothing in `std` is ever registered with the analyzer, so a value of either
/// had no type to resolve to. A cursor inside `timeout: (|)` was completed as
/// the field's value and offered the whole `(secs: 0, nanos: 0)` again — into
/// parentheses already written, making `((secs: 0, nanos: 0))` — and one inside
/// `timeout: (secs: 1, |)` was offered nothing, not even the `nanos` that is
/// still missing. With these the two are completed, described, validated and
/// filled in like any struct of the consumer's own.
///
/// A type of the consumer's own that shares the name is still found first, by
/// [`registered_or_std_record`].
fn std_record_type(type_name: &str) -> Option<&'static TypeInfo> {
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

    // serde declares both variants on every platform but refuses the other
    // one's ("cannot deserialize Windows OS string on Unix"). The server is
    // part of the application, so it runs where the document is read.
    static OS_STRING: LazyLock<TypeInfo> = LazyLock::new(|| {
        let (variant, unit, docs) = match cfg!(windows) {
            true => ("Windows", "u16", "The string's UTF-16 code units."),
            false => ("Unix", "u8", "The string's bytes."),
        };
        TypeInfo {
            name: "OsString".to_string(),
            docs: Some("`std::ffi::OsString`, as serde writes it.".to_string()),
            kind: TypeKind::Enum(vec![EnumVariant {
                name: variant.to_string(),
                fields: vec![FieldInfo {
                    name: "0".to_string(),
                    type_name: format!("Vec<{unit}>"),
                    ..Default::default()
                }],
                docs: Some(docs.to_string()),
                ..Default::default()
            }]),
            ..Default::default()
        }
    });

    match type_name {
        "Duration" => Some(&DURATION),
        "OsString" | "OsStr" => Some(&OS_STRING),
        "SystemTime" => Some(&SYSTEM_TIME),
        _ => None,
    }
}

/// The type a struct or enum value written for a field declared as
/// `type_name` belongs to (see [`registered_or_std_record`]), seeing through
/// every wrapper on the way down — the way diagnostics recurse into a field's
/// value.
///
/// A value of `Option<Box<Inner>>` is written `(a: 1)`, an element of
/// `Vec<Backend>` is written `Local(root: "/")`, and a value of
/// `HashMap<String, Limits>` is written `{"a": (max: 1)}`: what sits inside is
/// a value of `Inner`, `Backend` and `Limits` respectively. Stripping a single
/// generic layer stopped at `Box<Inner>`, and a map's `String,Limits` named no
/// type at all, so hover, completion and go-to-definition found nothing there.
///
/// A newtype struct is not an answer, being written as what it holds
/// (`unwrap_newtypes`): the `(a: 1)` of a field declared `Wrap(Inner)` is an
/// `Inner`.
pub fn value_type<'a>(analyzer: &'a RustAnalyzer, type_name: &str) -> Option<&'a TypeInfo> {
    layers(analyzer, type_name, Through::Contents)
        .filter_map(|clean| registered_or_std_record(analyzer, &clean))
        .find(|info| info.newtype_field().is_none())
}

// The types are read from Rust source, as a build script reads them.
#[cfg(all(test, feature = "analyze"))]
mod tests {
    use super::*;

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
            choice: (u8, Cache),
            maybe_choice: Option<(u8, Vec<Cache>)>,
            by_cache: BTreeMap<Cache, LogTarget>,
            both: Both,
            source: Source,
            clear: Option<Clear>,
            clears: Clears,
        }
        #[serde(transparent)]
        pub struct Clear { prod: Prod }
        #[serde(transparent)]
        pub struct Clears { #[serde(skip)] seen: bool, all: Vec<Clear> }
        pub enum Source { Local { from: Prod }, Remote { from: Region } }
        pub enum Both { Of(LogTarget, Cache), Held((LogTarget, Cache)) }
        pub enum Step { Run(Prod), Pr(Pair), Opt(Option<Box<Prod>>), Held(Wrapped), Seen(Clear) }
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
        owner_in("Config", document)
    }

    /// [`owner_at`] for a document whose root value is a `root`.
    fn owner_in(root: &str, document: &str) -> Option<String> {
        let mut analyzer = RustAnalyzer::with_root_type(root);
        analyzer.add_source_with_prefix("crate", SOURCE).unwrap();

        let cursor = document.find('|').expect("a `|` marks the cursor");
        let content = document.replacen('|', "", 1);
        let tree = ts_utils::parse(&content);
        let node = tree
            .root_node()
            .descendant_for_byte_range(cursor, cursor)
            .unwrap();
        let root = analyzer.root_type_info();
        let place = Place::at(&analyzer, root, &tree, &node, &content);
        place.owner.map(|info| info.name.clone())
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

    /// Two variants may each declare a field of the same name, and the value
    /// written for one is of the type the variant around it declares. The first
    /// variant with a field of that name used to answer for all of them.
    #[test]
    fn test_field_resolves_in_the_variant_it_is_written_in() {
        for (document, expected) in [
            ("Config(source: Local(from: (region: |)))", "crate::Prod"),
            ("Config(source: Remote(from: (name: |)))", "crate::Region"),
        ] {
            assert_eq!(owner_at(document).as_deref(), Some(expected), "{document}");
        }
        assert_eq!(
            owner_in("Source", "Remote(from: (name: |))").as_deref(),
            Some("crate::Region")
        );
    }

    /// The fields in a newtype variant's parentheses are the held struct's in
    /// the document's root value too, where they resolved to the enum.
    #[test]
    fn test_root_newtype_variant_resolves_to_the_struct_it_holds() {
        assert_eq!(owner_in("Step", "Run(|)").as_deref(), Some("crate::Prod"));
        assert_eq!(owner_in("Mode", "Prod(|)").as_deref(), Some("crate::Mode"));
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

    /// A named value written in a position, or as a map key, is a value of the
    /// type declared there too. Its field's whole type was asked for a variant
    /// of that name, which a tuple has none of, and then every other field: the
    /// `File(..)` of `choice: (1, File(..))` was taken for the `LogTarget` of
    /// `log`, whose `path` completion then offered in it. An enum no other
    /// field is declared as resolved to nothing at all.
    #[test]
    fn test_named_value_in_a_position_resolves_to_the_position_type() {
        for (document, expected) in [
            ("Config(choice: (1, File(|)))", "crate::Cache"),
            ("Config(maybe_choice: Some(1, [File(|)]))", "crate::Cache"),
            ("Config(maybe_choice: (1, [File(|)]))", "crate::Cache"),
            ("Config(by_cache: {File(|): Stderr})", "crate::Cache"),
            ("Config(by_cache: {Memory: File(|)})", "crate::LogTarget"),
            ("Config(both: Of(File(|), Memory))", "crate::LogTarget"),
            ("Config(both: Of(Stderr, File(|)))", "crate::Cache"),
            ("Config(both: Held(Stderr, File(|)))", "crate::Cache"),
            // A name the position doesn't declare still falls back to the type
            // it names.
            ("Config(choice: (1, Prod(|)))", "crate::Prod"),
        ] {
            assert_eq!(owner_at(document).as_deref(), Some(expected), "{document}");
        }
    }

    /// A `skip`ped field takes no position in the document: serde fills it in
    /// and reads the values written into the fields that are left. Positions
    /// were counted over the declared fields, so everything after a skipped
    /// one resolved to the type of the field before it.
    #[test]
    fn test_a_skipped_field_takes_no_position() {
        #[derive(Debug, PartialEq, serde::Deserialize)]
        struct Skips(#[serde(skip)] u8, String, bool);
        assert_eq!(
            crate::ron_options().from_str::<Skips>("(\"a\", true)"),
            Ok(Skips(0, "a".to_string(), true))
        );

        let mut analyzer = RustAnalyzer::with_root_type("Config");
        analyzer
            .add_source_with_prefix(
                "crate",
                "pub struct Config { skips: Skips, choice: Choice }
                 pub struct Skips(#[serde(skip)] u8, A, B);
                 pub enum Choice { Of(#[serde(skip)] u8, A, B), Held(Skips) }
                 pub struct A { a: u8 }
                 pub struct B { b: u8 }",
            )
            .unwrap();
        for document in [
            "Config(skips: ((a: 1), (b: 1)))",
            "Config(skips: Skips((a: 1), (b: 1)))",
            "Config(choice: Of((a: 1), (b: 1)))",
            "Config(choice: Held((a: 1), (b: 1)))",
        ] {
            let tree = ts_utils::parse(document);
            for (written, expected) in [("a: 1", "crate::A"), ("b: 1", "crate::B")] {
                let cursor = document.find(written).unwrap();
                let node = tree
                    .root_node()
                    .descendant_for_byte_range(cursor, cursor)
                    .unwrap();
                let root = analyzer.root_type_info();
                let place = Place::at(&analyzer, root, &tree, &node, document);
                assert_eq!(
                    place.owner.map(|info| info.name.as_str()),
                    Some(expected),
                    "{written} in {document}"
                );
            }
        }
        assert_eq!(
            super::super::type_utils::position_types("Skips", &analyzer).map(|types| types.len()),
            Some(2)
        );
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
            // A transparent struct is not written at all.
            "Config(clear: (region: |))",
            "Config(clear: Some(region: |))",
            "Config(clears: [(region: |)])",
            "Config(step: Seen(region: |))",
        ] {
            assert_eq!(
                owner_at(document).as_deref(),
                Some("crate::Prod"),
                "{document}"
            );
        }
    }

    /// The type declared for a value is its own and not that of the container
    /// it is written in, however deep it is and whatever around it the document
    /// leaves out.
    #[test]
    fn test_value_is_declared_as_what_its_container_holds() {
        let mut analyzer = RustAnalyzer::with_root_type("Config");
        analyzer
            .add_source_with_prefix(
                "crate",
                "pub struct Config {
                     lists: Option<Vec<Vec<A>>>,
                     tags: Tags,
                     map: HashMap<A, Vec<B>>,
                     pair: Option<(A, B)>,
                     twice: Option<Option<(A, B)>>,
                     not_a_list: A,
                 }
                 pub struct Tags(Box<[A]>);
                 pub enum A { X }
                 pub enum B { X }",
            )
            .unwrap();
        for (document, expected) in [
            ("Config(lists: |[[X]])", "Option<Vec<Vec<crate::A>>>"),
            ("Config(lists: [|[X]])", "Vec<crate::A>"),
            ("Config(lists: Some([[|X]]))", "crate::A"),
            ("Config(tags: [|X])", "crate::A"),
            ("Config(map: {|X: [X]})", "crate::A"),
            ("Config(map: {X: [|X]})", "crate::B"),
            ("Config(pair: Some(X, |X))", "crate::B"),
            ("Config(pair: (X, |X))", "crate::B"),
            (
                "Config(twice: Some(|Some(X, X)))",
                "Option<(crate::A,crate::B)>",
            ),
            ("Config(twice: Some(Some(X, |X)))", "crate::B"),
            ("Config(twice: Some(X, |X))", "crate::B"),
            // Brackets the type isn't written with.
            ("Config(not_a_list: [|X])", "crate::A"),
        ] {
            let start = document.find('|').unwrap();
            let content = document.replacen('|', "", 1);
            let tree = ts_utils::parse(&content);
            let mut node = tree
                .root_node()
                .descendant_for_byte_range(start, start + 1)
                .unwrap();
            // The value as a whole, rather than its name or its bracket.
            while let Some(parent) = node
                .parent()
                .filter(|p| p.start_byte() == start && p.kind() != "map_entry")
            {
                node = parent;
            }
            let root = analyzer.root_type_info();
            let place = Place::at(&analyzer, root, &tree, &node, &content);
            let declared = place.declared.map(|declared| declared.replace(' ', ""));
            assert_eq!(declared.as_deref(), Some(expected), "{document}");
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
