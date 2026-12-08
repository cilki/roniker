/// Tree-sitter based RON formatter with comment preservation
/// This formatter uses the AST to properly handle formatting while preserving comments
use super::ts_utils;
use tree_sitter::{Node, Tree};

/// One level of indentation when the client doesn't say otherwise: four spaces.
#[cfg(test)]
pub const DEFAULT_INDENT: &str = "    ";

/// One level of indentation as the client's formatting options ask for it:
/// `tab_size` spaces, or a tab when the client indents with tabs.
///
/// A width of zero would flatten every level onto the left margin, so it is
/// read as one space instead.
pub fn indent_unit(tab_size: u32, insert_spaces: bool) -> String {
    if insert_spaces {
        " ".repeat(tab_size.max(1) as usize)
    } else {
        "\t".to_string()
    }
}

/// The comments among `node`'s children, in document order.
fn comments<'t>(node: &Node<'t>) -> Vec<Node<'t>> {
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .filter(ts_utils::is_comment)
        .collect()
}

/// Format RON content using tree-sitter AST, preserving comments.
///
/// The server itself never needs this: an open document's tree is already in
/// hand, so a whole document goes through [`format_tree`] and a selection
/// through [`format_selection`]. Tests format from text.
#[cfg(test)]
pub fn format_ron(content: &str) -> String {
    format_selection(content, ts_utils::line_ending(content), "", DEFAULT_INDENT)
}

/// Lay `content` out as text cut out of a larger document — a
/// range-formatting selection — that sits on a line indented by `base`.
///
/// Every line ends with `newline` rather than with whatever `content` itself
/// uses: the selection's own line endings, if it even has a line break, don't
/// say what the document's are.
///
/// Every line but the first starts with `base`. The first line is already
/// where the selection starts in the document, but the ones after it are
/// written from column 0: without `base`, a nested value selected on an
/// indented line had its fields and its closing bracket pulled out to the
/// left margin, at or before the column of the line that opened it.
///
/// Each level of nesting is indented by one `indent`, which is
/// [`indent_unit`] of the client's formatting options.
///
/// A selection the layout leaves alone comes back as it was.
pub fn format_selection(content: &str, newline: &'static str, base: &str, indent: &str) -> String {
    layout(&ts_utils::parse(content), content, newline, base, indent)
        .unwrap_or_else(|| content.to_string())
}

/// Lay `content` out, whose parse tree the caller already has.
///
/// `tree` must be the tree of `content`: the layout is read off the tree and
/// the text of each leaf is read out of `content` at the byte offsets the tree
/// recorded, so a tree belonging to different text would reproduce that text's
/// contents.
///
/// Each level of nesting is indented by one `indent`, as in
/// [`format_selection`].
///
/// `None` when the document is to be left alone — it doesn't parse, or is too
/// deep to lay out. That is not the same as handing `content` back: the layout
/// ends at the root value, so the caller compares it with the text up to the
/// end of the last line, and an unchanged document ending in a line break
/// never matched. Every format-on-save of a half-typed file appended another
/// blank line to it.
pub fn format_tree(tree: &Tree, content: &str, indent: &str) -> Option<String> {
    layout(tree, content, ts_utils::line_ending(content), "", indent)
}

/// Lay out `content`, whose parse tree is `tree`, ending each line written with
/// `newline` and starting each but the first with `base`, then one `indent`
/// per level of nesting. Comments and other leaves are copied verbatim, line
/// breaks inside them included.
///
/// `None` when `content` is to be left as it is.
fn layout(
    tree: &Tree,
    content: &str,
    newline: &'static str,
    base: &str,
    indent: &str,
) -> Option<String> {
    // Laying the document out is recursive, so a tree too deep to walk is left
    // alone, exactly as an unparseable one is.
    if ts_utils::exceeds_max_depth(&tree.root_node()) {
        return None;
    }

    // So is a tree tree-sitter had to recover from a syntax error. Its ERROR
    // and MISSING nodes don't sit where the text has them — a half-typed
    // `timeout: ` has its name and its colon split into separate values — so
    // laying one out writes back something other than what was there:
    // `timeout,\n:,`. Editors format on save, which is exactly when a document
    // is most often half-typed, so the text is left alone until it parses.
    if tree.root_node().has_error() {
        return None;
    }

    let Some(main_value) = ts_utils::find_main_value(tree) else {
        return Some(String::new());
    };

    let mut formatter = Formatter {
        content,
        newline,
        base,
        indent,
        output: String::new(),
        malformed: false,
        prev_end: None,
    };

    // The document's top level is laid out like the inside of a container, one
    // piece per line and nothing after it: the `#![enable(...)]` header (and a
    // type annotation, if the grammar found one), which `node` copies as
    // written, then the root value. Comments keep their place around them —
    // above a piece, after it on its line, or at the end of the file. Writing
    // out only the root value deleted the header, and with `implicit_some`
    // gone a document `ron` accepted no longer loaded.
    let root = tree.root_node();
    let mut cursor = root.walk();
    let mut pieces: Vec<Node> = root
        .named_children(&mut cursor)
        .filter(|child| {
            child.end_byte() <= main_value.start_byte()
                && matches!(child.kind(), "extensions" | "extension" | "type_annotation")
        })
        .collect();
    pieces.push(main_value);
    formatter.lines(&root, &pieces, 0, "");

    // The grammar accepts a few things RON doesn't, without an ERROR node to
    // show for it; the layout notices them on the way and they are left alone
    // for the same reason a syntax error is.
    if formatter.malformed {
        return None;
    }

    Some(formatter.output.trim_end().to_string())
}

