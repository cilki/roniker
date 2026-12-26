use super::ts_utils::{
    ancestor_chain, ancestors, child_by_kind, field_name, innermost_of_kind, is_comment, is_some,
    is_some_wrapper, node_at_position, node_text, owning_field_for_children,
    position_to_byte_offset, struct_field_names, struct_fields, struct_name, struct_values,
    tuple_elements,
};
use std::collections::HashSet;
use tower_lsp_server::ls_types::Position;
use tree_sitter::{Node, Tree};

/// One struct value the cursor is inside, i.e. one step of the nesting path
/// from the document's root value down to the cursor.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TypeContext {
    /// The struct name written in the document, when the value has one
    /// (e.g. `User(...)`). RON lets the name be omitted (`(...)`), in which
    /// case this is `None` and only `field_name` says what the type is.
    pub type_name: Option<String>,
    /// The name of the field this value is the value of (`server` for the
    /// `(...)` in `server: (...)`), or `None` when the value belongs to no
    /// field — which is the case for the document's root value, and for a
    /// value written in a position of a tuple struct or a tuple variant.
    pub field_name: Option<String>,
    /// The steps from the value of `field_name` — or, with no field, from the
    /// struct value around it — down to this value: `[Position(1)]` for the
    /// `(a: 1)` of `Rate(5, (a: 1))`, `[Position(0)]` for the one of
    /// `pair: ((a: 1), 2)`, `[MapKey]` for the one of `limits: {(a: 1): 2}`,
    /// and empty for a value that is the field's value itself. A tuple, a tuple
    /// struct, a tuple variant and a map entry each add one; an array or a
    /// `Some(..)` adds none, since the type it is declared with says what its
    /// elements are.
    pub positions: Vec<Step>,
    /// With no `field_name` and some `positions`, the name written in front of
    /// the struct value around this one, which is what says which variant's
    /// positions they are when that value is an enum's: the `Rate` of
    /// `Rate(5, (a: 1))`.
    pub payload_of: Option<String>,
    /// [`Self::holds_option`] of the struct value `payload_of` names: whether
    /// `positions` starts at an `Option` written out, the `Some(..)` of
    /// `Opt(Some(5, (a: 1)))`, rather than at a position of what a newtype
    /// variant holds, `Opt(5, (a: 1))`.
    pub payload_in_option: bool,
    /// Whether the value holds an `Option`'s own spelling, `None` or
    /// `Some(..)`: the `Opt(Some(..))` of a newtype variant holding an
    /// `Option<Inner>`, as opposed to its `Opt(region: ..)`. Such a variant
    /// takes `Inner`'s fields straight in its parentheses, unless the `Option`
    /// is written out, which is the difference this keeps.
    pub holds_option: bool,
}

/// One step of [`TypeContext::positions`]: from a value to one written inside
/// it whose type its own declared type doesn't simply wrap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// A position of a tuple, a fixed-size array, a tuple struct or a tuple
    /// variant.
    Position(usize),
    /// The key of a map entry.
    MapKey,
    /// The value of a map entry.
    MapValue,
}

/// Where a value sits, as a walk down the parse tree carries it from a node to
/// that node's children: the field it is written for, and the steps between
/// it and that field (or the struct value around it). See
/// [`TypeContext::positions`].
#[derive(Debug, Clone, Default)]
pub struct ValuePlace<'a> {
    pub field: Option<&'a str>,
    pub positions: Vec<Step>,
    pub payload_of: Option<&'a str>,
    pub payload_in_option: bool,
}

impl<'a> ValuePlace<'a> {
    /// The place of `child`, one of `node`'s children, given that `self` is
    /// `node`'s own. `position` is where `child` is among
    /// [`positional_values`] of `node`, when it is one of them.
    ///
    /// A map entry's key and value used to add no step at all, so the key was
    /// taken for a value of the map's value type: nothing inside the `(a: 1)`
    /// of `{(a: 1): 2}` resolved, and in a map whose values are structs the
    /// key was given their fields — to complete, to hover and to rename.
    pub fn for_child(
        &self,
        node: &Node,
        child: &Node,
        content: &'a str,
        position: Option<usize>,
    ) -> Self {
        let field = owning_field_for_children(node, content, self.field);
        let mut place = if node.kind() == "field" {
            ValuePlace {
                field,
                ..ValuePlace::default()
            }
        } else if node.kind() == "struct" && !is_some(node, content) {
            ValuePlace {
                field,
                positions: Vec::new(),
                payload_of: struct_name(node, content),
                payload_in_option: holds_option(node, content),
            }
        } else {
            ValuePlace {
                field,
                ..self.clone()
            }
        };
        place.positions.extend(position.map(Step::Position));
        // The key is the entry's first value, whether or not the rest of the
        // entry has been typed yet.
        if node.kind() == "map_entry" && child.is_named() && !is_comment(child) {
            let mut walk = node.walk();
            let key = node
                .named_children(&mut walk)
                .find(|value| !is_comment(value) && !value.is_missing());
            place.positions.push(match key {
                Some(key) if key.id() == child.id() => Step::MapKey,
                _ => Step::MapValue,
            });
        }
        place
    }
}

