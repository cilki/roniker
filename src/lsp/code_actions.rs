use super::type_utils::ron_identifier;
use crate::rust_analyzer::{FieldInfo, RustAnalyzer, TypeInfo, TypeKind};
use std::borrow::Cow;
use tower_lsp_server::ls_types::*;
use tree_sitter::Tree;

/// Generate the code actions for `range` of a RON document: the ones for the
/// root, and the ones for every nested value that `range` touches.
pub fn generate_code_actions(
    tree: &Tree,
    content: &str,
    type_info: &TypeInfo,
    url: &Uri,
    analyzer: &RustAnalyzer,
    range: Range,
    context_diagnostics: &[Diagnostic],
) -> Vec<CodeActionOrCommand> {
    // Quick-fixes for diagnostics in the requested range: respell a misspelled
    // field or variant as the name it was close to, or remove an
    // unknown/duplicate field. The respelling comes first because it is the
    // likelier intent, and the only one that keeps the value written.
    let mut actions = generate_respell_actions(context_diagnostics, url);
    actions.extend(generate_remove_field_actions(
        tree,
        content,
        context_diagnostics,
        url,
    ));

    // Add actions for making struct names explicit
    actions.extend(generate_explicit_type_actions(
        tree, content, type_info, url, analyzer,
    ));

    // Add actions for missing fields, at the root and at every depth below it
    // that `range` reaches
    actions.extend(generate_missing_field_actions(
        tree, content, type_info, url, analyzer, range,
    ));

    actions
}

/// Quick-fixes that replace a name flagged as `unknown-field` or
/// `unknown-variant` with the spelling its "did you mean" suggested, which the
/// diagnostic carries as its `data`. A diagnostic without a suggestion gets
/// nothing here.
pub fn generate_respell_actions(diagnostics: &[Diagnostic], url: &Uri) -> Vec<CodeActionOrCommand> {
    use super::diagnostics::codes;

    diagnostics
        .iter()
        .filter_map(|diag| {
            let respellable = matches!(
                &diag.code,
                Some(NumberOrString::String(c))
                    if c == codes::UNKNOWN_FIELD || c == codes::UNKNOWN_VARIANT
            );
            let Some(LSPAny::String(name)) = diag.data.as_ref().filter(|_| respellable) else {
                return None;
            };
            let mut action = single_file_action(
                url,
                format!("Change to '{name}'"),
                CodeActionKind::QUICKFIX,
                vec![TextEdit {
                    range: diag.range,
                    new_text: ron_identifier(name).into_owned(),
                }],
                Some(vec![diag.clone()]),
            );
            if let CodeActionOrCommand::CodeAction(action) = &mut action {
                action.is_preferred = Some(true);
            }
            Some(action)
        })
        .collect()
}

/// Quick-fixes that delete fields flagged as `unknown-field` or
/// `duplicate-field` by the published diagnostics.
pub fn generate_remove_field_actions(
    tree: &Tree,
    content: &str,
    diagnostics: &[Diagnostic],
    url: &Uri,
) -> Vec<CodeActionOrCommand> {
    use super::diagnostics::codes;
    use super::ts_utils;

    let mut actions = Vec::new();
    let lines: Vec<&str> = content.lines().collect();

    for diag in diagnostics {
        let removable = matches!(
            &diag.code,
            Some(NumberOrString::String(c))
                if c == codes::UNKNOWN_FIELD || c == codes::DUPLICATE_FIELD
        );
        if !removable {
            continue;
        }

        let Some(node) = ts_utils::node_at_position(tree, content, diag.range.start) else {
            continue;
        };
        let Some(field_node) = ts_utils::innermost_of_kind(tree, node, "field") else {
            continue;
        };
        let Some(name) = ts_utils::field_name(&field_node, content) else {
            continue;
        };

        // Delete through the trailing comma if present
        let start = field_node.start_position();
        let start_byte = field_node.start_byte();
        let mut end = field_node.end_position();
        let mut end_byte = field_node.end_byte();
        if let Some(next) = field_node.next_sibling()
            && next.kind() == ","
        {
            end = next.end_position();
            end_byte = next.end_byte();
        }

        // If the field occupies its line(s) alone, remove the whole lines
        let line_prefix = lines
            .get(start.row)
            .map(|l| &l[..start.column.min(l.len())])
            .unwrap_or("");
        let line_suffix = lines
            .get(end.row)
            .map(|l| &l[end.column.min(l.len())..])
            .unwrap_or("");
        let range = if line_prefix.trim().is_empty() && line_suffix.trim().is_empty() {
            Range::new(
                Position::new(start.row as u32, 0),
                Position::new(end.row as u32 + 1, 0),
            )
        } else {
            Range::new(
                ts_utils::byte_offset_to_position(content, start_byte, start.row),
                ts_utils::byte_offset_to_position(content, end_byte, end.row),
            )
        };

        actions.push(single_file_action(
            url,
            format!("Remove field '{}'", name),
            CodeActionKind::QUICKFIX,
            vec![TextEdit {
                range,
                new_text: String::new(),
            }],
            Some(vec![diag.clone()]),
        ));
    }

    actions
}

/// Code actions for the fields missing from the document root and from every
/// value nested below it — the `ServerConfig(...)` of
/// `AppConfig(server: ServerConfig(...))` as much as the `Prod(...)` of
/// `Cfg(mode: Prod(...))`.
///
/// The root is compared against the document's type and is offered both its
/// required and all of its missing fields. Everything below it is resolved
/// against the type the field it belongs to declares, the way the validator
/// does, and is offered its required fields. The validator reports
/// `missing-required-field` at every depth, so anything this walk doesn't reach
/// is a diagnostic naming fields the user then has to type out by hand.
///
/// Only the values `range` touches are visited below the root. An editor asks
/// for code actions wherever the cursor lands, and walking every value in the
/// document to answer made each of those requests cost as much as a full
/// diagnostics pass, while offering actions for values nowhere near the cursor.
fn generate_missing_field_actions(
    tree: &Tree,
    content: &str,
    type_info: &TypeInfo,
    url: &Uri,
    analyzer: &RustAnalyzer,
    range: Range,
) -> Vec<CodeActionOrCommand> {
    let walk = NestedWalk {
        content,
        url,
        analyzer,
        span: (
            super::ts_utils::position_to_byte_offset(content, range.start),
            super::ts_utils::position_to_byte_offset(content, range.end),
        ),
    };
    let mut actions = Vec::new();

    // A root newtype struct is written as the value it holds
    // (`unwrap_newtypes`) and a root tuple struct as its values in order, with
    // or without its name: an array, a map, a tuple, or a value of another
    // type altogether, none of which is a struct value with the root type's
    // fields. It is walked as the value of a field declared as the root type
    // is, and so offered what a nested value is.
    if type_info.is_positional() {
        if let Some(value) = super::ts_utils::find_main_value(tree) {
            walk.walk_value(&value, &type_info.name, "", MAX_NESTING, &mut actions);
        }
        return actions;
    }

    let Some(root) = root_struct_node(tree, content) else {
        return Vec::new();
    };
    // The root is compared against the document's type the way every nested
    // value is compared against the type its field declares; it is just not
    // behind a field, so nothing resolves the type first and nothing names it.
    let Some(target) = walk.target(type_info, &root, "") else {
        return Vec::new();
    };

    if target.is_positional() {
        walk.walk_positions(&root, &target, MAX_NESTING, &mut actions);
        return actions;
    }
    walk.offer_missing_fields(&root, &target, true, &mut actions);
    // The root's children are named by their field alone, not by the variant
    // the root spells: `server`, not `Prod.server`.
    walk.walk_struct(&root, &target.fields, "", MAX_NESTING, &mut actions);
    actions
}

/// How many levels below the root the nested walk descends. The walk is
/// recursive, and [`super::ts_utils::MAX_TREE_DEPTH`] alone is too generous a
/// bound to lean on here; nothing a configuration file legitimately contains
/// comes anywhere near this.
const MAX_NESTING: usize = 32;

/// The nested walk's immutable context: everything it needs that doesn't change
/// as it descends.
struct NestedWalk<'a> {
    content: &'a str,
    url: &'a Uri,
    analyzer: &'a RustAnalyzer,
    /// The requested range, as byte offsets. Values it doesn't touch are not
    /// descended into.
    span: (usize, usize),
}

/// What a nested value is expected to contain, once the type its field declares
/// has been resolved.
struct NestedTarget<'a> {
    /// The names serde accepts, as `(serialized_name, field)` pairs — the same
    /// shape the root is compared against. A struct's are borrowed from the
    /// analyzer's cache, since the walk resolves one per value in the document.
    fields: Cow<'a, [(String, FieldInfo)]>,
    /// The container carries `#[serde(default)]`, so nothing is required of it.
    has_default: bool,
    /// How an action title names this value: a dotted field path, with `::` in
    /// front of an enum variant (`server.tls`, `mode::Prod`). The root is named
    /// by the variant it spells, and not at all when it is a struct.
    path: String,
}

impl<'a> NestedWalk<'a> {
    /// Whether `node` overlaps the requested range. The ends count, so that a
    /// cursor just past a value's closing paren still sees that value.
    fn touches(&self, node: &tree_sitter::Node) -> bool {
        let (start, end) = self.span;
        node.start_byte() <= end && start <= node.end_byte()
    }

    /// Visit each named field of `node` — a value expected to contain
    /// `expected` — and descend into the field's value. `path` names `node`
    /// itself, and is empty for the document root.
    fn walk_struct(
        &self,
        node: &tree_sitter::Node,
        expected: &[(String, FieldInfo)],
        path: &str,
        depth: usize,
        actions: &mut Vec<CodeActionOrCommand>,
    ) {
        use super::ts_utils;

        if depth == 0 {
            return;
        }

        for field_node in ts_utils::struct_fields(node) {
            if !self.touches(&field_node) {
                continue;
            }
            let Some(field_name) = ts_utils::field_name(&field_node, self.content) else {
                continue;
            };
            let Some(value) = ts_utils::field_value(&field_node) else {
                continue;
            };
            // A field the containing type doesn't have is already reported as
            // unknown; there is no type to validate its value against.
            let Some(field) = crate::rust_analyzer::matching_field(expected, field_name) else {
                continue;
            };

            let child_path = match path.is_empty() {
                true => field_name.to_string(),
                false => format!("{path}.{field_name}"),
            };
            self.walk_value(&value, &field.type_name, &child_path, depth - 1, actions);
        }
    }

    /// Offer the required fields `value` is missing, then descend into it.
    ///
    /// `declared_type` is the type the field holding `value` declares. Array
    /// elements and the contents of a `Some(...)` are visited as values in their
    /// own right under the field's declared type, which [`Self::resolve`] sees
    /// through, so `Vec<T>` and `Option<T>` are walked the same as a plain `T`.
    fn walk_value(
        &self,
        value: &tree_sitter::Node,
        declared_type: &str,
        path: &str,
        depth: usize,
        actions: &mut Vec<CodeActionOrCommand>,
    ) {
        use super::ts_utils;

        if depth == 0 {
            return;
        }

        let kind = ts_utils::value_kind(value, self.content);
        if kind == "array" {
            for (index, element) in ts_utils::array_elements(value, self.content)
                .iter()
                .enumerate()
            {
                if !self.touches(element) {
                    continue;
                }
                self.walk_value(
                    element,
                    declared_type,
                    &format!("{path}[{index}]"),
                    depth - 1,
                    actions,
                );
            }
            return;
        }

        // Each value of a `HashMap<K, V>` or `BTreeMap<K, V>` is a value of `V`
        // in its own right, the way each element of a `Vec<T>` is one of `T`,
        // and each key one of `K`. The validator reports a required field
        // missing from either, and without this the quick-fix for it never
        // showed up.
        if value.kind() == "map" {
            // The map's own types, through the wrappers the walk carried
            // `declared_type` through to get here: the `Option` of a
            // `Some({..})`, or the `Vec` whose elements are maps.
            let entry_types = super::navigation::map_types(self.analyzer, declared_type);
            for (key, entry) in ts_utils::map_entries(value) {
                let key_text = ts_utils::node_text(&key, self.content).unwrap_or("?");
                if let Some((key_type, _)) = &entry_types
                    && self.touches(&key)
                {
                    self.walk_value(
                        &key,
                        key_type,
                        &format!("{path}[key {key_text}]"),
                        depth - 1,
                        actions,
                    );
                }
                if !self.touches(&entry) {
                    continue;
                }
                // Without the map's own types (a map behind a type alias, say),
                // `value_type` still sees through the declared type to `V`.
                let entry_type = match &entry_types {
                    Some((_, entry_type)) => entry_type.as_str(),
                    None => declared_type,
                };
                self.walk_value(
                    &entry,
                    entry_type,
                    &format!("{path}[{key_text}]"),
                    depth - 1,
                    actions,
                );
            }
            return;
        }

        // RON spells an inhabited `Option` as `Some(value)`. The field's type
        // describes the value inside, not the `Some` wrapper.
        if let Some(inner) = ts_utils::unwrap_some(value, self.content) {
            self.walk_value(&inner, declared_type, path, depth - 1, actions);
            return;
        }

        // A tuple, a fixed-size array or a tuple struct written without its
        // name: each element is a value of the type its position declares,
        // named by that position the way Rust names a tuple's fields
        // (`pair.1`). The validator reports a required field missing from a
        // struct written in one, and without this the quick-fix never showed.
        // So is a `Some(..)` holding several values, which is a tuple's
        // values written straight into it (`unwrap_variant_newtypes`).
        let elements = match kind {
            "tuple" => Some(ts_utils::tuple_elements(value, self.content)),
            "struct"
                if ts_utils::is_some(value, self.content)
                    && ts_utils::struct_fields(value).is_empty() =>
            {
                Some(ts_utils::struct_values(value, self.content)).filter(|values| values.len() > 1)
            }
            _ => None,
        };
        if let Some(elements) = elements {
            for (index, element) in elements.iter().enumerate() {
                if !self.touches(element) {
                    continue;
                }
                let Some(element_type) =
                    super::navigation::position_type(self.analyzer, declared_type, index)
                else {
                    continue;
                };
                self.walk_value(
                    element,
                    &element_type,
                    &format!("{path}.{index}"),
                    depth - 1,
                    actions,
                );
            }
            return;
        }

        // `unit` is the empty unnamed struct `()`: a value whose fields are all
        // missing, and which has parens of its own to insert them into.
        // A bare `None`, or any other unit variant, is an `identifier`: it
        // supplies no fields and has nowhere to insert any.
        if !matches!(kind, "struct" | "unit") {
            return;
        }
        // `Option<Box<Server>>` and `Vec<Server>` resolve to `Server`, matching
        // how the validator recurses. A type the analyzer doesn't know (a
        // `HashMap`, say) is nothing to compare against.
        let Some(info) = super::navigation::value_type(self.analyzer, declared_type) else {
            return;
        };
        let Some(target) = self.target(info, value, path) else {
            return;
        };

        if target.is_positional() {
            self.walk_positions(value, &target, depth - 1, actions);
            return;
        }
        self.offer_missing_fields(value, &target, false, actions);
        self.walk_struct(value, &target.fields, &target.path, depth - 1, actions);
    }

    /// Descend into each value written in `node`'s parentheses — a named tuple
    /// struct (`Wrap(1, Inner(..))`) or a tuple variant's payload
    /// (`Move(1, (..))`) — as a value of the type its position declares.
    /// Positions are matched to the declared fields in order, the way the
    /// validator matches them. A positional value has no field of its own
    /// that could be missing, so nothing is offered for `node` itself.
    fn walk_positions(
        &self,
        node: &tree_sitter::Node,
        target: &NestedTarget,
        depth: usize,
        actions: &mut Vec<CodeActionOrCommand>,
    ) {
        let values = super::ts_utils::struct_values(node, self.content);
        for (index, (value, (_, field))) in values.iter().zip(target.fields.iter()).enumerate() {
            if !self.touches(value) {
                continue;
            }
            self.walk_value(
                value,
                &field.type_name,
                &format!("{}.{index}", target.path),
                depth,
                actions,
            );
        }
    }

