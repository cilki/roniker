//! Document symbols: a nested outline of the RON document built from the
//! cached tree-sitter parse tree.
use super::ts_utils;
use super::ts_utils::LineIndex;
use tower_lsp_server::ls_types::{DocumentSymbol, SymbolKind};
use tree_sitter::{Node, Tree};

/// Build the document outline for a RON file.
pub fn document_symbols(tree: &Tree, content: &str) -> Vec<DocumentSymbol> {
    let Some(main_value) = ts_utils::find_main_value(tree) else {
        return Vec::new();
    };
    // The outline is built recursively, so a tree too deep to walk gets none.
    if ts_utils::exceeds_max_depth(&main_value) {
        return Vec::new();
    }
    // Every value and every field contributes a symbol, and every symbol
    // carries two ranges, so the outline converts byte offsets to positions a
    // fixed number of times per node. Index the long rows once rather than
    // scanning the row each conversion lands on, which on a document written as
    // one line is the whole document, every time.
    let lines = LineIndex::new(content);
    value_symbols(&main_value, content, &lines)
}

/// Symbols for a value node: named structs become container symbols,
/// anonymous structs contribute their fields directly, arrays and tuples
/// recurse (an anonymous struct element outlined under its position, see
/// [`element_symbols`]), and each map entry becomes a symbol named by its key.
///
/// The values written in order inside a struct's parentheses — a tuple
/// struct's or tuple variant's payload, `Remote(Backend(host: ..))` — are
/// outlined as that struct's children like its fields are, and an `Option`'s
/// `Some(..)` is seen straight through to the value it wraps, so a struct
/// nested in one of those still shows up in the outline with its fields. When
/// there are several of them they are a tuple's positions, outlined as a
/// tuple's elements are.
fn value_symbols(node: &Node, content: &str, lines: &LineIndex) -> Vec<DocumentSymbol> {
    match ts_utils::value_kind(node, content) {
        "struct" => {
            let fields = ts_utils::struct_fields(node);
            let values = ts_utils::struct_values(node, content);
            // Two or more values are a tuple's positions, and are outlined
            // like a tuple's elements are, so that unnamed structs among
            // them don't run together; a single value is seen through.
            let positional = |(i, value): (usize, &Node)| match values.len() {
                1 => value_symbols(value, content, lines),
                _ => element_symbols(value, &i.to_string(), content, lines),
            };
            let children: Vec<DocumentSymbol> = fields
                .iter()
                .filter_map(|f| field_symbol(f, content, lines))
                .chain(values.iter().enumerate().flat_map(positional))
                .collect();

            match written_name(node, content) {
                Some(name) => vec![symbol(
                    name.to_string(),
                    SymbolKind::STRUCT,
                    node,
                    node.child(0).as_ref().unwrap_or(node),
                    children,
                    content,
                    lines,
                )],
                // Anonymous struct: hoist its fields to the parent level
                None => children,
            }
        }
        "array" => ts_utils::array_elements(node, content)
            .iter()
            .enumerate()
            .flat_map(|(i, element)| element_symbols(element, &format!("[{i}]"), content, lines))
            .collect(),
        "tuple" => ts_utils::tuple_elements(node, content)
            .iter()
            .enumerate()
            .flat_map(|(i, element)| element_symbols(element, &i.to_string(), content, lines))
            .collect(),
        "map" => ts_utils::children_by_kind(node, "map_entry")
            .iter()
            .filter_map(|entry| entry_symbol(entry, content, lines))
            .collect(),
        _ => Vec::new(),
    }
}

/// Symbols for one element of an array or tuple, `label` being its position
/// as Rust names it (`[1]` in an array, `1` in a tuple).
///
/// An unnamed struct written as an element would hoist its fields to the
/// array's level like any other unnamed struct, so the elements of
/// `servers: [(host: "a"), (host: "b")]` used to run together into one list of
/// `host`, `host` with nothing telling where one element ends and the next
/// begins. The same goes for an element that is itself a tuple, an array or a
/// map holding symbols — `pairs: [("a", (x: 1)), ("b", (x: 2))]`. Such an
/// element is outlined under its position instead. An element that names its
/// struct already has a symbol of its own and is left as it is.
fn element_symbols(
    element: &Node,
    label: &str,
    content: &str,
    lines: &LineIndex,
) -> Vec<DocumentSymbol> {
    let children = value_symbols(element, content, lines);

    // `Some(..)` is seen through, so it is the struct it wraps that decides.
    let mut value = *element;
    while let Some(inner) = ts_utils::unwrap_some(&value, content) {
        value = inner;
    }
    if written_name(&value, content).is_some() || children.is_empty() {
        return children;
    }
    let kind = match ts_utils::value_kind(&value, content) {
        "array" | "tuple" => SymbolKind::ARRAY,
        _ => SymbolKind::OBJECT,
    };

    vec![symbol(
        label.to_string(),
        kind,
        element,
        element.child(0).as_ref().unwrap_or(element),
        children,
        content,
        lines,
    )]
}