/// The values of `node` that are written in a position, each standing for the
/// declared type of that position: those of a tuple, and of a tuple struct or a
/// tuple variant. Empty for any other node, and for a `Some(..)`, whose value
/// is the `Option`'s and is found by unwrapping its type instead.
pub fn positional_values<'a>(node: &Node<'a>, content: &str) -> Vec<Node<'a>> {
    match node.kind() {
        "tuple" => tuple_elements(node),
        "struct" if !is_some_wrapper(node, content) => struct_values(node, content),
        _ => Vec::new(),
    }
}

/// Find the nested type context at a cursor position using tree-sitter.
/// Returns a stack of type contexts from outermost to innermost, with one
/// entry per enclosing struct value whether or not it names its type. The
/// first entry is therefore always the document's root value, which lets
/// [`navigate_type_contexts`] walk the stack without having to guess how the
/// document was written.
///
/// [`navigate_type_contexts`]: super::navigation::navigate_type_contexts
pub fn find_type_context_at_position(
    tree: &Tree,
    content: &str,
    position: Position,
) -> Vec<TypeContext> {
    let Some(current) = node_at_position(tree, content, position) else {
        return Vec::new();
    };

    // The chain arrives outermost first, which is the order the contexts are
    // wanted in, and costs one descent rather than one `parent` call per level.
    // Each struct's owning field comes down the chain with it for the same
    // reason: asking per struct is another walk back up per struct.
    let mut contexts = Vec::new();
    let mut place = ValuePlace::default();
    let chain = ancestor_chain(tree, current);
    for (i, node) in chain.iter().enumerate() {
        if is_struct_value(node, content) {
            contexts.push(struct_type_context(node, content, &place));
        }
        if let Some(child) = chain.get(i + 1) {
            let position = positional_values(node, content)
                .iter()
                .position(|value| value.id() == child.id());
            place = place.for_child(node, child, content, position);
        }
    }
    contexts
}

/// Whether `node` is a struct value, one step of the nesting path a
/// [`TypeContext`] describes. A `Some(..)` is not: the value inside it is the
/// value of the field the `Some` is written for, and so are the values of a
/// tuple written straight in it (`unwrap_variant_newtypes`), each in its
/// position. One holding named fields is that struct value itself, without
/// parentheses of its own, and so a step like an unnamed struct (see
/// [`struct_type_context`]).
pub fn is_struct_value(node: &Node, content: &str) -> bool {
    node.kind() == "struct" && (!is_some(node, content) || writes_fields(node, content))
}

/// Whether the struct value `node` writes named fields, counting one whose
/// value isn't typed yet: `region: ` with no value parses as an identifier
/// followed by a stray `:`, which is no `field` node at all.
fn writes_fields(node: &Node, content: &str) -> bool {
    if !struct_fields(node).is_empty() {
        return true;
    }
    let mut walk = node.walk();
    let children: Vec<Node> = node.children(&mut walk).collect();
    children.windows(2).any(|pair| {
        pair[0].kind() == "identifier"
            && pair[1].kind() == "ERROR"
            && node_text(&pair[1], content).map(str::trim) == Some(":")
    })
}

/// The type context a `struct` node contributes: the type name the value writes
/// out, when it writes one, and where it is written — see [`TypeContext`].
///
/// `place` is where the node sits, which the caller supplies because it is
/// walking the tree and so already has it — see [`ValuePlace::for_child`].
pub fn struct_type_context(node: &Node, content: &str, place: &ValuePlace) -> TypeContext {
    TypeContext {
        // `Some(a: 1)` names no type: it is the `Option`'s value, as `(a: 1)`
        // would be.
        type_name: struct_name(node, content)
            .filter(|_| !is_some(node, content))
            .map(str::to_string),
        field_name: place.field.map(str::to_string),
        positions: place.positions.clone(),
        payload_of: place
            .payload_of
            .filter(|_| place.field.is_none() && !place.positions.is_empty())
            .map(str::to_string),
        payload_in_option: place.payload_in_option,
        holds_option: holds_option(node, content),
    }
}