    /// Offer to insert the required fields `value` — a value expected to
    /// contain `target` — is missing, and with `offer_all` also every field it
    /// is missing, required or not.
    fn offer_missing_fields(
        &self,
        value: &tree_sitter::Node,
        target: &NestedTarget,
        offer_all: bool,
        actions: &mut Vec<CodeActionOrCommand>,
    ) {
        use super::ts_utils;

        // A value written in order where named fields belong (`Run(Inner())`)
        // is a mismatch of its own, and `ron` parses no field next to one.
        if !ts_utils::struct_values(value, self.content).is_empty() {
            return;
        }

        // Only the value's own fields count as supplied. Descending into them
        // would credit it with field names belonging to a nested type, which is
        // how a required field could be considered present because something
        // nested inside it happened to share its name.
        let present = ts_utils::struct_field_names(value, self.content);
        let present = |name: &str| present.contains(name);

        // A container `#[serde(default)]` fills in whatever is absent, so none
        // of its fields need spelling out.
        let required = match target.has_default {
            true => Vec::new(),
            false => super::type_utils::missing_required_fields(&target.fields, present),
        };
        let all: Vec<_> = match offer_all {
            true => super::type_utils::missing_fields(&target.fields, present)
                .cloned()
                .collect(),
            false => Vec::new(),
        };
        // The required fields are a subset of the missing ones, so when there
        // are as many of each the two actions would make the very same edit.
        // Offering both just puts two indistinguishable entries in the menu.
        let all = match all.len() == required.len() {
            true => Vec::new(),
            false => all,
        };
        let suffix = match target.path.is_empty() {
            true => String::new(),
            false => format!(" to {}", target.path),
        };

        for (lead, kind, fields) in [("Add", "required", required), ("Add all", "missing", all)] {
            if fields.is_empty() {
                continue;
            }
            // Into this value's own parens, not the document root's.
            let Some(edits) =
                generate_field_insertions(value, self.content, &fields, self.analyzer)
            else {
                continue;
            };
            actions.push(single_file_action(
                self.url,
                format!(
                    "{lead} {} {kind} field{}{suffix}",
                    fields.len(),
                    plural(fields.len())
                ),
                CodeActionKind::QUICKFIX,
                edits,
                None,
            ));
        }
    }

    /// What `value`, a value of the type `info`, is expected to contain, named
    /// in an action's title under `path` — empty for the document root.
    ///
    /// A struct is compared against its own fields, an enum against the fields
    /// of whichever variant `value` names; that is the whole difference between
    /// the two, so everything downstream can ignore it. The root and every
    /// value below it go through here, so the two cannot drift apart in what
    /// they offer.
    ///
    /// `None` when there is nothing to compare against: an enum value that
    /// names no known variant — an unknown-variant error rather than a set of
    /// absent fields. A tuple struct or tuple variant resolves to its
    /// positional fields (`"0"`, `"1"`, ...), which have no name that could be
    /// inserted; see [`NestedTarget::is_positional`].
    fn target(
        &self,
        info: &TypeInfo,
        value: &tree_sitter::Node,
        path: &str,
    ) -> Option<NestedTarget<'a>> {
        let (fields, has_default) =
            super::navigation::written_fields(info, value, self.content, self.analyzer)?;
        // The root is named by its variant alone, a nested value by its field
        // and then the variant: `Prod`, `mode::Prod`.
        let variant = super::ts_utils::struct_name(value, self.content)
            .filter(|_| matches!(info.kind, TypeKind::Enum(_)));
        let path = match variant {
            Some(variant) if path.is_empty() => variant.to_string(),
            Some(variant) => format!("{path}::{variant}"),
            None => path.to_string(),
        };

        Some(NestedTarget {
            fields,
            has_default,
            path,
        })
    }
}

impl NestedTarget<'_> {
    /// Whether the value is a tuple struct or tuple variant, written with its
    /// values in order rather than with named fields: there are no fields to
    /// offer, only positions to descend into.
    fn is_positional(&self) -> bool {
        self.fields.iter().any(|(_, field)| field.is_positional())
    }
}

/// Code actions that write out the type name an unnamed struct leaves to be
/// inferred: the root value's — `(id: 1)` → `User(id: 1)` — and that of each of
/// the root's field values — `author: (..)` → `author: Author(..)`.
///
/// One pass over the root's field nodes, each matched to the field it supplies
/// the way the validator matches it — see
/// [`RustAnalyzer::field_written_as`].
fn generate_explicit_type_actions(
    tree: &Tree,
    content: &str,
    type_info: &TypeInfo,
    url: &Uri,
    analyzer: &RustAnalyzer,
) -> Vec<CodeActionOrCommand> {
    use super::ts_utils;

    let Some(main_value) = ts_utils::find_main_value(tree) else {
        return Vec::new();
    };
    if main_value.kind() != "struct" {
        return Vec::new();
    }

    // A root newtype struct is written as the value it holds
    // (`unwrap_newtypes`): the `(host: "a")` of a `Wrap(Server)` is a
    // `Server`, which is the one name `ron` takes in front of it, and its
    // fields are `Server`'s. One that holds no struct has no name to write.
    let type_info = match type_info.newtype_field() {
        Some(held) => {
            let held = super::navigation::written_through(&held.type_name, analyzer, true);
            match analyzer.get_type_info(&held) {
                Some(held) => held,
                None => return Vec::new(),
            }
        }
        None => type_info,
    };
    // An enum's own name is never written: a value in parentheses that names
    // no variant is a `type-mismatch`, which a name in front doesn't mend.
    if type_info.fields().is_none() {
        return Vec::new();
    }

    let mut actions = Vec::new();
    if ts_utils::struct_name(&main_value, content).is_none() {
        let type_name = type_info.written_name();
        actions.push(insert_type_name_action(
            url,
            format!("Make struct name explicit: {type_name}"),
            &main_value,
            content,
            ron_identifier(type_name),
        ));
    }

    for field_node in ts_utils::struct_fields(&main_value) {
        if let Some(field_name) = ts_utils::field_name(&field_node, content)
            && let Some(field) = analyzer.field_written_as(type_info, field_name)
            && let Some(value_node) = ts_utils::field_value(&field_node)
            && value_node.kind() == "struct"
            && ts_utils::struct_name(&value_node, content).is_none()
        {
            let type_name = written_type_name(&field.type_name, analyzer);
            actions.push(insert_type_name_action(
                url,
                format!("Make field type explicit: {} {type_name}", field.name),
                &value_node,
                content,
                ron_identifier(&type_name),
            ));
        }
    }

    actions
}

/// The name a RON document spells a struct value of `type_name` by: the last
/// path segment of the type the field holds once the `Option`, the smart
/// pointers and the newtype structs RON writes straight through are peeled
/// off, without its generic arguments. `Option<crate::models::Author>` is
/// written `Author(..)`, unless `Author` carries a container
/// `#[serde(rename)]`, whose name it is written by instead.
fn written_type_name(type_name: &str, analyzer: &RustAnalyzer) -> String {
    let clean = super::navigation::written_through(type_name, analyzer, true);
    let head = clean.split('<').next().unwrap_or(&clean);
    match analyzer.get_type_info(head) {
        Some(info) => info.written_name().to_string(),
        None => super::type_utils::short_name(head).to_string(),
    }
}

/// A refactor inserting `type_name` in front of the unnamed struct `value`.
fn insert_type_name_action(
    url: &Uri,
    title: String,
    value: &tree_sitter::Node,
    content: &str,
    type_name: impl Into<String>,
) -> CodeActionOrCommand {
    let pos = super::ts_utils::node_start_position(value, content);
    single_file_action(
        url,
        title,
        CodeActionKind::REFACTOR,
        vec![TextEdit {
            range: Range::new(pos, pos),
            new_text: type_name.into(),
        }],
        None,
    )
}

/// The `struct` node holding the document's root value, i.e. the one whose
/// fields are compared against the root type.
///
/// `find_main_value` returns the first named, non-annotation child of the root,
/// which already includes any `struct` or `ERROR` node. A half-typed document
/// parses as an `ERROR` with the struct as its *sibling* rather than its child,
/// so that case looks one level up. A document that is just `()` parses as a
/// `unit`: an unnamed struct value with no field written, which is where the
/// fields the root type requires most need adding. `None` when the document's
/// root value is not a struct at all.
fn root_struct_node<'a>(tree: &'a Tree, content: &str) -> Option<tree_sitter::Node<'a>> {
    use super::ts_utils;

    match ts_utils::find_main_value(tree)? {
        main_value
            if matches!(
                ts_utils::value_kind(&main_value, content),
                "struct" | "unit"
            ) =>
        {
            Some(main_value)
        }
        main_value if main_value.kind() == "ERROR" => {
            ts_utils::child_by_kind(&tree.root_node(), "struct")
        }
        _ => None,
    }
}

/// Generate text edits to insert missing fields into `struct_node`'s parens.
/// Takes `(serialized_name, field)` pairs so inserted names match what serde expects.
///
/// The edits are anchored on the last thing inside the struct's parens rather
/// than on the closing paren itself, so a separator is only emitted when the
/// previous field doesn't already end in one. Anchoring on the closing paren
/// instead produced `a: 1,\n,\n    b: 0` for any document whose last field
/// carries a trailing comma — which is every document this server's own
/// formatter emits.
fn generate_field_insertions(
    struct_node: &tree_sitter::Node,
    content: &str,
    missing_fields: &[(String, FieldInfo)],
    analyzer: &RustAnalyzer,
) -> Option<Vec<TextEdit>> {
    use super::ts_utils;

    // `()` — an unnamed struct with no field written — is a single leaf token,
    // so there are no `(` and `)` children to anchor on. There is also nothing
    // inside it to separate the new fields from, which leaves one insertion
    // between its two characters, on the line it already occupies.
    if struct_node.kind() == "unit" {
        let inside = ts_utils::byte_offset_to_position(
            content,
            struct_node.start_byte() + 1,
            struct_node.start_position().row,
        );
        return Some(vec![TextEdit {
            range: Range::new(inside, inside),
            new_text: one_line_fields(missing_fields, analyzer),
        }]);
    }

    // The parentheses of `( )` are brackets in the tree (see
    // [`ts_utils::value_kind`]).
    let delimiter = |paren, bracket| {
        ts_utils::child_by_kind(struct_node, paren)
            .or_else(|| ts_utils::child_by_kind(struct_node, bracket))
    };
    let open = delimiter("(", "[")?;
    // Tree-sitter supplies a zero-width `MISSING ")"` node while the struct is
    // still unterminated, so this also resolves for a half-typed document.
    let close = delimiter(")", "]")?;

    // Anchor on the last node inside the parens, ignoring comments, so the edit
    // lands after the final field instead of on the closing paren's line.
    let mut cursor = struct_node.walk();
    let anchor = struct_node
        .children(&mut cursor)
        .take_while(|child| child.id() != close.id())
        .filter(|child| !ts_utils::is_comment(child))
        .last()
        .unwrap_or(open);

    // A separator is needed unless the struct is empty or already ends in one.
    let needs_separator = !matches!(anchor.kind(), "(" | "[" | ",");

    // Keep a struct that already fits on one line on one line.
    let on_one_line = !content
        .get(open.end_byte()..close.start_byte())
        .unwrap_or_default()
        .contains('\n');

    let anchor_pos = anchor.end_position();
    let separator_pos = ts_utils::node_end_position(&anchor, content);

    let mut body = String::new();
    if on_one_line {
        if needs_separator {
            body.push(' ');
        }
        body.push_str(&one_line_fields(missing_fields, analyzer));
    } else {
        let indent = field_indent(content, struct_node);
        let newline = ts_utils::line_ending(content);
        for (name, field) in missing_fields {
            body.push_str(newline);
            body.push_str(&indent);
            body.push_str(&ron_identifier(name));
            body.push_str(": ");
            body.push_str(&generate_default_value(&field.type_name, analyzer));
            body.push(',');
        }
    }

    // Step over whatever is left on the anchor's line — a trailing comment, say
    // — so the new fields start on a line of their own instead of landing
    // inside it. The separator still has to go right after the anchor, which is
    // why this can need two edits. The line ends before a `\r\n`'s `\r`.
    let bytes = content.as_bytes();
    let anchor_end = anchor.end_byte();
    let mut body_byte = anchor_end;
    if !on_one_line {
        let limit = close.start_byte().max(anchor_end);
        while body_byte < limit && !matches!(bytes[body_byte], b'\n' | b'\r') {
            body_byte += 1;
        }
    }
    // `body_byte` never crosses a newline, so it is still on the anchor's row.
    let body_pos = ts_utils::byte_offset_to_position(content, body_byte, anchor_pos.row);

    let separator = if needs_separator { "," } else { "" };
    if body_pos == separator_pos {
        return Some(vec![TextEdit {
            range: Range::new(body_pos, body_pos),
            new_text: format!("{separator}{body}"),
        }]);
    }

    let mut edits = Vec::new();
    if needs_separator {
        edits.push(TextEdit {
            range: Range::new(separator_pos, separator_pos),
            new_text: separator.to_string(),
        });
    }
    edits.push(TextEdit {
        range: Range::new(body_pos, body_pos),
        new_text: body,
    });
    Some(edits)
}

