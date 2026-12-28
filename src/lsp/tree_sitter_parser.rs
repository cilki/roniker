use super::ts_utils::{
    is_some, is_some_wrapper, node_text, struct_fields, struct_values, tuple_elements, value_kind,
};
use tree_sitter::Node;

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

/// The field of `struct_node` whose value `cursor` is positioned to type, when
/// that value is unterminated and so has no `field` node of its own: the cursor
/// must be at or past the dangling `:`. Callers choosing between completing a field name and
/// completing a value have no `field` node to go on in that case.
///
/// A `,` between the colon and the cursor closes the field off: a field left
/// without a value (`shape: ,`) dangles the same way, and the cursor anywhere
/// after its comma is on a later field — or between fields — not on its value.
pub fn unterminated_value_field<'a>(
    struct_node: &Node,
    content: &'a str,
    cursor: usize,
) -> Option<&'a str> {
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
    node_text(&children[at], content)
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