/// Whether the one value in the parentheses of `node` is an `Option`'s own
/// spelling, `None` or `Some(..)`. See [`TypeContext::holds_option`].
fn holds_option(node: &Node, content: &str) -> bool {
    match struct_values(node, content).as_slice() {
        [only] => is_some(only, content) || node_text(only, content) == Some("None"),
        _ => false,
    }
}

/// Get the field name at a specific position in RON content using tree-sitter
pub fn get_field_at_position(tree: &Tree, content: &str, position: Position) -> Option<String> {
    let current = node_at_position(tree, content, position)?;

    // While a value is still being typed with no terminator (e.g. `mode: ` with
    // no trailing comma yet), tree-sitter can't build a `field` node: the field
    // name parses as a bare `identifier` and the dangling `:` becomes an `ERROR`
    // sibling. The ancestor walk below would then skip past the real field and
    // report the enclosing field instead (or nothing at all), so value
    // completion falls back to offering every workspace type. Recover the field
    // name from that `identifier ERROR(":")` pair first.
    if let Some(name) = unterminated_field_pair(tree, current, content, position)
        .and_then(|(name, _)| node_text(&name, content))
    {
        return Some(name.to_string());
    }

    // Walk up to find a field node
    ancestors(tree, current).find_map(|node| field_name(&node, content).map(str::to_string))
}

/// The field whose value the cursor is positioned to type, when that value is
/// unterminated and so has no `field` node of its own: the cursor must be at or
/// past the dangling `:`. Callers choosing between completing a field name and
/// completing a value have no `field` node to go on in that case.
pub fn unterminated_value_field(tree: &Tree, content: &str, position: Position) -> Option<String> {
    let node = node_at_position(tree, content, position)?;
    let (name, colon) = unterminated_field_pair(tree, node, content, position)?;
    if position_to_byte_offset(content, position) < colon.end_byte() {
        return None;
    }
    node_text(&name, content).map(str::to_string)
}

/// Locate the `identifier` / `ERROR(":")` child pair that an unterminated field
/// leaves behind in the struct containing `node`, if the cursor is at or past it.
///
/// A `,` between the colon and the cursor closes the field off: a field left
/// without a value (`shape: ,`) is still such a pair, and the cursor anywhere
/// after its comma is on a later field — or between fields — not on its value.
fn unterminated_field_pair<'a>(
    tree: &'a Tree,
    node: Node<'a>,
    content: &str,
    position: Position,
) -> Option<(Node<'a>, Node<'a>)> {
    let cursor_byte = position_to_byte_offset(content, position);
    let struct_node = innermost_of_kind(tree, node, "struct")?;

    let mut walk = struct_node.walk();
    let children: Vec<Node> = struct_node.children(&mut walk).collect();
    let (at, pair) = children
        .windows(2)
        .enumerate()
        .filter(|(_, pair)| pair[0].kind() == "identifier" && pair[1].kind() == "ERROR")
        .filter(|(_, pair)| node_text(&pair[1], content).map(str::trim) == Some(":"))
        .rfind(|(_, pair)| cursor_byte >= pair[0].start_byte())?;
    let closed = children[at + 2..]
        .iter()
        .take_while(|child| child.end_byte() <= cursor_byte)
        .any(|child| child.kind() == ",");
    (!closed).then_some((pair[0], pair[1]))
}

/// Whether byte offset `cursor` is on the name `struct_node` is written with —
/// the `ServerConfig` of `ServerConfig(..)`, from its first character to just
/// past its last — rather than inside its parentheses. Always `false` for a
/// value written without a name, `(..)`.
pub fn cursor_on_struct_name(struct_node: &Node, cursor: usize) -> bool {
    struct_node.kind() == "struct"
        && struct_node.child(0).is_some_and(|name| {
            name.kind() == "identifier" && name.start_byte() <= cursor && cursor <= name.end_byte()
        })
}

/// Whether `position` is on the name of the innermost struct value around it,
/// as [`cursor_on_struct_name`] decides. A `Some(..)` is no value of its own
/// (see [`is_struct_value`]), so the cursor on a `Some` is not counted.
pub fn on_struct_value_name(tree: &Tree, content: &str, position: Position) -> bool {
    let cursor = position_to_byte_offset(content, position);
    node_at_position(tree, content, position)
        .and_then(|current| innermost_of_kind(tree, current, "struct"))
        .is_some_and(|node| is_struct_value(&node, content) && cursor_on_struct_name(&node, cursor))
}