/// The missing fields written out for a struct that is staying on one line:
/// `name: value, name: value`.
fn one_line_fields(missing_fields: &[(String, FieldInfo)], analyzer: &RustAnalyzer) -> String {
    missing_fields
        .iter()
        .map(|(name, field)| {
            format!(
                "{}: {}",
                ron_identifier(name),
                generate_default_value(&field.type_name, analyzer)
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// The indentation to put in front of a field inserted into `struct_node`:
/// copied from the struct's own fields when it has any on a line of their own,
/// and otherwise one level deeper than the line the struct starts on.
fn field_indent(content: &str, struct_node: &tree_sitter::Node) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let leading = |row: usize| -> String {
        lines
            .get(row)
            .map(|line| {
                line.chars()
                    .take_while(|c| *c == ' ' || *c == '\t')
                    .collect()
            })
            .unwrap_or_default()
    };

    let own_row = struct_node.start_position().row;
    match super::ts_utils::struct_fields(struct_node)
        .iter()
        .find(|field| field.start_position().row != own_row)
    {
        Some(field) => leading(field.start_position().row),
        None => leading(own_row) + "    ",
    }
}

/// How many layers of user-defined type the placeholder generator descends
/// through. A newtype wrapping a newtype is ordinary; a type that contains
/// itself (`struct Node(Box<Node>)` with the `Box` written out) is not, and the
/// recursion must not chase it forever.
const MAX_DEFAULT_DEPTH: usize = 4;

/// Generate a placeholder value for a field of the given Rust type.
///
/// The placeholder has to be something RON will actually parse, because the
/// whole point of the action is to save the user from typing it. For a named
/// struct `Server()` is enough — its own required fields come back as a
/// `missing-required-field` diagnostic with a nested "add fields" action to
/// finish the job. An enum and a tuple struct have no such follow-up, so they
/// have to be emitted complete:
///
/// - an enum names one of its variants, preferring a unit variant since that is
///   a whole value on its own. `Mode()` names no variant at all and came back as
///   an `unknown-variant` error with no fix offered.
/// - a tuple struct supplies its elements. `Pair()` is a `Pair` missing its
///   elements, which no diagnostic covers — serde rejects the file the server
///   called clean.
/// - a newtype struct is the value it holds, which is how `unwrap_newtypes`
///   has it written: `0` for a `UserId(u64)`, never `UserId(0)`.
/// - a newtype variant's parentheses are filled in the way
///   `unwrap_variant_newtypes` has it: `Pair(0, 0)` for a variant holding a
///   `(u8, u8)`, `Run()` for one holding a struct, whose fields are then
///   reported missing like those of any other.
fn generate_default_value(type_name: &str, analyzer: &RustAnalyzer) -> String {
    generate_default_value_depth(type_name, analyzer, MAX_DEFAULT_DEPTH)
}

fn generate_default_value_depth(type_name: &str, analyzer: &RustAnalyzer, depth: usize) -> String {
    use super::type_utils::{
        MAP_WRAPPERS, TRANSPARENT_WRAPPERS, is_number_type, is_wrapped_by, wrapped_type,
    };

    let clean = super::type_utils::normalize_type(type_name);

    // Matched by the wrapper with its `<`, so a workspace type that merely
    // starts the same way — an `Options` struct, a `Vector3` — keeps its own
    // constructor instead of being handed `None` or `[]`.
    let literal = match clean.as_ref() {
        _ if clean.starts_with("Option<") => Some("None"),
        // A set serializes as a sequence, the same as a `Vec`. A fixed-size
        // array does not, despite the brackets in its name: see the tuple
        // branch below.
        _ if super::type_utils::array_element_type(&clean).is_some() => Some("[]"),
        _ if is_wrapped_by(&clean, &MAP_WRAPPERS) => Some("{}"),
        "bool" => Some("false"),
        // A `char` is a quoted character, and the one thing it is not is
        // `char()` — which is what the opaque fallback below used to insert.
        "char" => Some("'a'"),
        _ if is_number_type(&clean) => Some("0"),
        // A `ron::Value` or `serde_json::Value` reads anything, and `()` is
        // the value that says nothing: its unit, or JSON's `null`. The
        // opaque `Value()` below is read too, but as an empty sequence.
        _ if crate::rust_analyzer::is_any_value(&clean) => Some("()"),
        _ => None,
    };
    if let Some(literal) = literal {
        return literal.to_string();
    }
    // RON writes a tuple and a fixed-size array alike as a parenthesized list
    // of exactly as many values as the type declares, each filled in from the
    // type of its own position. Neither has a follow-up diagnostic to finish
    // the job from, so both have to be emitted complete — `(String,u16)()` is
    // not RON at all, and the `[]` a `[u32; 3]` used to get is RON that `ron`
    // then refuses to read.
    if let Some(element_types) = super::type_utils::tuple_element_types(&clean) {
        let next = depth.saturating_sub(1);
        let elements: Vec<String> = element_types
            .iter()
            .map(|element| generate_default_value_depth(element, analyzer, next))
            .collect();
        // `ron` takes `(0)` as well, but the grammar loses the rest of the
        // document over it, and the server then reports the wrong arity here
        // and nothing after it.
        if let [element] = elements.as_slice() {
            return format!("({element},)");
        }
        return format!("({})", elements.join(", "));
    }

    // A custom type is spelled by its last path segment: a field declared
    // `config::Server` is written `Server(...)` in RON.
    let short = super::type_utils::short_name(&clean).to_string();
    // Constructor notation with no contents, for a named struct whose own
    // required fields come back as a `missing-required-field` diagnostic with a
    // nested action to finish the job.
    let opaque = || format!("{short}()");
    // For a name the analyzer has no definition of at all: the value `ron`
    // reads a standard-library type from, since the analyzer was never going to
    // have one of those. `PathBuf()` is not a `PathBuf` — the very thing this
    // generator exists to avoid — and nor are `SocketAddr()` or `Duration()`.
    // Asked only once the analyzer has been, so a workspace type sharing a name
    // with one of them keeps its own constructor.
    let unresolved = || match crate::rust_analyzer::std_type(&clean) {
        // `Plaintext("")` is no `Secret<u16>`: its `FromStr` reads none of an
        // empty string, so the first stock plaintext it does read.
        Some(std) if std.shape == crate::rust_analyzer::StdShape::Secret => {
            const STOCK: [&str; 8] = [
                "",
                "0",
                "1",
                "false",
                "0.0.0.0",
                "::",
                "0.0.0.0:0",
                "[::]:0",
            ];
            let accepted = |plaintext: &&str| {
                super::diagnostics::secret_plaintext_accepted(&clean, plaintext) != Some(false)
            };
            let plaintext = STOCK.into_iter().find(accepted).unwrap_or_default();
            format!("Plaintext(\"{plaintext}\")")
        }
        Some(std) => std.placeholder.to_string(),
        None => opaque(),
    };

    if depth == 0 {
        return unresolved();
    }

    // Serde sees straight through a smart pointer, and so does RON: a
    // `Box<Server>` field is written exactly like a `Server` one.
    if let Some(inner) = wrapped_type(&clean, &TRANSPARENT_WRAPPERS) {
        return generate_default_value_depth(inner, analyzer, depth - 1);
    }

    let Some(info) = analyzer.get_type_info(&clean) else {
        return unresolved();
    };

    match &info.kind {
        TypeKind::Enum(variants) => {
            // A unit variant is a complete value by itself, so prefer one;
            // failing that, the first variant with its own elements supplied.
            let Some(variant) = variants
                .iter()
                .find(|variant| variant.is_unit())
                .or_else(|| variants.first())
            else {
                // An enum with no variants has no inhabitant to name.
                return opaque();
            };
            let serialized = variant.serialized_name(info.rename_all.as_deref());
            let name = ron_identifier(&serialized);
            if let Some(held) = variant.newtype_field() {
                return format!("{name}({})", newtype_payload_default(held, analyzer, depth));
            }
            match positional_elements(&variant.fields, analyzer, depth) {
                Some(elements) => format!("{name}({elements})"),
                None if variant.is_unit() => name.into_owned(),
                // A struct variant's named fields are reported as missing and
                // can be added from there, as for a named struct. One declared
                // with an empty `{}` or `()` is complete as `Nothing()`.
                None => format!("{name}()"),
            }
        }
        // A unit struct is written as its bare name: `ron` refuses `Marker()`.
        // A struct is named the way serde names it, container rename included.
        TypeKind::Struct(_) if info.unit => ron_identifier(info.written_name()).into_owned(),
        TypeKind::Struct(_) if info.newtype_field().is_some() => {
            let held = info
                .newtype_field()
                .map(|f| f.type_name.as_str())
                .unwrap_or_default();
            generate_default_value_depth(held, analyzer, depth - 1)
        }
        TypeKind::Struct(fields) => {
            let name = ron_identifier(info.written_name());
            match positional_elements(fields, analyzer, depth) {
                Some(elements) => format!("{name}({elements})"),
                None => format!("{name}()"),
            }
        }
    }
}

/// What goes between the parentheses of a newtype variant holding `held`, the
/// way `unwrap_variant_newtypes` has it written (see
/// [`NewtypePayload`](super::type_utils::NewtypePayload)): a tuple's values
/// with no parentheses of their own, nothing for a struct — whose fields come
/// back as missing, with an action to add them — or for a unit, and the value
/// itself for anything else. An `Option` is `None`, a whole value on its own.
fn newtype_payload_default(held: &FieldInfo, analyzer: &RustAnalyzer, depth: usize) -> String {
    use super::type_utils::{NewtypePayload, is_option_through_wrappers, newtype_payload};

    let clean = super::type_utils::normalize_type(&held.type_name);
    if is_option_through_wrappers(&clean) {
        return "None".to_string();
    }
    match newtype_payload(&clean, analyzer) {
        NewtypePayload::Struct(_) | NewtypePayload::Unit(_) => String::new(),
        NewtypePayload::Tuple { fields, .. } => {
            positional_elements(&fields, analyzer, depth).unwrap_or_default()
        }
        NewtypePayload::Value | NewtypePayload::Unknown => {
            generate_default_value_depth(&held.type_name, analyzer, depth - 1)
        }
    }
}

/// The comma-separated placeholders for a tuple or newtype's elements, or `None`
/// when `fields` are named (or absent) and so aren't written positionally.
fn positional_elements(
    fields: &[FieldInfo],
    analyzer: &RustAnalyzer,
    depth: usize,
) -> Option<String> {
    if fields.is_empty() || !fields.iter().all(|field| field.is_positional()) {
        return None;
    }
    Some(
        fields
            .iter()
            .map(|field| generate_default_value_depth(&field.type_name, analyzer, depth - 1))
            .collect::<Vec<_>>()
            .join(", "),
    )
}

/// Plural suffix for a count: `""` for exactly one, `"s"` otherwise.
fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

/// Build a `CodeAction` that applies `edits` to a single document (`url`).
///
/// Every code action in this module targets one file, so they all wrap their
/// edits in the same single-entry `changes` map and `WorkspaceEdit`; this
/// centralizes that boilerplate.
fn single_file_action(
    url: &Uri,
    title: String,
    kind: CodeActionKind,
    edits: Vec<TextEdit>,
    diagnostics: Option<Vec<Diagnostic>>,
) -> CodeActionOrCommand {
    let mut changes = std::collections::HashMap::new();
    changes.insert(url.clone(), edits);

    CodeActionOrCommand::CodeAction(CodeAction {
        title,
        kind: Some(kind),
        diagnostics,
        edit: Some(WorkspaceEdit {
            changes: Some(changes),
            ..Default::default()
        }),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(content: &str) -> Tree {
        super::super::ts_utils::parse(content)
    }
    use crate::rust_analyzer::{EnumVariant, TypeKind};

    /// A requested range that touches every value in any document, for tests
    /// about what is offered rather than where.
    const WHOLE_DOCUMENT: Range = Range {
        start: Position {
            line: 0,
            character: 0,
        },
        end: Position {
            line: u32::MAX,
            character: u32::MAX,
        },
    };

    #[test]
    fn test_generate_default_value() {
        let analyzer = RustAnalyzer::new();
        let default_value = |type_name: &str| generate_default_value(type_name, &analyzer);

        assert_eq!(default_value("bool"), "false");
        assert_eq!(default_value("String"), "\"\"");
        assert_eq!(default_value("Option<u32>"), "None");
        assert_eq!(default_value("Vec<u8>"), "[]");
        assert_eq!(default_value("HashMap<String, u32>"), "{}");
        // A set is written as a sequence, not as a `HashSet(...)` call.
        assert_eq!(default_value("HashSet<String>"), "[]");
        assert_eq!(default_value("BTreeSet<u8>"), "[]");

        // Every numeric primitive defaults to 0, including the pointer-sized
        // integers whose names contain non-`iuf` letters.
        for numeric in [
            "i8", "i16", "i32", "i64", "i128", "isize", "u8", "u16", "u32", "u64", "u128", "usize",
            "f32", "f64",
        ] {
            assert_eq!(default_value(numeric), "0", "type: {numeric}");
        }

        // Unknown/custom types fall back to constructor notation, spelled the
        // way RON spells a type: by its last path segment.
        assert_eq!(default_value("Server"), "Server()");
        assert_eq!(default_value("config::Server"), "Server()");

        // A value that takes anything is filled in with the one that says
        // nothing, rather than a `Value()` that `ron` reads as `[]`. A
        // `ron::Map` is the map it is.
        assert_eq!(default_value("ron::Value"), "()");
        assert_eq!(default_value("serde_json::Value"), "()");
        assert_eq!(default_value("Box<ron::value::Value>"), "()");
        assert_eq!(default_value("ron::Map"), "{}");
        assert_eq!(ron::from_str::<ron::Value>("()").unwrap(), ron::Value::Unit);
        assert_eq!(
            ron::from_str::<serde_json::Value>("()").unwrap(),
            serde_json::Value::Null
        );
    }

    /// A field that names a std type through its module path used to miss
    /// every prefix check here and fall through to constructor notation, so
    /// the quick-fix inserted `HashMap<String,u32>()` — which RON cannot
    /// parse. Each of these has to produce the same placeholder as the bare
    /// spelling does.
    #[test]
    fn test_generate_default_value_for_qualified_std_types() {
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "crate::config::Server".to_string(),
            kind: TypeKind::Struct(vec![]),
            ..Default::default()
        });
        let default_value = |type_name: &str| generate_default_value(type_name, &analyzer);

        assert_eq!(
            default_value("std::collections::HashMap<String, u32>"),
            "{}"
        );
        assert_eq!(
            default_value("std::collections::BTreeMap<String, u32>"),
            "{}"
        );
        assert_eq!(default_value("std::collections::HashSet<String>"), "[]");
        assert_eq!(default_value("std::vec::Vec<String>"), "[]");
        assert_eq!(default_value("std::option::Option<u64>"), "None");
        assert_eq!(default_value("std::string::String"), "\"\"");
        // A secret is filled in as the plaintext to encrypt, not as `Secret()`,
        // and as one its type's `FromStr` reads: an empty string is no `u16`.
        assert_eq!(default_value("roniker::Secret"), "Plaintext(\"\")");
        assert_eq!(default_value("roniker::Secret<u16>"), "Plaintext(\"0\")");
        assert_eq!(default_value("Secret<NonZero<u8>>"), "Plaintext(\"1\")");
        assert_eq!(default_value("Secret<bool>"), "Plaintext(\"false\")");
        assert_eq!(
            default_value("Secret<std::net::SocketAddr>"),
            "Plaintext(\"0.0.0.0:0\")"
        );
        assert_eq!(default_value("Secret<Ipv6Addr>"), "Plaintext(\"::\")");
        // A smart pointer is seen through to the type it wraps, qualified or
        // not.
        assert_eq!(default_value("std::boxed::Box<Server>"), "Server()");

        // Each one has to be something RON will actually parse.
        for type_name in [
            "std::collections::HashMap<String, u32>",
            "std::collections::HashSet<String>",
            "std::vec::Vec<String>",
            "std::option::Option<u64>",
            "std::string::String",
        ] {
            let document = format!("Cfg(field: {})", default_value(type_name));
            ron::from_str::<ron::Value>(&document).unwrap_or_else(|e| {
                panic!("placeholder for {type_name} is not valid RON ({e}): {document}")
            });
        }
    }

    /// An enum field's placeholder has to name a variant. `Mode()` names none of
    /// them, so the quick-fix used to hand back a document carrying an
    /// `unknown-variant` error with no further fix on offer.
    #[test]
    fn test_generate_default_value_for_enum_names_a_variant() {
        let variant = |name: &str, fields: Vec<FieldInfo>| EnumVariant {
            name: name.to_string(),
            fields,
            ..Default::default()
        };
        let positional = |type_name: &str| FieldInfo {
            name: "0".to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };

        let mut analyzer = RustAnalyzer::new();
        // A unit variant is a whole value on its own, so it wins even though a
        // tuple variant comes first.
        analyzer.add_type(TypeInfo {
            name: "Mode".to_string(),
            kind: TypeKind::Enum(vec![
                variant("Wait", vec![positional("u64")]),
                variant("Prod", vec![]),
            ]),
            ..Default::default()
        });
        // With no unit variant to pick, the first one is supplied in full.
        analyzer.add_type(TypeInfo {
            name: "Delay".to_string(),
            kind: TypeKind::Enum(vec![variant("Wait", vec![positional("u64")])]),
            ..Default::default()
        });
        // A struct variant's named fields come back as missing-required-field,
        // with a nested action to add them — as for a named struct.
        analyzer.add_type(TypeInfo {
            name: "Send".to_string(),
            kind: TypeKind::Enum(vec![variant(
                "To",
                vec![FieldInfo {
                    name: "addr".to_string(),
                    type_name: "String".to_string(),
                    ..Default::default()
                }],
            )]),
            ..Default::default()
        });
        // `rename_all` decides the name serde expects, so it decides the name
        // the placeholder spells.
        analyzer.add_type(TypeInfo {
            name: "Level".to_string(),
            kind: TypeKind::Enum(vec![variant("VeryLoud", vec![])]),
            rename_all: Some("snake_case".to_string()),
            ..Default::default()
        });
        // A variant declared `Idle {}` has no fields but is no unit variant:
        // `ron` reads it as `Idle()` and refuses the bare name, so the unit
        // variant after it is preferred, and on its own it gets parentheses.
        let braced = EnumVariant {
            parenthesized: true,
            ..variant("Idle", vec![])
        };
        analyzer.add_type(TypeInfo {
            name: "State".to_string(),
            kind: TypeKind::Enum(vec![braced.clone(), variant("Off", vec![])]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Idle".to_string(),
            kind: TypeKind::Enum(vec![braced]),
            ..Default::default()
        });

        assert_eq!(generate_default_value("State", &analyzer), "Off");
        assert_eq!(generate_default_value("Idle", &analyzer), "Idle()");
        assert_eq!(generate_default_value("Mode", &analyzer), "Prod");
        assert_eq!(generate_default_value("Delay", &analyzer), "Wait(0)");
        assert_eq!(generate_default_value("Send", &analyzer), "To()");
        assert_eq!(generate_default_value("Level", &analyzer), "very_loud");
        // Still reachable through the wrappers the validator strips.
        assert_eq!(generate_default_value("Option<Mode>", &analyzer), "None");
    }

    /// A tuple struct has to be given its elements: `Pair()` is a `Pair` short
    /// its elements, which no diagnostic reports — the server called the
    /// document clean and serde then refused to read it. A newtype struct is
    /// the value it holds alone, which is how `unwrap_newtypes` reads it:
    /// `UserId(0)` is refused ("Expected integer").
    #[test]
    fn test_generate_default_value_for_tuple_struct_supplies_elements() {
        let positional = |index: usize, type_name: &str| FieldInfo {
            name: index.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };

        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "UserId".to_string(),
            kind: TypeKind::Struct(vec![positional(0, "u32")]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Pair".to_string(),
            kind: TypeKind::Struct(vec![positional(0, "String"), positional(1, "UserId")]),
            ..Default::default()
        });
        // A named struct keeps the bare constructor: its own required fields are
        // reported and can be added from there.
        analyzer.add_type(TypeInfo {
            name: "Server".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "host".to_string(),
                type_name: "String".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        });
        // A type that contains itself must not send the recursion spinning.
        analyzer.add_type(TypeInfo {
            name: "Node".to_string(),
            kind: TypeKind::Struct(vec![positional(0, "Box<Node>")]),
            ..Default::default()
        });

        assert_eq!(generate_default_value("UserId", &analyzer), "0");
        assert_eq!(generate_default_value("Pair", &analyzer), "Pair(\"\", 0)");
        assert_eq!(generate_default_value("Server", &analyzer), "Server()");
        // A smart pointer is transparent to serde and to RON alike, so it is
        // written as whatever it points at.
        assert_eq!(generate_default_value("Box<UserId>", &analyzer), "0");
        assert_eq!(generate_default_value("Arc<Server>", &analyzer), "Server()");
        assert_eq!(
            generate_default_value("Node", &analyzer),
            "Node()",
            "the recursion is cut off, not followed"
        );
    }

    /// A tuple field, a fixed-size array field and a `char` field all used to
    /// be given a placeholder `ron` cannot read: a tuple got the type name as
    /// a constructor (`(String,u16)()`, which is not RON at all), a `char` got
    /// `char()`, and an array got the `[]` its brackets suggest — RON that
    /// `ron` then refuses to deserialize, since a fixed-size array is written
    /// as a tuple.
    #[test]
    fn test_generate_default_value_for_std_composites() {
        let analyzer = RustAnalyzer::new();

        assert_eq!(
            generate_default_value("(String, u16)", &analyzer),
            "(\"\", 0)"
        );
        assert_eq!(generate_default_value("[u32; 3]", &analyzer), "(0, 0, 0)");
        assert_eq!(generate_default_value("()", &analyzer), "()");
        assert_eq!(generate_default_value("char", &analyzer), "'a'");
        assert_eq!(
            generate_default_value("(bool, Vec<u8>, Option<u8>)", &analyzer),
            "(false, [], None)"
        );
        // A sequence whose length the value decides keeps the brackets.
        assert_eq!(generate_default_value("Vec<u8>", &analyzer), "[]");
        assert_eq!(generate_default_value("HashSet<u8>", &analyzer), "[]");
    }

    /// The point of the placeholders above: the document the quick-fix leaves
    /// behind has to be one the configured application can actually load.
    #[test]
    fn test_missing_field_action_inserts_a_deserializable_document() {
        #[derive(serde::Deserialize)]
        #[allow(dead_code)]
        struct Cfg {
            pair: (String, u16),
            triple: [u32; 3],
            single: (u8,),
            only: [u8; 1],
            initial: char,
            tags: Vec<String>,
        }

        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };
        let type_info = TypeInfo {
            name: "Cfg".to_string(),
            kind: TypeKind::Struct(vec![
                field("pair", "(String, u16)"),
                field("triple", "[u32; 3]"),
                field("single", "(u8,)"),
                field("only", "[u8; 1]"),
                field("initial", "char"),
                field("tags", "Vec<String>"),
            ]),
            ..Default::default()
        };

        let actions = missing_field_actions("Cfg()", &type_info, &RustAnalyzer::new());
        assert!(!actions.is_empty(), "the fields should be offered");
        for (title, document) in actions {
            ron::from_str::<Cfg>(&document).unwrap_or_else(|e| {
                panic!("{title:?} produced {document:?}, which ron rejects: {e}")
            });
            let mut errors = super::super::diagnostics::validate_ron_with_analyzer(
                &document,
                None,
                &type_info,
                &RustAnalyzer::new(),
            );
            errors.retain(|d| d.severity == Some(DiagnosticSeverity::ERROR));
            assert!(errors.is_empty(), "{title:?}: {errors:?}");
        }
    }

    /// Same again for the standard-library types, which the analyzer never
    /// registers and which the opaque fallback therefore reached: the quick-fix
    /// used to fill a required `PathBuf` in as `PathBuf()`, a required
    /// `SocketAddr` as `SocketAddr()` and a required `Duration` as
    /// `Duration()`, none of which `ron` will read.
    #[test]
    fn test_missing_std_field_action_inserts_a_deserializable_document() {
        use std::net::{IpAddr, Ipv6Addr, SocketAddr};
        use std::num::NonZeroU32;
        use std::path::PathBuf;
        use std::time::Duration;

        #[derive(serde::Deserialize)]
        #[allow(dead_code)]
        struct Cfg {
            log_file: PathBuf,
            addr: SocketAddr,
            advertise: IpAddr,
            v6: Ipv6Addr,
            workers: NonZeroU32,
            timeout: Duration,
            queue: std::collections::VecDeque<String>,
            boxed: Box<PathBuf>,
        }

        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };
        let type_info = TypeInfo {
            name: "Cfg".to_string(),
            kind: TypeKind::Struct(vec![
                field("log_file", "PathBuf"),
                field("addr", "SocketAddr"),
                field("advertise", "IpAddr"),
                field("v6", "Ipv6Addr"),
                field("workers", "NonZeroU32"),
                field("timeout", "std::time::Duration"),
                field("queue", "VecDeque<String>"),
                field("boxed", "Box<PathBuf>"),
            ]),
            ..Default::default()
        };

        let actions = missing_field_actions("Cfg()", &type_info, &RustAnalyzer::new());
        assert!(!actions.is_empty(), "the fields should be offered");
        for (title, document) in actions {
            ron::from_str::<Cfg>(&document).unwrap_or_else(|e| {
                panic!("{title:?} produced {document:?}, which ron rejects: {e}")
            });
        }
    }

    /// A type the workspace defines is spelled by its own constructor even when
    /// it shares a name with one of the standard-library types, since its
    /// missing fields come back as a diagnostic with a nested action to finish
    /// the job.
    #[test]
    fn test_std_placeholder_does_not_shadow_a_workspace_type() {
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

        assert_eq!(generate_default_value("Duration", &analyzer), "Duration()");
        // Nothing registered under that name: serde's spelling, not `Duration()`.
        assert_eq!(
            generate_default_value("Duration", &RustAnalyzer::new()),
            "(secs: 0, nanos: 0)"
        );
    }

    /// A workspace type whose name only *begins* like a standard-library
    /// generic is not that generic. Matching the bare prefix used to fill a
    /// required `Options` field in as `None`, a `Vector3` as `[]` and a
    /// `HashMapping` as `{}` — none of which `ron` reads as those structs.
    #[test]
    fn test_generate_default_value_for_lookalike_type_names() {
        let mut analyzer = RustAnalyzer::new();
        for name in ["Options", "Vector3", "HashMapping", "BTreeSetup"] {
            analyzer.add_type(TypeInfo {
                name: name.to_string(),
                kind: TypeKind::Struct(vec![FieldInfo {
                    name: "x".to_string(),
                    type_name: "u8".to_string(),
                    ..Default::default()
                }]),
                ..Default::default()
            });
            assert_eq!(generate_default_value(name, &analyzer), format!("{name}()"));
        }
    }

    /// A unit struct is filled in as its bare name. `Marker()` — what every
    /// struct used to get — is refused by `ron`, so the quick-fix turned a
    /// missing field into a document that still didn't load.
    #[test]
    fn test_generate_default_value_for_unit_struct() {
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "crate::config::Marker".to_string(),
            kind: TypeKind::Struct(Vec::new()),
            unit: true,
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "crate::config::Braced".to_string(),
            kind: TypeKind::Struct(Vec::new()),
            ..Default::default()
        });
        assert_eq!(generate_default_value("Marker", &analyzer), "Marker");
        assert_eq!(generate_default_value("Option<Marker>", &analyzer), "None");
        assert_eq!(generate_default_value("Braced", &analyzer), "Braced()");
    }

    /// A struct with a container `#[serde(rename)]` is written under that
    /// name, and `ron` refuses its Rust name: the quick-fixes used to insert
    /// `Window()` and turn a correct `window: (..)` into `window: Window(..)`
    /// for a `Window` renamed `Win`.
    #[test]
    fn test_actions_write_a_renamed_struct_by_its_serde_name() {
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "crate::config::Window".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "w".to_string(),
                type_name: "u32".to_string(),
                ..Default::default()
            }]),
            rename: Some("Win".to_string()),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "crate::config::Pair".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "0".to_string(),
                type_name: "u8".to_string(),
                ..Default::default()
            }]),
            rename: Some("P".to_string()),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "crate::config::Marker".to_string(),
            kind: TypeKind::Struct(Vec::new()),
            unit: true,
            rename: Some("Mk".to_string()),
            ..Default::default()
        });
        assert_eq!(generate_default_value("Window", &analyzer), "Win()");
        assert_eq!(generate_default_value("Box<Window>", &analyzer), "Win()");
        // A newtype is written as what it holds, under any name.
        assert_eq!(generate_default_value("Pair", &analyzer), "0");
        assert_eq!(generate_default_value("Marker", &analyzer), "Mk");

        let root = TypeInfo {
            name: "crate::config::Config".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "window".to_string(),
                type_name: "Option<Window>".to_string(),
                ..Default::default()
            }]),
            rename: Some("Cfg".to_string()),
            ..Default::default()
        };
        let content = "(window: (w: 1))";
        let url = "file:///test.ron".parse::<Uri>().unwrap();
        let titles: Vec<String> =
            generate_explicit_type_actions(&parse(content), content, &root, &url, &analyzer)
                .into_iter()
                .filter_map(|action| match action {
                    CodeActionOrCommand::CodeAction(action) => Some(action.title),
                    _ => None,
                })
                .collect();
        assert_eq!(
            titles,
            [
                "Make struct name explicit: Cfg",
                "Make field type explicit: window Win"
            ]
        );
    }

    /// The one "make ... explicit" action, among those offered for `content`
    /// as a document of `type_info`, whose title starts with `title`.
    fn explicit_type_action(
        content: &str,
        type_info: &TypeInfo,
        title: &str,
    ) -> Option<CodeActionOrCommand> {
        let url = "file:///test.ron".parse::<Uri>().unwrap();
        let mut actions: Vec<_> =
            generate_explicit_type_actions(
                &parse(content),
                content,
                type_info,
                &url,
                &RustAnalyzer::new(),
            )
                .into_iter()
                .filter(|action| {
                    matches!(action, CodeActionOrCommand::CodeAction(a) if a.title.starts_with(title))
                })
                .collect();
        assert!(actions.len() <= 1, "more than one action titled {title}");
        actions.pop()
    }

    /// A root struct type holding `field` alone.
    fn owning(field: FieldInfo) -> TypeInfo {
        TypeInfo {
            name: "Root".to_string(),
            kind: TypeKind::Struct(vec![field]),
            ..Default::default()
        }
    }

    #[test]
    fn test_explicit_root_type_next_line() {
        let content = "(\n    id: 1,\n    name: \"test\"\n)";
        let type_info = TypeInfo {
            name: "example::User".to_string(),
            kind: TypeKind::Struct(vec![]),
            docs: None,
            source_file: None,
            line: None,
            column: None,
            has_default: false,
            ..Default::default()
        };

        let action = explicit_type_action(content, &type_info, "Make struct name explicit");
        assert!(action.is_some());

        if let Some(CodeActionOrCommand::CodeAction(action)) = action {
            assert_eq!(action.title, "Make struct name explicit: User");
            let edit = action.edit.unwrap();
            let changes = edit.changes.unwrap();
            let text_edits = changes.values().next().unwrap();
            assert_eq!(text_edits.len(), 1);
            assert_eq!(text_edits[0].new_text, "User");
            assert_eq!(text_edits[0].range.start.line, 0);
            assert_eq!(text_edits[0].range.start.character, 0);
        }
    }

    #[test]
    fn test_explicit_field_type_same_line() {
        let content = "User(author: (id: 1, name: \"test\"))";
        let field = FieldInfo {
            name: "author".to_string(),
            type_name: "Author".to_string(),
            docs: None,
            line: None,
            column: None,
            has_default: false,
            ..Default::default()
        };

        let action = explicit_type_action(content, &owning(field), "Make field type explicit");
        assert!(action.is_some());

        if let Some(CodeActionOrCommand::CodeAction(action)) = action {
            assert_eq!(action.title, "Make field type explicit: author Author");
            let edit = action.edit.unwrap();
            let changes = edit.changes.unwrap();
            let text_edits = changes.values().next().unwrap();
            assert_eq!(text_edits.len(), 1);
            assert_eq!(text_edits[0].new_text, "Author");
            // Should insert before the opening paren after "author: "
            assert_eq!(text_edits[0].range.start.line, 0);
            assert_eq!(text_edits[0].range.start.character, 13); // position of '(' after "author: "
        }
    }

    #[test]
    fn test_explicit_field_type_next_line() {
        let content = r#"Post(
    author: (
        id: 5,
        name: "Charlie",
        email: "charlie@example.com"
    )
)"#;
        let field = FieldInfo {
            name: "author".to_string(),
            type_name: "User".to_string(),
            docs: None,
            line: None,
            column: None,
            has_default: false,
            ..Default::default()
        };

        let action = explicit_type_action(content, &owning(field), "Make field type explicit");
        assert!(action.is_some());

        if let Some(CodeActionOrCommand::CodeAction(action)) = action {
            assert_eq!(action.title, "Make field type explicit: author User");
            let edit = action.edit.unwrap();
            let changes = edit.changes.unwrap();
            let text_edits = changes.values().next().unwrap();
            assert_eq!(text_edits.len(), 1);
            assert_eq!(text_edits[0].new_text, "User");
            // Should insert at the opening paren on line 1
            assert_eq!(text_edits[0].range.start.line, 1);
            assert_eq!(text_edits[0].range.start.character, 12); // position of '(' on second line
        }
    }

    /// RON names a struct value by its type's last path segment, after the
    /// `Option` and any smart pointer it is written straight through. Taking
    /// the last segment of the whole declared type instead inserted `Author>`
    /// for an `Option<crate::models::Author>`, and `Box<Author>` for a boxed
    /// one, neither of which RON can parse.
    #[test]
    fn test_explicit_field_type_names_the_wrapped_type() {
        let content = "User(author: (id: 1))";
        for declared in [
            "Option<crate::models::Author>",
            "Option < crate :: models :: Author >",
            "Box<Author>",
            "Option<Arc<models::Author>>",
            "crate::models::Author",
        ] {
            let field = FieldInfo {
                name: "author".to_string(),
                type_name: declared.to_string(),
                ..Default::default()
            };
            let Some(CodeActionOrCommand::CodeAction(action)) =
                explicit_type_action(content, &owning(field), "Make field type explicit")
            else {
                panic!("no action for {declared}");
            };
            assert_eq!(
                action.title, "Make field type explicit: author Author",
                "{declared}"
            );
            let edits =
                &action.edit.unwrap().changes.unwrap()[&"file:///test.ron".parse::<Uri>().unwrap()];
            assert_eq!(edits[0].new_text, "Author", "{declared}");
        }
    }

    /// A newtype struct is written as the value it holds and nothing else
    /// (`unwrap_newtypes`), so the name that goes in front of a struct written
    /// for one is the held struct's. Naming the newtype itself turned a clean
    /// `author: (id: 1)` into an `author: Wrapped(id: 1)` that `ron` refuses.
    #[test]
    fn test_explicit_field_type_names_what_a_newtype_struct_holds() {
        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "crate::models::Author".to_string(),
            kind: TypeKind::Struct(vec![field("id", "u32")]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "crate::models::Wrapped".to_string(),
            kind: TypeKind::Struct(vec![field("0", "Box<Author>")]),
            ..Default::default()
        });
        let root = owning(field("author", "Option<Wrapped>"));
        let content = "(author: (id: 1))";
        let url = "file:///test.ron".parse::<Uri>().unwrap();

        let named: Vec<_> =
            generate_explicit_type_actions(&parse(content), content, &root, &url, &analyzer)
                .into_iter()
                .filter_map(|action| match action {
                    CodeActionOrCommand::CodeAction(action) => {
                        let edits = &action.edit?.changes?[&url];
                        Some((action.title, apply(content, edits)))
                    }
                    _ => None,
                })
                .filter(|(title, _)| title.starts_with("Make field type explicit"))
                .collect();
        assert_eq!(
            named,
            [(
                "Make field type explicit: author Author".to_string(),
                "(author: Author(id: 1))".to_string()
            )]
        );
        let (_, document) = &named[0];
        let reported =
            super::super::diagnostics::validate_ron_with_analyzer(document, None, &root, &analyzer);
        assert!(reported.is_empty(), "{reported:?}");
    }

    /// A field written under one of its `#[serde(alias)]` names is the same
    /// field the validator accepts it as, so its value is offered the type
    /// name all the same.
    #[test]
    fn test_explicit_field_type_under_an_alias() {
        let content = "User(writer: (id: 1))";
        let field = FieldInfo {
            name: "author".to_string(),
            type_name: "Author".to_string(),
            aliases: vec!["writer".to_string()],
            ..Default::default()
        };
        assert!(
            explicit_type_action(content, &owning(field), "Make field type explicit").is_some()
        );
    }

    #[test]
    fn test_no_action_for_explicit_type() {
        let content = "User(id: 1, name: \"test\")";
        let type_info = TypeInfo {
            name: "User".to_string(),
            kind: TypeKind::Struct(vec![]),
            docs: None,
            source_file: None,
            line: None,
            column: None,
            has_default: false,
            ..Default::default()
        };

        // Should not offer action since type is already explicit
        let action = explicit_type_action(content, &type_info, "Make struct name explicit");
        assert!(action.is_none());
    }

    #[test]
    fn test_no_action_for_explicit_field_type() {
        let content = "User(author: Author(id: 1, name: \"test\"))";
        let field = FieldInfo {
            name: "author".to_string(),
            type_name: "Author".to_string(),
            docs: None,
            line: None,
            column: None,
            has_default: false,
            ..Default::default()
        };

        // Should not offer action since field type is already explicit
        let action = explicit_type_action(content, &owning(field), "Make field type explicit");
        assert!(action.is_none());
    }

    #[test]
    fn test_real_world_with_comments_and_spacing() {
        let content = r#"Post(
    id: 123,
    title: "Mixed Syntax Example",
    content: "Demonstrating both explicit and unnamed struct syntax",

    // Explicit type name for author
    author: (
        id: 5,
        name: "Charlie",
        email: "charlie@example.com",
        age: 28,
        bio: None,
        is_active: true,
        roles: ["editor"],
    ),

    likes: 50,
    tags: ["example", "syntax"],
    published: true,
    post_type: Short,
)"#;
        let field = FieldInfo {
            name: "author".to_string(),
            type_name: "User".to_string(),
            docs: None,
            line: None,
            column: None,
            has_default: false,
            ..Default::default()
        };

        let action = explicit_type_action(content, &owning(field), "Make field type explicit");
        assert!(action.is_some());

        if let Some(CodeActionOrCommand::CodeAction(action)) = action {
            assert_eq!(action.title, "Make field type explicit: author User");
            let edit = action.edit.unwrap();
            let changes = edit.changes.unwrap();
            let text_edits = changes.values().next().unwrap();
            assert_eq!(text_edits.len(), 1);
            assert_eq!(text_edits[0].new_text, "User");
            // The opening paren is on line 6 (0-indexed), after the comment
            assert_eq!(text_edits[0].range.start.line, 6);
            // The opening paren is at column 12 (after "    author: ")
            assert_eq!(text_edits[0].range.start.character, 12);

            println!(
                "Line: {}, Character: {}",
                text_edits[0].range.start.line, text_edits[0].range.start.character
            );
        }
    }

    #[test]
    fn test_enum_variant_missing_fields() {
        use crate::rust_analyzer::EnumVariant;

        let variant = EnumVariant {
            name: "StructVariant".to_string(),
            fields: vec![
                FieldInfo {
                    name: "field_a".to_string(),
                    type_name: "String".to_string(),
                    docs: None,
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
            docs: None,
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

        // How RON actually spells an enum value: the bare variant name. The
        // `Enum::Variant(...)` form this used to be written with is a RON syntax
        // error, so it never exercised the feature on a real document.
        let content = "StructVariant(\n    field_a: \"test\"\n)";
        let url = "file:///test.ron".parse::<Uri>().unwrap();

        // Create mock analyzer and client for the test
        use crate::rust_analyzer::RustAnalyzer;

        let analyzer = RustAnalyzer::new();

        let actions = generate_code_actions(
            &parse(content),
            content,
            &type_info,
            &url,
            &analyzer,
            WHOLE_DOCUMENT,
            &[],
        );

        // Should suggest adding missing field_b
        assert!(!actions.is_empty());

        let titles: Vec<String> = actions
            .iter()
            .filter_map(|a| {
                if let CodeActionOrCommand::CodeAction(action) = a {
                    Some(action.title.clone())
                } else {
                    None
                }
            })
            .collect();

        // Should have action mentioning the variant name
        assert!(
            titles.iter().any(|t| t.contains("StructVariant")),
            "got: {titles:?}"
        );
        assert!(
            titles.iter().any(|t| t.contains("field")),
            "got: {titles:?}"
        );
    }

    /// The struct and enum roots share one code path, so the fields a root enum
    /// variant is missing must be inserted exactly as a struct's would be.
    #[test]
    fn test_enum_variant_missing_field_insertion_matches_struct() {
        use crate::rust_analyzer::EnumVariant;

        let fields = vec![
            FieldInfo {
                name: "a".to_string(),
                type_name: "u32".to_string(),
                ..Default::default()
            },
            FieldInfo {
                name: "b".to_string(),
                type_name: "String".to_string(),
                ..Default::default()
            },
        ];
        let as_enum = TypeInfo {
            name: "Mode".to_string(),
            kind: TypeKind::Enum(vec![EnumVariant {
                name: "Prod".to_string(),
                fields: fields.clone(),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let as_struct = TypeInfo {
            name: "Prod".to_string(),
            kind: TypeKind::Struct(fields),
            ..Default::default()
        };

        let content = "Prod(\n    a: 1,\n)";
        let url = "file:///test.ron".parse::<Uri>().unwrap();
        let analyzer = RustAnalyzer::new();

        let edit_sets = |type_info: &TypeInfo| -> Vec<Vec<TextEdit>> {
            generate_code_actions(
                &parse(content),
                content,
                type_info,
                &url,
                &analyzer,
                WHOLE_DOCUMENT,
                &[],
            )
            .iter()
            .filter_map(|a| match a {
                CodeActionOrCommand::CodeAction(a) if a.title.contains("field") => {
                    Some(a.edit.as_ref()?.changes.as_ref()?.get(&url)?.clone())
                }
                _ => None,
            })
            .collect()
        };

        let from_enum = edit_sets(&as_enum);
        assert!(
            !from_enum.is_empty(),
            "a root enum variant's missing fields should be offered"
        );
        assert_eq!(
            from_enum,
            edit_sets(&as_struct),
            "the enum root's edits diverged from the struct root's"
        );
        for edits in &from_enum {
            assert_eq!(apply(content, edits), "Prod(\n    a: 1,\n    b: \"\",\n)");
        }
    }

    /// A tuple variant's fields are positional, so there is no name to insert and
    /// the action must not be offered at all.
    #[test]
    fn test_no_missing_field_action_for_tuple_variant() {
        use crate::rust_analyzer::EnumVariant;

        let type_info = TypeInfo {
            name: "Mode".to_string(),
            kind: TypeKind::Enum(vec![EnumVariant {
                name: "Port".to_string(),
                fields: vec![
                    FieldInfo {
                        name: "0".to_string(),
                        type_name: "u16".to_string(),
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

        let content = "Port(80)";
        let url = "file:///test.ron".parse::<Uri>().unwrap();
        let analyzer = RustAnalyzer::new();

        let actions = generate_code_actions(
            &parse(content),
            content,
            &type_info,
            &url,
            &analyzer,
            WHOLE_DOCUMENT,
            &[],
        );
        let titles: Vec<&str> = actions
            .iter()
            .filter_map(|a| match a {
                CodeActionOrCommand::CodeAction(a) => Some(a.title.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            !titles.iter().any(|t| t.contains("field")),
            "positional fields have no name to insert: {titles:?}"
        );
    }

    /// Adding the root's missing fields has to leave a document the validator
    /// then accepts — that is the whole value of the action. An enum field used
    /// to be filled in as `Mode()`, which names no variant and so came back as
    /// `unknown-variant`, and a newtype field as `UserId()`, which serde
    /// refuses to read while no diagnostic says so. It is filled in as the
    /// value the newtype holds, the one spelling `unwrap_newtypes` reads.
    #[tokio::test]
    async fn test_added_fields_leave_a_document_the_validator_accepts() {
        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };

        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "Mode".to_string(),
            kind: TypeKind::Enum(vec![
                EnumVariant {
                    name: "Dev".to_string(),
                    ..Default::default()
                },
                EnumVariant {
                    name: "Prod".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "UserId".to_string(),
            kind: TypeKind::Struct(vec![field("0", "u32")]),
            ..Default::default()
        });
        let root = TypeInfo {
            name: "Cfg".to_string(),
            kind: TypeKind::Struct(vec![field("mode", "Mode"), field("owner", "UserId")]),
            ..Default::default()
        };
        analyzer.add_type(root.clone());

        let content = "Cfg(\n)";
        let actions = missing_field_actions(content, &root, &analyzer);
        assert_eq!(
            actions,
            vec![(
                "Add 2 required fields".to_string(),
                "Cfg(\n    mode: Dev,\n    owner: 0,\n)".to_string(),
            )]
        );

        for (title, fixed) in actions {
            let errors: Vec<_> = super::super::diagnostics::validate_ron_with_analyzer(
                &fixed, None, &root, &analyzer,
            )
            .into_iter()
            .filter(|d| d.severity != Some(DiagnosticSeverity::INFORMATION))
            .map(|d| d.message)
            .collect();
            assert!(
                errors.is_empty(),
                "'{title}' left problems in:\n{fixed}\n{errors:?}"
            );
            assert!(
                ron::from_str::<ron::Value>(&fixed).is_ok(),
                "'{title}' left unparseable RON:\n{fixed}"
            );
        }
    }

    /// A root type carrying one enum-typed field `mode: Mode`, where `Mode`'s
    /// `Prod` variant requires both `a` and `b`.
    fn nested_variant_fixture() -> (TypeInfo, RustAnalyzer) {
        use crate::rust_analyzer::EnumVariant;

        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "Mode".to_string(),
            kind: TypeKind::Enum(vec![EnumVariant {
                name: "Prod".to_string(),
                fields: vec![
                    FieldInfo {
                        name: "a".to_string(),
                        type_name: "u32".to_string(),
                        ..Default::default()
                    },
                    FieldInfo {
                        name: "b".to_string(),
                        type_name: "String".to_string(),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }]),
            ..Default::default()
        });

        let root = TypeInfo {
            name: "Cfg".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "mode".to_string(),
                type_name: "Mode".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        };
        (root, analyzer)
    }

    /// The titles and resulting documents of every missing-field action offered
    /// for `content`.
    fn missing_field_actions(
        content: &str,
        type_info: &TypeInfo,
        analyzer: &RustAnalyzer,
    ) -> Vec<(String, String)> {
        missing_field_actions_in(content, type_info, analyzer, WHOLE_DOCUMENT)
    }

    /// A struct in a `Some(..)` or a newtype variant is written with its
    /// fields straight in their parentheses (`unwrap_variant_newtypes`), and
    /// that is where the fields it is missing go, under the path of the value
    /// around them. A newtype variant holding a struct is filled in that way,
    /// and so is the one holding a tuple, with each position's placeholder.
    #[test]
    fn test_fields_are_added_to_what_a_newtype_holds() {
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
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "Server".to_string(),
            kind: TypeKind::Struct(vec![field("host", "String"), field("port", "u16")]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Step".to_string(),
            kind: TypeKind::Enum(vec![
                newtype("Run", "Server"),
                newtype("Pair", "(u8, bool)"),
            ]),
            ..Default::default()
        });
        let root = TypeInfo {
            name: "Cfg".to_string(),
            kind: TypeKind::Struct(vec![
                field("server", "Option<Server>"),
                field("step", "Step"),
            ]),
            ..Default::default()
        };

        assert_eq!(
            missing_field_actions(
                "Cfg(server: Some(port: 1), step: Run(port: 2))",
                &root,
                &analyzer
            ),
            vec![
                (
                    "Add 1 required field to server".to_string(),
                    "Cfg(server: Some(port: 1, host: \"\"), step: Run(port: 2))".to_string(),
                ),
                (
                    "Add 1 required field to step::Run".to_string(),
                    "Cfg(server: Some(port: 1), step: Run(port: 2, host: \"\"))".to_string(),
                ),
            ]
        );
        assert_eq!(generate_default_value("Step", &analyzer), "Run()");
        analyzer.add_type(TypeInfo {
            name: "Step".to_string(),
            kind: TypeKind::Enum(vec![newtype("Pair", "(u8, bool)")]),
            ..Default::default()
        });
        assert_eq!(generate_default_value("Step", &analyzer), "Pair(0, false)");
    }

    /// A `Duration` is offered the fields it is missing like a struct of the
    /// workspace's own, wherever it sits.
    #[test]
    fn test_fields_are_added_to_a_std_record() {
        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };
        let root = TypeInfo {
            name: "Cfg".to_string(),
            kind: TypeKind::Struct(vec![
                field("timeout", "std::time::Duration"),
                field("grace", "Option<Duration>"),
            ]),
            ..Default::default()
        };
        assert_eq!(
            missing_field_actions(
                "Cfg(timeout: Duration(secs: 5), grace: Some(nanos: 1))",
                &root,
                &RustAnalyzer::new()
            ),
            vec![
                (
                    "Add 1 required field to timeout".to_string(),
                    "Cfg(timeout: Duration(secs: 5, nanos: 0), grace: Some(nanos: 1))".to_string(),
                ),
                (
                    "Add 1 required field to grace".to_string(),
                    "Cfg(timeout: Duration(secs: 5), grace: Some(nanos: 1, secs: 0))".to_string(),
                ),
            ]
        );
    }

    /// A newtype variant holding an `Option` takes the `Option`'s own `None` and
    /// `Some(..)` as well as what it holds. The fields of the struct in there
    /// were offered next to either, which made a correct document one `ron`
    /// can't parse; they belong in the `Some(..)`, and nowhere in a `None`.
    #[cfg(feature = "analyze")]
    #[test]
    fn test_fields_are_added_inside_an_option_spelled_in_a_variant() {
        let mut analyzer = RustAnalyzer::new();
        let source = r#"
            pub struct Cfg { step: Step }
            pub enum Step {
                Run(Server),
                Maybe(Option<Box<Server>>),
                Pair(Option<(u8, Server)>),
            }
            pub struct Server { host: String }
        "#;
        analyzer.add_source_with_prefix("crate", source).unwrap();
        let root = analyzer.get_type_info("Cfg").unwrap();
        let step = analyzer.get_type_info("Step").unwrap();

        for (written, fixed) in [
            ("Maybe(None)", None),
            ("Maybe(Some(host: \"a\"))", None),
            ("Maybe()", Some(("::Maybe", "Maybe(host: \"\")"))),
            (
                "Maybe(Some())",
                Some(("::Maybe.0", "Maybe(Some(host: \"\"))")),
            ),
            ("Pair(None)", None),
            ("Pair(1, ())", Some(("::Pair.1", "Pair(1, (host: \"\"))"))),
            (
                "Pair(Some(1, ()))",
                Some(("::Pair.0.1", "Pair(Some(1, (host: \"\")))")),
            ),
            // Refused as it is, and no better with a field added after it.
            ("Run(Server())", None),
        ] {
            let nested: Vec<_> = fixed
                .iter()
                .map(|(path, fixed)| {
                    (
                        format!("Add 1 required field to step{path}"),
                        format!("Cfg(step: {fixed})"),
                    )
                })
                .collect();
            let content = format!("Cfg(step: {written})");
            assert_eq!(
                missing_field_actions(&content, root, &analyzer),
                nested,
                "{content}"
            );

            // The same value as the document's root.
            let at_root: Vec<_> = fixed
                .iter()
                .map(|(path, fixed)| {
                    (
                        format!("Add 1 required field to {}", &path[2..]),
                        fixed.to_string(),
                    )
                })
                .collect();
            assert_eq!(
                missing_field_actions(written, step, &analyzer),
                at_root,
                "{written}"
            );
        }
    }

    /// A root newtype struct is written as the value it holds and a root
    /// tuple struct as its values in order, neither of which is a struct value
    /// with the root type's fields. Nothing was offered for a field missing
    /// anywhere in one, and the struct a root newtype holds was offered the
    /// newtype's own name, which `ron` refuses.
    #[test]
    fn test_actions_in_a_root_newtype_or_tuple_struct() {
        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };
        let tuple_struct = |name: &str, fields: &[&str]| TypeInfo {
            name: name.to_string(),
            kind: TypeKind::Struct(
                fields
                    .iter()
                    .enumerate()
                    .map(|(i, held)| field(&i.to_string(), held))
                    .collect(),
            ),
            ..Default::default()
        };
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "Server".to_string(),
            kind: TypeKind::Struct(vec![field("host", "String"), field("tls", "Option<Tls>")]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Tls".to_string(),
            kind: TypeKind::Struct(vec![field("cert", "String")]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Mode".to_string(),
            kind: TypeKind::Enum(vec![EnumVariant {
                name: "Slow".to_string(),
                fields: vec![field("level", "u8")],
                ..Default::default()
            }]),
            ..Default::default()
        });
        let url = "file:///test.ron".parse::<Uri>().unwrap();

        for (root, content, title, expected) in [
            (
                tuple_struct("Servers", &["Vec<Server>"]),
                "[(tls: None), (host: \"b\")]",
                "Add 1 required field to [0]",
                "[(tls: None, host: \"\"), (host: \"b\")]",
            ),
            (
                tuple_struct("ByName", &["HashMap<String, Server>"]),
                "{\"a\": ()}",
                "Add 1 required field to [\"a\"]",
                "{\"a\": (host: \"\")}",
            ),
            (
                tuple_struct("Wrap", &["Server"]),
                "(tls: None)",
                "Add 1 required field",
                "(tls: None, host: \"\")",
            ),
            (
                tuple_struct("Wrap", &["Server"]),
                "(host: \"a\", tls: ())",
                "Add 1 required field to tls",
                "(host: \"a\", tls: (cert: \"\"))",
            ),
            (
                tuple_struct("MaybeServer", &["Option<Server>"]),
                "Some(tls: None)",
                "Add 1 required field",
                "Some(tls: None, host: \"\")",
            ),
            (
                tuple_struct("WrapMode", &["Mode"]),
                "Slow()",
                "Add 1 required field to Slow",
                "Slow(level: 0)",
            ),
            // A tuple struct, with its name and without.
            (
                tuple_struct("Route", &["String", "Server"]),
                "(\"a\", ())",
                "Add 1 required field to .1",
                "(\"a\", (host: \"\"))",
            ),
            (
                tuple_struct("Route", &["String", "Server"]),
                "Route(\"a\", ())",
                "Add 1 required field to .1",
                "Route(\"a\", (host: \"\"))",
            ),
        ] {
            analyzer.add_type(root.clone());
            assert_eq!(
                missing_field_actions(content, &root, &analyzer),
                [(title.to_string(), expected.to_string())],
                "{}: {content}",
                root.name
            );
            let reported = super::super::diagnostics::validate_ron_with_analyzer(
                expected, None, &root, &analyzer,
            );
            assert!(reported.is_empty(), "{expected}: {reported:?}");
        }

        // The name in front of what a root newtype holds is the held
        // struct's, and its fields are named from that struct's.
        let explicit = |root: &TypeInfo, content: &str| -> Vec<(String, String)> {
            generate_explicit_type_actions(&parse(content), content, root, &url, &analyzer)
                .into_iter()
                .filter_map(|action| match action {
                    CodeActionOrCommand::CodeAction(action) => {
                        let edits = &action.edit?.changes?[&url];
                        Some((action.title, apply(content, edits)))
                    }
                    _ => None,
                })
                .collect()
        };
        let wrap = tuple_struct("Wrap", &["Server"]);
        assert_eq!(
            explicit(&wrap, "(host: \"a\", tls: (cert: \"c\"))"),
            [
                (
                    "Make struct name explicit: Server".to_string(),
                    "Server(host: \"a\", tls: (cert: \"c\"))".to_string()
                ),
                (
                    "Make field type explicit: tls Tls".to_string(),
                    "(host: \"a\", tls: Tls(cert: \"c\"))".to_string()
                ),
            ]
        );
        // One that holds no struct has no name to write, and neither has an
        // enum, whose own name is never written.
        let servers = tuple_struct("Servers", &["Vec<Server>"]);
        assert_eq!(explicit(&servers, "(host: \"a\")"), []);
        let wrap_mode = tuple_struct("WrapMode", &["Mode"]);
        assert_eq!(explicit(&wrap_mode, "(level: 1)"), []);
        let mode = analyzer.get_type_info("Mode").unwrap();
        assert_eq!(explicit(mode, "(level: 1)"), []);
    }

    /// "Add all missing fields" is only worth offering when it adds something
    /// "Add required fields" doesn't. When every missing field is required the
    /// two made the same edit, and the menu showed the fix twice under two
    /// titles. With an optional field missing too, both stay on offer.
    #[test]
    fn test_add_all_is_not_offered_when_it_adds_only_the_required_fields() {
        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };
        let root = TypeInfo {
            name: "Cfg".to_string(),
            kind: TypeKind::Struct(vec![
                field("port", "u16"),
                field("host", "String"),
                field("timeout", "Option<u64>"),
            ]),
            ..Default::default()
        };
        let analyzer = RustAnalyzer::new();
        let titles = |content: &str| -> Vec<String> {
            missing_field_actions(content, &root, &analyzer)
                .into_iter()
                .map(|(title, _)| title)
                .collect()
        };

        // Only required fields are missing: one action.
        assert_eq!(
            titles("Cfg(\n    timeout: None,\n)"),
            vec!["Add 2 required fields"]
        );
        // An optional field is missing as well: both, since they now differ.
        assert_eq!(
            titles("Cfg(\n)"),
            vec!["Add 2 required fields", "Add all 3 missing fields"]
        );
        // Only an optional field is missing: just the "all" action.
        assert_eq!(
            titles("Cfg(\n    port: 1,\n    host: \"\",\n)"),
            vec!["Add all 1 missing field"]
        );
    }

    /// [`missing_field_actions`] for an editor asking about `range` only.
    fn missing_field_actions_in(
        content: &str,
        type_info: &TypeInfo,
        analyzer: &RustAnalyzer,
        range: Range,
    ) -> Vec<(String, String)> {
        let url = "file:///test.ron".parse::<Uri>().unwrap();
        generate_code_actions(
            &parse(content),
            content,
            type_info,
            &url,
            analyzer,
            range,
            &[],
        )
        .iter()
        .filter_map(|a| match a {
            CodeActionOrCommand::CodeAction(a) if a.title.contains("field") => {
                let edits = a.edit.as_ref()?.changes.as_ref()?.get(&url)?;
                Some((a.title.clone(), apply(content, edits)))
            }
            _ => None,
        })
        .collect()
    }

    /// An editor asks for code actions wherever the cursor lands, so the
    /// nested missing-field actions are the ones for the values under the
    /// cursor. Walking every value in the document to answer cost as much as a
    /// full diagnostics pass per request, and filled the menu with fixes for
    /// values nowhere near it.
    #[test]
    fn test_nested_actions_are_offered_for_the_values_the_range_touches() {
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "Item".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "a".to_string(),
                    type_name: "u32".to_string(),
                    ..Default::default()
                },
                FieldInfo {
                    name: "b".to_string(),
                    type_name: "String".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        });
        let root = TypeInfo {
            name: "Cfg".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "items".to_string(),
                type_name: "Vec<Item>".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let content = "Cfg(\n    items: [\n        Item(a: 1),\n        Item(b: \"x\"),\n    ],\n)";
        let at = |line, character| {
            Range::new(
                Position::new(line, character),
                Position::new(line, character),
            )
        };
        let titles = |range| -> Vec<String> {
            missing_field_actions_in(content, &root, &analyzer, range)
                .into_iter()
                .map(|(title, _)| title)
                .collect()
        };

        assert_eq!(titles(at(2, 14)), ["Add 1 required field to items[0]"]);
        assert_eq!(titles(at(3, 14)), ["Add 1 required field to items[1]"]);
        // A selection spanning both elements is offered both.
        assert_eq!(
            titles(Range::new(Position::new(2, 8), Position::new(3, 8))),
            [
                "Add 1 required field to items[0]",
                "Add 1 required field to items[1]"
            ]
        );
        // On the root's own name, neither element is under the cursor.
        assert!(titles(at(0, 1)).is_empty());
    }

    /// Fields missing from an enum variant nested under a root field have to be
    /// inserted into that variant's own parens. They used to go through the
    /// root-only insertion path, which appended them to the document root — so
    /// the quick-fix left the variant still incomplete and added fields the root
    /// type doesn't have.
    #[test]
    fn test_nested_variant_fields_are_inserted_into_the_variant() {
        let (root, analyzer) = nested_variant_fixture();
        let content = "Cfg(\n    mode: Prod(\n        a: 1,\n    ),\n)";

        assert_eq!(
            missing_field_actions(content, &root, &analyzer),
            vec![(
                "Add 1 required field to mode::Prod".to_string(),
                "Cfg(\n    mode: Prod(\n        a: 1,\n        b: \"\",\n    ),\n)".to_string(),
            )]
        );
    }

    /// Only a variant's own fields count as supplied. The walk used to descend
    /// through them, so a field of some nested type that happened to share a
    /// name with a required one made the variant look complete.
    #[test]
    fn test_nested_variant_ignores_field_names_of_nested_values() {
        let (root, analyzer) = nested_variant_fixture();
        // `b` here belongs to `Inner`, not to `Prod`.
        let content = "Cfg(\n    mode: Prod(\n        a: 1,\n        junk: Inner(b: 2),\n    ),\n)";

        let actions = missing_field_actions(content, &root, &analyzer);
        assert_eq!(
            actions.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>(),
            ["Add 1 required field to mode::Prod"],
            "`b` is still missing from `Prod`"
        );
    }

    /// A root type `Cfg(server, certs, extra)` over nested *structs*:
    /// `Server` requires `host` and `port` and carries an optional
    /// `tls: Option<Tls>`, `Tls` requires `cert`, `certs` is a `Vec<Tls>` with a
    /// default, and `extra: Option<Defaults>` resolves to a type carrying a
    /// container-level `#[serde(default)]`.
    ///
    /// Every test below spells out all three root fields, so the only actions
    /// left are the nested ones under test.
    fn nested_struct_fixture() -> (TypeInfo, RustAnalyzer) {
        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };

        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "Server".to_string(),
            kind: TypeKind::Struct(vec![
                field("host", "String"),
                field("port", "u16"),
                field("tls", "Option<Tls>"),
            ]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Tls".to_string(),
            kind: TypeKind::Struct(vec![field("cert", "String")]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Defaults".to_string(),
            kind: TypeKind::Struct(vec![field("anything", "String")]),
            has_default: true,
            ..Default::default()
        });

        let root = TypeInfo {
            name: "Cfg".to_string(),
            kind: TypeKind::Struct(vec![
                field("server", "Server"),
                FieldInfo {
                    has_default: true,
                    ..field("certs", "Vec<Tls>")
                },
                field("extra", "Option<Defaults>"),
            ]),
            ..Default::default()
        };
        (root, analyzer)
    }

    /// The fields a nested *struct* value is missing used to get no quick-fix at
    /// all: only the document root and an enum variant one level under it were
    /// walked, so the `missing-required-field` diagnostic the validator reports
    /// for `server` named a field the user then had to type out by hand.
    #[test]
    fn test_nested_struct_fields_are_inserted_into_the_struct() {
        let (root, analyzer) = nested_struct_fixture();
        let content = "Cfg(\n    server: Server(\n        port: 1,\n    ),\n    certs: [],\n    extra: None,\n)";

        assert_eq!(
            missing_field_actions(content, &root, &analyzer),
            vec![(
                "Add 1 required field to server".to_string(),
                "Cfg(\n    server: Server(\n        port: 1,\n        host: \"\",\n    ),\n    certs: [],\n    extra: None,\n)".to_string(),
            )]
        );
    }

    /// The walk keeps going below the first nested value, and sees through the
    /// `Some(...)` that RON spells an inhabited `Option` with — so `Tls` is
    /// recognized as the value of `tls`, rather than `Some` being mistaken for
    /// it.
    #[test]
    fn test_nested_struct_walk_descends_through_option() {
        let (root, analyzer) = nested_struct_fixture();
        let content = "Cfg(\n    server: Server(host: \"h\", port: 1, tls: Some(Tls())),\n    certs: [],\n    extra: None,\n)";

        assert_eq!(
            missing_field_actions(content, &root, &analyzer),
            vec![(
                "Add 1 required field to server.tls".to_string(),
                "Cfg(\n    server: Server(host: \"h\", port: 1, tls: Some(Tls(cert: \"\"))),\n    certs: [],\n    extra: None,\n)".to_string(),
            )]
        );
    }

    /// Each element of a `Vec<T>` is a value of `T` in its own right, and the
    /// action has to name which one it fills in.
    #[test]
    fn test_nested_struct_walk_visits_array_elements() {
        let (root, analyzer) = nested_struct_fixture();
        let content = "Cfg(\n    server: Server(host: \"h\", port: 1),\n    certs: [Tls(cert: \"a\"), Tls()],\n    extra: None,\n)";

        assert_eq!(
            missing_field_actions(content, &root, &analyzer),
            vec![(
                "Add 1 required field to certs[1]".to_string(),
                "Cfg(\n    server: Server(host: \"h\", port: 1),\n    certs: [Tls(cert: \"a\"), Tls(cert: \"\")],\n    extra: None,\n)".to_string(),
            )]
        );
    }

    /// Each value of a `HashMap<K, V>` is a value of `V`, the same as an
    /// element of a `Vec<V>`, and the action names it by its key. The walk
    /// stopped at the map, so the validator's `missing-required-field` on a
    /// map value came with no quick-fix.
    #[test]
    fn test_nested_struct_walk_visits_map_values() {
        let (_, analyzer) = nested_struct_fixture();
        let root = TypeInfo {
            name: "Cfg".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "certs".to_string(),
                type_name: "HashMap<String, Option<Tls>>".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let content = "Cfg(\n    certs: {\n        \"a\": Some(Tls(cert: \"x\")),\n        \"b\": Some(Tls()),\n    },\n)";

        assert_eq!(
            missing_field_actions(content, &root, &analyzer),
            vec![(
                "Add 1 required field to certs[\"b\"]".to_string(),
                "Cfg(\n    certs: {\n        \"a\": Some(Tls(cert: \"x\")),\n        \"b\": Some(Tls(cert: \"\")),\n    },\n)".to_string(),
            )]
        );
    }

    /// Each key of a `HashMap<K, V>` is a value of `K`, and gets the quick-fix
    /// for the `missing-required-field` the validator reports on it. The walk
    /// left the keys alone, so a struct written as a key was the one nested
    /// value with the diagnostic and no fix. A map in another map's values is
    /// keyed by its own `K`, not the outer map's.
    #[test]
    fn test_nested_struct_walk_visits_map_keys() {
        let (_, analyzer) = nested_struct_fixture();
        let root = TypeInfo {
            name: "Cfg".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "pins".to_string(),
                    type_name: "Option<BTreeMap<Tls, Tls>>".to_string(),
                    ..Default::default()
                },
                FieldInfo {
                    name: "nested".to_string(),
                    type_name: "HashMap<String, Vec<HashMap<Tls, u8>>>".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        let content = "Cfg(\n    pins: Some({(): Tls(cert: \"x\"), Tls(cert: \"y\"): ()}),\n    nested: {\"a\": [{Tls(): 1}]},\n)";

        assert_eq!(
            missing_field_actions(content, &root, &analyzer),
            vec![
                (
                    "Add 1 required field to pins[key ()]".to_string(),
                    "Cfg(\n    pins: Some({(cert: \"\"): Tls(cert: \"x\"), Tls(cert: \"y\"): ()}),\n    nested: {\"a\": [{Tls(): 1}]},\n)".to_string(),
                ),
                (
                    "Add 1 required field to pins[Tls(cert: \"y\")]".to_string(),
                    "Cfg(\n    pins: Some({(): Tls(cert: \"x\"), Tls(cert: \"y\"): (cert: \"\")}),\n    nested: {\"a\": [{Tls(): 1}]},\n)".to_string(),
                ),
                (
                    "Add 1 required field to nested[\"a\"][0][key Tls()]".to_string(),
                    "Cfg(\n    pins: Some({(): Tls(cert: \"x\"), Tls(cert: \"y\"): ()}),\n    nested: {\"a\": [{Tls(cert: \"\"): 1}]},\n)".to_string(),
                ),
            ]
        );
    }

    /// A map spelled with its module path inside an `Option` or a `Vec` is the
    /// map it is: only the outermost name of a declared type loses its path
    /// when it is normalized, so the `std::collections::BTreeMap<..>` an
    /// `Option` held was taken for a type of the consumer's own and its keys
    /// got no quick-fix.
    #[test]
    fn test_nested_struct_walk_finds_a_path_qualified_map_inside_a_wrapper() {
        let (_, analyzer) = nested_struct_fixture();
        let root = TypeInfo {
            name: "Cfg".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "pins".to_string(),
                    type_name: "Option<std::collections::BTreeMap<Tls, u8>>".to_string(),
                    ..Default::default()
                },
                FieldInfo {
                    name: "all".to_string(),
                    type_name: "Vec<std::collections::HashMap<Tls, u8>>".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        let content = "Cfg(pins: Some({(): 1}), all: [{Tls(): 2}])";

        assert_eq!(
            missing_field_actions(content, &root, &analyzer),
            vec![
                (
                    "Add 1 required field to pins[key ()]".to_string(),
                    "Cfg(pins: Some({(cert: \"\"): 1}), all: [{Tls(): 2}])".to_string(),
                ),
                (
                    "Add 1 required field to all[0][key Tls()]".to_string(),
                    "Cfg(pins: Some({(): 1}), all: [{Tls(cert: \"\"): 2}])".to_string(),
                ),
            ]
        );
    }

    /// A map is found through everything a document writes it straight
    /// through, by the one walk hover and completion find it with: a newtype
    /// struct is written as the map it holds (`unwrap_newtypes`), and a slice
    /// as an array of them. The walk here had a copy of that loop which knew
    /// neither, so the keys of both maps got the validator's
    /// `missing-required-field` and no quick-fix.
    #[test]
    fn test_nested_struct_walk_finds_map_keys_behind_a_newtype_struct_and_a_slice() {
        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };
        let (_, mut analyzer) = nested_struct_fixture();
        analyzer.add_type(TypeInfo {
            name: "Pins".to_string(),
            kind: TypeKind::Struct(vec![field("0", "BTreeMap<Tls, u8>")]),
            ..Default::default()
        });
        let root = TypeInfo {
            name: "Cfg".to_string(),
            kind: TypeKind::Struct(vec![
                field("pins", "Pins"),
                field("all", "Box<[HashMap<Tls, u8>]>"),
            ]),
            ..Default::default()
        };
        let content = "Cfg(pins: {(): 1}, all: [{Tls(): 2}])";

        // The validator asks for both keys' fields.
        let reported: Vec<_> =
            super::super::diagnostics::validate_ron_with_analyzer(content, None, &root, &analyzer)
                .into_iter()
                .filter(|diagnostic| diagnostic.severity == Some(DiagnosticSeverity::ERROR))
                .map(|diagnostic| diagnostic.message)
                .collect();
        assert_eq!(reported, ["Required fields: cert"; 2]);
        assert_eq!(
            missing_field_actions(content, &root, &analyzer),
            vec![
                (
                    "Add 1 required field to pins[key ()]".to_string(),
                    "Cfg(pins: {(cert: \"\"): 1}, all: [{Tls(): 2}])".to_string(),
                ),
                (
                    "Add 1 required field to all[0][key Tls()]".to_string(),
                    "Cfg(pins: {(): 1}, all: [{Tls(cert: \"\"): 2}])".to_string(),
                ),
            ]
        );
    }

    /// A field's declared type is seen through every wrapper, the way the
    /// validator recurses: a value of `Option<Box<Tls>>` and an element of
    /// `Vec<Option<Tls>>` are both values of `Tls`. Stripping a single generic
    /// layer stopped at `Box<Tls>` and `Option<Tls>`, which name no type.
    #[test]
    fn test_nested_struct_walk_sees_through_every_wrapper() {
        let (_, analyzer) = nested_struct_fixture();
        let root = TypeInfo {
            name: "Cfg".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "pinned".to_string(),
                    type_name: "Option<Box<Tls>>".to_string(),
                    ..Default::default()
                },
                FieldInfo {
                    name: "chain".to_string(),
                    type_name: "Vec<Option<Tls>>".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        let content = "Cfg(\n    pinned: Some(Tls()),\n    chain: [Some(Tls())],\n)";

        assert_eq!(
            missing_field_actions(content, &root, &analyzer)
                .iter()
                .map(|(title, _)| title.as_str())
                .collect::<Vec<_>>(),
            [
                "Add 1 required field to pinned",
                "Add 1 required field to chain[0]"
            ]
        );
    }

    /// A struct written in a position — of a tuple, a fixed-size array, a tuple
    /// struct with or without its name, or a tuple variant's payload — is a
    /// value of the type that position declares, named by the position. The
    /// walk stopped at every one of them, so the validator's
    /// `missing-required-field` there came with no quick-fix.
    #[test]
    fn test_nested_struct_walk_visits_positions() {
        use crate::rust_analyzer::EnumVariant;

        let (_, mut analyzer) = nested_struct_fixture();
        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };
        analyzer.add_type(TypeInfo {
            name: "Pinned".to_string(),
            kind: TypeKind::Struct(vec![field("0", "u8"), field("1", "Tls")]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Mode".to_string(),
            kind: TypeKind::Enum(vec![EnumVariant {
                name: "Chain".to_string(),
                fields: vec![field("0", "u8"), field("1", "Vec<Tls>")],
                ..Default::default()
            }]),
            ..Default::default()
        });
        let root = TypeInfo {
            name: "Cfg".to_string(),
            kind: TypeKind::Struct(vec![
                field("pair", "(String, Tls)"),
                field("pairs", "Option<Vec<(u8, Tls)>>"),
                field("both", "[Tls; 2]"),
                field("pinned", "Pinned"),
                field("unnamed", "Pinned"),
                field("mode", "Mode"),
            ]),
            ..Default::default()
        };
        let content = "Cfg(\n    pair: (\"a\", Tls()),\n    pairs: Some([(1, Tls(cert: \"x\")), (2, ())]),\n    both: (Tls(cert: \"x\"), Tls()),\n    pinned: Pinned(1, Tls()),\n    unnamed: (1, ()),\n    mode: Chain(1, [Tls()]),\n)";

        let actions = missing_field_actions(content, &root, &analyzer);
        assert_eq!(
            actions
                .iter()
                .map(|(title, _)| title.as_str())
                .collect::<Vec<_>>(),
            [
                "Add 1 required field to pair.1",
                "Add 1 required field to pairs[1].1",
                "Add 1 required field to both.1",
                "Add 1 required field to pinned.1",
                "Add 1 required field to unnamed.1",
                "Add 1 required field to mode::Chain.1[0]",
            ]
        );
        // Each into the value it names, and nowhere else.
        assert_eq!(
            actions[1].1,
            content.replace("(2, ())", "(2, (cert: \"\"))"),
        );
        assert_eq!(
            actions[5].1,
            content.replace("[Tls()]", "[Tls(cert: \"\")]"),
        );
    }

    /// An absent `Option` is written as the bare `None`, which parses as a
    /// `struct` node named `None`. Taking it for a value of the field's own type
    /// would offer to fill in fields of a value that isn't there.
    #[test]
    fn test_no_nested_action_for_absent_option() {
        let (root, analyzer) = nested_struct_fixture();
        let content = "Cfg(\n    server: Server(host: \"h\", port: 1, tls: None),\n    certs: [],\n    extra: None,\n)";

        assert_eq!(missing_field_actions(content, &root, &analyzer), vec![]);
    }

    /// A container-level `#[serde(default)]` fills in whatever is absent, so
    /// nothing nested under it is required.
    #[test]
    fn test_no_nested_action_for_container_default() {
        let (root, analyzer) = nested_struct_fixture();
        let content = "Cfg(\n    server: Server(host: \"h\", port: 1),\n    certs: [],\n    extra: Defaults(),\n)";

        assert_eq!(missing_field_actions(content, &root, &analyzer), vec![]);
    }

    #[test]
    fn test_remove_unknown_field_action() {
        let content = "(\n    name: \"a\",\n    bogus: 1,\n)";
        let url = "file:///test.ron".parse::<Uri>().unwrap();
        let diagnostic = Diagnostic {
            range: Range::new(Position::new(2, 4), Position::new(2, 9)),
            severity: Some(DiagnosticSeverity::ERROR),
            message: "Unknown field 'bogus'".to_string(),
            code: Some(NumberOrString::String("unknown-field".to_string())),
            ..Default::default()
        };

        let actions = generate_remove_field_actions(&parse(content), content, &[diagnostic], &url);
        assert_eq!(actions.len(), 1);
        let CodeActionOrCommand::CodeAction(action) = &actions[0] else {
            panic!("expected code action");
        };
        assert_eq!(action.title, "Remove field 'bogus'");

        let edits = &action.edit.as_ref().unwrap().changes.as_ref().unwrap()[&url];
        assert_eq!(edits.len(), 1);
        // The field is alone on its line: the whole line is removed
        assert_eq!(edits[0].new_text, "");
        assert_eq!(edits[0].range.start, Position::new(2, 0));
        assert_eq!(edits[0].range.end, Position::new(3, 0));
    }

    /// Edit ranges are columns in UTF-16 code units, not bytes. A non-ASCII
    /// string value earlier on the line used to shift every edit on that line
    /// one column right per extra byte, so applying the quick-fix ate the
    /// wrong text instead of the field it named.
    #[test]
    fn test_remove_field_action_columns_are_utf16() {
        let content = "(host: \"münchen\", bogus: 1, port: 80)";
        let url = "file:///test.ron".parse::<Uri>().unwrap();
        let start = content.chars().position(|c| c == 'b').unwrap() as u32;
        let diagnostic = Diagnostic {
            range: Range::new(Position::new(0, start), Position::new(0, start + 5)),
            severity: Some(DiagnosticSeverity::ERROR),
            message: "Unknown field 'bogus'".to_string(),
            code: Some(NumberOrString::String("unknown-field".to_string())),
            ..Default::default()
        };

        let actions = generate_remove_field_actions(&parse(content), content, &[diagnostic], &url);
        let CodeActionOrCommand::CodeAction(action) = &actions[0] else {
            panic!("expected code action, got {actions:?}");
        };
        assert_eq!(action.title, "Remove field 'bogus'");

        let edits = &action.edit.as_ref().unwrap().changes.as_ref().unwrap()[&url];
        assert_eq!(
            apply(content, edits),
            // The separating space is left behind, as it is for an ASCII-only
            // document; what matters is that `bogus: 1,` is what went away.
            "(host: \"münchen\",  port: 80)",
            "the quick-fix must remove the field it named and nothing else"
        );
    }

    /// Insertions anchor on the last thing inside the parens, whose column is
    /// likewise reported in UTF-16 code units.
    #[test]
    fn test_field_insertion_columns_are_utf16() {
        assert_eq!(
            insert("(host: \"münchen\")", &[("port", "u16")]),
            "(host: \"münchen\", port: 0)"
        );
        assert_eq!(
            insert(
                "Config(\n    host: \"münchen\", // the office\n)",
                &[("port", "u16")]
            ),
            "Config(\n    host: \"münchen\", // the office\n    port: 0,\n)"
        );
    }

    /// A CRLF document gets CRLF lines. The field used to be inserted between
    /// the anchor line's `\r` and its `\n`, at a column past the end of the
    /// line, and to end in a bare `\n`.
    #[test]
    fn test_field_insertion_keeps_crlf() {
        let content = "Config(\r\n    host: \"x\", // c\r\n    a: 1,\r\n)\r\n";
        let tree = parse(content);
        let edits = root_insertions(&tree, content, &[("port", "u16")]);
        assert!(
            edits.iter().all(|e| e.range.end.character
                <= super::super::ts_utils::line_width(content, e.range.end.line as usize)),
            "an edit reached past the end of its line: {edits:?}"
        );
        assert_eq!(
            insert(content, &[("port", "u16")]),
            "Config(\r\n    host: \"x\", // c\r\n    a: 1,\r\n    port: 0,\r\n)\r\n"
        );
        assert_eq!(
            insert("Config(\r\n    host: \"x\" // c\r\n)", &[("port", "u16")]),
            "Config(\r\n    host: \"x\", // c\r\n    port: 0,\r\n)"
        );
    }

    /// A document with a misspelled field and a misspelled variant, nested and
    /// at the root, alongside the analyzer and root type it is validated
    /// against.
    fn misspelled_fixture() -> (RustAnalyzer, TypeInfo) {
        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "Mode".to_string(),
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
        });
        analyzer.add_type(TypeInfo {
            name: "Server".to_string(),
            kind: TypeKind::Struct(vec![
                field("max_connections", "u32"),
                FieldInfo {
                    rename: Some("retry-limit".to_string()),
                    has_default: true,
                    ..field("retry_limit", "u32")
                },
            ]),
            ..Default::default()
        });
        let root = TypeInfo {
            name: "Cfg".to_string(),
            kind: TypeKind::Struct(vec![field("mode", "Mode"), field("server", "Server")]),
            ..Default::default()
        };
        analyzer.add_type(root.clone());
        (analyzer, root)
    }

    /// The "did you mean" of an unknown field or variant is offered as the
    /// quick-fix it describes. Only removing the field used to be offered,
    /// which threw the value away along with the typo.
    #[test]
    fn test_respell_actions_fix_what_the_diagnostics_suggest() {
        use super::super::diagnostics::validate_ron_with_analyzer;

        let (analyzer, root) = misspelled_fixture();
        let url = "file:///test.ron".parse::<Uri>().unwrap();
        let respell = |content: &str| {
            let diagnostics = validate_ron_with_analyzer(content, None, &root, &analyzer);
            let tree = parse(content);
            let edits: Vec<TextEdit> = generate_code_actions(
                &tree,
                content,
                &root,
                &url,
                &analyzer,
                WHOLE_DOCUMENT,
                &diagnostics,
            )
            .into_iter()
            .filter_map(|action| match action {
                CodeActionOrCommand::CodeAction(a) if a.title.starts_with("Change to") => {
                    assert_eq!(a.kind, Some(CodeActionKind::QUICKFIX));
                    assert_eq!(a.is_preferred, Some(true));
                    Some(a.edit.unwrap().changes.unwrap().remove(&url).unwrap())
                }
                _ => None,
            })
            .flatten()
            .collect();
            apply(content, &edits)
        };

        assert_eq!(
            respell(
                "Cfg(\n    mode: Produktion,\n    server: Server(\n        max_conections: 5,\n    ),\n)"
            ),
            "Cfg(\n    mode: Production,\n    server: Server(\n        max_connections: 5,\n    ),\n)"
        );

        // A kebab-case name can only be written as a raw identifier: `ron`
        // refuses a bare `retry-limit` and says to write `r#retry-limit`.
        assert_eq!(
            respell("Cfg(server: Server(max_connections: 5, retry_limit: 3))"),
            "Cfg(server: Server(max_connections: 5, r#retry-limit: 3))"
        );
    }

    /// Respelling has to leave a document the validator then accepts.
    #[test]
    fn test_respelled_document_validates() {
        use super::super::diagnostics::validate_ron_with_analyzer;

        let (analyzer, root) = misspelled_fixture();
        let url = "file:///test.ron".parse::<Uri>().unwrap();
        let content = "Cfg(\n    mode: Produktion,\n    server: Server(\n        max_conections: 5,\n    ),\n)";
        let diagnostics = validate_ron_with_analyzer(content, None, &root, &analyzer);
        let edits: Vec<TextEdit> = generate_respell_actions(&diagnostics, &url)
            .into_iter()
            .flat_map(|action| match action {
                CodeActionOrCommand::CodeAction(a) => {
                    a.edit.unwrap().changes.unwrap().remove(&url).unwrap()
                }
                _ => Vec::new(),
            })
            .collect();
        assert_eq!(edits.len(), 2, "one respelling per typo: {edits:?}");

        // A respelled `r#retry-limit` is left out: the grammar does not read
        // a raw identifier back yet (#68).
        let fixed = apply(content, &edits);
        let errors: Vec<_> = validate_ron_with_analyzer(&fixed, None, &root, &analyzer)
            .into_iter()
            .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
            .collect();
        assert!(
            errors.is_empty(),
            "the respelled document still has {errors:?}"
        );
    }

    /// A field written as a raw identifier is read as the name `ron` reads,
    /// and an edit to it takes in the `r#`: the respelled `r#retry-limit`
    /// validates, and removing an unknown `r#bogus` leaves no `r#` behind,
    /// which `ron` would refuse.
    #[test]
    fn test_raw_identifier_field_edited_whole() {
        use super::super::diagnostics::validate_ron_with_analyzer;

        let (analyzer, root) = misspelled_fixture();
        let url = "file:///test.ron".parse::<Uri>().unwrap();
        let errors = |content: &str| {
            validate_ron_with_analyzer(content, None, &root, &analyzer)
                .into_iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .collect::<Vec<_>>()
        };

        let respelled =
            "Cfg(mode: Production, server: Server(max_connections: 5, r#retry-limit: 3))";
        assert_eq!(errors(respelled), []);

        let content = "Cfg(mode: Production, server: Server(max_connections: 5, r#bogus: 3))";
        let diagnostics = errors(content);
        let [unknown] = diagnostics.as_slice() else {
            panic!("expected one error, got {diagnostics:?}");
        };
        assert_eq!(unknown.message, "Unknown field 'bogus'");
        let tree = super::super::ts_utils::parse(content);
        let edits: Vec<TextEdit> =
            generate_remove_field_actions(&tree, content, &diagnostics, &url)
                .into_iter()
                .flat_map(|action| match action {
                    CodeActionOrCommand::CodeAction(a) => {
                        a.edit.unwrap().changes.unwrap().remove(&url).unwrap()
                    }
                    _ => Vec::new(),
                })
                .collect();
        assert_eq!(
            apply(content, &edits),
            "Cfg(mode: Production, server: Server(max_connections: 5, ))"
        );
    }

    /// A name close to nothing serde accepts has no spelling to change to, and
    /// a suggestion on any other code is not a respelling.
    #[test]
    fn test_no_respell_action_without_a_suggestion() {
        use super::super::diagnostics::validate_ron_with_analyzer;

        let (analyzer, root) = misspelled_fixture();
        let content = "Cfg(mode: Zzz, unrelated: 1)";
        let diagnostics = validate_ron_with_analyzer(content, None, &root, &analyzer);
        assert!(
            diagnostics
                .iter()
                .any(|d| d.message.starts_with("Unknown variant 'Zzz'"))
        );
        let url = "file:///test.ron".parse::<Uri>().unwrap();
        assert!(generate_respell_actions(&diagnostics, &url).is_empty());

        let mismatch = Diagnostic {
            code: Some(NumberOrString::String("type-mismatch".to_string())),
            data: Some(LSPAny::String("true".to_string())),
            ..Default::default()
        };
        assert!(generate_respell_actions(&[mismatch], &url).is_empty());
    }

    #[test]
    fn test_remove_field_action_ignores_other_codes() {
        let content = "(name: \"a\")";
        let url = "file:///test.ron".parse::<Uri>().unwrap();
        let diagnostic = Diagnostic {
            range: Range::new(Position::new(0, 1), Position::new(0, 5)),
            message: "Type mismatch: expected u32".to_string(),
            code: Some(NumberOrString::String("type-mismatch".to_string())),
            ..Default::default()
        };

        let actions = generate_remove_field_actions(&parse(content), content, &[diagnostic], &url);
        assert!(actions.is_empty());
    }

    /// Apply single-document `TextEdit`s so tests can assert on the document a
    /// user would actually end up with. Edits are applied back to front, the
    /// way a client does it.
    fn apply(content: &str, edits: &[TextEdit]) -> String {
        let offset = |pos| super::super::ts_utils::position_to_byte_offset(content, pos);
        let mut ordered: Vec<&TextEdit> = edits.iter().collect();
        ordered.sort_by_key(|e| std::cmp::Reverse(offset(e.range.start)));

        let mut result = content.to_string();
        for edit in ordered {
            result.replace_range(
                offset(edit.range.start)..offset(edit.range.end),
                &edit.new_text,
            );
        }
        result
    }

    fn missing(names: &[(&str, &str)]) -> Vec<(String, FieldInfo)> {
        names
            .iter()
            .map(|(name, type_name)| {
                (
                    name.to_string(),
                    FieldInfo {
                        name: name.to_string(),
                        type_name: type_name.to_string(),
                        ..Default::default()
                    },
                )
            })
            .collect()
    }

    /// The edits that insert `fields` into the root struct of `content`.
    fn root_insertions(tree: &Tree, content: &str, fields: &[(&str, &str)]) -> Vec<TextEdit> {
        let root = root_struct_node(tree, content).expect("expected a root struct");
        generate_field_insertions(&root, content, &missing(fields), &RustAnalyzer::new())
            .expect("expected an insertion edit")
    }

    /// Insert `fields` into the root struct of `content` and return the
    /// resulting document, asserting it still parses as RON.
    fn insert(content: &str, fields: &[(&str, &str)]) -> String {
        let tree = parse(content);
        let result = apply(content, &root_insertions(&tree, content, fields));
        ron::from_str::<ron::Value>(&result)
            .unwrap_or_else(|e| panic!("insertion produced invalid RON ({e}):\n{result}"));
        result
    }

    /// A kebab-case field name is inserted as the raw identifier `ron` reads,
    /// on a line of its own, on the struct's one line and into `()` alike: a
    /// bare `max-size: 0` is not RON at all.
    #[test]
    fn test_insert_kebab_case_names_as_raw_identifiers() {
        assert_eq!(
            insert("Cfg(\n    a: 1,\n)", &[("max-size", "u32")]),
            "Cfg(\n    a: 1,\n    r#max-size: 0,\n)"
        );
        assert_eq!(
            insert("Cfg(a: 1)", &[("max-size", "u32"), ("a.b", "bool")]),
            "Cfg(a: 1, r#max-size: 0, r#a.b: false)"
        );
        assert_eq!(insert("()", &[("max-size", "u32")]), "(r#max-size: 0)");
    }

    /// The placeholder for an enum names a variant, and one renamed to a
    /// kebab-case name only as the raw identifier `ron` reads.
    #[test]
    fn test_generate_default_value_for_kebab_case_variant() {
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "Speed".to_string(),
            kind: TypeKind::Enum(vec![EnumVariant {
                name: "SlowIo".to_string(),
                ..Default::default()
            }]),
            rename_all: Some("kebab-case".to_string()),
            ..Default::default()
        });
        assert_eq!(generate_default_value("Speed", &analyzer), "r#slow-io");
        assert_eq!(
            generate_default_value("Option<Speed>", &analyzer),
            "None",
            "an Option is still left out"
        );
    }

    #[test]
    fn test_insert_after_existing_trailing_comma() {
        // The formatter this server ships emits a trailing comma after the last
        // field, so this is the shape nearly every real document has.
        assert_eq!(
            insert("Cfg(\n    a: 1,\n)", &[("b", "u32")]),
            "Cfg(\n    a: 1,\n    b: 0,\n)"
        );
    }

    #[test]
    fn test_insert_adds_missing_separator() {
        assert_eq!(
            insert("Cfg(\n    a: 1\n)", &[("b", "u32")]),
            "Cfg(\n    a: 1,\n    b: 0,\n)"
        );
    }

    #[test]
    fn test_insert_multiple_fields() {
        assert_eq!(
            insert("Cfg(\n    a: 1,\n)", &[("b", "String"), ("c", "bool")]),
            "Cfg(\n    a: 1,\n    b: \"\",\n    c: false,\n)"
        );
    }

    #[test]
    fn test_insert_into_empty_struct() {
        assert_eq!(insert("Cfg(\n)", &[("b", "u32")]), "Cfg(\n    b: 0,\n)");
        assert_eq!(insert("Cfg()", &[("b", "u32")]), "Cfg(b: 0)");
    }

    /// `()` is a struct value with nothing in it, but the grammar hands it back
    /// as one indivisible `unit` token — no `(` and `)` children to anchor an
    /// insertion between. Without a path of its own the missing-field quick-fix
    /// had nothing to offer on the very document that is missing everything.
    #[test]
    fn test_insert_into_empty_unnamed_struct() {
        assert_eq!(insert("()", &[("b", "u32")]), "(b: 0)");
        assert_eq!(
            insert("()", &[("b", "u32"), ("c", "String")]),
            "(b: 0, c: \"\")"
        );
        // Not on the first line, and not at column 0: the insertion point is
        // one character past the `(` wherever that happens to be.
        assert_eq!(
            insert("// a comment\n    ()", &[("b", "u32")]),
            "// a comment\n    (b: 0)"
        );
    }

    /// Nor does the grammar know `()` with space inside, which is what pressing
    /// Enter between the parentheses leaves.
    #[test]
    fn test_insert_into_unnamed_struct_holding_only_space() {
        assert_eq!(insert("( )", &[("b", "u32")]), "(b: 0 )");
        assert_eq!(insert("(\n)", &[("b", "u32")]), "(\n    b: 0,\n)");
        assert_eq!(
            insert("(\n    // todo\n)", &[("b", "u32")]),
            "(\n    b: 0,\n    // todo\n)"
        );
    }

    #[test]
    fn test_insert_keeps_single_line_struct_on_one_line() {
        assert_eq!(insert("Cfg(a: 1)", &[("b", "u32")]), "Cfg(a: 1, b: 0)");
    }

    #[test]
    fn test_insert_after_trailing_comment() {
        // The comma must not land inside the comment.
        assert_eq!(
            insert("Cfg(\n    a: 1 // about a\n)", &[("b", "u32")]),
            "Cfg(\n    a: 1, // about a\n    b: 0,\n)"
        );
    }

    #[test]
    fn test_insert_matches_existing_indentation() {
        assert_eq!(
            insert("Cfg(\n\ta: 1,\n)", &[("b", "u32")]),
            "Cfg(\n\ta: 1,\n\tb: 0,\n)"
        );
        assert_eq!(
            insert("Cfg(\n        a: 1,\n)", &[("b", "u32")]),
            "Cfg(\n        a: 1,\n        b: 0,\n)"
        );
    }

    #[test]
    fn test_insert_into_unterminated_struct() {
        // Mid-edit documents have a zero-width MISSING ")" instead of a real
        // one; the insertion still belongs after the last field.
        let content = "Cfg(\n    a: 1,\n";
        let tree = parse(content);
        let edits = root_insertions(&tree, content, &[("b", "u32")]);
        assert_eq!(apply(content, &edits), "Cfg(\n    a: 1,\n    b: 0,\n");
    }

    #[test]
    fn test_add_missing_fields_action_yields_valid_ron() {
        // End to end through the public entry point, on the document shape the
        // formatter produces.
        let content = "Cfg(\n    a: 1,\n)";
        let type_info = TypeInfo {
            name: "Cfg".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "a".to_string(),
                    type_name: "u32".to_string(),
                    ..Default::default()
                },
                FieldInfo {
                    name: "b".to_string(),
                    type_name: "String".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        let url = "file:///test.ron".parse::<Uri>().unwrap();
        let analyzer = RustAnalyzer::new();

        let actions = generate_code_actions(
            &parse(content),
            content,
            &type_info,
            &url,
            &analyzer,
            WHOLE_DOCUMENT,
            &[],
        );
        let edit_sets: Vec<&Vec<TextEdit>> = actions
            .iter()
            .filter_map(|a| match a {
                CodeActionOrCommand::CodeAction(a) if a.title.contains("field") => {
                    a.edit.as_ref()?.changes.as_ref()?.get(&url)
                }
                _ => None,
            })
            .collect();
        assert!(!edit_sets.is_empty(), "expected a missing-field action");
        for edits in edit_sets {
            assert_eq!(apply(content, edits), "Cfg(\n    a: 1,\n    b: \"\",\n)");
        }
    }

    /// A field written under its `#[serde(alias)]` is present, as the validator
    /// and the required-field action already agreed. "Add all missing fields"
    /// only looked at the serialized and Rust names, so it offered to insert
    /// the aliased field a second time — a document `ron` then refuses.
    #[test]
    fn test_add_all_missing_fields_skips_a_field_written_under_an_alias() {
        let type_info = TypeInfo {
            name: "Cfg".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "debug_mode".to_string(),
                    type_name: "Option<bool>".to_string(),
                    aliases: vec!["verbose".to_string()],
                    ..Default::default()
                },
                FieldInfo {
                    name: "port".to_string(),
                    type_name: "Option<u16>".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        let url = "file:///test.ron".parse::<Uri>().unwrap();
        let content = "Cfg(\n    verbose: Some(true),\n)";

        let actions = generate_code_actions(
            &parse(content),
            content,
            &type_info,
            &url,
            &RustAnalyzer::new(),
            WHOLE_DOCUMENT,
            &[],
        );
        let titles: Vec<&str> = actions
            .iter()
            .filter_map(|a| match a {
                CodeActionOrCommand::CodeAction(a) => Some(a.title.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(titles, vec!["Add all 1 missing field"]);
    }

    /// The validator reports `missing-required-field` on a nested `()`, so the
    /// quick-fix that fills it in has to reach it too — otherwise the error
    /// names fields the user is left to type out by hand.
    #[test]
    fn test_nested_empty_unnamed_struct_gets_its_own_action() {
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
            name: "Cfg".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "srv".to_string(),
                type_name: "Server".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let url = "file:///test.ron".parse::<Uri>().unwrap();

        let content = "Cfg(\n    srv: (),\n)";
        let actions = generate_code_actions(
            &parse(content),
            content,
            &config,
            &url,
            &analyzer,
            WHOLE_DOCUMENT,
            &[],
        );
        let nested: Vec<(&String, &Vec<TextEdit>)> = actions
            .iter()
            .filter_map(|a| match a {
                CodeActionOrCommand::CodeAction(a) if a.title.ends_with("to srv") => {
                    Some((&a.title, a.edit.as_ref()?.changes.as_ref()?.get(&url)?))
                }
                _ => None,
            })
            .collect();

        assert_eq!(
            nested.len(),
            1,
            "expected one action for the nested value. Got: {actions:?}"
        );
        assert_eq!(nested[0].0, "Add 1 required field to srv");
        assert_eq!(
            apply(content, nested[0].1),
            "Cfg(\n    srv: (host: \"\"),\n)",
            "the field goes into the empty value's own parens"
        );
    }
}