/// The document being laid out, and the text being laid out from it.
///
/// Every step of the layout needs the source — to read each node's text out of
/// — and somewhere to write, and neither changes as it descends. Holding both
/// here leaves each step taking only what actually varies: the node, and how
/// deep it sits.
struct Formatter<'a> {
    content: &'a str,
    /// What every line written ends with: the document's own line terminator.
    newline: &'static str,
    /// What every line written starts with, ahead of its own indentation —
    /// the indentation of the line a selection sits on — bar the first, which
    /// continues the line the text was cut from.
    base: &'a str,
    /// One level of indentation, as the client's formatting options ask for.
    indent: &'a str,
    output: String,
    /// Set when the tree holds something RON can't parse that tree-sitter
    /// accepted anyway, and that the layout would lose part of.
    malformed: bool,
    /// Where the last line-starting piece of the current container (an item,
    /// or a comment on its own line) ends in `content`, or `None` before the
    /// first one. A blank line in the source between it and the next piece is
    /// kept, so the groups a document is written in survive formatting.
    prev_end: Option<usize>,
}

/// The name a struct or field starts with, as the document writes it: a raw
/// identifier keeps its `r#`, which [`ts_utils::field_name`] and
/// [`ts_utils::struct_name`] leave out.
fn name_as_written<'a>(node: &Node, content: &'a str) -> Option<&'a str> {
    let name = node.child(0).filter(|c| c.kind() == "identifier")?;
    ts_utils::source_text(&name, content)
}

/// True if `gap` holds a line with nothing but whitespace on it.
///
/// The first and last lines of `gap` are the tails of the lines the pieces on
/// either side sit on, so only the lines strictly between them count. That
/// keeps a block comment spanning several lines from reading as a blank line.
fn has_blank_line(gap: &str) -> bool {
    let lines: Vec<&str> = gap.split('\n').collect();
    lines.len() > 2
        && lines[1..lines.len() - 1]
            .iter()
            .any(|l| l.trim().is_empty())
}