/// Find the current variant context (enum variant name) at a position
pub fn find_current_variant_context(
    tree: &Tree,
    content: &str,
    position: Position,
) -> Option<String> {
    let node = find_current_variant_node(tree, content, position)?;
    struct_name(&node, content).map(str::to_string)
}

/// The struct value whose name [`find_current_variant_context`] finds.
pub fn find_current_variant_node<'a>(
    tree: &'a Tree,
    content: &str,
    position: Position,
) -> Option<Node<'a>> {
    // Walk up to find the innermost struct node with a name. An `Option`'s
    // `Some(..)` names no variant of the enum being completed: it wraps one of
    // the values of the variant around it, `Pair(Fast, Some(|))`. Nor does a
    // value the cursor is on the name of, rather than inside: the `Fast` of
    // `Mode(Fa|st(..))` is one of the values of `Mode`, the variant around it.
    let cursor = position_to_byte_offset(content, position);
    let current = node_at_position(tree, content, position)?;
    // Whatever the name's case: serde spells a variant renamed by
    // `rename_all = "snake_case"` and the like in lowercase, `custom(..)`.
    // Whether it really names a variant is the caller's to decide, against
    // the enum's serialized names.
    ancestors(tree, current).find(|node| {
        is_struct_value(node, content)
            && !cursor_on_struct_name(node, cursor)
            && struct_name(node, content).is_some()
    })
}

