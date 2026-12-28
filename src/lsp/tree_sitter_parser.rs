use super::ts_utils::{
    ancestors, child_by_kind, field_name, innermost_of_kind, is_some, is_some_wrapper,
    node_at_position, node_text, position_to_byte_offset, struct_field_names, struct_fields,
    struct_name, struct_values, tuple_elements, value_kind,
};
use std::collections::HashSet;
use tower_lsp_server::ls_types::Position;
use tree_sitter::{Node, Tree};

/// The values of `node` that are written in a position, each standing for the
/// declared type of that position: those of a tuple, and of a tuple struct or a
/// tuple variant. Empty for any other node, and for a `Some(..)`, whose value
/// is the `Option`'s and is found by unwrapping its type instead.
pub fn positional_values<'a>(node: &Node<'a>, content: &str) -> Vec<Node<'a>> {
    match value_kind(node, content) {
        "tuple" => tuple_elements(node, content),
        "struct" if !is_some_wrapper(node, content) => struct_values(node, content),
        _ => Vec::new(),
    }
}

/// The children of `node` in document order, each with where it is among the
/// [`positional_values`] of `node`, when it is one of them.
pub fn positioned_children<'a>(node: &Node<'a>, content: &str) -> Vec<(Node<'a>, Option<usize>)> {
    let values = positional_values(node, content);
    let mut values = values.iter().enumerate().peekable();
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .map(|child| {
            let value = values.next_if(|(_, value)| value.id() == child.id());
            (child, value.map(|(position, _)| position))
        })
        .collect()
}

/// Whether `node` is a struct value, one with a type of its own that owns the
/// fields in it. A `Some(..)` is not: the value inside it is the
/// value of the field the `Some` is written for, and so are the values of a
/// tuple written straight in it (`unwrap_variant_newtypes`), each in its
/// position. One holding named fields is that struct value itself, without
/// parentheses of its own, and so counts like an unnamed struct.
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
