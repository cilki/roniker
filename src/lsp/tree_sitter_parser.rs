use super::ts_utils::{
    ancestors, child_by_kind, innermost_of_kind, is_some, is_some_wrapper, node_at_position,
    node_text, position_to_byte_offset, struct_field_names, struct_fields, struct_name,
    struct_values, tuple_elements, value_kind,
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
    children
        .windows(2)
        .any(|pair| pair[0].kind() == "identifier" && is_dangling_colon(&pair[1], content))
}

/// Whether the identifier `name` is a field's, `mode` in `mode: Fast` — or in
/// a `mode: ` with no value yet, which has no `field` node: the name is a bare
/// identifier there, and the `:` an `ERROR` after it.
pub fn is_field_name(name: &Node, content: &str) -> bool {
    match name.parent() {
        Some(field) if field.kind() == "field" => {
            field.child(0).is_some_and(|first| first.id() == name.id())
        }
        _ => name
            .next_sibling()
            .is_some_and(|next| is_dangling_colon(&next, content)),
    }
}

/// Whether `node` is the `:` of a field whose value isn't typed yet.
fn is_dangling_colon(node: &Node, content: &str) -> bool {
    node.kind() == "ERROR" && node_text(node, content).map(str::trim) == Some(":")
}

/// The field whose value the cursor is positioned to type, when that value is
/// unterminated and so has no `field` node of its own: the cursor must be at or
/// past the dangling `:`. Callers choosing between completing a field name and
/// completing a value have no `field` node to go on in that case.
///
/// A `,` between the colon and the cursor closes the field off: a field left
/// without a value (`shape: ,`) dangles the same way, and the cursor anywhere
/// after its comma is on a later field — or between fields — not on its value.
pub fn unterminated_value_field(tree: &Tree, content: &str, position: Position) -> Option<String> {
    let cursor = position_to_byte_offset(content, position);
    let node = node_at_position(tree, content, position)?;
    let struct_node = innermost_of_kind(tree, node, "struct")?;

    let mut walk = struct_node.walk();
    let children: Vec<Node> = struct_node.children(&mut walk).collect();
    let at = children.windows(2).rposition(|pair| {
        pair[0].kind() == "identifier"
            && is_dangling_colon(&pair[1], content)
            && pair[0].start_byte() <= cursor
    })?;
    let closed = children[at + 2..]
        .iter()
        .take_while(|child| child.end_byte() <= cursor)
        .any(|child| child.kind() == ",");
    if closed || cursor < children[at + 1].end_byte() {
        return None;
    }
    node_text(&children[at], content).map(str::to_string)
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

/// The innermost named struct value `position` is in the parentheses of: the
/// variant being spelled out, in a value of an enum.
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

    /// The name of the variant [`find_current_variant_node`] finds.
    fn variant_at(content: &str, position: Position) -> Option<String> {
        let tree = parse(content);
        let node = find_current_variant_node(&tree, content, position)?;
        struct_name(&node, content).map(str::to_string)
    }

    #[test]
    fn test_find_current_variant_node() {
        let content = r#"Detailed(
    length: 1,
)"#;
        let variant = variant_at(content, Position::new(1, 12));
        assert_eq!(variant, Some("Detailed".to_string()));

        // On the name of a value written in a variant's parentheses, the
        // variant being spelled out is the one around that value.
        let content = "Mode(Fast(level: 1))";
        for column in [5, 7, 9] {
            let variant = variant_at(content, Position::new(0, column));
            assert_eq!(variant, Some("Mode".to_string()), "column {column}");
        }
        let variant = variant_at(content, Position::new(0, 10));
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

        let variant = variant_at(content, position);
        assert_eq!(variant, Some("Detailed".to_string()));
    }
}