/// The field names already written in the struct value the cursor is inside —
/// the innermost one, which is the value whose type completion offers fields
/// from. Reading them off the document's root value instead, whatever the
/// depth, hid a nested field whenever the root happened to share its name and
/// re-offered the ones the nested value had already written.
///
/// A cursor inside no struct at all (in whitespace around the root value) falls
/// back to the root value's fields.
pub fn extract_fields_from_ron<'a>(
    tree: &Tree,
    content: &'a str,
    position: Position,
) -> HashSet<&'a str> {
    node_at_position(tree, content, position)
        .and_then(|node| innermost_of_kind(tree, node, "struct"))
        .or_else(|| child_by_kind(&tree.root_node(), "struct"))
        .map(|struct_node| struct_field_names(&struct_node, content))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(content: &str) -> Tree {
        super::super::ts_utils::parse(content)
    }

    #[test]
    fn test_find_type_context_nested() {
        let content = r#"PostReference(Post(
    id: 42,
    author: User(
        name: "Alice",
    ),
))"#;
        // Position inside User
        let contexts =
            find_type_context_at_position(&parse(content), content, Position::new(3, 20));
        assert_eq!(contexts.len(), 3);
        assert_eq!(contexts[0].type_name.as_deref(), Some("PostReference"));
        assert_eq!(contexts[1].type_name.as_deref(), Some("Post"));
        assert_eq!(contexts[2].type_name.as_deref(), Some("User"));
        // Only `User` is the value of a field; the other two are the root value
        // and a tuple-struct payload.
        assert_eq!(contexts[0].field_name, None);
        assert_eq!(contexts[1].field_name, None);
        assert_eq!(contexts[2].field_name.as_deref(), Some("author"));
    }

    /// Each struct's owning field comes down the ancestor chain with it now,
    /// rather than from a walk back out of it, so every level of the nesting
    /// has to still name the field it is the value of — and the root, which is
    /// the value of none, has to still say so.
    #[test]
    fn test_find_type_context_names_the_owning_field_at_every_level() {
        let content = "A(b: B(c: C(d: D(e: 1))))";
        // on the `1`
        let contexts = find_type_context_at_position(
            &parse(content),
            content,
            Position::new(0, content.find('1').unwrap() as u32),
        );
        let named: Vec<_> = contexts
            .iter()
            .map(|c| (c.type_name.as_deref(), c.field_name.as_deref()))
            .collect();
        assert_eq!(
            named,
            vec![
                (Some("A"), None),
                (Some("B"), Some("b")),
                (Some("C"), Some("c")),
                (Some("D"), Some("d")),
            ]
        );
    }

    #[test]
    fn test_find_type_context_unnamed_structs() {
        // RON lets a struct value omit its name. Every enclosing struct still
        // gets a context, so the first entry is always the root value and the
        // field name is there to resolve the type from.
        let content = "(\n    server: (\n        host: \"x\",\n    ),\n)";
        let contexts =
            find_type_context_at_position(&parse(content), content, Position::new(2, 10));
        assert_eq!(contexts.len(), 2);
        assert_eq!(
            contexts[0],
            TypeContext {
                type_name: None,
                field_name: None,
                ..Default::default()
            }
        );
        assert_eq!(
            contexts[1],
            TypeContext {
                type_name: None,
                field_name: Some("server".to_string()),
                ..Default::default()
            }
        );
    }

    #[test]
    fn test_find_type_context_unnamed_struct_in_array() {
        // An array is not a struct, so the element's owning field is still
        // found through it.
        let content = "Config(\n    servers: [\n        (host: \"x\"),\n    ],\n)";
        let contexts =
            find_type_context_at_position(&parse(content), content, Position::new(2, 12));
        assert_eq!(contexts.len(), 2);
        assert_eq!(contexts[0].type_name.as_deref(), Some("Config"));
        assert_eq!(
            contexts[1],
            TypeContext {
                type_name: None,
                field_name: Some("servers".to_string()),
                ..Default::default()
            }
        );
    }

    #[test]
    fn test_get_field_at_position() {
        let content = r#"MyStruct(
    name: "test",
    age: 30,
)"#;
        // Position on "name" field
        let field = get_field_at_position(&parse(content), content, Position::new(1, 8));
        assert_eq!(field, Some("name".to_string()));
    }

    #[test]
    fn test_get_field_at_position_unterminated_value() {
        // A value being typed with no trailing comma: the field name parses as a
        // bare identifier and the `:` becomes an ERROR node, so the plain
        // ancestor walk can't see the `mode` field. The recovery should still
        // report it.
        let content = "AppConfig(\n    server: ServerConfig(\n        mode: \n    ),\n)";
        // Cursor just after `mode: `.
        let field = get_field_at_position(&parse(content), content, Position::new(2, 14));
        assert_eq!(field, Some("mode".to_string()));
    }

    #[test]
    fn test_get_field_at_position_unterminated_toplevel() {
        // Same situation at the top level: the walk finds no enclosing field, so
        // without recovery the field would come back as None.
        let content = "Config(\n    mode: \n)";
        let field = get_field_at_position(&parse(content), content, Position::new(1, 10));
        assert_eq!(field, Some("mode".to_string()));
    }

    #[test]
    fn test_get_field_at_position_unterminated_after_prior_field() {
        // A well-formed earlier field must not be misattributed to the dangling
        // one. Cursor on the earlier field's value still resolves to that field.
        let content = "S(\n    name: \"x\",\n    mode: \n)";
        let on_name = get_field_at_position(&parse(content), content, Position::new(1, 12));
        assert_eq!(on_name, Some("name".to_string()));
        // Cursor on the unterminated field resolves to it.
        let on_mode = get_field_at_position(&parse(content), content, Position::new(2, 10));
        assert_eq!(on_mode, Some("mode".to_string()));
    }

    #[test]
    fn test_find_current_variant_context() {
        let content = r#"Detailed(
    length: 1,
)"#;
        let variant = find_current_variant_context(&parse(content), content, Position::new(1, 12));
        assert_eq!(variant, Some("Detailed".to_string()));

        // On the name of a value written in a variant's parentheses, the
        // variant being spelled out is the one around that value.
        let content = "Mode(Fast(level: 1))";
        for column in [5, 7, 9] {
            let variant =
                find_current_variant_context(&parse(content), content, Position::new(0, column));
            assert_eq!(variant, Some("Mode".to_string()), "column {column}");
        }
        let variant = find_current_variant_context(&parse(content), content, Position::new(0, 10));
        assert_eq!(variant, Some("Fast".to_string()));
    }

    #[test]
    fn test_extract_fields_from_ron() {
        let content = r#"MyStruct(
    name: "test",
    age: 30,
    items: [],
)"#;
        let fields = extract_fields_from_ron(&parse(content), content, Position::new(1, 4));
        assert_eq!(fields, HashSet::from(["name", "age", "items"]));
    }

    #[test]
    fn test_enum_variant_field_detection() {
        let content = r#"Post(
    id: 42,
    post_type: Detailed(
        length: 1,
    ),
)"#;
        let position = Position::new(3, 16);

        let variant = find_current_variant_context(&parse(content), content, position);
        assert_eq!(variant, Some("Detailed".to_string()));
    }
}