/// The name a struct value is outlined under. A `Some(..)` has none: it is the
/// `Option`'s spelling, whatever it holds — one value, `Some(Db(..))`, or
/// what `unwrap_variant_newtypes` writes straight in it, `Some(host: ..)`,
/// `Some(1, 2)` — and is outlined as the unnamed struct it stands for.
fn written_name<'a>(node: &Node, content: &'a str) -> Option<&'a str> {
    ts_utils::struct_name(node, content).filter(|_| !ts_utils::is_some(node, content))
}

/// Symbol for one `key: value` entry of a map, named by the key as written
/// (`"main"`), with nested symbols from its value.
fn entry_symbol(entry: &Node, content: &str, lines: &LineIndex) -> Option<DocumentSymbol> {
    let (key, value) = ts_utils::map_entry_halves(entry)?;
    let name = ts_utils::node_text(&key, content)?;

    Some(symbol(
        name.to_string(),
        SymbolKind::KEY,
        entry,
        &key,
        value_symbols(&value, content, lines),
        content,
        lines,
    ))
}

/// Symbol for one `name: value` field, with nested symbols from its value.
fn field_symbol(field_node: &Node, content: &str, lines: &LineIndex) -> Option<DocumentSymbol> {
    let name = ts_utils::field_name(field_node, content)?;
    let name_node = field_node.child(0)?;

    let children = ts_utils::field_value(field_node)
        .map(|value| value_symbols(&value, content, lines))
        .unwrap_or_default();

    Some(symbol(
        name.to_string(),
        SymbolKind::FIELD,
        field_node,
        &name_node,
        children,
        content,
        lines,
    ))
}