impl Formatter<'_> {
    /// Write an empty line before a piece starting at `start` if the source
    /// had at least one between it and the piece before. Several blank lines
    /// are written as one, and nothing is written before a container's first
    /// piece.
    fn separate_from_previous(&mut self, start: usize) {
        if let Some(prev) = self.prev_end
            && prev < start
            && has_blank_line(&self.content[prev..start])
        {
            self.output.push_str(self.newline);
        }
    }

    /// Write `level` levels of indentation, after the base indentation unless
    /// this is the first line.
    fn indent(&mut self, level: usize) {
        if !self.output.is_empty() {
            self.output.push_str(self.base);
        }
        for _ in 0..level {
            self.output.push_str(self.indent);
        }
    }

    /// Lay out a single node, recursing into whatever it contains.
    fn node(&mut self, node: &Node, level: usize) {
        match node.kind() {
            "struct" => self.struct_value(node, level),
            "array" => self.container(node, level, ('[', ']'), &ts_utils::array_elements(node)),
            "tuple" => self.container(node, level, ('(', ')'), &ts_utils::tuple_elements(node)),
            "map" => {
                let entries = ts_utils::children_by_kind(node, "map_entry");
                self.container(node, level, ('{', '}'), &entries)
            }
            "field" | "map_entry" => self.pair(node, level),
            // Leaf nodes, and anything the grammar hands us that we don't lay
            // out ourselves, are reproduced verbatim
            _ => {
                if let Some(text) = ts_utils::source_text(node, self.content) {
                    self.output.push_str(text);
                }
            }
        }
    }

    /// Lay out `items` one per line between `delimiters`, each at one extra
    /// level of indentation and ending in a comma, with their comments.
    ///
    /// This is the one layout rule shared by arrays, maps, tuples and
    /// field-style structs — they differ only in their delimiters and in what
    /// their items are. An empty container keeps its delimiters adjacent,
    /// unless it holds a comment: that is laid out on a line of its own, as it
    /// would be after the last item, rather than deleted with the space
    /// between the delimiters.
    fn container(
        &mut self,
        node: &Node,
        level: usize,
        (open, close): (char, char),
        items: &[Node<'_>],
    ) {
        self.output.push(open);
        if !items.is_empty() || !comments(node).is_empty() {
            self.output.push_str(self.newline);
            self.lines(node, items, level + 1, ",");
            self.indent(level);
        }
        self.output.push(close);
    }

    /// Lay out `items`, the children of `node`, one per line at `level` levels
    /// of indentation, with `node`'s comments kept in their place: leading
    /// comments above the item, the item itself followed by `terminator` and
    /// any trailing comments after it, and the comments that follow the last
    /// item on lines of their own after it. Every line written ends in a line
    /// break, the last one included.
    ///
    /// The comments are taken in document order, each by the first of those
    /// three places it reaches, so every one of them is written exactly once.
    ///
    /// A comment is trailing when the item ends on the line it starts on. Only
    /// an item counts: the struct name ahead of the `(` and the punctuation
    /// between items are never anchors, so `Foo( // c` keeps its comment above
    /// the first item, while `A, // c` keeps it after `A` — whatever kind of
    /// node `A` is.
    fn lines(&mut self, node: &Node, items: &[Node<'_>], level: usize, terminator: &str) {
        let content = self.content;
        let comments = comments(node);
        let mut comments = comments.iter().peekable();

        self.prev_end = None;
        for (i, item) in items.iter().enumerate() {
            while let Some(comment) = comments.next_if(|c| c.start_byte() < item.start_byte()) {
                self.own_line_comment(comment, level);
            }

            self.separate_from_previous(item.start_byte());
            self.indent(level);
            self.node(item, level);
            self.prev_end = Some(item.end_byte());
            self.output.push_str(terminator);

            let next_start = items.get(i + 1).map_or(usize::MAX, Node::start_byte);
            while let Some(comment) = comments.next_if(|c| {
                c.start_byte() < next_start
                    && !content[item.end_byte()..c.start_byte()].contains('\n')
            }) {
                self.output.push(' ');
                self.output.push_str(comment_text(comment, content));
            }
            self.output.push_str(self.newline);
        }

        for comment in comments {
            self.own_line_comment(comment, level);
        }
    }

    /// Lay out a struct value: `Name(...)`, or `(...)` when the document leaves
    /// the name to be inferred.
    fn struct_value(&mut self, node: &Node, level: usize) {
        if let Some(name) = name_as_written(node, self.content) {
            self.output.push_str(name);
        }

        // A struct is either field-style — `User(id: 1)` — or tuple-style —
        // `Point(1, 2)`, `Some("value")`. Both are containers and lay out as
        // one, bar the single exception below.
        let fields = ts_utils::struct_fields(node);
        let values = ts_utils::struct_values(node, self.content);

        // The grammar lets the two styles mix — `Config(port: 1, debug)` parses
        // as a struct with one field and one value, with no ERROR node — but
        // RON doesn't, and laying out only the fields deleted the bare value.
        // That is a field whose name has been typed and its colon not yet,
        // exactly what format-on-save meets mid-edit.
        if !fields.is_empty() && !values.is_empty() {
            self.malformed = true;
            return;
        }

        if !fields.is_empty() {
            self.container(node, level, ('(', ')'), &fields);
            return;
        }

        // A tuple-style struct holding one value keeps that value on the
        // struct's own line: `Some([` rather than `Some(\n    [`. The value
        // therefore sits at the struct's level and not one deeper — whatever it
        // opens has to close back at the column the struct's own `)` is in.
        //
        // A comment among the values is the one thing that line can't hold, so
        // it gives up the shorter form rather than the comment.
        if let [only] = values.as_slice()
            && comments(node).is_empty()
        {
            self.output.push('(');
            self.node(only, level);
            self.output.push(')');
            return;
        }

        self.container(node, level, ('(', ')'), &values);
    }

    /// Lay out a `name: value` field of a struct or a `key: value` entry of a
    /// map, whose children are the name or key, the colon and the value, with
    /// any comments written among them kept where they are: `name /* n */:
    /// /* v */ value`. A line comment ends its line, so what follows it goes
    /// on the next one, and is laid out one level deeper.
    ///
    /// Writing out only the name, the colon and the value deleted those
    /// comments.
    fn pair(&mut self, node: &Node, mut level: usize) {
        let deeper = level + 1;
        let mut cursor = node.walk();
        let mut previous: Option<Node> = None;
        for child in node.children(&mut cursor) {
            if let Some(previous) = previous
                && !is_line_comment(&previous, self.content)
                && child.kind() != ":"
            {
                self.output.push(' ');
            }

            if ts_utils::is_comment(&child) {
                self.output.push_str(comment_text(&child, self.content));
                if is_line_comment(&child, self.content) {
                    level = deeper;
                    self.output.push_str(self.newline);
                    self.indent(level);
                }
            } else {
                self.node(&child, level);
            }
            previous = Some(child);
        }
    }

    /// Write `comment` on a line of its own at `level` levels of indentation,
    /// after a blank line if the source had one before it.
    fn own_line_comment(&mut self, comment: &Node, level: usize) {
        self.separate_from_previous(comment.start_byte());
        self.indent(level);
        self.output.push_str(comment_text(comment, self.content));
        self.output.push_str(self.newline);
        self.prev_end = Some(comment.end_byte());
    }
}

/// A comment's text as it is written out. A line comment in a CRLF document
/// runs up to the `\n`, so its `\r` is cut off here: the formatter ends the
/// line itself.
fn comment_text<'a>(comment: &Node, content: &'a str) -> &'a str {
    ts_utils::node_text(comment, content)
        .unwrap_or_default()
        .trim_end_matches('\r')
}

/// True if `comment` is a `// ...` comment, which runs to the end of its line.
fn is_line_comment(comment: &Node, content: &str) -> bool {
    ts_utils::is_comment(comment) && comment_text(comment, content).starts_with("//")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_simple_struct() {
        let input = "User(id: 1, name: \"Alice\")";
        let formatted = format_ron(input);
        println!("Formatted:\n{}", formatted);
        assert!(formatted.contains("User("));
        assert!(formatted.contains("    id: 1,"));
        assert!(formatted.contains("    name: \"Alice\","));
        assert!(formatted.contains(")"));
    }

    #[test]
    fn test_empty_parens() {
        let input = "Unit()";
        let formatted = format_ron(input);
        println!("Formatted: '{}'", formatted);
        assert_eq!(formatted, "Unit()");
    }

    #[test]
    fn test_nested_struct() {
        let input = "Post(author: User(id: 1))";
        let formatted = format_ron(input);
        println!("Formatted:\n{}", formatted);
        assert!(formatted.contains("Post("));
        assert!(formatted.contains("    author: User("));
        assert!(formatted.contains("        id: 1,"));
        assert!(formatted.contains("    )"));
        assert!(formatted.trim().ends_with(")"));
    }

    #[test]
    fn test_array() {
        let input = r#"Config(roles: ["admin", "user"])"#;
        let formatted = format_ron(input);
        println!("Formatted:\n{}", formatted);
        assert!(formatted.contains("roles: ["));
        assert!(formatted.contains(r#"        "admin","#));
        assert!(formatted.contains(r#"        "user","#));
        assert!(formatted.contains("    ],") || formatted.contains("    ]\n)"));
    }

    // Comment preservation tests

    #[test]
    fn test_top_level_line_comment() {
        let input = "// This is a config file\nUser(id: 1)";
        let formatted = format_ron(input);
        println!("Formatted:\n{}", formatted);
        assert!(formatted.contains("// This is a config file"));
        assert!(formatted.contains("User("));
        assert!(formatted.contains("    id: 1,"));
    }

    #[test]
    fn test_top_level_block_comment() {
        let input = "/* Config for user */\nUser(id: 1)";
        let formatted = format_ron(input);
        println!("Formatted:\n{}", formatted);
        assert!(formatted.contains("/* Config for user */"));
        assert!(formatted.contains("User("));
    }

    #[test]
    fn test_comment_before_field() {
        let input = "User(\n    // The user's ID\n    id: 1,\n)";
        let formatted = format_ron(input);
        println!("Formatted:\n{}", formatted);
        assert!(formatted.contains("    // The user's ID"));
        assert!(formatted.contains("    id: 1,"));
    }

    #[test]
    fn test_inline_comment_after_field() {
        let input = "User(\n    id: 1, // User identifier\n)";
        let formatted = format_ron(input);
        println!("Formatted:\n{}", formatted);
        assert!(formatted.contains("id: 1, // User identifier"));
    }

    /// A bare identifier written as a value — an enum variant — anchors the
    /// comment after it on its line like any other value. It used to be taken
    /// for a struct's name and skipped, so the comment was moved onto a line of
    /// its own above the next value.
    #[test]
    fn test_inline_comment_after_bare_variant() {
        for (input, expected) in [
            ("[\n    A, // c\n    B,\n]", "[\n    A, // c\n    B,\n]"),
            (
                "Foo(\n    A, // c\n    B,\n)",
                "Foo(\n    A, // c\n    B,\n)",
            ),
            ("(A, /* c */ B)", "(\n    A, /* c */\n    B,\n)"),
        ] {
            assert_eq!(format_ron(input), expected, "{input}");
        }
        // The struct's name is not an item: a comment after its `(` stays
        // above the first one.
        assert_eq!(
            format_ron("Foo( // c\n    A,\n    B,\n)"),
            "Foo(\n    // c\n    A,\n    B,\n)"
        );
    }

    /// Every comment after an item on its line stays there, not only the first
    /// of them, and so does one written straight after the item with no space
    /// between. Both used to be left out of the layout, and so deleted.
    #[test]
    fn test_every_inline_comment_after_an_item_is_kept() {
        for (input, expected) in [
            (
                "(a: 1, /* x */ /* y */\n b: 2)",
                "(\n    a: 1, /* x */ /* y */\n    b: 2,\n)",
            ),
            (
                "[1, /* a */ /* b */ 2 /* c */ // d\n]",
                "[\n    1, /* a */ /* b */\n    2, /* c */ // d\n]",
            ),
            ("(a: 1/* c */, b: 2)", "(\n    a: 1, /* c */\n    b: 2,\n)"),
        ] {
            assert_eq!(format_ron(input), expected, "{input}");
            // Laying the result out again changes nothing.
            assert_eq!(format_ron(expected), expected, "{expected}");
        }
    }

    #[test]
    fn test_multiple_comments() {
        let input = r#"// Top comment
User(
    // Comment for id
    id: 1, // ID value
    // Comment for name
    name: "Alice", // Name value
)"#;
        let formatted = format_ron(input);
        println!("Formatted:\n{}", formatted);
        assert!(formatted.contains("// Top comment"));
        assert!(formatted.contains("    // Comment for id"));
        assert!(formatted.contains("id: 1, // ID value"));
        assert!(formatted.contains("    // Comment for name"));
        assert!(formatted.contains("name: \"Alice\", // Name value"));
    }

    #[test]
    fn test_comment_in_array() {
        let input = r#"Config(
    roles: [
        // Admin role
        "admin",
        // User role
        "user",
    ],
)"#;
        let formatted = format_ron(input);
        println!("Formatted:\n{}", formatted);
        assert!(formatted.contains("        // Admin role"));
        assert!(formatted.contains("        \"admin\","));
        assert!(formatted.contains("        // User role"));
        assert!(formatted.contains("        \"user\","));
    }

    #[test]
    fn test_block_comment_inside_struct() {
        let input = "User(/* user id */ id: 1)";
        let formatted = format_ron(input);
        println!("Formatted:\n{}", formatted);
        assert!(formatted.contains("/* user id */"));
        assert!(formatted.contains("id: 1,"));
    }

    #[test]
    fn test_map_entries_and_nested_containers() {
        let input = r#"Config(
    m: {
        // key a
        "a": 1, // one
        "b": [1, 2, { "deep": (3, 4) }],
        // tail
    },
)"#;
        let expected = r#"Config(
    m: {
        // key a
        "a": 1, // one
        "b": [
            1,
            2,
            {
                "deep": (
                    3,
                    4,
                ),
            },
        ],
        // tail
    },
)"#;
        assert_eq!(format_ron(input), expected);
        // Formatting an already-formatted document is a no-op
        assert_eq!(format_ron(expected), expected);
    }

    #[test]
    fn test_tuple_elements_with_comments() {
        let input = r#"Config(
    t: (
        // first
        1, // one
        (2, 3),
        // tail
    ),
)"#;
        let expected = r#"Config(
    t: (
        // first
        1, // one
        (
            2,
            3,
        ),
        // tail
    ),
)"#;
        assert_eq!(format_ron(input), expected);
        assert_eq!(format_ron(expected), expected);
    }

    /// A tuple struct holding one value keeps it on the struct's own line, so
    /// the value belongs at the struct's level of indentation: what it opens on
    /// that line has to close back at the column the struct's own `)` is in.
    /// Laying the value out one level deeper instead pushed every nested
    /// container — which is every `Option` field written `Some([...])` or
    /// `Some(Inner(...))` — four spaces past where it belongs, and left its
    /// closing delimiter hanging inside the struct's.
    #[test]
    fn test_single_value_tuple_struct_indents_its_value_at_its_own_level() {
        assert_eq!(
            format_ron("Root(extra: Some([1, 2]))"),
            "Root(\n    extra: Some([\n        1,\n        2,\n    ]),\n)"
        );
        assert_eq!(
            format_ron("Root(server: Some(Inner(a: 1)))"),
            "Root(\n    server: Some(Inner(\n        a: 1,\n    )),\n)"
        );
        // Nesting one inside another compounded the error four spaces at a time
        assert_eq!(
            format_ron("Root(a: Some(Some([1])))"),
            "Root(\n    a: Some(Some([\n        1,\n    ])),\n)"
        );
        // A root value of its own has nothing above it to be relative to
        assert_eq!(format_ron("Some([1])"), "Some([\n    1,\n])");
        // ...and a value that needs no line of its own still gets none
        assert_eq!(format_ron("Root(x: Some(2))"), "Root(\n    x: Some(2),\n)");
    }

    /// Every other container terminates its items with a comma; a tuple struct
    /// separated them instead, so the last value of `Span(1, 2)` came back
    /// without one. RON accepts the trailing comma here as it does everywhere
    /// else, and the README documents one after each item.
    #[test]
    fn test_multi_value_tuple_struct_terminates_its_values() {
        let formatted = format_ron("Root(span: Span(1, 5))");
        assert_eq!(
            formatted,
            "Root(\n    span: Span(\n        1,\n        5,\n    ),\n)"
        );
        assert_eq!(format_ron(&formatted), formatted);
    }

    /// `struct_values` counted a comment as a value, and a comment laid out as a
    /// value got a terminating comma of its own: `Some(/* why */ 1)` came back
    /// as `Some(/* why */, 1)`, which RON rejects — formatting turned a
    /// deserializable document into an unparseable one. The comment is a
    /// comment, and belongs on its own line above the value like any other.
    #[test]
    fn test_comment_in_tuple_struct_stays_a_comment() {
        let formatted = format_ron("Some(/* why */ 1)");
        assert_eq!(formatted, "Some(\n    /* why */\n    1,\n)");
        assert_eq!(
            ron::from_str::<Option<u32>>(&formatted).ok(),
            Some(Some(1)),
            "the formatted document still deserializes: {formatted:?}"
        );
        assert_eq!(format_ron(&formatted), formatted);
    }

    /// And a comment *after* a tuple struct's value is a trailing comment,
    /// which stays on that value's line. Laying the comments out as values put
    /// `// one` on a line of its own below the `1` it describes, and appended a
    /// comma that the line comment then swallowed.
    #[test]
    fn test_trailing_comment_in_tuple_struct_keeps_its_line() {
        let expected = "Point(\n    // first\n    1, // one\n    2,\n)";
        assert_eq!(format_ron("Point(// first\n1, // one\n2)"), expected);
        assert_eq!(format_ron(expected), expected);
    }

    /// Config files group their fields with blank lines, and the formatter
    /// used to delete every one of them: with format-on-save, a file's
    /// sections ran together on the first save. A blank line between two
    /// items, or between an item and a comment above the next one, is kept;
    /// a run of them is collapsed to one, and one just inside a delimiter is
    /// dropped.
    #[test]
    fn test_blank_lines_between_items_are_kept() {
        let input = "// header\n\n\nAppConfig(\n\n    debug: true, // why\n\n\n    // network\n    port: 8080,\n\n    server: ServerConfig(\n        host: \"localhost\",\n\n        mode: Production,\n\n    ),\n    features: [\n        \"a\",\n\n        \"b\",\n    ],\n)\n";
        let expected = "// header\n\nAppConfig(\n    debug: true, // why\n\n    // network\n    port: 8080,\n\n    server: ServerConfig(\n        host: \"localhost\",\n\n        mode: Production,\n    ),\n    features: [\n        \"a\",\n\n        \"b\",\n    ],\n)";
        assert_eq!(format_ron(input), expected);
        assert_eq!(format_ron(expected), expected);
    }

    /// A block comment spanning several lines has no blank line in it, so it
    /// doesn't add one; nor does a comment directly above its item.
    #[test]
    fn test_multiline_block_comment_is_not_a_blank_line() {
        let input =
            "Config(\n    a: 1, /* first\n    second */\n    b: 2,\n    // about c\n    c: 3,\n)";
        assert_eq!(format_ron(input), input);
    }

    #[test]
    fn test_empty_containers() {
        assert_eq!(
            format_ron("Config(a: [], b: {}, c: Unit())"),
            "Config(\n    a: [],\n    b: {},\n    c: Unit(),\n)"
        );
    }

    /// The `ron::Value` `text` deserializes to, for checking that formatting
    /// left a document meaning what it did.
    fn ron_value(text: &str) -> ron::Value {
        ron::from_str(text).unwrap_or_else(|e| panic!("{text:?} doesn't parse: {e}"))
    }

    /// A comment between a field's colon and its value was taken for the value:
    /// `a: /* why */ 1` was laid out as `a: /* why */,`, deleting the `1` and
    /// leaving a document `ron` refuses. With a line comment the comma that
    /// replaced the value was swallowed by it. A comment anywhere inside a
    /// field or a map entry was deleted outright. They stay where they are now,
    /// and what follows a line comment goes on the next line.
    #[test]
    fn test_comment_inside_a_field_or_map_entry_is_kept() {
        for (input, expected) in [
            (
                "(a: /* why */ 1, b: 2)",
                "(\n    a: /* why */ 1,\n    b: 2,\n)",
            ),
            ("(a /* n */ : 1)", "(\n    a /* n */: 1,\n)"),
            (
                "(a: // why\n1, b: 2)",
                "(\n    a: // why\n        1,\n    b: 2,\n)",
            ),
            (
                "{\"k\" /* k */ : /* v */ 1}",
                "{\n    \"k\" /* k */: /* v */ 1,\n}",
            ),
            (
                "(m: {\"k\": // v\n[1]})",
                "(\n    m: {\n        \"k\": // v\n            [\n                1,\n            ],\n    },\n)",
            ),
        ] {
            let formatted = format_ron(input);
            assert_eq!(formatted, expected, "formatting {input:?}");
            assert_eq!(ron_value(&formatted), ron_value(input), "{formatted:?}");
            assert_eq!(
                format_ron(&formatted),
                formatted,
                "reformatting {formatted:?}"
            );
        }
    }

    /// An empty container only kept its delimiters, and with them went any
    /// comment written between them: `[ /* none yet */ ]` came out `[]`. One
    /// that holds a comment is laid out like any other container now.
    #[test]
    fn test_comment_in_an_empty_container_is_kept() {
        for (input, expected) in [
            (
                "(a: [ /* c */ ])",
                "(\n    a: [\n        /* c */\n    ],\n)",
            ),
            ("(a: { // c\n})", "(\n    a: {\n        // c\n    },\n)"),
            (
                "(a: Foo(/* c */))",
                "(\n    a: Foo(\n        /* c */\n    ),\n)",
            ),
        ] {
            let formatted = format_ron(input);
            assert_eq!(formatted, expected, "formatting {input:?}");
            assert_eq!(ron_value(&formatted), ron_value(input), "{formatted:?}");
            assert_eq!(
                format_ron(&formatted),
                formatted,
                "reformatting {formatted:?}"
            );
        }
    }

    #[test]
    fn test_nested_struct_with_comments() {
        let input = r#"// Post configuration
Post(
    // Author information
    author: User(
        // The author's ID
        id: 1,
    ),
)"#;
        let formatted = format_ron(input);
        println!("Formatted:\n{}", formatted);
        assert!(formatted.contains("// Post configuration"));
        assert!(formatted.contains("    // Author information"));
        assert!(formatted.contains("        // The author's ID"));
    }

    /// RON's extension header is a node of the document rather than a comment
    /// (`source_file: seq(optional($.extensions), ..., $._value)`). The layout
    /// used to write out only the root value and the comments above it, so the
    /// header was deleted — and with `implicit_some` gone every `Option`
    /// written as a bare value stopped deserializing. It is kept as written.
    #[test]
    fn test_extension_header_is_kept() {
        let input = "#![enable(implicit_some)]\nConfig(port: 8080)";
        assert_eq!(
            format_ron(input),
            "#![enable(implicit_some)]\nConfig(\n    port: 8080,\n)"
        );
    }

    /// Several extensions, the comments among and after them, and the blank
    /// line between the header and the value all keep their place; a comment
    /// on the header's own line stays on it.
    #[test]
    fn test_extension_header_keeps_its_comments_and_blank_lines() {
        let input = "#![enable(implicit_some)] // for Option fields\n// and newtypes\n#![enable(unwrap_newtypes)]\n\n// the config\nConfig(\n    port: 8080,\n)";
        assert_eq!(format_ron(input), input);
    }

    /// A comment after the root value is a sibling of it rather than a child,
    /// so the layout of the root value never saw it and it used to be deleted.
    /// It is kept, on its own line or on the root value's closing line,
    /// whichever it was written on, along with the blank lines before it.
    #[test]
    fn test_comment_after_root_value_is_kept() {
        let formatted = format_ron(
            "Config(port: 8080) // end\n// keep this in sync with nginx\n\n/* last */\n",
        );
        assert_eq!(
            formatted,
            "Config(\n    port: 8080,\n) // end\n// keep this in sync with nginx\n\n/* last */"
        );
    }

    /// The header and the comments around it are written with the document's
    /// own line endings, and formatting the result again changes nothing.
    #[test]
    fn test_header_and_trailing_comment_in_crlf_document_are_stable() {
        let input = "#![enable(implicit_some)]\r\nConfig(port: 8080)\r\n// tail\r\n";
        let formatted = format_ron(input);
        assert_eq!(
            formatted,
            "#![enable(implicit_some)]\r\nConfig(\r\n    port: 8080,\r\n)\r\n// tail"
        );
        assert_eq!(format_ron(&formatted), formatted);
    }

    /// A document with no value in it is one tree-sitter reports a missing
    /// value for, so it is left alone like any other that doesn't parse. It
    /// used to be laid out as nothing at all, and the server turned that into
    /// an edit emptying the file.
    #[test]
    fn test_document_with_no_value_is_left_alone() {
        let input = "// TODO: fill this in\n";
        assert_eq!(format_ron(input), input);
    }

    /// A half-typed document doesn't parse, and the tree tree-sitter recovers
    /// for it has its pieces in the wrong places: laying it out turned
    /// `timeout: ` into `timeout,\n:,`. Format-on-save hands the server exactly
    /// these documents, so they come back unchanged.
    #[test]
    fn test_document_with_syntax_error_is_left_alone() {
        for input in [
            "AppConfig(\n    server: ServerConfig(timeout: ),\n)\n",
            "AppConfig(\n    port: 1,\n    host: \n)\n",
            "Config(port: 8080\n",
        ] {
            assert_eq!(format_ron(input), input);
        }
    }

    /// A signed literal `ron` reads — `+80`, `-inf`, `+NaN` — is laid out like
    /// any other, sign and all. The grammar knew no `+` and no sign on `inf` or
    /// `NaN`, so a document holding one parsed with an `ERROR` in it and was
    /// left alone: format-on-save did nothing to a perfectly valid file.
    #[test]
    fn test_signed_literals_are_formatted() {
        let input = "Cfg(port: +80, lo: -inf, hi: +inf, nan: Some(-NaN), xs: [+1.5, -2])";
        let expected = "Cfg(\n    port: +80,\n    lo: -inf,\n    hi: +inf,\n    nan: Some(-NaN),\n    xs: [\n        +1.5,\n        -2,\n    ],\n)";
        assert_eq!(format_ron(input), expected);
        assert_eq!(format_ron(expected), expected, "formatting is idempotent");
    }

    /// A raw identifier — `r#type`, `r#max-size` — is laid out like any other
    /// name, its `r#` kept. The grammar read the `r#` as an `ERROR`, so a
    /// document holding one was left alone, and range formatting couldn't
    /// widen a selection anywhere in it.
    #[test]
    fn test_raw_identifiers_are_formatted() {
        let input = "r#Cfg(r#type: 1, mode: Some(r#Named(r#ref: r#struct)), r#max-size: 3)";
        let expected = "r#Cfg(\n    r#type: 1,\n    mode: Some(r#Named(\n        r#ref: r#struct,\n    )),\n    r#max-size: 3,\n)";
        assert_eq!(format_ron(input), expected);
        assert_eq!(format_ron(expected), expected, "formatting is idempotent");
    }

    /// A byte string — `b"..."`, `br"..."`, what `ron` reads into a field
    /// through `serde_bytes` — is laid out as written. The grammar knows no
    /// byte strings, so a document holding one parsed with an `ERROR` in it
    /// and format-on-save did nothing to it.
    #[test]
    fn test_byte_strings_are_formatted() {
        let input = r##"Cfg(key: b"\x00\xff", raw: br#"a"b"#, keys: [b"x"], n: 1)"##;
        let expected = "Cfg(\n    key: b\"\\x00\\xff\",\n    raw: br#\"a\"b\"#,\n    keys: [\n        b\"x\",\n    ],\n    n: 1,\n)";
        assert_eq!(format_ron(input), expected);
        assert_eq!(format_ron(expected), expected, "formatting is idempotent");
    }

    /// A field name typed without its colon yet — `debug` among `name: value`
    /// fields — isn't RON, but the grammar takes it as a tuple-style value in
    /// a field-style struct and reports no error. Laying out only the fields
    /// deleted it, so format-on-save threw away what was being typed. It is
    /// left alone like any other document that doesn't parse.
    #[test]
    fn test_struct_mixing_fields_and_values_is_left_alone() {
        for input in [
            "AppConfig(\n    port: 1,\n    debug\n)\n",
            "AppConfig(\n    debug,\n    port: 1,\n)\n",
            "AppConfig(\n    server: ServerConfig(host: \"h\", mode),\n)\n",
            "(port: 1, true)\n",
        ] {
            assert_eq!(format_ron(input), input);
        }
    }

    /// Laying out a document is recursive, so a document nested far enough
    /// used to exhaust the stack — aborting the whole language server process,
    /// which no amount of error handling in the editor can survive. A document
    /// that deep is left as it is instead.
    ///
    /// If the depth guard regresses this test does not fail, it kills the test
    /// binary with a stack overflow, which is the point.
    #[test]
    fn test_deeply_nested_document_is_left_alone() {
        let depth = ts_utils::MAX_TREE_DEPTH * 20;
        let input = format!("{}1{}", "Outer(inner: ".repeat(depth), ")".repeat(depth));
        assert_eq!(format_ron(&input), input);
    }

    /// A CRLF document is laid out with CRLF lines. It used to come back with
    /// every line ending in a bare `\n`, so formatting it rewrote every line of
    /// the file, and an already formatted one could never be left alone.
    #[test]
    fn test_crlf_document_keeps_crlf() {
        let input = "// top\r\nConfig(\r\n    // lead\r\n    port: 1, // trail\r\n    tags: [\"a\"],\r\n    inner: Inner(a: 1),\r\n    /* done */\r\n)\r\n";
        let expected = "// top\r\nConfig(\r\n    // lead\r\n    port: 1, // trail\r\n    tags: [\r\n        \"a\",\r\n    ],\r\n    inner: Inner(\r\n        a: 1,\r\n    ),\r\n    /* done */\r\n)";
        assert_eq!(format_ron(input), expected);
        assert_eq!(format_ron(expected), expected, "formatting is idempotent");

        // A selection without a line break of its own takes the document's.
        assert_eq!(
            format_selection("Inner(a: 1)", "\r\n", "", DEFAULT_INDENT),
            "Inner(\r\n    a: 1,\r\n)"
        );
        assert_eq!(format_ron("Inner(a: 1)"), "Inner(\n    a: 1,\n)");
    }

    /// The blank line kept between groups of a CRLF document is a CRLF line
    /// too, not a bare `\n` in the middle of the file.
    #[test]
    fn test_crlf_blank_lines_are_kept_as_crlf() {
        let input =
            "// top\r\n\r\nConfig(\r\n    a: 1,\r\n\r\n\r\n    // net\r\n    b: 2,\r\n)\r\n";
        let expected = "// top\r\n\r\nConfig(\r\n    a: 1,\r\n\r\n    // net\r\n    b: 2,\r\n)";
        assert_eq!(format_ron(input), expected);
        assert_eq!(format_ron(expected), expected, "formatting is idempotent");
    }

    /// A selection on an indented line is laid out at that line's
    /// indentation: everything after its first line, the closing bracket
    /// included, starts with the line's own indentation, while the first line
    /// — already where the selection starts — and blank lines get none.
    #[test]
    fn test_selection_keeps_its_line_indentation() {
        let input = "// lead\nInner(a: 1,\n\nb: [2], // two\n)";
        assert_eq!(
            format_selection(input, "\n", "\t", DEFAULT_INDENT),
            "// lead\n\tInner(\n\t    a: 1,\n\n\t    b: [\n\t        2,\n\t    ], // two\n\t)"
        );

        // A multi-line string is a leaf, copied as written: indenting its
        // lines would change the value it holds.
        assert_eq!(
            format_selection("Inner(a: \"x\ny\")", "\n", "  ", DEFAULT_INDENT),
            "Inner(\n      a: \"x\ny\",\n  )"
        );
    }

    /// Each level is indented the way the client's formatting options ask:
    /// by `tabSize` spaces, or by a tab. The layout always wrote four spaces,
    /// so a document kept at two spaces or in tabs was rewritten line by line
    /// every time it was formatted.
    #[test]
    fn test_indentation_follows_the_formatting_options() {
        let input = "Config(inner: Inner(tags: [\"a\"]), port: 1)";
        let layout = |indent: &str| format_selection(input, "\n", "", indent);

        assert_eq!(
            layout(&indent_unit(2, true)),
            "Config(\n  inner: Inner(\n    tags: [\n      \"a\",\n    ],\n  ),\n  port: 1,\n)"
        );
        assert_eq!(
            layout(&indent_unit(4, false)),
            "Config(\n\tinner: Inner(\n\t\ttags: [\n\t\t\t\"a\",\n\t\t],\n\t),\n\tport: 1,\n)"
        );
        assert_eq!(layout(&indent_unit(4, true)), format_ron(input));

        // A width of zero would put every level on the left margin.
        assert_eq!(indent_unit(0, true), " ");

        // A selection on an indented line keeps that line's indentation and
        // nests inside it with the requested unit.
        assert_eq!(
            format_selection("Inner(a: 1)", "\n", "\t", &indent_unit(4, false)),
            "Inner(\n\t\ta: 1,\n\t)"
        );
    }
}