#[allow(deprecated)] // DocumentSymbol::deprecated must still be initialized
#[allow(clippy::too_many_arguments)]
fn symbol(
    name: String,
    kind: SymbolKind,
    node: &Node,
    selection_node: &Node,
    children: Vec<DocumentSymbol>,
    content: &str,
    lines: &LineIndex,
) -> DocumentSymbol {
    DocumentSymbol {
        name,
        detail: None,
        kind,
        tags: None,
        deprecated: None,
        range: lines.node_range(node, content),
        selection_range: lines.node_range(selection_node, content),
        children: if children.is_empty() {
            None
        } else {
            Some(children)
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower_lsp_server::ls_types::Position;

    fn parse(content: &str) -> Tree {
        ts_utils::parse(content)
    }

    #[test]
    fn test_named_struct_outline() {
        let content =
            "Config(\n    debug: true,\n    server: Server(\n        port: 80,\n    ),\n)";
        let symbols = document_symbols(&parse(content), content);

        assert_eq!(symbols.len(), 1);
        assert_eq!(symbols[0].name, "Config");
        assert_eq!(symbols[0].kind, SymbolKind::STRUCT);

        let fields = symbols[0].children.as_ref().unwrap();
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[0].name, "debug");
        assert_eq!(fields[0].kind, SymbolKind::FIELD);
        assert_eq!(fields[1].name, "server");

        let server = fields[1].children.as_ref().unwrap();
        assert_eq!(server.len(), 1);
        assert_eq!(server[0].name, "Server");
        let server_fields = server[0].children.as_ref().unwrap();
        assert_eq!(server_fields[0].name, "port");
    }

    #[test]
    fn test_anonymous_struct_hoists_fields() {
        let content = "(\n    debug: true,\n)";
        let symbols = document_symbols(&parse(content), content);

        assert_eq!(symbols.len(), 1);
        assert_eq!(symbols[0].name, "debug");
        assert_eq!(symbols[0].kind, SymbolKind::FIELD);
    }

    /// A symbol's ranges are columns in UTF-16 code units: an editor uses them
    /// to highlight and reveal the symbol, so a non-ASCII value earlier on the
    /// line must not shift them.
    #[test]
    fn test_selection_range_columns_are_utf16() {
        let content = "Config(host: \"münchen\", port: 80)";
        let symbols = document_symbols(&parse(content), content);

        let fields = symbols[0].children.as_ref().unwrap();
        let port = fields.iter().find(|s| s.name == "port").unwrap();

        let units: Vec<u16> = content.encode_utf16().collect();
        let selected = String::from_utf16(
            &units[port.selection_range.start.character as usize
                ..port.selection_range.end.character as usize],
        )
        .unwrap();
        assert_eq!(selected, "port");
    }

    #[test]
    fn test_array_elements() {
        let content = "(\n    users: [\n        User(id: 1),\n        User(id: 2),\n    ],\n)";
        let symbols = document_symbols(&parse(content), content);

        assert_eq!(symbols.len(), 1);
        assert_eq!(symbols[0].name, "users");
        let users = symbols[0].children.as_ref().unwrap();
        assert_eq!(users.len(), 2);
        assert!(users.iter().all(|s| s.name == "User"));
    }

    /// The names of `symbols` and of their children, depth first, each indented
    /// by its depth, so a test can compare a whole outline at once.
    fn outline(symbols: &[DocumentSymbol]) -> Vec<String> {
        fn walk(symbols: &[DocumentSymbol], depth: usize, out: &mut Vec<String>) {
            for s in symbols {
                out.push(format!("{}{}", "  ".repeat(depth), s.name));
                walk(s.children.as_deref().unwrap_or_default(), depth + 1, out);
            }
        }
        let mut out = Vec::new();
        walk(symbols, 0, &mut out);
        out
    }

    /// A struct written inside a tuple variant or tuple struct's parentheses
    /// is outlined with its fields, under the value that holds it. Only the
    /// fields of a struct used to be walked, so the payload of
    /// `Remote(Backend(..))` vanished from the outline, fields and all.
    #[test]
    fn test_positional_values_are_outlined() {
        let content = "Config(\n    backend: Remote(Backend(host: \"h\", port: 1)),\n    pair: Pair(1, Inner(x: 2)),\n)";
        let symbols = document_symbols(&parse(content), content);

        assert_eq!(
            outline(&symbols),
            [
                "Config",
                "  backend",
                "    Remote",
                "      Backend",
                "        host",
                "        port",
                "  pair",
                "    Pair",
                "      Inner",
                "        x",
            ]
        );
    }

    /// `Some(..)` is how an `Option` field holding a struct is written, and the
    /// struct inside it is outlined directly under the field, the `Some` seen
    /// through rather than standing in for the value it wraps. So is a `Some`
    /// that holds a struct's fields or a tuple's values straight in its
    /// parentheses (`unwrap_variant_newtypes`), which used to be outlined as a
    /// struct named `Some`.
    #[test]
    fn test_some_is_seen_through() {
        let content = "Config(\n    db: Some(Database(host: \"h\")),\n    limit: Some(3),\n    cache: Some(host: \"c\"),\n    pair: Some(1, Inner(x: 2)),\n    spares: [Some(host: \"s\")],\n)";
        let symbols = document_symbols(&parse(content), content);

        assert_eq!(
            outline(&symbols),
            [
                "Config",
                "  db",
                "    Database",
                "      host",
                "  limit",
                "  cache",
                "    host",
                "  pair",
                "    Inner",
                "      x",
                "  spares",
                "    [0]",
                "      host",
            ]
        );
    }

    /// An unnamed struct in an array or tuple is outlined under its position,
    /// so its fields don't run together with the next element's, and so is a
    /// tuple or map element with symbols inside. A named struct keeps its own
    /// symbol, and an element with nothing to outline contributes nothing.
    #[test]
    fn test_unnamed_elements_are_outlined_by_position() {
        let content = "Config(\n    servers: [\n        (host: \"a\", port: 1),\n        // spare\n        Some((host: \"b\")),\n        Server(host: \"c\"),\n        (),\n    ],\n    corners: ((x: 0), Point(x: 1)),\n    grid: [1, 2],\n    pairs: [(\"a\", (x: 1)), (\"b\", 2), {\"k\": (x: 3)}],\n)";
        let symbols = document_symbols(&parse(content), content);

        assert_eq!(
            outline(&symbols),
            [
                "Config",
                "  servers",
                "    [0]",
                "      host",
                "      port",
                "    [1]",
                "      host",
                "    Server",
                "      host",
                "  corners",
                "    0",
                "      x",
                "    Point",
                "      x",
                "  grid",
                "  pairs",
                "    [0]",
                "      1",
                "        x",
                "    [2]",
                "      \"k\"",
                "        x",
            ]
        );

        let servers = &symbols[0].children.as_ref().unwrap()[0];
        let first = &servers.children.as_ref().unwrap()[0];
        assert_eq!(first.kind, SymbolKind::OBJECT);
        assert_eq!(first.range.start, Position::new(2, 8));
        assert_eq!(first.range.end, Position::new(2, 28));

        let pairs = &symbols[0].children.as_ref().unwrap()[3];
        assert_eq!(pairs.children.as_ref().unwrap()[0].kind, SymbolKind::ARRAY);
    }

    /// The values of a tuple struct or a tuple variant, and the ones a
    /// `Some(..)` holds straight in its parentheses, are a tuple's positions
    /// and are outlined as a tuple's elements are: an unnamed struct among
    /// them under its position. They used to be hoisted like a lone value
    /// is, so the two structs of `Route((host: "a"), (host: "b"))` ran
    /// together into `host`, `host`. A single value is still seen through.
    #[test]
    fn test_positional_values_are_outlined_by_position() {
        let content = "Config(\n    route: Route((host: \"a\"), (host: \"b\")),\n    mode: Pair(1, (x: 2), Point(x: 3)),\n    spare: Some((host: \"c\"), Server(host: \"d\")),\n    lone: Some((host: \"e\")),\n)";
        let symbols = document_symbols(&parse(content), content);

        assert_eq!(
            outline(&symbols),
            [
                "Config",
                "  route",
                "    Route",
                "      0",
                "        host",
                "      1",
                "        host",
                "  mode",
                "    Pair",
                "      1",
                "        x",
                "      Point",
                "        x",
                "  spare",
                "    0",
                "      host",
                "    Server",
                "      host",
                "  lone",
                "    host",
            ]
        );

        let route = &symbols[0].children.as_ref().unwrap()[0]
            .children
            .as_ref()
            .unwrap()[0];
        let first = &route.children.as_ref().unwrap()[0];
        assert_eq!(first.kind, SymbolKind::OBJECT);
        assert_eq!(first.range.start, Position::new(1, 17));
        assert_eq!(first.range.end, Position::new(1, 28));
    }

    /// Each entry of a map is outlined under its key, as written, with the
    /// struct it holds and that struct's fields below it.
    #[test]
    fn test_map_entries_are_outlined_by_key() {
        let content = "Config(\n    backends: {\n        \"main\": Backend(host: \"a\"),\n        \"spare\": (host: \"b\"),\n    },\n)";
        let symbols = document_symbols(&parse(content), content);

        assert_eq!(
            outline(&symbols),
            [
                "Config",
                "  backends",
                "    \"main\"",
                "      Backend",
                "        host",
                "    \"spare\"",
                "      host",
            ]
        );

        let backends = &symbols[0].children.as_ref().unwrap()[0];
        let main = &backends.children.as_ref().unwrap()[0];
        assert_eq!(main.kind, SymbolKind::KEY);
        assert_eq!(main.selection_range.start, Position::new(2, 8));
        assert_eq!(main.selection_range.end, Position::new(2, 14));
    }

    /// The outline is built recursively, so a document nested far enough used
    /// to exhaust the stack and abort the process. Editors ask for the outline
    /// on their own, without the user requesting anything, so merely opening
    /// such a file was enough to take the server down.
    ///
    /// If the depth guard regresses this test does not fail, it kills the test
    /// binary with a stack overflow, which is the point.
    #[test]
    fn test_deeply_nested_document_yields_no_symbols() {
        let depth = ts_utils::MAX_TREE_DEPTH * 20;
        let content = format!("{}1{}", "Outer(inner: ".repeat(depth), ")".repeat(depth));
        assert!(document_symbols(&parse(&content), &content).is_empty());
    }

    /// Nothing stops a RON document from being written on a single line, and a
    /// generated one usually is. Deriving each symbol's range by scanning the
    /// row it sits on then costs the length of the whole document per symbol,
    /// and the outline has a symbol per value and per field: at 16000 values on
    /// one line a release build took 4.5 seconds, against 61ms for the same
    /// values one per line, and doubling the document quadrupled it. Editors ask
    /// for the outline themselves after every change, so that is the server
    /// unusable on a file it can otherwise handle.
    ///
    /// The bound below is deliberately loose. What it tests is the complexity
    /// class, not the constant.
    #[test]
    fn test_outline_cost_does_not_grow_with_the_square_of_the_row() {
        let values = 4000;
        let content = format!("Config(items: [{}])", "Item(host: \"x\"), ".repeat(values));

        let started = std::time::Instant::now();
        let symbols = document_symbols(&parse(&content), &content);
        let elapsed = started.elapsed();

        let items = symbols[0].children.as_ref().expect("Config has fields");
        let entries = items[0].children.as_ref().expect("items has entries");
        assert_eq!(entries.len(), values, "every entry of the list is outlined");
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "outlining {values} values on one line took {elapsed:?}"
        );
    }
}
