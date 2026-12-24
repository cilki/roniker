mod code_actions;
mod completion;
mod diagnostics;
mod format;
mod navigation;
mod rules;
mod symbols;
mod tree_sitter_parser;
mod ts_utils;
mod type_utils;

use crate::rust_analyzer::{self, RustAnalyzer};

use std::borrow::Cow;
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::RwLock;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tower_lsp_server::jsonrpc::Result;
use tower_lsp_server::ls_types::*;
use tower_lsp_server::{Client, LanguageServer, LspService, Server};
use tower_service::Service;

/// The JSON-RPC message types the server loop deals in, named out of the way of
/// the `ls_types` glob above.
type RpcRequest = tower_lsp_server::jsonrpc::Request;
type RpcResponse = tower_lsp_server::jsonrpc::Response;

#[derive(Clone)]
pub struct Document {
    content: String,
    // Parsed once per change and shared by all request handlers.
    // Cloning a Tree is cheap (tree-sitter trees are copy-on-write).
    tree: tree_sitter::Tree,
    // Whether `tree` can seed an incremental re-parse after an edit; see
    // `ts_utils::parse_with`.
    tree_reusable: bool,
}

impl Document {
    pub fn new(content: String) -> Self {
        let (tree, tree_reusable) = ts_utils::parse_with(&content, None);
        Self {
            content,
            tree,
            tree_reusable,
        }
    }

    /// Apply a single LSP content change: incremental when a range is given,
    /// full-document replacement otherwise.
    pub fn apply_change(&mut self, change: TextDocumentContentChangeEvent) {
        let Some(range) = change.range else {
            *self = Document::new(change.text);
            return;
        };

        // A range whose end precedes its start is not something the protocol
        // allows, but splicing with a backwards range panics, and a panic here
        // takes the whole server down along with every other open document. Put
        // the two ends back in order instead.
        let (range_start, range_end) = order(range.start, range.end);

        let start_byte = ts_utils::position_to_byte_offset(&self.content, range_start);
        let old_end_byte = ts_utils::position_to_byte_offset(&self.content, range_end);

        // tree-sitter Points use byte columns
        let start_position = byte_point(&self.content, start_byte, range_start.line as usize);
        let old_end_position = byte_point(&self.content, old_end_byte, range_end.line as usize);

        self.content
            .replace_range(start_byte..old_end_byte, &change.text);

        let new_end_byte = start_byte + change.text.len();
        let new_end_position = match change.text.rfind('\n') {
            Some(last_newline) => tree_sitter::Point {
                row: start_position.row + change.text.matches('\n').count(),
                column: change.text.len() - last_newline - 1,
            },
            None => tree_sitter::Point {
                row: start_position.row,
                column: start_position.column + change.text.len(),
            },
        };

        let old_tree = if self.tree_reusable {
            self.tree.edit(&tree_sitter::InputEdit {
                start_byte,
                old_end_byte,
                new_end_byte,
                start_position,
                old_end_position,
                new_end_position,
            });
            Some(&self.tree)
        } else {
            None
        };
        (self.tree, self.tree_reusable) = ts_utils::parse_with(&self.content, old_tree);
    }
}

/// The two positions in document order, swapped if they arrive reversed.
fn order(a: Position, b: Position) -> (Position, Position) {
    if (a.line, a.character) <= (b.line, b.character) {
        (a, b)
    } else {
        (b, a)
    }
}

/// What a range-formatting request over the bytes `start..end` of `content`
/// (the document `range` covers, whose tree is `tree`) lays out: those bytes
/// and `range` themselves when the text between them is one whole value, and
/// otherwise the smallest struct, array, tuple or map in the document that
/// holds all of it, with that container's own range.
///
/// The layout formats one value. A selection of a few fields or elements — the
/// usual "select these lines, format selection" — doesn't parse on its own, so
/// it used to be left as it was. Formatting the value around it instead lays
/// out what was selected, at the depth it really sits at, and touches nothing
/// outside that value.
///
/// `None` when the selection isn't a value and the document doesn't parse
/// either: there is no tree to find the surrounding value in that the layout
/// would accept.
///
/// Parsing the selected text on its own isn't enough to tell a whole value
/// from part of one: a field's name (`host`), a struct's name in front of its
/// parentheses (`DatabaseConfig`) or a piece of a word (`ho`) all parse as a
/// value by themselves. Taken as one, each was laid out as itself and the
/// request did nothing, so when the document parses the selection also has to
/// be exactly one of its values.
fn formatting_span(
    tree: &tree_sitter::Tree,
    content: &str,
    start: usize,
    end: usize,
    range: Range,
) -> Option<(usize, usize, Range)> {
    let selected = &content[start..end];
    let value = selected.trim();
    if value.is_empty() {
        return Some((start, end, range));
    }
    let parses_alone = !ts_utils::parse(value).root_node().has_error();
    if tree.root_node().has_error() {
        return parses_alone.then_some((start, end, range));
    }

    let value_start = start + (selected.len() - selected.trim_start().len());
    let value_end = value_start + value.len();
    let mut node = tree
        .root_node()
        .descendant_for_byte_range(value_start, value_end)?;
    if parses_alone
        && node.start_byte() == value_start
        && node.end_byte() == value_end
        && !is_name(&node)
    {
        return Some((start, end, range));
    }
    while !matches!(node.kind(), "struct" | "array" | "tuple" | "map") {
        node = node.parent()?;
    }
    Some((
        node.start_byte(),
        node.end_byte(),
        ts_utils::node_to_lsp_range(&node, content),
    ))
}

/// True for the identifier naming a field (`host` in `host: "h"`) or a struct
/// (`DatabaseConfig` in `DatabaseConfig(..)`): the grammar puts both first in
/// their parent. A bare identifier written as a value, such as the enum
/// variant in `level: Warn`, is not a name.
fn is_name(node: &tree_sitter::Node) -> bool {
    node.kind() == "identifier"
        && node.parent().is_some_and(|parent| {
            matches!(parent.kind(), "field" | "struct")
                && parent.child(0).is_some_and(|first| first.id() == node.id())
        })
}

/// Compute the tree-sitter Point (row + byte column) for a byte offset.
fn byte_point(content: &str, byte_offset: usize, line: usize) -> tree_sitter::Point {
    tree_sitter::Point {
        row: line,
        column: byte_offset - ts_utils::line_start(content, byte_offset),
    }
}

pub struct Backend {
    pub client: Client,
    pub documents: RwLock<HashMap<String, Document>>,
    pub rust_analyzer: RustAnalyzer,
    pub info_diagnostics: bool,
    /// Whether the client inserts a completion's snippet syntax (`${1}`, `$0`)
    /// as tab stops, which it says in `initialize`. One that doesn't would
    /// insert it literally, so its completions are sent as plain text.
    snippet_support: AtomicBool,
}

impl Backend {
    pub fn new(client: Client, analyzer: RustAnalyzer, info_diagnostics: bool) -> Self {
        Self {
            client,
            documents: RwLock::new(HashMap::new()),
            rust_analyzer: analyzer,
            info_diagnostics,
            snippet_support: AtomicBool::new(true),
        }
    }

    /// `items` as this client can insert them: unchanged for one that takes
    /// snippets, and with every snippet turned into the plain text it expands
    /// to for one that doesn't.
    fn for_client(&self, items: Vec<CompletionItem>) -> Vec<CompletionItem> {
        if self.snippet_support.load(Ordering::Relaxed) {
            items
        } else {
            items.into_iter().map(completion::without_snippet).collect()
        }
    }
}

impl LanguageServer for Backend {
    async fn initialize(&self, params: InitializeParams) -> Result<InitializeResult> {
        // Snippets are an opt-in of the client's: one that leaves
        // `snippetSupport` out takes plain text only.
        let snippet_support = params
            .capabilities
            .text_document
            .as_ref()
            .and_then(|text_document| text_document.completion.as_ref())
            .and_then(|completion| completion.completion_item.as_ref())
            .and_then(|item| item.snippet_support)
            .unwrap_or(false);
        self.snippet_support
            .store(snippet_support, Ordering::Relaxed);

        // Log workspace info (types are now added via add_file/add_source methods)
        if let Some(workspace_folders) = &params.workspace_folders
            && let Some(folder) = workspace_folders.first()
        {
            self.client
                .log_message(
                    MessageType::INFO,
                    format!("Workspace root: {}", folder.uri.as_str()),
                )
                .await;
        }

        // Log registered types
        let types = self.rust_analyzer.get_all_types();
        self.client
            .log_message(
                MessageType::INFO,
                format!("Registered {} types", types.len()),
            )
            .await;
        for type_info in types.iter().take(10) {
            self.client
                .log_message(MessageType::INFO, format!("  - {}", type_info.name))
                .await;
        }

        Ok(InitializeResult {
            capabilities: ServerCapabilities {
                text_document_sync: Some(TextDocumentSyncCapability::Kind(
                    TextDocumentSyncKind::INCREMENTAL,
                )),
                completion_provider: Some(CompletionOptions {
                    trigger_characters: Some(vec![
                        ":".to_string(),
                        " ".to_string(),
                        ",".to_string(),
                    ]),
                    ..Default::default()
                }),
                hover_provider: Some(HoverProviderCapability::Simple(true)),
                // Only debug builds keep the source paths a definition points
                // at; see `goto_definition`.
                definition_provider: cfg!(debug_assertions).then_some(OneOf::Left(true)),
                rename_provider: Some(OneOf::Right(RenameOptions {
                    prepare_provider: Some(true),
                    work_done_progress_options: Default::default(),
                })),
                document_symbol_provider: Some(OneOf::Left(true)),
                code_action_provider: Some(CodeActionProviderCapability::Simple(true)),
                document_formatting_provider: Some(OneOf::Left(true)),
                document_range_formatting_provider: Some(OneOf::Left(true)),
                ..Default::default()
            },
            ..Default::default()
        })
    }

    async fn initialized(&self, _: InitializedParams) {
        self.client
            .log_message(MessageType::INFO, "RON LSP server initialized!")
            .await;
    }

    async fn shutdown(&self) -> Result<()> {
        Ok(())
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let url = params.text_document.uri;
        let doc = Document::new(params.text_document.text);

        self.documents
            .write()
            .await
            .insert(url.to_string(), doc.clone());

        // Publish diagnostics using root type from rust_analyzer
        self.publish_diagnostics(url, &doc).await;
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        let url = params.text_document.uri;

        let doc = {
            let mut documents = self.documents.write().await;
            let doc = documents
                .entry(url.to_string())
                .or_insert_with(|| Document::new(String::new()));
            for change in params.content_changes {
                doc.apply_change(change);
            }
            doc.clone()
        };

        // Publish diagnostics using root type from rust_analyzer
        self.publish_diagnostics(url, &doc).await;
    }

    async fn did_save(&self, params: DidSaveTextDocumentParams) {
        let url = params.text_document.uri;
        let doc = self.documents.read().await.get(url.as_str()).cloned();
        if let Some(doc) = doc {
            self.publish_diagnostics(url, &doc).await;
        }
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        let url = params.text_document.uri;
        self.documents.write().await.remove(url.as_str());

        // Diagnostics are only ever computed for open documents, so once one is
        // closed nothing would replace what was last published for it. A client
        // keeps showing those (VS Code lists them under Problems indefinitely),
        // and they go on describing a file that may since have been fixed or
        // deleted outside the editor. Withdraw them.
        self.client.publish_diagnostics(url, Vec::new(), None).await;
    }

    async fn goto_definition(
        &self,
        params: GotoDefinitionParams,
    ) -> Result<Option<GotoDefinitionResponse>> {
        // Go-to-definition is a debug-build feature: a release build's analyzer
        // carries no source paths, so that none are embedded in the binary,
        // and one registered by hand is not answered with either.
        if !cfg!(debug_assertions) {
            return Ok(None);
        }

        let Some(symbol) = self.symbol_at(&params.text_document_position_params).await else {
            return Ok(None);
        };

        let (source_file, line, column) = match symbol {
            Symbol::Field { owner, field } => (&owner.source_file, field.line, field.column),
            Symbol::Variant { owner, variant } => {
                (&owner.source_file, variant.line, variant.column)
            }
            Symbol::Type(info) => (&info.source_file, info.line, info.column),
        };
        create_location_response(source_file, line, column)
    }

    async fn hover(&self, params: HoverParams) -> Result<Option<Hover>> {
        let Some(symbol) = self.symbol_at(&params.text_document_position_params).await else {
            return Ok(None);
        };

        let value = match symbol {
            Symbol::Field { field, .. } => format!(
                "```rust\n{}: {}\n```\n\n{}{}",
                field.name,
                field.type_name,
                field.docs.as_deref().unwrap_or(""),
                rules::rules_markdown(&field.rules)
            ),
            Symbol::Variant { owner, variant } => format_variant_hover(&owner.name, variant),
            Symbol::Type(info) => format_type_hover(info),
        };

        Ok(Some(Hover {
            contents: HoverContents::Markup(MarkupContent {
                kind: MarkupKind::Markdown,
                value,
            }),
            range: None,
        }))
    }

    async fn completion(&self, params: CompletionParams) -> Result<Option<CompletionResponse>> {
        let uri = params.text_document_position.text_document.uri.to_string();

        let documents = self.documents.read().await;
        let Some(doc) = documents.get(&uri) else {
            return Ok(None);
        };

        // The document is completed as it is written, or from a copy in which
        // what is still being typed parses: each step below that has something
        // to rewrite replaces the copy with its own.
        let mut content = Cow::Borrowed(doc.content.as_str());
        let mut tree = doc.tree.clone();
        let mut position = params.text_document_position.position;

        // A document still being typed has delimiters it hasn't closed yet,
        // which leaves tree-sitter nothing to say where the cursor is. The
        // copy closes them at its end.
        if let Some(closed) = completion::with_closed_delimiters(&content) {
            tree = ts_utils::parse(&closed);
            content = Cow::Owned(closed);
        }

        let holder;
        let Some(mut root) = self.resolve_root_type_info(&content, &tree) else {
            return Ok(None);
        };

        // A root newtype or tuple struct is written as values that belong to
        // no field, which is what completion finds its way by. The copy writes
        // it as the value of a field declared as the root type, in a struct of
        // that one field.
        if let Some(copy) = completion::root_as_field(root, &content, position) {
            holder = copy.holder;
            root = &holder;
            (content, tree, position) = (Cow::Owned(copy.content), copy.tree, copy.position);
        }

        // Nor does a tuple parse with more than one of its positions still
        // empty, which is what accepting this server's own `(...)` snippet
        // leaves: `(|, , )`. The copy gives the other positions a value.
        if let Some((filled, moved)) = completion::with_filled_positions(&content, position) {
            tree = ts_utils::parse(&filled);
            (content, position) = (Cow::Owned(filled), moved);
        }

        // Parentheses just opened for an unnamed value don't parse as what
        // they will hold. The copy makes a struct of them when the value
        // written there really is a struct with named fields, and otherwise a
        // tuple: a unit struct's `()` is already complete, a tuple's or a tuple
        // struct's parentheses take values rather than field names, and the
        // `( )` an editor leaves after `(` and Enter doesn't parse at all.
        let opened = completion::with_open_unnamed_struct(&content, position)
            .map(|patched| (ts_utils::parse(&patched), patched))
            .filter(|(tree, patched)| {
                self.resolve_completion_owner_at(root, patched, tree, position)
                    .and_then(|info| info.fields())
                    .is_some_and(|fields| {
                        !fields.is_empty() && !fields.iter().any(|f| f.is_positional())
                    })
            })
            .or_else(|| {
                completion::with_open_unnamed_tuple(&content, position)
                    .map(|patched| (ts_utils::parse(&patched), patched))
            });
        if let Some((patched_tree, patched)) = opened {
            (content, tree) = (Cow::Owned(patched), patched_tree);
        }

        let Some(type_info) = self.resolve_completion_owner_at(root, &content, &tree, position)
        else {
            return Ok(None);
        };
        let completions = completion::generate_completions_for_type(
            &tree,
            &content,
            position,
            type_info,
            &self.rust_analyzer,
        );
        Ok(Some(CompletionResponse::Array(
            self.for_client(completions),
        )))
    }

    async fn code_action(&self, params: CodeActionParams) -> Result<Option<CodeActionResponse>> {
        let url = params.text_document.uri;
        let uri = url.to_string();

        let documents = self.documents.read().await;
        let Some(doc) = documents.get(&uri) else {
            return Ok(None);
        };
        let Some(type_info) = self.resolve_root_type_info(&doc.content, &doc.tree) else {
            return Ok(None);
        };

        let actions = code_actions::generate_code_actions(
            &doc.tree,
            &doc.content,
            type_info,
            &url,
            &self.rust_analyzer,
            params.range,
            &params.context.diagnostics,
        );
        Ok((!actions.is_empty()).then_some(actions))
    }

    async fn formatting(&self, params: DocumentFormattingParams) -> Result<Option<Vec<TextEdit>>> {
        let uri = params.text_document.uri.to_string();

        let documents = self.documents.read().await;
        if let Some(doc) = documents.get(&uri) {
            // Basic RON formatting: normalize whitespace and indentation. The
            // document's own tree is laid out directly: it is the tree of
            // exactly this content, and parsing a large file again costs more
            // than the layout itself.
            let indent = format::indent_unit(params.options.tab_size, params.options.insert_spaces);
            let Some(formatted) = format::format_tree(&doc.tree, &doc.content, &indent) else {
                return Ok(None);
            };

            // The edit stops at the end of the last line, so the line break a
            // file ends with is kept rather than replaced — and the layout,
            // which ends at the root value, is compared with exactly the text
            // it would replace. Comparing with the whole content instead never
            // matched a file ending in a newline, so every format of an
            // already-formatted file handed the editor a whole-document edit.
            let line_count = doc.content.lines().count() as u32;
            let last_line = line_count.saturating_sub(1);
            let last_column = ts_utils::line_width(&doc.content, last_line as usize);
            let end = Position::new(last_line, last_column);
            let replaced = &doc.content[..ts_utils::position_to_byte_offset(&doc.content, end)];
            if formatted != replaced {
                return Ok(Some(vec![TextEdit {
                    range: Range::new(Position::new(0, 0), end),
                    new_text: formatted,
                }]));
            }
        }

        Ok(None)
    }

    async fn range_formatting(
        &self,
        params: DocumentRangeFormattingParams,
    ) -> Result<Option<Vec<TextEdit>>> {
        let uri = params.text_document.uri.to_string();
        // Put a reversed selection back in order: `end_line - start_line` below
        // underflows on one, which panics and takes the server down.
        let (range_start, range_end) = order(params.range.start, params.range.end);
        let range = Range::new(range_start, range_end);

        let documents = self.documents.read().await;
        let Some(doc) = documents.get(&uri) else {
            return Ok(None);
        };
        // A selection reaching past the last line names text that isn't there.
        // The empty line after a trailing newline is still part of the
        // document: it is where an editor puts the end of a select-all.
        if range.end.line as usize > doc.content.matches('\n').count() {
            return Ok(None);
        }

        // The selection is the document's text between its two ends, each
        // clamped to the end of its line — widened to the value around it when
        // it is only part of one.
        let start = ts_utils::position_to_byte_offset(&doc.content, range.start);
        let end = ts_utils::position_to_byte_offset(&doc.content, range.end);
        let Some((start, end, range)) = formatting_span(&doc.tree, &doc.content, start, end, range)
        else {
            return Ok(None);
        };
        let selected_text = &doc.content[start..end];

        // Only the value is laid out; the whitespace around it is kept as it
        // is. The layout writes the value and nothing after it, so a selection
        // of whole lines — a select-all included — would otherwise lose the
        // line break it ends with and join the line after it, and one starting
        // at column 0 of an indented line would lose that indentation.
        let trimmed_start = selected_text.trim_start();
        let leading = &selected_text[..selected_text.len() - trimmed_start.len()];
        let value = trimmed_start.trim_end();
        let trailing = &trimmed_start[value.len()..];

        // The value's lines after its first are indented from the line it
        // starts on, so a nested value closes at the column of the line that
        // opened it instead of at the left margin.
        let value_start = start + leading.len();
        let line = &doc.content[ts_utils::line_start(&doc.content, value_start)..value_start];
        let base = &line[..line.len() - line.trim_start_matches([' ', '\t']).len()];

        // Lines end the way the document's do: a selection on one line has no
        // line break of its own to go by.
        let indent = format::indent_unit(params.options.tab_size, params.options.insert_spaces);
        let formatted = format!(
            "{leading}{}{trailing}",
            format::format_selection(value, ts_utils::line_ending(&doc.content), base, &indent)
        );
        if formatted == selected_text {
            return Ok(None);
        }
        Ok(Some(vec![TextEdit {
            range,
            new_text: formatted,
        }]))
    }

    async fn document_symbol(
        &self,
        params: DocumentSymbolParams,
    ) -> Result<Option<DocumentSymbolResponse>> {
        let uri = params.text_document.uri.to_string();

        let documents = self.documents.read().await;
        let Some(doc) = documents.get(&uri) else {
            return Ok(None);
        };

        let symbols = symbols::document_symbols(&doc.tree, &doc.content);
        if symbols.is_empty() {
            return Ok(None);
        }
        Ok(Some(DocumentSymbolResponse::Nested(symbols)))
    }

    async fn prepare_rename(
        &self,
        params: TextDocumentPositionParams,
    ) -> Result<Option<PrepareRenameResponse>> {
        let uri = params.text_document.uri.to_string();
        let position = params.position;

        let documents = self.documents.read().await;
        let Some(doc) = documents.get(&uri) else {
            return Ok(None);
        };

        // Only field name identifiers are renameable
        Ok(
            field_name_node_at(&doc.tree, &doc.content, position).map(|name_node| {
                PrepareRenameResponse::Range(ts_utils::node_to_lsp_range(&name_node, &doc.content))
            }),
        )
    }

    async fn rename(&self, params: RenameParams) -> Result<Option<WorkspaceEdit>> {
        let url = params.text_document_position.text_document.uri;
        let uri = url.to_string();
        let position = params.text_document_position.position;
        let new_name = params.new_name;

        if !type_utils::is_identifier(&new_name) {
            return Err(tower_lsp_server::jsonrpc::Error::invalid_params(format!(
                "'{}' is not a valid identifier",
                new_name
            )));
        }

        let documents = self.documents.read().await;
        let Some(doc) = documents.get(&uri) else {
            return Ok(None);
        };
        let tree = &doc.tree;
        let content = &doc.content;
        let Some(name_node) = field_name_node_at(tree, content, position) else {
            return Ok(None);
        };
        let Some(field_name) = ts_utils::node_text(&name_node, content) else {
            return Ok(None);
        };

        // A root newtype or tuple struct is written as values that belong to
        // no field, so the struct values among them are not the root value
        // the owners are resolved from: in a `Pairs(Vec<Pair>)` written
        // `[(server: (host: "a"), db: (host: "b"))]`, both `host`s were owned
        // by nothing, and renaming one renamed the other. They are resolved
        // in the copy that writes the root value as a field's, as hover and
        // completion resolve them.
        let root = self.resolve_root_type_info(content, tree);
        let as_field = root.and_then(|root| completion::root_as_field(root, content, position));
        let (walk_root, walk_tree, walk_content, walk_position) = match &as_field {
            Some(copy) => (
                Some(&copy.holder),
                &copy.tree,
                copy.content.as_str(),
                copy.position,
            ),
            None => (root, tree, content.as_str(), position),
        };
        let fields = self.fields_named(walk_root, walk_tree, walk_content, field_name);

        // The type that owns the field being renamed, so occurrences of the
        // same name under *other* types are left alone
        let target_type = field_name_node_at(walk_tree, walk_content, walk_position)
            .and_then(|at| fields.iter().find(|(node, _)| node.id() == at.id()))
            .and_then(|(_, owner)| *owner);

        // Collect the exact name-node ranges of matching fields. Every
        // occurrence is one byte-offset-to-position conversion, and a document
        // can hold as many occurrences as it is long, so the long rows are
        // indexed once instead of being scanned again for every edit.
        let lines = ts_utils::LineIndex::new(content);
        let original = |offset| match &as_field {
            Some(copy) => copy.original_offset(offset),
            None => offset,
        };
        let mut changes = Vec::new();
        for (node, owner) in fields {
            // When either side can't be resolved, fall back to matching by name
            if let (Some(target), Some(owner)) = (target_type, owner)
                && target.name != owner.name
            {
                continue;
            }

            // A field name holds no line break, and neither does the copy's
            // prefix, so the rows are the original's.
            let row = node.start_position().row;
            changes.push(TextEdit {
                range: Range {
                    start: lines.position(content, original(node.start_byte()), row),
                    end: lines.position(content, original(node.end_byte()), row),
                },
                new_text: new_name.clone(),
            });
        }

        if changes.is_empty() {
            return Ok(None);
        }

        let mut map = std::collections::HashMap::new();
        map.insert(url, changes);
        Ok(Some(WorkspaceEdit {
            changes: Some(map),
            ..Default::default()
        }))
    }
}

/// What an identifier in a RON document refers to, together with the type that
/// declares it.
///
/// Hover and go-to-definition ask the same question of a word under the cursor
/// and differ only in what they report about the answer — a Markdown
/// description or a source location — so the lookup lives in one place
/// ([`Backend::resolve_symbol`]) and they each render what it returns.
enum Symbol<'a> {
    /// A field of a struct, or of one of `owner`'s enum variants. Both are
    /// declared in `owner`'s source file.
    Field {
        owner: &'a rust_analyzer::TypeInfo,
        field: &'a rust_analyzer::FieldInfo,
    },
    /// A variant of the enum `owner`.
    Variant {
        owner: &'a rust_analyzer::TypeInfo,
        variant: &'a rust_analyzer::EnumVariant,
    },
    /// A struct or enum named by the document.
    Type(&'a rust_analyzer::TypeInfo),
}

/// The identifier node of the field whose *name* contains `position`, if any.
fn field_name_node_at<'a>(
    tree: &'a tree_sitter::Tree,
    content: &str,
    position: Position,
) -> Option<tree_sitter::Node<'a>> {
    let node = ts_utils::node_at_position(tree, content, position)?;
    let field_node = ts_utils::innermost_of_kind(tree, node, "field")?;
    let name_node = field_node.child(0)?;

    // The cursor must be on the name itself, not the value
    let byte_offset = ts_utils::position_to_byte_offset(content, position);
    if byte_offset < name_node.start_byte() || byte_offset > name_node.end_byte() {
        return None;
    }
    Some(name_node)
}

fn create_location_response(
    source_file: &Option<PathBuf>,
    line: Option<usize>,
    column: Option<usize>,
) -> Result<Option<GotoDefinitionResponse>> {
    let source_file = match source_file.as_ref() {
        Some(f) => f,
        None => return Ok(None),
    };

    let line = line.unwrap_or(1).saturating_sub(1) as u32;
    let column = column.unwrap_or(0) as u32;

    let Some(uri) = Uri::from_file_path(source_file) else {
        return Ok(None);
    };

    Ok(Some(GotoDefinitionResponse::Scalar(Location {
        uri,
        range: Range::new(Position::new(line, column), Position::new(line, column)),
    })))
}

/// The identifier the cursor is on: the one it is inside of, or that starts or
/// ends right at it. `None` between two separators, on a number, and past the
/// end of the line.
fn get_word_at_position(content: &str, position: Position) -> Option<&str> {
    let line = content.lines().nth(position.line as usize)?;

    // The LSP character offset is a column in UTF-16 code units, not a byte
    // index, so a multibyte character (in a string value or comment) earlier
    // on the line shifts the two apart.
    if position.character > ts_utils::utf16_column(line, line.len()) {
        return None;
    }
    let cursor = ts_utils::utf16_column_to_byte(line, position.character as usize);

    // The word is whatever word characters run up to the cursor from the left
    // and on from it to the right, so one that only touches the cursor is
    // found the same way as one around it.
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let start = line[..cursor].trim_end_matches(is_word).len();
    let end = line.len() - line[cursor..].trim_start_matches(is_word).len();
    let word = &line[start..end];

    // Only identifiers: a word starting with a digit is a number.
    type_utils::is_identifier(word).then_some(word)
}

/// The name a raw identifier the cursor is on spells, without its `r#`:
/// `max-size` for anywhere in `r#max-size`. Read off the tree, because the
/// `-`, `.` and `+` a raw identifier may hold split it into several words for
/// [`get_word_at_position`], none of them the name serde reads. `None` on
/// anything else, a plain identifier included.
fn raw_identifier_at<'a>(
    tree: &tree_sitter::Tree,
    content: &'a str,
    position: Position,
) -> Option<&'a str> {
    let node = ts_utils::node_at_position(tree, content, position)?;
    (node.kind() == "identifier" && ts_utils::source_text(&node, content)?.starts_with("r#"))
        .then(|| ts_utils::node_text(&node, content))
        .flatten()
}

impl Backend {
    /// Resolve the root TypeInfo for a document, either from the configured root type
    /// or by inferring it from the struct name at the top of the RON content.
    ///
    /// Either way the answer is one of the analyzer's registered types, so it
    /// is borrowed from the analyzer — as is everything resolved from it below
    /// — rather than copied, fields, docs and all, once per request.
    fn resolve_root_type_info(
        &self,
        content: &str,
        tree: &tree_sitter::Tree,
    ) -> Option<&rust_analyzer::TypeInfo> {
        self.rust_analyzer.root_type_info().or_else(|| {
            let main_value = ts_utils::find_main_value(tree)?;
            let name = ts_utils::struct_name(&main_value, content)?;
            self.rust_analyzer.get_written_type(name)
        })
    }

    /// What the word under the cursor of an open document refers to — the
    /// question hover and go-to-definition both ask. See
    /// [`Backend::resolve_symbol`].
    async fn symbol_at(&self, params: &TextDocumentPositionParams) -> Option<Symbol<'_>> {
        let documents = self.documents.read().await;
        let doc = documents.get(&params.text_document.uri.to_string())?;
        self.resolve_symbol(&doc.tree, &doc.content, params.position)
    }

    /// What the word at `position` refers to, resolved against the type that
    /// owns the value the cursor is in: the document's root type navigated
    /// through the nested type contexts around the position.
    ///
    /// `None` when there is no identifier at `position`, or it names nothing
    /// the analyzer knows about.
    fn resolve_symbol(
        &self,
        tree: &tree_sitter::Tree,
        content: &str,
        position: Position,
    ) -> Option<Symbol<'_>> {
        let word = raw_identifier_at(tree, content, position)
            .or_else(|| get_word_at_position(content, position))?;
        let root = self.resolve_root_type_info(content, tree);

        // A root newtype or tuple struct is written as values that belong to
        // no field, and the struct values among them are none of them the
        // root value the path below starts from: the `(host: "a")` of a
        // `Servers(Vec<Server>)` written `[(host: "a")]` was taken for a
        // `Servers`, which has no `host`. It is resolved from the copy
        // completion reads, where the root value is a field's.
        let as_field = root.and_then(|root| completion::root_as_field(root, content, position));
        let (tree, content, position) = match &as_field {
            Some(copy) => (&copy.tree, copy.content.as_str(), copy.position),
            None => (tree, content, position),
        };

        let contexts = tree_sitter_parser::find_type_context_at_position(tree, content, position);

        // The name of a newtype variant holding a struct, the `One` of
        // `mode: One(port: 1)`: the fields in its parentheses are the held
        // struct's, so that is the type the value at `position` resolves to,
        // and neither it nor any field of it names the variant. The variant is
        // one of the values the type around it declares there, as on the name
        // of any other value written with parentheses.
        let start = as_field.as_ref().map_or(root, |copy| Some(&copy.holder));
        if tree_sitter_parser::on_struct_value_name(tree, content, position)
            && let Some((_, outer)) = contexts.split_last()
            && let Some(owner) =
                navigation::navigate_type_contexts(&self.rust_analyzer, start, outer)
            && let Some(variant) = self.variant_of_value_at(owner, word, tree, content, position)
        {
            return Some(variant);
        }

        // The first context of the copy is the struct it wrote around the root
        // value, which declares nothing a word could name: the path starts at
        // the value below it. With none below, the cursor is on a value written
        // for its one field with no struct value in between: `Fast`, `[Fast]`.
        let symbol = match (&as_field, contexts.as_slice()) {
            (Some(copy), [_]) => {
                self.variant_of_value_at(&copy.holder, word, tree, content, position)
            }
            (Some(copy), path) => path.get(1).and_then(|first| {
                let first = navigation::step_type_context(&self.rust_analyzer, &copy.holder, first);
                navigation::navigate_type_contexts(&self.rust_analyzer, first, &path[1..])
                    .and_then(|owner| self.symbol_in(owner, word, tree, content, position))
            }),
            (None, path) => navigation::navigate_type_contexts(&self.rust_analyzer, root, path)
                .and_then(|owner| self.symbol_in(owner, word, tree, content, position)),
        };

        // Nothing in the surrounding type accounts for the word, so it may name
        // a type outright.
        symbol.or_else(|| self.rust_analyzer.get_written_type(word).map(Symbol::Type))
    }

    /// What `word`, at `position`, refers to in a value whose fields `owner`
    /// owns: one of its fields, one of its variants, the type itself, or a
    /// variant of the type a value written inside it is declared as.
    fn symbol_in<'a>(
        &'a self,
        owner: &'a rust_analyzer::TypeInfo,
        word: &str,
        tree: &tree_sitter::Tree,
        content: &str,
        position: Position,
    ) -> Option<Symbol<'a>> {
        let cursor_field = tree_sitter_parser::get_field_at_position(tree, content, position);

        // The field the cursor is on, when the word is its name: a field of
        // the enum variant being spelled out, or one of the type's own.
        if cursor_field.as_deref() == Some(word) {
            let in_variant =
                tree_sitter_parser::find_current_variant_context(tree, content, position)
                    .and_then(|variant_name| owner.find_variant(&variant_name))
                    .and_then(|variant| variant.field_written_as(word));
            if let Some(field) =
                in_variant.or_else(|| self.rust_analyzer.field_written_as(owner, word))
            {
                return Some(Symbol::Field { owner, field });
            }
        }

        // A variant of the enum the cursor is in — the `Detailed` of
        // `Detailed(length: 1)`.
        if let Some(variant) = owner.find_variant(word) {
            return Some(Symbol::Variant { owner, variant });
        }

        // The name of the type itself.
        if owner.name == word || owner.name.ends_with(&format!("::{}", word)) {
            return Some(Symbol::Type(owner));
        }

        self.variant_of_value_at(owner, word, tree, content, position)
    }

    /// `word` as a variant of the type the value under the cursor is declared
    /// as — the `Short` of `post_type: Short`, which `owner` is not the enum
    /// for because the value names no variant to navigate into. The value may
    /// sit inside containers the field's type declares — `mode: Some(Fast)`,
    /// `modes: [Fast]`, `pair: (1, Fast)`, `by_mode: {Fast: 1}` — or in a
    /// position of a tuple struct or a tuple variant, `Pair(1, Fast)`.
    fn variant_of_value_at(
        &self,
        owner: &rust_analyzer::TypeInfo,
        word: &str,
        tree: &tree_sitter::Tree,
        content: &str,
        position: Position,
    ) -> Option<Symbol<'_>> {
        let value_type =
            completion::value_type_at(tree, content, position, owner, &self.rust_analyzer)?;
        let field_type = navigation::value_type(&self.rust_analyzer, &value_type)?;
        let variant = field_type.find_variant(word)?;
        Some(Symbol::Variant {
            owner: field_type,
            variant,
        })
    }

    /// The type a completion at `position` is answered from: the one owning
    /// the fields there, `root` navigated through the nested type contexts
    /// around the position — except on the name of a struct value, `Serv|erConfig(..)`. What is
    /// completed there is the value's name, which the type the value sits in
    /// decides; the value's own type only has field names to offer, and none
    /// of them is the field being completed, so every type in the workspace
    /// used to be offered instead, an enum field's variants among them never.
    ///
    /// `root` is the type of the document's root value, which completion may
    /// have written as a field's value (see [`completion::with_root_as_field`]).
    fn resolve_completion_owner_at<'a>(
        &'a self,
        root: &'a rust_analyzer::TypeInfo,
        content: &str,
        tree: &tree_sitter::Tree,
        position: Position,
    ) -> Option<&'a rust_analyzer::TypeInfo> {
        let mut contexts =
            tree_sitter_parser::find_type_context_at_position(tree, content, position);
        if tree_sitter_parser::on_struct_value_name(tree, content, position) {
            contexts.pop();
        }
        navigation::navigate_type_contexts(&self.rust_analyzer, Some(root), &contexts)
    }

    /// Every field in the document whose name is spelled `field_name`, as
    /// `(name node, the type that owns it)` pairs in document order, `root`
    /// being the type of the document's root value. A `None` type means the
    /// value the field belongs to could not be resolved.
    ///
    /// This is [`navigation::navigate_type_contexts`] for a whole document at
    /// once, and is what a caller wanting more than one position should use.
    /// Resolving positions one at a time re-walks the nesting path up to the
    /// root and re-resolves every step of it for each of them, so a pass over
    /// the document costs time proportional to its size *squared*. The type of
    /// a struct value follows from the type of the value it sits in, so walking
    /// the document downwards instead resolves each of them exactly once.
    fn fields_named<'a, 't>(
        &'a self,
        root: Option<&'a rust_analyzer::TypeInfo>,
        tree: &'t tree_sitter::Tree,
        content: &str,
        field_name: &str,
    ) -> Vec<(tree_sitter::Node<'t>, Option<&'a rust_analyzer::TypeInfo>)> {
        // The type owning each struct value's fields, by node id, filled in as
        // the walk descends. Nodes carry the id of the struct value enclosing
        // them rather than the type itself, which keeps what the walk passes
        // around to one `usize`.
        let mut owners: HashMap<usize, Option<&rust_analyzer::TypeInfo>> = HashMap::new();
        let mut found = Vec::new();
        // Children are pushed in reverse so that they pop in document order.
        // Each carries where its value is written — the field it belongs to,
        // and the positions on the way — for the same reason it carries the
        // enclosing struct: recovering either from the node means walking
        // back up the tree, once per value.
        let mut stack = vec![(
            tree.root_node(),
            None,
            tree_sitter_parser::ValuePlace::default(),
        )];

        while let Some((node, enclosing, place)) = stack.pop() {
            // The struct values are the steps hover and completion resolve a
            // position through, so that a field is owned by the same type here
            // as there.
            let enclosing = if tree_sitter_parser::is_struct_value(&node, content) {
                let owner = match enclosing.map(|id| owners[&id]) {
                    // One step down from the value this one sits in.
                    Some(Some(outer)) => navigation::step_type_context(
                        &self.rust_analyzer,
                        outer,
                        &tree_sitter_parser::struct_type_context(&node, content, &place),
                    ),
                    // Nothing encloses it, so it is the document's root value.
                    None => root,
                    // The value it sits in didn't resolve, so neither can it.
                    Some(None) => None,
                };
                owners.insert(node.id(), owner);
                Some(node.id())
            } else {
                enclosing
            };

            if node.kind() == "field"
                && let Some(name) = node.child(0)
                && ts_utils::node_text(&name, content) == Some(field_name)
            {
                found.push((name, enclosing.and_then(|id| owners[&id])));
            }

            // Both lists are in document order, so each value's position is
            // found by walking them side by side rather than by a search.
            let values = tree_sitter_parser::positional_values(&node, content);
            let mut next_value = 0;
            let children: Vec<_> = (0..node.child_count())
                .filter_map(|i| node.child(i))
                .map(|child| {
                    let position = values
                        .get(next_value)
                        .filter(|value| value.id() == child.id())
                        .map(|_| {
                            next_value += 1;
                            next_value - 1
                        });
                    (child, place.for_child(&node, &child, content, position))
                })
                .collect();
            for (child, child_place) in children.into_iter().rev() {
                stack.push((child, enclosing, child_place));
            }
        }

        found
    }

    async fn publish_diagnostics(&self, url: Uri, doc: &Document) {
        let mut diagnostics = match self.resolve_root_type_info(&doc.content, &doc.tree) {
            Some(type_info) => diagnostics::validate_ron_with_analyzer(
                &doc.content,
                Some(&doc.tree),
                type_info,
                &self.rust_analyzer,
            ),
            None => vec![],
        };
        if !self.info_diagnostics {
            diagnostics.retain(|d| d.severity != Some(DiagnosticSeverity::INFORMATION));
        }

        self.client
            .log_message(
                MessageType::LOG,
                format!(
                    "Publishing {} diagnostics for {}",
                    diagnostics.len(),
                    url.as_str()
                ),
            )
            .await;
        self.client
            .publish_diagnostics(url, diagnostics, None)
            .await;
    }
}

/// Run the LSP server on stdin/stdout for the given analyzer.
///
/// Returns once the client has sent the `exit` notification, or once the input
/// stream ends, so the caller can let its process terminate.
///
/// `info_diagnostics` turns on the informational diagnostics that annotate a
/// field with the type it is declared as (`port: u16`). They are only emitted
/// for the root value's own fields, and only where the value doesn't already
/// name its type; pass `false` to leave them out.
pub async fn serve(analyzer: RustAnalyzer, info_diagnostics: bool) {
    serve_on(
        stdin_stream(),
        tokio::io::stdout(),
        analyzer,
        info_diagnostics,
    )
    .await
}

/// `stdin` as a stream the caller's runtime can walk away from.
///
/// [`tokio::io::stdin`] reads on the runtime's blocking pool, and a blocking
/// read can't be cancelled: dropping the server loop leaves a `read(2)` on the
/// pipe outstanding, and shutting the runtime down then waits for it to come
/// back. Nothing but the editor closing the pipe ends that wait, so a process
/// that returns from [`serve`] still hangs at the end of `main` — which is where
/// a `#[tokio::main]` application drops its runtime. Reading on a plain OS
/// thread leaves the shutdown nothing to join; the thread goes when the process
/// does.
fn stdin_stream() -> ThreadedStdin {
    let (chunks_tx, chunks_rx) = mpsc::channel(4);

    std::thread::spawn(move || {
        use std::io::Read;

        let mut stdin = std::io::stdin().lock();
        loop {
            let mut chunk = vec![0; 8192];
            match stdin.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => {
                    chunk.truncate(read);
                    // The server is gone; so is any reason to keep reading.
                    if chunks_tx.blocking_send(Ok(chunk)).is_err() {
                        break;
                    }
                }
                Err(error) => {
                    let _ = chunks_tx.blocking_send(Err(error));
                    break;
                }
            }
        }
    });

    ThreadedStdin {
        chunks: chunks_rx,
        chunk: Vec::new(),
        handed_out: 0,
    }
}

/// The reading half of [`stdin_stream`]: the chunks that thread sends, handed to
/// the server loop as an [`AsyncRead`].
struct ThreadedStdin {
    chunks: mpsc::Receiver<std::io::Result<Vec<u8>>>,
    /// The chunk currently being handed out, and how much of it already was.
    chunk: Vec<u8>,
    handed_out: usize,
}

impl AsyncRead for ThreadedStdin {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();

        if this.handed_out == this.chunk.len() {
            match this.chunks.poll_recv(cx) {
                Poll::Ready(Some(Ok(chunk))) => {
                    this.chunk = chunk;
                    this.handed_out = 0;
                }
                Poll::Ready(Some(Err(error))) => return Poll::Ready(Err(error)),
                // The reading thread is done, which is end of input.
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Pending => return Poll::Pending,
            }
        }

        let take = buf.remaining().min(this.chunk.len() - this.handed_out);
        buf.put_slice(&this.chunk[this.handed_out..this.handed_out + take]);
        this.handed_out += take;

        Poll::Ready(Ok(()))
    }
}

/// [`serve`] over an arbitrary pair of streams, so the shutdown handshake can be
/// driven from a test without taking over the process's stdio.
async fn serve_on<I, O>(input: I, output: O, analyzer: RustAnalyzer, info_diagnostics: bool)
where
    I: AsyncRead + Unpin,
    O: AsyncWrite,
{
    let (service, socket) =
        LspService::new(|client| Backend::new(client, analyzer, info_diagnostics));

    let (exited_tx, exited_rx) = oneshot::channel();
    let service = ExitNotifier {
        inner: service,
        exited: Some(exited_tx),
    };

    // `tower_lsp_server`'s loop only learns that the service has exited when it tries
    // to dispatch the *next* message, and after `exit` there is no next message:
    // it parks on the input stream forever. A client that sends `exit` and then
    // waits for the process to go away — which is what the protocol says `exit`
    // means — waits until it gives up and kills us. Stop as soon as the
    // notification has been handled instead.
    tokio::select! {
        _ = Server::new(input, output, socket).serve(service) => {}
        _ = exited_rx => {}
    }
}

/// Wraps the LSP service to signal `exited` once the client's `exit`
/// notification has been handled.
///
/// `exit` is answered by `tower_lsp_server`'s own router rather than by [`Backend`],
/// so this is the only place the request is visible to us.
struct ExitNotifier<S> {
    inner: S,
    exited: Option<oneshot::Sender<()>>,
}

impl<S> Service<RpcRequest> for ExitNotifier<S>
where
    S: Service<RpcRequest, Response = Option<RpcResponse>>,
    S::Future: Send + 'static,
    S::Error: Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = std::result::Result<S::Response, S::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<std::result::Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: RpcRequest) -> Self::Future {
        // Claim the sender before handing the request on: `req` is moved into
        // the inner service, and only one `exit` can be the one that stops us.
        let exited = if req.method() == "exit" {
            self.exited.take()
        } else {
            None
        };

        let response = self.inner.call(req);
        Box::pin(async move {
            let response = response.await;
            if let Some(exited) = exited {
                let _ = exited.send(());
            }
            response
        })
    }
}

/// Build the Markdown hover shown when the cursor is on an enum variant name,
/// listing the variant's docs and any tuple/struct fields. `enum_type_name` is
/// the fully-qualified name of the owning enum; only its last segment is shown.
fn format_variant_hover(enum_type_name: &str, variant: &rust_analyzer::EnumVariant) -> String {
    let mut hover_text = format!(
        "```rust\nenum {}\n```\n\n**Variant:** `{}`",
        type_utils::short_name(enum_type_name),
        variant.name
    );
    push_docs(&mut hover_text, &variant.docs);
    push_field_list(&mut hover_text, &variant.fields);
    hover_text
}

/// Build the Markdown hover shown when the cursor is on a struct or enum name:
/// its declaration, its docs, and its fields or variants.
fn format_type_hover(type_info: &rust_analyzer::TypeInfo) -> String {
    let keyword = match type_info.kind {
        rust_analyzer::TypeKind::Struct(_) => "struct",
        rust_analyzer::TypeKind::Enum(_) => "enum",
    };
    let mut hover_text = format!(
        "```rust\n{keyword} {}\n```",
        type_utils::short_name(&type_info.name)
    );
    push_docs(&mut hover_text, &type_info.docs);

    match &type_info.kind {
        rust_analyzer::TypeKind::Struct(fields) => push_field_list(&mut hover_text, fields),
        rust_analyzer::TypeKind::Enum(variants) if !variants.is_empty() => {
            hover_text.push_str("\n\n**Variants:**\n");
            for variant in variants {
                hover_text.push_str(&format!("- `{}`", variant.name));
                if !variant.fields.is_empty() {
                    hover_text.push_str(" with fields:");
                    for field in &variant.fields {
                        hover_text
                            .push_str(&format!("\n  - `{}`: `{}`", field.name, field.type_name));
                    }
                }
                if let Some(docs) = &variant.docs {
                    hover_text.push_str(&format!(" - {}", docs));
                }
                hover_text.push('\n');
            }
        }
        rust_analyzer::TypeKind::Enum(_) => {}
    }
    hover_text
}

/// Append a hover's doc paragraph, when there are docs to show.
fn push_docs(hover_text: &mut String, docs: &Option<String>) {
    if let Some(docs) = docs {
        hover_text.push_str(&format!("\n\n{}", docs));
    }
}

/// Append a hover's `**Fields:**` list, one item per field with its type and
/// docs, when there are fields to list.
fn push_field_list(hover_text: &mut String, fields: &[rust_analyzer::FieldInfo]) {
    if fields.is_empty() {
        return;
    }
    hover_text.push_str("\n\n**Fields:**\n");
    for field in fields {
        hover_text.push_str(&format!("- `{}`: `{}`", field.name, field.type_name));
        if let Some(docs) = &field.docs {
            hover_text.push_str(" - ");
            hover_text.push_str(&indent_list_item_continuation(docs));
        }
        for rule in &field.rules {
            hover_text.push_str(&format!("\n  - {rule}"));
        }
        hover_text.push('\n');
    }
}

/// `docs` laid out as the content of a `- ` list item: every line after the
/// first indented by the two columns the marker takes. Without it, a field's
/// second paragraph, its code block or its own bullet list would end the
/// field's item and be read as text between the items, or as an item of the
/// field list.
fn indent_list_item_continuation(docs: &str) -> String {
    let mut lines = docs.lines();
    let mut out = lines.next().unwrap_or_default().to_string();
    for line in lines {
        out.push('\n');
        if !line.is_empty() {
            out.push_str("  ");
            out.push_str(line);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rust_analyzer::{EnumVariant, FieldInfo, TypeInfo, TypeKind};

    /// The formatting options of a client indenting by four spaces, the
    /// layout the formatter's own tests are written in.
    fn four_spaces() -> FormattingOptions {
        FormattingOptions {
            tab_size: 4,
            insert_spaces: true,
            ..Default::default()
        }
    }

    /// Helper to create a test service around a Backend with a pre-configured
    /// analyzer; the Backend is borrowed from it with `inner()`.
    async fn create_test_backend_with_analyzer(analyzer: RustAnalyzer) -> LspService<Backend> {
        let (service, _) = LspService::new(|client| Backend::new(client, analyzer, true));
        service
    }

    /// A client that doesn't say it takes snippets is sent the text a snippet
    /// expands to, as plain text, rather than `${1}` for it to insert as is.
    #[tokio::test]
    async fn test_completion_is_plain_text_without_snippet_support() {
        let mut analyzer = RustAnalyzer::with_root_type("Cfg");
        analyzer.add_type(TypeInfo {
            name: "Cfg".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "server".to_string(),
                type_name: "Server".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Server".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "host".to_string(),
                    type_name: "String".to_string(),
                    ..Default::default()
                },
                FieldInfo {
                    name: "port".to_string(),
                    type_name: "u16".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        });
        let uri: Uri = "file:///test/cfg.ron".parse().unwrap();
        let content = "Cfg(server: )";

        for (snippet_support, insert_text, format) in [
            (
                None,
                "Server(\n    host: ,\n    port: ,\n)",
                InsertTextFormat::PLAIN_TEXT,
            ),
            (
                Some(false),
                "Server(\n    host: ,\n    port: ,\n)",
                InsertTextFormat::PLAIN_TEXT,
            ),
            (
                Some(true),
                "Server(\n    host: ${1},\n    port: ${2},\n)",
                InsertTextFormat::SNIPPET,
            ),
        ] {
            let (service, _) =
                LspService::new(|client| Backend::new(client, analyzer.clone(), true));
            let backend = service.inner();
            let completion_item =
                snippet_support.map(|snippet_support| CompletionClientCapabilities {
                    completion_item: Some(CompletionItemCapability {
                        snippet_support: Some(snippet_support),
                        ..Default::default()
                    }),
                    ..Default::default()
                });
            backend
                .initialize(InitializeParams {
                    capabilities: ClientCapabilities {
                        text_document: Some(TextDocumentClientCapabilities {
                            completion: completion_item,
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    ..Default::default()
                })
                .await
                .unwrap();
            backend
                .documents
                .write()
                .await
                .insert(uri.to_string(), Document::new(content.to_string()));

            let Some(CompletionResponse::Array(items)) = backend
                .completion(CompletionParams {
                    text_document_position: TextDocumentPositionParams {
                        text_document: TextDocumentIdentifier { uri: uri.clone() },
                        position: Position::new(0, 12),
                    },
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                    context: None,
                })
                .await
                .unwrap()
            else {
                panic!("no completions");
            };
            let item = items
                .iter()
                .find(|item| item.label == "Server")
                .unwrap_or_else(|| panic!("no Server among {items:?}"));
            assert_eq!(
                item.insert_text.as_deref(),
                Some(insert_text),
                "{snippet_support:?}"
            );
            assert_eq!(item.insert_text_format, Some(format), "{snippet_support:?}");
        }
    }

    /// The `exit` notification means "stop the process", so a server that goes
    /// on reading its input after one arrives leaves the editor waiting on a
    /// process that never goes away. Drive the real handshake over a pipe and
    /// check that `serve_on` returns by itself — with the client's write half
    /// still open, so that nothing but `exit` can be what ended it.
    #[tokio::test]
    async fn serve_returns_after_exit_notification() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (client, server) = tokio::io::duplex(64 * 1024);
        let (mut client_read, mut client_write) = tokio::io::split(client);
        let (server_read, server_write) = tokio::io::split(server);

        let serving = tokio::spawn(serve_on(
            server_read,
            server_write,
            RustAnalyzer::new(),
            false,
        ));

        // Drain the replies, so the server never parks on a full pipe instead.
        let draining = tokio::spawn(async move {
            let mut buf = [0u8; 1024];
            while client_read.read(&mut buf).await.unwrap_or(0) > 0 {}
        });

        for message in [
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{}}}"#,
            r#"{"jsonrpc":"2.0","method":"initialized","params":{}}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"shutdown"}"#,
            r#"{"jsonrpc":"2.0","method":"exit"}"#,
        ] {
            client_write
                .write_all(format!("Content-Length: {}\r\n\r\n{message}", message.len()).as_bytes())
                .await
                .unwrap();
            client_write.flush().await.unwrap();
        }

        tokio::time::timeout(std::time::Duration::from_secs(10), serving)
            .await
            .expect("serve kept running after the exit notification")
            .unwrap();

        drop(client_write);
        draining.abort();
    }

    /// Diagnostics are only computed for open documents, so closing one has to
    /// withdraw what was published for it: otherwise the editor goes on listing
    /// errors for a file the server no longer looks at. Drive open and close
    /// over a pipe and check that the close is answered with an empty set.
    #[tokio::test]
    async fn closing_a_document_clears_its_diagnostics() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

        let (client, server) = tokio::io::duplex(64 * 1024);
        let (client_read, mut client_write) = tokio::io::split(client);
        let (server_read, server_write) = tokio::io::split(server);

        let mut analyzer = RustAnalyzer::with_root_type("Config");
        analyzer.add_type(TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "port".to_string(),
                type_name: "u16".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        });
        let serving = tokio::spawn(serve_on(server_read, server_write, analyzer, false));

        let uri = "file:///config.ron";
        let open = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {"textDocument": {
                "uri": uri, "languageId": "ron", "version": 1,
                "text": "Config(port: \"x\")",
            }},
        });
        let close = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didClose",
            "params": {"textDocument": {"uri": uri}},
        });

        let mut send = async |message: String| {
            client_write
                .write_all(format!("Content-Length: {}\r\n\r\n{message}", message.len()).as_bytes())
                .await
                .unwrap();
            client_write.flush().await.unwrap();
        };

        // The next message the server sends that `wanted` accepts, skipping
        // every other one.
        let mut reader = BufReader::new(client_read);
        let mut next = async |wanted: &dyn Fn(&serde_json::Value) -> bool| loop {
            let mut length = None;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).await.unwrap();
                let header = header.trim_end();
                if header.is_empty() {
                    break;
                }
                if let Some(value) = header.strip_prefix("Content-Length: ") {
                    length = Some(value.parse::<usize>().unwrap());
                }
            }
            let mut body = vec![0; length.unwrap()];
            reader.read_exact(&mut body).await.unwrap();
            let message: serde_json::Value = serde_json::from_slice(&body).unwrap();
            if wanted(&message) {
                return message;
            }
        };
        let diagnostics_for_uri = |message: &serde_json::Value| {
            message["method"] == "textDocument/publishDiagnostics"
                && message["params"]["uri"] == uri
        };
        let count =
            |message: serde_json::Value| message["params"]["diagnostics"].as_array().unwrap().len();
        let timeout = std::time::Duration::from_secs(10);

        // Wait for the reply to `initialize` before going on, as a client must:
        // the server drops notifications that arrive while it is uninitialized.
        send(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{}}}"#.into(),
        )
        .await;
        tokio::time::timeout(timeout, next(&|message| message["id"] == 1))
            .await
            .expect("no reply to initialize");
        send(r#"{"jsonrpc":"2.0","method":"initialized","params":{}}"#.into()).await;

        send(open.to_string()).await;
        let opened = tokio::time::timeout(timeout, next(&diagnostics_for_uri))
            .await
            .expect("opening the document published nothing for it");
        assert_eq!(
            count(opened),
            1,
            "a string in a u16 field should be reported"
        );

        send(close.to_string()).await;
        let closed = tokio::time::timeout(timeout, next(&diagnostics_for_uri))
            .await
            .expect("closing the document published nothing for it");
        assert_eq!(
            count(closed),
            0,
            "closing the document should withdraw its diagnostics"
        );

        serving.abort();
    }

    /// A JSON-RPC frame doesn't arrive in one `read(2)`, so the reader behind
    /// [`stdin_stream`] has to hand a chunk out across as many `poll_read`s as
    /// the caller's buffer needs, then go back for the next one. Read a pair of
    /// chunks two bytes at a time and check nothing is lost or repeated at the
    /// seam, that the error the thread reports surfaces, and that the thread
    /// hanging up reads as end of input.
    #[tokio::test]
    async fn threaded_stdin_hands_out_chunks_in_order() {
        use tokio::io::AsyncReadExt;

        let (chunks_tx, chunks_rx) = mpsc::channel(4);
        chunks_tx.send(Ok(b"Content-Len".to_vec())).await.unwrap();
        chunks_tx.send(Ok(b"gth: 2".to_vec())).await.unwrap();

        let mut stdin = ThreadedStdin {
            chunks: chunks_rx,
            chunk: Vec::new(),
            handed_out: 0,
        };

        let mut read = Vec::new();
        let mut buf = [0u8; 2];
        for _ in 0.."Content-Length: 2".len().div_ceil(2) {
            let n = stdin.read(&mut buf).await.unwrap();
            read.extend_from_slice(&buf[..n]);
        }
        assert_eq!(read, b"Content-Length: 2");

        chunks_tx
            .send(Err(std::io::Error::other("pipe broke")))
            .await
            .unwrap();
        let error = stdin.read(&mut buf).await.unwrap_err();
        assert_eq!(error.to_string(), "pipe broke");

        drop(chunks_tx);
        assert_eq!(stdin.read(&mut buf).await.unwrap(), 0);
    }

    /// A document names a variant the way serde serializes it, so hover has to
    /// resolve that name — not only the Rust one. Both `rename_all` and an
    /// explicit `rename` have to be honored.
    #[tokio::test]
    async fn test_lsp_hover_on_serde_renamed_enum_variant() {
        let mut analyzer = RustAnalyzer::with_root_type("crate::Status");
        analyzer.add_type(TypeInfo {
            name: "crate::Status".to_string(),
            kind: TypeKind::Enum(vec![
                EnumVariant {
                    name: "OnVacation".to_string(),
                    docs: Some("The user is away".to_string()),
                    ..Default::default()
                },
                EnumVariant {
                    name: "Retired".to_string(),
                    rename: Some("legacy".to_string()),
                    docs: Some("The user is never coming back".to_string()),
                    ..Default::default()
                },
            ]),
            rename_all: Some("snake_case".to_string()),
            ..Default::default()
        });

        let service = create_test_backend_with_analyzer(analyzer).await;
        let backend = service.inner();

        // `on_vacation` is OnVacation under rename_all = "snake_case";
        // `legacy` comes from the explicit rename on Retired.
        for (content, column, expected_docs) in [
            ("on_vacation", 3, "The user is away"),
            ("legacy", 1, "The user is never coming back"),
        ] {
            let uri: Uri = "file:///test/status.ron".parse().unwrap();
            backend
                .documents
                .write()
                .await
                .insert(uri.to_string(), Document::new(content.to_string()));

            let hover_result = backend
                .hover(HoverParams {
                    text_document_position_params: TextDocumentPositionParams {
                        text_document: TextDocumentIdentifier { uri },
                        position: Position::new(0, column),
                    },
                    work_done_progress_params: WorkDoneProgressParams::default(),
                })
                .await
                .unwrap();

            let Some(Hover {
                contents: HoverContents::Markup(markup),
                ..
            }) = hover_result
            else {
                panic!("Hover should resolve the serialized variant name '{content}'");
            };
            assert!(
                markup.value.contains(expected_docs),
                "Hover on '{content}' should document the variant. Got: {}",
                markup.value
            );
        }
    }

    /// A field documented over several paragraphs stays inside its own item
    /// of the type hover's field list: its second paragraph, code block and
    /// bullets are indented under it, rather than ending the list and showing
    /// up as text between two fields or as a field of their own.
    #[test]
    fn test_type_hover_keeps_multi_paragraph_field_docs_in_their_item() {
        let field = |name: &str, docs: Option<&str>| FieldInfo {
            name: name.to_string(),
            type_name: "u16".to_string(),
            docs: docs.map(str::to_string),
            ..Default::default()
        };
        let type_info = TypeInfo {
            name: "crate::Config".to_string(),
            kind: TypeKind::Struct(vec![
                field(
                    "port",
                    Some("Port to bind.\n\n    port: 8080\n\n- `0` picks one"),
                ),
                field("backlog", None),
            ]),
            ..Default::default()
        };

        assert_eq!(
            format_type_hover(&type_info),
            "```rust\nstruct Config\n```\n\n**Fields:**\n\
             - `port`: `u16` - Port to bind.\n\n      port: 8080\n\n  - `0` picks one\n\
             - `backlog`: `u16`\n"
        );
    }

    /// Test that hover returns None for positions with no meaningful content
    #[tokio::test]
    async fn test_lsp_hover_on_whitespace() {
        let simple_type = TypeInfo {
            name: "crate::Simple".to_string(),
            kind: TypeKind::Struct(vec![]),
            docs: None,
            source_file: None,
            line: None,
            column: None,
            has_default: false,
            ..Default::default()
        };

        let mut analyzer = RustAnalyzer::with_root_type("crate::Simple");
        analyzer.add_type(simple_type);
        let service = create_test_backend_with_analyzer(analyzer).await;
        let backend = service.inner();

        let uri: Uri = "file:///test/simple.ron".parse().unwrap();
        let content = r#"Simple(

)"#;

        backend
            .documents
            .write()
            .await
            .insert(uri.to_string(), Document::new(content.to_string()));

        // Test hover on empty line (line 1, which is just whitespace)
        let hover_params = HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position: Position::new(1, 0), // Empty line
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
        };

        let hover_result = backend.hover(hover_params).await.unwrap();
        assert!(
            hover_result.is_none(),
            "Hover on whitespace should return None"
        );
    }

    /// A root type that was configured but never registered is not a usable
    /// root, so the document's own struct name is used instead. Diagnostics and
    /// code actions have always done this; hover, go-to-definition and
    /// completion now resolve the root the same way.
    #[tokio::test]
    async fn test_hover_falls_back_when_root_type_unregistered() {
        let mut analyzer = RustAnalyzer::with_root_type("crate::NotRegistered");
        analyzer.add_type(TypeInfo {
            name: "crate::User".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "id".to_string(),
                type_name: "u64".to_string(),
                docs: Some("The unique user identifier".to_string()),
                ..Default::default()
            }]),
            ..Default::default()
        });

        let service = create_test_backend_with_analyzer(analyzer).await;
        let backend = service.inner();
        let uri: Uri = "file:///test/user.ron".parse().unwrap();
        let content = "User(\n    id: 42,\n)";
        backend
            .documents
            .write()
            .await
            .insert(uri.to_string(), Document::new(content.to_string()));

        let hover = backend
            .hover(HoverParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri },
                    position: Position::new(1, 6),
                },
                work_done_progress_params: WorkDoneProgressParams::default(),
            })
            .await
            .unwrap()
            .expect("hover should fall back to the document's struct name");

        let HoverContents::Markup(markup) = hover.contents else {
            panic!("Expected Markup hover contents");
        };
        assert!(
            markup.value.contains("u64") && markup.value.contains("unique user identifier"),
            "Hover should describe User::id. Got: {}",
            markup.value
        );
    }

    /// RON lets a struct value omit its name, both at the root (`(...)`) and
    /// for a nested value (`server: (...)`). Hover, go-to-definition and
    /// completion inside a nested value must resolve the nested type in all
    /// four spellings; they used to resolve one level too shallow — against
    /// the outer type — whenever a name was left out.
    #[tokio::test]
    async fn test_nested_resolution_with_omitted_struct_names() {
        let mut analyzer = RustAnalyzer::with_root_type("crate::Config");
        analyzer.add_type(TypeInfo {
            name: "crate::Config".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "server".to_string(),
                type_name: "crate::Server".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "crate::Server".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "port".to_string(),
                    type_name: "u16".to_string(),
                    docs: Some("Port to bind".to_string()),
                    line: Some(7),
                    column: Some(4),
                    ..Default::default()
                },
                FieldInfo {
                    name: "host".to_string(),
                    type_name: "String".to_string(),
                    ..Default::default()
                },
            ]),
            source_file: Some(std::path::PathBuf::from("/test/src/config.rs")),
            ..Default::default()
        });
        let service = create_test_backend_with_analyzer(analyzer).await;
        let backend = service.inner();

        for (root, nested) in [
            ("Config", "Server"),
            ("Config", ""),
            ("", "Server"),
            ("", ""),
        ] {
            let content = format!("{root}(\n    server: {nested}(\n        port: 80,\n    ),\n)");
            let label = format!("root {:?}, nested {:?}", root, nested);
            let uri: Uri = "file:///test/config.ron".parse().unwrap();
            backend
                .documents
                .write()
                .await
                .insert(uri.to_string(), Document::new(content.clone()));

            // Hover on the nested `port` must describe Server::port.
            let hover = backend
                .hover(HoverParams {
                    text_document_position_params: TextDocumentPositionParams {
                        text_document: TextDocumentIdentifier { uri: uri.clone() },
                        position: Position::new(2, 9),
                    },
                    work_done_progress_params: WorkDoneProgressParams::default(),
                })
                .await
                .unwrap();
            let Some(Hover {
                contents: HoverContents::Markup(markup),
                ..
            }) = hover
            else {
                panic!("hover on nested 'port' returned nothing ({label})");
            };
            assert!(
                markup.value.contains("Port to bind"),
                "hover should document Server::port ({label}). Got: {}",
                markup.value
            );

            // Go-to-definition must point at Server::port's source location.
            let definition = backend
                .goto_definition(GotoDefinitionParams {
                    text_document_position_params: TextDocumentPositionParams {
                        text_document: TextDocumentIdentifier { uri: uri.clone() },
                        position: Position::new(2, 9),
                    },
                    work_done_progress_params: WorkDoneProgressParams::default(),
                    partial_result_params: PartialResultParams::default(),
                })
                .await
                .unwrap();
            if cfg!(debug_assertions) {
                let Some(GotoDefinitionResponse::Scalar(location)) = definition else {
                    panic!("goto_definition on nested 'port' returned nothing ({label})");
                };
                assert_eq!(
                    location.range.start,
                    Position::new(6, 4),
                    "definition should land on Server::port ({label})"
                );
            } else {
                assert!(definition.is_none(), "release builds serve no definitions");
            }

            // Completion on a fresh line inside the nested value must offer
            // Server's fields, not Config's — and of those, only the ones the
            // nested value hasn't written yet.
            let with_blank_line =
                format!("{root}(\n    server: {nested}(\n        port: 80,\n        \n    ),\n)");
            backend
                .documents
                .write()
                .await
                .insert(uri.to_string(), Document::new(with_blank_line));
            let completion = backend
                .completion(CompletionParams {
                    text_document_position: TextDocumentPositionParams {
                        text_document: TextDocumentIdentifier { uri: uri.clone() },
                        position: Position::new(3, 8),
                    },
                    work_done_progress_params: WorkDoneProgressParams::default(),
                    partial_result_params: PartialResultParams::default(),
                    context: None,
                })
                .await
                .unwrap();
            let Some(CompletionResponse::Array(items)) = completion else {
                panic!("completion inside the nested value returned nothing ({label})");
            };
            let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
            assert!(
                labels.contains(&"host"),
                "completion should offer Server's own fields ({label}). Got: {labels:?}"
            );
            assert!(
                !labels.contains(&"port"),
                "completion should not offer a field the value has written ({label}). \
                 Got: {labels:?}"
            );
            assert!(
                !labels.contains(&"server"),
                "completion should not offer Config's fields ({label}). Got: {labels:?}"
            );
        }
    }

    /// An `Option<Server>` field is written `Some(Server(..))` or `Some((..))`,
    /// and the value inside the `Some` is a `Server` just as it would be
    /// written bare. The `Some` parses as a struct of its own, though, which
    /// resolved to no type: hover found nothing, completion offered nothing,
    /// and rename fell back to matching by name, renaming the root's own
    /// `port` along with the server's.
    #[tokio::test]
    async fn test_nested_resolution_sees_through_some() {
        let mut analyzer = RustAnalyzer::with_root_type("crate::Config");
        analyzer.add_type(TypeInfo {
            name: "crate::Config".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "server".to_string(),
                    type_name: "Option<crate::Server>".to_string(),
                    ..Default::default()
                },
                FieldInfo {
                    name: "port".to_string(),
                    type_name: "u16".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "crate::Server".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "port".to_string(),
                    type_name: "u16".to_string(),
                    docs: Some("Port to bind".to_string()),
                    ..Default::default()
                },
                FieldInfo {
                    name: "host".to_string(),
                    type_name: "String".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        });
        let service = create_test_backend_with_analyzer(analyzer).await;
        let backend = service.inner();
        let uri: Uri = "file:///test/config.ron".parse().unwrap();
        let at = |position| TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            position,
        };

        for nested in ["Server", ""] {
            let content = format!(
                "(\n    server: Some({nested}(\n        port: 80,\n    )),\n    port: 1,\n)"
            );
            backend
                .documents
                .write()
                .await
                .insert(uri.to_string(), Document::new(content));

            let hover = backend
                .hover(HoverParams {
                    text_document_position_params: at(Position::new(2, 9)),
                    work_done_progress_params: WorkDoneProgressParams::default(),
                })
                .await
                .unwrap();
            let Some(Hover {
                contents: HoverContents::Markup(markup),
                ..
            }) = hover
            else {
                panic!("hover on 'port' inside Some({nested}(..)) returned nothing");
            };
            assert!(
                markup.value.contains("Port to bind"),
                "hover inside Some({nested}(..)) should document Server::port. Got: {}",
                markup.value
            );

            let edit = backend
                .rename(RenameParams {
                    text_document_position: at(Position::new(2, 9)),
                    new_name: "listen".to_string(),
                    work_done_progress_params: WorkDoneProgressParams::default(),
                })
                .await
                .unwrap()
                .expect("rename inside Some(..) should produce an edit");
            let edits = &edit.changes.unwrap()[&uri];
            let lines: Vec<u32> = edits.iter().map(|e| e.range.start.line).collect();
            assert_eq!(
                lines,
                vec![2],
                "rename inside Some({nested}(..)) should leave Config::port alone"
            );

            let with_blank_line = format!(
                "(\n    server: Some({nested}(\n        port: 80,\n        \n    )),\n    port: 1,\n)"
            );
            backend
                .documents
                .write()
                .await
                .insert(uri.to_string(), Document::new(with_blank_line));
            let completion = backend
                .completion(CompletionParams {
                    text_document_position: at(Position::new(3, 8)),
                    work_done_progress_params: WorkDoneProgressParams::default(),
                    partial_result_params: PartialResultParams::default(),
                    context: None,
                })
                .await
                .unwrap();
            let Some(CompletionResponse::Array(items)) = completion else {
                panic!("completion inside Some({nested}(..)) returned nothing");
            };
            let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
            assert_eq!(
                labels,
                vec!["host"],
                "completion inside Some({nested}(..)) should offer Server's unwritten fields"
            );
        }
    }

    /// A value written inside a container — an element of a `Vec` or a tuple,
    /// what a `Some(..)` wraps, a map entry's key or value — takes the values
    /// of the type the container holds, not of the field's whole declared type. The
    /// container used to be ignored: inside `modes: [|]` the `Vec<Mode>` was
    /// offered another `[]`/`[...]` where a `Mode` belongs, and inside an empty
    /// `Some(|)` — which is what accepting the `Some` completion leaves behind —
    /// nothing at all was offered.
    #[tokio::test]
    async fn test_value_completion_inside_containers() {
        let mut analyzer = RustAnalyzer::with_root_type("Config");
        analyzer.add_type(TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(
                [
                    ("modes", "Vec<Mode>"),
                    ("grid", "Vec<Vec<Mode>>"),
                    ("fallback", "Option<Mode>"),
                    ("maybe_modes", "Option<Vec<Mode>>"),
                    ("by_name", "HashMap<String, Mode>"),
                    ("lists", "HashMap<String, Vec<Mode>>"),
                    ("ports", "Box<Vec<u16>>"),
                    ("route", "(u16, Mode)"),
                    ("routes", "Vec<(String, Mode)>"),
                    ("trio", "[Mode; 3]"),
                    ("server", "Server"),
                ]
                .into_iter()
                .map(|(name, type_name)| FieldInfo {
                    name: name.to_string(),
                    type_name: type_name.to_string(),
                    ..Default::default()
                })
                .collect(),
            ),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Mode".to_string(),
            kind: TypeKind::Enum(
                ["Fast", "Slow"]
                    .into_iter()
                    .map(|name| EnumVariant {
                        name: name.to_string(),
                        ..Default::default()
                    })
                    .collect(),
            ),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Server".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "host".to_string(),
                type_name: "String".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        });
        let service = create_test_backend_with_analyzer(analyzer).await;
        let backend = service.inner();
        let uri: Uri = "file:///test/config.ron".parse().unwrap();

        let variants = vec!["Fast", "Slow"];
        let sequence = vec!["[]", "[...]"];
        let tuple = vec!["(...)"];
        // The document, with `|` marking the cursor, and what completing there
        // offers.
        for (marked, expected) in [
            ("Config(modes: [|])", &variants),
            ("Config(modes: [Fast, |])", &variants),
            ("Config(modes: [\n    Fast,\n    |\n])", &variants),
            ("Config(modes: [Fa|])", &variants),
            ("Config(grid: [[|]])", &variants),
            ("Config(fallback: Some(|))", &variants),
            ("Config(maybe_modes: Some([|]))", &variants),
            ("Config(by_name: {\"a\": |})", &variants),
            ("Config(by_name: {\"a\": Fast, \"b\": Sl|})", &variants),
            ("Config(by_name: {|})", &vec!["\"\""]),
            ("Config(lists: {\"a\": [|]})", &variants),
            // A comment beside the colon is neither the key nor the value.
            ("Config(lists: {\"a\": /* c */ [|]})", &variants),
            ("Config(lists: {\"a\" /* c */ : [|]})", &variants),
            (
                "Config(lists: {/* c */ \"a\": // c\n [Fast, |]})",
                &variants,
            ),
            ("Config(ports: [|])", &vec!["0"]),
            // A tuple's element takes the type of its position. Inside the
            // `()` that accepting the tuple's snippet leaves behind, another
            // `(...)` used to be offered.
            ("Config(route: (|))", &vec!["0"]),
            ("Config(route: (1, |))", &variants),
            ("Config(route: (1, Sl|))", &variants),
            ("Config(route: (|1, Fast))", &vec!["0"]),
            ("Config(routes: [(\"a\", |)])", &variants),
            ("Config(trio: (Fast, Slow, |))", &variants),
            // Parentheses written for a struct are its own, not a tuple's: they
            // take the struct's fields, even before the first one is typed.
            ("Config(server: (|))", &vec!["host"]),
            // One container out, the containers' own spellings are still what
            // the cursor's value takes.
            ("Config(grid: [|])", &sequence),
            ("Config(maybe_modes: Some(|))", &sequence),
            ("Config(modes: |[])", &sequence),
            ("Config(modes: []|)", &sequence),
            ("Config(route: |())", &tuple),
            ("Config(routes: [|])", &tuple),
        ] {
            let offset = marked.find('|').unwrap();
            let content = marked.replacen('|', "", 1);
            let line = content[..offset].matches('\n').count() as u32;
            let character = (offset - content[..offset].rfind('\n').map_or(0, |i| i + 1)) as u32;
            backend
                .documents
                .write()
                .await
                .insert(uri.to_string(), Document::new(content));

            let completion = backend
                .completion(CompletionParams {
                    text_document_position: TextDocumentPositionParams {
                        text_document: TextDocumentIdentifier { uri: uri.clone() },
                        position: Position::new(line, character),
                    },
                    work_done_progress_params: WorkDoneProgressParams::default(),
                    partial_result_params: PartialResultParams::default(),
                    context: None,
                })
                .await
                .unwrap();
            let Some(CompletionResponse::Array(items)) = completion else {
                panic!("completion in {marked:?} returned nothing");
            };
            let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
            assert_eq!(&labels, expected, "completion in {marked:?}");
        }
    }

    /// The parentheses of a struct value written without its name take that
    /// struct's fields from the moment they are opened. Until a `name:` was
    /// typed in them they didn't parse as a struct — `()` is a unit value, and
    /// `( )` or a half-typed `(ho)` is a syntax error — so the type's name was
    /// offered inside its own parentheses, or the error recovery put the cursor
    /// in the enclosing struct and its fields were offered instead; see
    /// <https://git.cilki.net/cilki/roniker/issues/157>.
    #[tokio::test]
    async fn test_completion_in_the_empty_parentheses_of_an_unnamed_struct() {
        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };
        let mut analyzer = RustAnalyzer::with_root_type("Config");
        analyzer.add_type(TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![
                field("server", "Server"),
                field("servers", "Vec<Server>"),
                field("backup", "Option<Server>"),
                field("route", "(u16, u16)"),
                field("routes", "Vec<(u16, u16)>"),
                field("name", "String"),
            ]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Server".to_string(),
            kind: TypeKind::Struct(vec![field("host", "String"), field("port", "u16")]),
            ..Default::default()
        });
        let service = create_test_backend_with_analyzer(analyzer).await;
        let backend = service.inner();
        let uri: Uri = "file:///test/config.ron".parse().unwrap();

        let server = vec!["host", "port"];
        for (marked, expected) in [
            ("Config(server: (|))", &server),
            ("Config(server: ( | ))", &server),
            ("Config(server: (\n    |\n))", &server),
            ("Config(server: (ho|))", &server),
            ("Config(server: (h|o))", &server),
            ("Config(name: \"\", server: (|), route: (1, 2))", &server),
            ("Config(servers: [(|)])", &server),
            ("Config(servers: [Server(host: \"a\"), (|)])", &server),
            ("Config(backup: Some((|)))", &server),
            // A comment between the colon and the value is no name.
            ("Config(server: /* primary */ (|))", &server),
            ("Config(server: // primary\n    (|))", &server),
            (
                "Config(server: /* a /* nested */ b */ (\n    |\n))",
                &server,
            ),
            ("Config(servers: [/* first */ (|)])", &server),
            ("Config(backup: Some( /* c */ (|)))", &server),
            // Once a field is written the value parsed as a struct already.
            ("Config(server: (host: \"a\", |))", &vec!["port"]),
            // A tuple's parentheses still take the values of its positions,
            // with space in them too, although `( )` isn't the `()` the
            // grammar knows; see
            // <https://git.cilki.net/cilki/roniker/issues/130>.
            ("Config(route: (|))", &vec!["0"]),
            ("Config(route: ( | ))", &vec!["0"]),
            ("Config(route: (\n    |\n))", &vec!["0"]),
            ("Config(route: (1|))", &vec!["0"]),
            ("Config(routes: [(\n    |\n)])", &vec!["0"]),
            ("Config(route: /* c */ ( | ))", &vec!["0"]),
            ("Config(\n    route: (\n        |", &vec!["0"]),
            // And with more of the document after the value.
            (
                "Config(\n    route: (\n        |\n    ),\n    name: \"\",\n)",
                &vec!["0"],
            ),
        ] {
            let offset = marked.find('|').unwrap();
            let content = marked.replacen('|', "", 1);
            let line = content[..offset].matches('\n').count() as u32;
            let character = (offset - content[..offset].rfind('\n').map_or(0, |i| i + 1)) as u32;
            backend
                .documents
                .write()
                .await
                .insert(uri.to_string(), Document::new(content));

            let completion = backend
                .completion(CompletionParams {
                    text_document_position: TextDocumentPositionParams {
                        text_document: TextDocumentIdentifier { uri: uri.clone() },
                        position: Position::new(line, character),
                    },
                    work_done_progress_params: WorkDoneProgressParams::default(),
                    partial_result_params: PartialResultParams::default(),
                    context: None,
                })
                .await
                .unwrap();
            let Some(CompletionResponse::Array(items)) = completion else {
                panic!("completion in {marked:?} returned nothing");
            };
            let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
            assert_eq!(&labels, expected, "completion in {marked:?}");
        }
    }

    /// A document typed top to bottom has none of its closing delimiters yet.
    /// tree-sitter made one `ERROR` of it, so completion found neither a struct
    /// nor a field around the cursor and offered the root's fields wherever it
    /// was — inside a nested struct, after a field's colon, inside a `[` or a
    /// `Some(`; see <https://git.cilki.net/cilki/roniker/issues/183>.
    #[tokio::test]
    async fn test_completion_before_the_closing_delimiters_are_typed() {
        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };
        let mut analyzer = RustAnalyzer::with_root_type("Config");
        analyzer.add_type(TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![
                field("port", "u16"),
                field("server", "Server"),
                field("modes", "Vec<Mode>"),
                field("backup", "Option<Mode>"),
            ]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Server".to_string(),
            kind: TypeKind::Struct(vec![field("host", "String"), field("mode", "Mode")]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Mode".to_string(),
            kind: TypeKind::Enum(vec![
                EnumVariant {
                    name: "Fast".to_string(),
                    ..Default::default()
                },
                EnumVariant {
                    name: "Slow".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        });
        let service = create_test_backend_with_analyzer(analyzer).await;
        let backend = service.inner();
        let uri: Uri = "file:///test/config.ron".parse().unwrap();

        let modes = vec!["Fast", "Slow"];
        for (marked, expected) in [
            (
                "Config(\n    server: Server(\n        |",
                vec!["host", "mode"],
            ),
            (
                "Config(\n    server: Server(\n        host: \"a\",\n        |",
                vec!["mode"],
            ),
            (
                "Config(\n    server: Server(\n        mode: |",
                modes.clone(),
            ),
            (
                "Config(\n    server: Server(\n        mode: Fa|",
                modes.clone(),
            ),
            ("Config(\n    server: Serv|", vec!["Server"]),
            (
                "Config(\n    backup: |",
                vec!["Some(Fast)", "Some(Slow)", "None"],
            ),
            ("Config(port: 1, server: Server(mode: |", modes.clone()),
            ("Config(\n    modes: [|", modes.clone()),
            ("Config(\n    modes: [Fast, |", modes.clone()),
            ("Config(\n    backup: Some(|", modes.clone()),
            // A field written after the cursor is still left out.
            (
                "Config(\n    |\n    port: 1,",
                vec!["server", "modes", "backup"],
            ),
            // A line comment at the end doesn't swallow the closers.
            (
                "Config(\n    server: Server(\n        | // the server",
                vec!["host", "mode"],
            ),
            // Neither does a delimiter inside a string or a comment count.
            (
                "Config(\n    server: Server(host: \"(\", /* ( */ |",
                vec!["mode"],
            ),
        ] {
            let offset = marked.find('|').unwrap();
            let content = marked.replacen('|', "", 1);
            let line = content[..offset].matches('\n').count() as u32;
            let character = (offset - content[..offset].rfind('\n').map_or(0, |i| i + 1)) as u32;
            backend
                .documents
                .write()
                .await
                .insert(uri.to_string(), Document::new(content));

            let completion = backend
                .completion(CompletionParams {
                    text_document_position: TextDocumentPositionParams {
                        text_document: TextDocumentIdentifier { uri: uri.clone() },
                        position: Position::new(line, character),
                    },
                    work_done_progress_params: WorkDoneProgressParams::default(),
                    partial_result_params: PartialResultParams::default(),
                    context: None,
                })
                .await
                .unwrap();
            let Some(CompletionResponse::Array(items)) = completion else {
                panic!("completion in {marked:?} returned nothing");
            };
            let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
            assert_eq!(labels, expected, "completion in {marked:?}");
        }
    }

    /// Accepting the `(...)` this server offers for a tuple leaves `(|, , )`:
    /// the cursor in the first position and the others still empty. That
    /// doesn't parse as a tuple, so the root's fields were offered there —
    /// and for a pair, `(|, )`, another `(...)` when it is a `Vec`'s element.
    #[tokio::test]
    async fn test_completion_in_a_tuple_whose_other_positions_are_empty() {
        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };
        let mut analyzer = RustAnalyzer::with_root_type("Config");
        analyzer.add_type(TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![
                field("name", "String"),
                field("version", "(Mode, u8, bool)"),
                field("pairs", "Vec<(String, Mode)>"),
                field("bytes", "[u8; 4]"),
                field("window", "Window"),
            ]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Window".to_string(),
            kind: TypeKind::Struct(vec![
                field("0", "u16"),
                field("1", "Mode"),
                field("2", "Mode"),
            ]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Mode".to_string(),
            kind: TypeKind::Enum(
                ["Fast", "Slow"]
                    .into_iter()
                    .map(|name| EnumVariant {
                        name: name.to_string(),
                        ..Default::default()
                    })
                    .collect(),
            ),
            ..Default::default()
        });
        let service = create_test_backend_with_analyzer(analyzer).await;
        let backend = service.inner();
        let uri: Uri = "file:///test/config.ron".parse().unwrap();

        let modes = vec!["Fast", "Slow"];
        for (marked, expected) in [
            ("Config(version: (|, , ))", modes.clone()),
            ("Config(version: (, |, ))", vec!["0"]),
            ("Config(version: (, , |))", vec!["true", "false"]),
            ("Config(version: (Fa|, , ))", modes.clone()),
            ("Config(bytes: (1, |, , ))", vec!["0"]),
            ("Config(pairs: [(|, )])", vec!["\"\""]),
            ("Config(pairs: [(, |)])", modes.clone()),
            ("Config(pairs: [(\"a\", Fast), (|, )])", vec!["\"\""]),
            ("Config(window: Window(|, , ))", vec!["0"]),
            ("Config(window: Window(, |, ))", modes.clone()),
            ("Config(window: Window(, , |))", modes.clone()),
            // One empty position parses as the gap it is, but the comma in
            // front of it is no child of the tuple then.
            ("Config(version: (|, 2, true))", modes.clone()),
            ("Config(version: (Fast, |, true))", vec!["0"]),
            ("Config(window: Window(1, |, Slow))", modes.clone()),
            // The document the root's own snippet leaves, one value accepted.
            (
                "Config(\n    name: ,\n    version: (|, , ),\n    pairs: ,\n)",
                modes.clone(),
            ),
            // Positions filled in before the cursor move it along its line,
            // whatever else is on it.
            (
                "Config(name: \"é\", version: (, , ), pairs: [(, |)])",
                modes.clone(),
            ),
            (
                "Config(name: \"(, , )\", /* (, , ) */ version: (, , |))",
                vec!["true", "false"],
            ),
            // Nothing closed yet.
            ("Config(\n    version: (|, , ", modes.clone()),
            // The struct around such a tuple still names its fields.
            (
                "Config(version: (, , ), bytes: (, , , ), |)",
                vec!["name", "pairs", "window"],
            ),
        ] {
            let offset = marked.find('|').unwrap();
            let content = marked.replacen('|', "", 1);
            let position = ts_utils::byte_offset_to_position(
                &content,
                offset,
                content[..offset].matches('\n').count(),
            );
            backend
                .documents
                .write()
                .await
                .insert(uri.to_string(), Document::new(content));

            let completion = backend
                .completion(CompletionParams {
                    text_document_position: TextDocumentPositionParams {
                        text_document: TextDocumentIdentifier { uri: uri.clone() },
                        position,
                    },
                    work_done_progress_params: WorkDoneProgressParams::default(),
                    partial_result_params: PartialResultParams::default(),
                    context: None,
                })
                .await
                .unwrap();
            let Some(CompletionResponse::Array(items)) = completion else {
                panic!("completion in {marked:?} returned nothing");
            };
            let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
            assert_eq!(labels, expected, "completion in {marked:?}");
        }
    }

    /// Inside the parentheses of a tuple struct or a tuple variant go its
    /// values, in order. Their fields are named by their index, and those
    /// names used to be offered as field names: `Wrapper(|)` offered `0: `,
    /// which accepted turns a valid document into `Wrapper(0: )`, a syntax
    /// error.
    #[tokio::test]
    async fn test_completion_inside_a_tuple_struct_or_variant() {
        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };
        let mut analyzer = RustAnalyzer::with_root_type("Config");
        analyzer.add_type(TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![
                field("port", "Port"),
                field("shapes", "Vec<Shape>"),
                field("levels", "Vec<Level>"),
            ]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Level".to_string(),
            kind: TypeKind::Enum(vec![
                EnumVariant {
                    name: "Info".to_string(),
                    ..Default::default()
                },
                EnumVariant {
                    name: "Custom".to_string(),
                    fields: vec![field("verbosity", "u8")],
                    ..Default::default()
                },
                EnumVariant {
                    name: "Pair".to_string(),
                    fields: vec![field("0", "Mode"), field("1", "Mode")],
                    ..Default::default()
                },
            ]),
            rename_all: Some("snake_case".to_string()),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Port".to_string(),
            kind: TypeKind::Struct(vec![field("0", "u16")]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Mode".to_string(),
            kind: TypeKind::Enum(
                ["Fast", "Slow"]
                    .into_iter()
                    .map(|name| EnumVariant {
                        name: name.to_string(),
                        ..Default::default()
                    })
                    .collect(),
            ),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Shape".to_string(),
            kind: TypeKind::Enum(vec![
                EnumVariant {
                    name: "Pair".to_string(),
                    fields: vec![field("0", "Mode"), field("1", "Option<Mode>")],
                    ..Default::default()
                },
                EnumVariant {
                    name: "Named".to_string(),
                    fields: vec![field("0", "String")],
                    ..Default::default()
                },
                EnumVariant {
                    name: "Many".to_string(),
                    fields: vec![field("0", "Vec<Mode>")],
                    ..Default::default()
                },
                EnumVariant {
                    name: "Circle".to_string(),
                    fields: vec![field("radius", "f64")],
                    ..Default::default()
                },
                EnumVariant {
                    name: "Nested".to_string(),
                    fields: vec![field("0", "Level")],
                    ..Default::default()
                },
            ]),
            ..Default::default()
        });
        let service = create_test_backend_with_analyzer(analyzer).await;
        let backend = service.inner();
        let uri: Uri = "file:///test/config.ron".parse().unwrap();

        let modes = vec!["Fast", "Slow"];
        let none: Vec<&str> = Vec::new();
        for (marked, expected) in [
            ("Config(port: Port(|))", &vec!["0"]),
            ("Config(shapes: [Pair(|)])", &modes),
            ("Config(shapes: [Pair(Sl|)])", &modes),
            (
                "Config(shapes: [Pair(Fast, |)])",
                &vec!["Some(Fast)", "Some(Slow)", "None"],
            ),
            ("Config(shapes: [Pair(Fast, Some(|))])", &modes),
            ("Config(shapes: [Pair(Fast, None, |)])", &none),
            // The index names a different field in each variant: it is the
            // variant written that decides.
            ("Config(shapes: [Named(|)])", &vec!["\"\""]),
            ("Config(shapes: [Many([|])])", &modes),
            // A struct variant still takes its fields by name.
            ("Config(shapes: [Circle(|)])", &vec!["radius"]),
            // A variant serde spells in lowercase is one all the same.
            ("Config(levels: [custom(|)])", &vec!["verbosity"]),
            ("Config(levels: [pair(|)])", &modes),
            // On the name of a value with its parentheses already written in
            // a position, it is that position's type whose names are offered,
            // not the variant's own enum: this used to offer `Shape`'s
            // variants, taking the value under the cursor for the variant
            // whose fields were being completed.
            (
                "Config(shapes: [Nested(cus|tom(verbosity: 1))])",
                &vec!["info", "custom", "pair"],
            ),
            (
                "Config(shapes: [Nested(|pair(Fast, Slow))])",
                &vec!["info", "custom", "pair"],
            ),
            ("Config(levels: [pair(Fast, Sl|ow)])", &modes),
        ] {
            let offset = marked.find('|').unwrap();
            let content = marked.replacen('|', "", 1);
            backend
                .documents
                .write()
                .await
                .insert(uri.to_string(), Document::new(content));

            let completion = backend
                .completion(CompletionParams {
                    text_document_position: TextDocumentPositionParams {
                        text_document: TextDocumentIdentifier { uri: uri.clone() },
                        position: Position::new(0, offset as u32),
                    },
                    work_done_progress_params: WorkDoneProgressParams::default(),
                    partial_result_params: PartialResultParams::default(),
                    context: None,
                })
                .await
                .unwrap();
            let Some(CompletionResponse::Array(items)) = completion else {
                panic!("completion in {marked:?} returned nothing");
            };
            let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
            assert_eq!(&labels, expected, "completion in {marked:?}");
            assert!(
                items.iter().all(|item| !item
                    .insert_text
                    .as_deref()
                    .is_some_and(|text| text.starts_with(|c: char| c.is_ascii_digit())
                        && text.ends_with(": "))),
                "completion in {marked:?} offered a positional field name: {items:?}"
            );
        }
    }

    /// On the name of a value that already has its parentheses — a struct or
    /// a variant carrying data — completion offers what the field it is
    /// written for takes, and inserts only the name. It used to resolve the
    /// value's own type, find no field of that type to complete for, and offer
    /// every type in the workspace as a full snippet: an enum field never got
    /// its variants, and accepting anything added a second pair of parentheses.
    #[tokio::test]
    async fn test_completion_on_the_name_of_a_value_with_parentheses() {
        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };
        let mut analyzer = RustAnalyzer::with_root_type("Config");
        analyzer.add_type(TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![
                field("mode", "Mode"),
                field("server", "Server"),
                field("servers", "Vec<Server>"),
                field("backup", "Option<Server>"),
                field("by_name", "HashMap<String, Server>"),
            ]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Server".to_string(),
            kind: TypeKind::Struct(vec![field("port", "u16")]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Mode".to_string(),
            kind: TypeKind::Enum(vec![
                EnumVariant {
                    name: "Fast".to_string(),
                    ..Default::default()
                },
                EnumVariant {
                    name: "Custom".to_string(),
                    fields: vec![field("level", "u8")],
                    ..Default::default()
                },
            ]),
            ..Default::default()
        });
        let service = create_test_backend_with_analyzer(analyzer).await;
        let backend = service.inner();
        let uri: Uri = "file:///test/config.ron".parse().unwrap();

        let variants = vec!["Fast", "Custom"];
        let server = vec!["Server"];
        // The document, with `|` marking the cursor, and what completing there
        // offers.
        for (marked, expected) in [
            ("Config(mode: Cu|stom(level: 1))", &variants),
            ("Config(mode: |Custom(level: 1))", &variants),
            ("Config(mode: Custom|(level: 1))", &variants),
            ("Config(server: Ser|ver(port: 1))", &server),
            ("Config(server: Server|())", &server),
            ("Config(servers: [Ser|ver(port: 1)])", &server),
            ("Config(backup: Some(Ser|ver(port: 1)))", &server),
            ("Config(by_name: {\"a\": Ser|ver(port: 1)})", &server),
        ] {
            let offset = marked.find('|').unwrap();
            let content = marked.replacen('|', "", 1);
            backend
                .documents
                .write()
                .await
                .insert(uri.to_string(), Document::new(content));

            let completion = backend
                .completion(CompletionParams {
                    text_document_position: TextDocumentPositionParams {
                        text_document: TextDocumentIdentifier { uri: uri.clone() },
                        position: Position::new(0, offset as u32),
                    },
                    work_done_progress_params: WorkDoneProgressParams::default(),
                    partial_result_params: PartialResultParams::default(),
                    context: None,
                })
                .await
                .unwrap();
            let Some(CompletionResponse::Array(items)) = completion else {
                panic!("completion in {marked:?} returned nothing");
            };
            let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
            assert_eq!(&labels, expected, "completion in {marked:?}");
            for item in &items {
                assert_eq!(
                    item.insert_text.as_deref(),
                    Some(item.label.as_str()),
                    "completion in {marked:?} inserts more than the name"
                );
                assert_eq!(item.insert_text_format, None, "completion in {marked:?}");
            }
        }

        // Inside the parentheses the value's own fields are still what is
        // offered.
        backend.documents.write().await.insert(
            uri.to_string(),
            Document::new("Config(server: Server())".to_string()),
        );
        let completion = backend
            .completion(CompletionParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: Position::new(0, 22),
                },
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: PartialResultParams::default(),
                context: None,
            })
            .await
            .unwrap();
        let Some(CompletionResponse::Array(items)) = completion else {
            panic!("completion inside Server() returned nothing");
        };
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(labels, vec!["port"]);
    }

    /// Inside the parentheses of a `Duration` or `SystemTime` value — which
    /// `ron` reads as a struct of their own — what is offered is the fields
    /// still missing from it, not the whole value again, and hovering one of
    /// them describes it. Neither type is ever registered with the analyzer.
    #[tokio::test]
    async fn completes_and_hovers_the_fields_of_a_std_record_value() {
        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };
        let mut analyzer = RustAnalyzer::with_root_type("Config");
        analyzer.add_type(TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![
                field("timeout", "std::time::Duration"),
                field("grace", "Option<Duration>"),
                field("steps", "Vec<Duration>"),
                field("since", "SystemTime"),
            ]),
            ..Default::default()
        });
        let service = create_test_backend_with_analyzer(analyzer).await;
        let backend = service.inner();
        let uri: Uri = "file:///test/config.ron".parse().unwrap();
        let position_params = |marked: &str| {
            let offset = marked.find('|').unwrap();
            TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(0, offset as u32),
            }
        };

        for (marked, expected) in [
            ("Config(timeout: (|))", vec!["secs", "nanos"]),
            ("Config(timeout: ( | ))", vec!["secs", "nanos"]),
            ("Config(timeout: (secs: 1, |))", vec!["nanos"]),
            ("Config(timeout: Duration(|))", vec!["secs", "nanos"]),
            ("Config(grace: Some((nanos: 1, |)))", vec!["secs"]),
            ("Config(grace: Some(Duration(|)))", vec!["secs", "nanos"]),
            (
                "Config(steps: [(secs: 1, nanos: 0), (|)])",
                vec!["secs", "nanos"],
            ),
            (
                "Config(since: (|))",
                vec!["secs_since_epoch", "nanos_since_epoch"],
            ),
        ] {
            backend
                .documents
                .write()
                .await
                .insert(uri.to_string(), Document::new(marked.replacen('|', "", 1)));
            let completion = backend
                .completion(CompletionParams {
                    text_document_position: position_params(marked),
                    work_done_progress_params: WorkDoneProgressParams::default(),
                    partial_result_params: PartialResultParams::default(),
                    context: None,
                })
                .await
                .unwrap();
            let Some(CompletionResponse::Array(items)) = completion else {
                panic!("completion in {marked:?} returned nothing");
            };
            let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
            assert_eq!(labels, expected, "completion in {marked:?}");
        }

        let marked = "Config(timeout: (se|cs: 1, nanos: 0))";
        backend
            .documents
            .write()
            .await
            .insert(uri.to_string(), Document::new(marked.replacen('|', "", 1)));
        let hover = backend
            .hover(HoverParams {
                text_document_position_params: position_params(marked),
                work_done_progress_params: WorkDoneProgressParams::default(),
            })
            .await
            .unwrap()
            .expect("hovering a Duration's field should describe it");
        let HoverContents::Markup(markup) = hover.contents else {
            panic!("hover is markdown");
        };
        assert!(markup.value.contains("secs: u64"), "{}", markup.value);
    }

    /// A field written in the document is the field serde fills from it, for
    /// completion and hover as for the diagnostics: under its serde name or an
    /// alias, through a `flatten`, and never a `skip`ped one. Each used to be
    /// looked up by its own rule — the Rust name for hover, the serde name
    /// with nothing flattened or skipped for completion — so the value of a
    /// flattened field was offered every type in the workspace, a renamed or
    /// flattened field had no hover, and a skipped one was completed.
    #[tokio::test]
    async fn looks_a_written_field_up_the_way_serde_reads_it() {
        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };
        let mut analyzer = RustAnalyzer::with_root_type("Config");
        analyzer.add_type(TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    flatten: true,
                    ..field("common", "Common")
                },
                FieldInfo {
                    rename: Some("srv".to_string()),
                    docs: Some("The server.".to_string()),
                    ..field("server", "Limits")
                },
                FieldInfo {
                    skip: true,
                    ..field("hidden", "Mode")
                },
            ]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Common".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    aliases: vec!["lvl".to_string()],
                    docs: Some("How fast.".to_string()),
                    ..field("mode", "Mode")
                },
                field("limits", "Limits"),
            ]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Limits".to_string(),
            kind: TypeKind::Struct(vec![field("rps", "u32")]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Mode".to_string(),
            kind: TypeKind::Enum(vec![
                EnumVariant {
                    name: "Fast".to_string(),
                    ..Default::default()
                },
                EnumVariant {
                    name: "Slow".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        });
        let service = create_test_backend_with_analyzer(analyzer).await;
        let backend = service.inner();
        let uri: Uri = "file:///test/config.ron".parse().unwrap();
        let open = |marked: &str| {
            let offset = marked.find('|').unwrap();
            let content = marked.replacen('|', "", 1);
            let params = TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(0, offset as u32),
            };
            (content, params)
        };

        for (marked, expected) in [
            ("Config(mode: |)", vec!["Fast", "Slow"]),
            ("Config(lvl: |)", vec!["Fast", "Slow"]),
            ("Config(limits: (|))", vec!["rps"]),
            ("Config(srv: (|))", vec!["rps"]),
        ] {
            let (content, params) = open(marked);
            backend
                .documents
                .write()
                .await
                .insert(uri.to_string(), Document::new(content));
            let Some(CompletionResponse::Array(items)) = backend
                .completion(CompletionParams {
                    text_document_position: params,
                    work_done_progress_params: WorkDoneProgressParams::default(),
                    partial_result_params: PartialResultParams::default(),
                    context: None,
                })
                .await
                .unwrap()
            else {
                panic!("completion in {marked:?} returned nothing");
            };
            let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
            assert_eq!(labels, expected, "completion in {marked:?}");
        }

        // A skipped field is no field serde reads, so nothing it declares is
        // offered for its value: the fallback of every type is.
        let (content, params) = open("Config(hidden: |)");
        backend
            .documents
            .write()
            .await
            .insert(uri.to_string(), Document::new(content));
        let Some(CompletionResponse::Array(items)) = backend
            .completion(CompletionParams {
                text_document_position: params,
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: PartialResultParams::default(),
                context: None,
            })
            .await
            .unwrap()
        else {
            panic!("completion for a skipped field returned nothing");
        };
        assert!(items.iter().any(|i| i.label == "Config"), "{items:?}");

        for (marked, expected) in [
            ("Config(mo|de: Fast)", "How fast."),
            ("Config(l|vl: Fast)", "How fast."),
            ("Config(s|rv: (rps: 1))", "The server."),
            ("Config(limits: (r|ps: 1))", "rps: u32"),
            ("Config(mode: Fa|st)", "**Variant:** `Fast`"),
        ] {
            let (content, params) = open(marked);
            backend
                .documents
                .write()
                .await
                .insert(uri.to_string(), Document::new(content));
            let hover = backend
                .hover(HoverParams {
                    text_document_position_params: params,
                    work_done_progress_params: WorkDoneProgressParams::default(),
                })
                .await
                .unwrap()
                .unwrap_or_else(|| panic!("hover in {marked:?} returned nothing"));
            let HoverContents::Markup(markup) = hover.contents else {
                panic!("hover is markdown");
            };
            assert!(
                markup.value.contains(expected),
                "{marked:?}: {}",
                markup.value
            );
        }
    }

    /// An unnamed struct value written in a position — of a tuple variant, a
    /// tuple struct or a tuple — is a value of the type that position
    /// declares. With no field around it, it used to resolve to nothing, so
    /// the `Duration` of `Rate(5, (|))` was offered its whole value again
    /// instead of its fields; and with one, to the field's whole type, so the
    /// `(host: ..)` of a `Pair` written `(1, (|))` was offered `Pair`'s.
    #[tokio::test]
    async fn completes_and_hovers_an_unnamed_value_written_in_a_position() {
        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };
        let mut analyzer = RustAnalyzer::with_root_type("Config");
        analyzer.add_type(TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![
                field("rule", "Rule"),
                field("pair", "Pair"),
                field("pairs", "Option<Vec<(Inner, u8)>>"),
            ]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Rule".to_string(),
            kind: TypeKind::Enum(vec![
                EnumVariant {
                    name: "Rate".to_string(),
                    fields: vec![field("0", "u32"), field("1", "Duration")],
                    ..Default::default()
                },
                EnumVariant {
                    name: "Route".to_string(),
                    fields: vec![field("0", "Duration"), field("1", "Inner")],
                    ..Default::default()
                },
            ]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Pair".to_string(),
            kind: TypeKind::Struct(vec![field("0", "u8"), field("1", "Inner")]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Inner".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    docs: Some("Where to connect.".to_string()),
                    ..field("host", "String")
                },
                field("port", "u16"),
            ]),
            ..Default::default()
        });
        let service = create_test_backend_with_analyzer(analyzer).await;
        let backend = service.inner();
        let uri: Uri = "file:///test/config.ron".parse().unwrap();
        let position_params = |marked: &str| {
            let offset = marked.find('|').unwrap();
            TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(0, offset as u32),
            }
        };

        for (marked, expected) in [
            ("Config(rule: Rate(5, (|)))", vec!["secs", "nanos"]),
            ("Config(rule: Rate(5, (secs: 1, |)))", vec!["nanos"]),
            // The variant named in front decides whose second position it is.
            (
                "Config(rule: Route((secs: 1, nanos: 0), (|)))",
                vec!["host", "port"],
            ),
            ("Config(pair: Pair(1, (host: \"a\", |)))", vec!["port"]),
            ("Config(pair: (1, (|)))", vec!["host", "port"]),
            ("Config(pairs: Some([((port: 1, |), 2)]))", vec!["host"]),
        ] {
            backend
                .documents
                .write()
                .await
                .insert(uri.to_string(), Document::new(marked.replacen('|', "", 1)));
            let completion = backend
                .completion(CompletionParams {
                    text_document_position: position_params(marked),
                    work_done_progress_params: WorkDoneProgressParams::default(),
                    partial_result_params: PartialResultParams::default(),
                    context: None,
                })
                .await
                .unwrap();
            let Some(CompletionResponse::Array(items)) = completion else {
                panic!("completion in {marked:?} returned nothing");
            };
            let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
            assert_eq!(labels, expected, "completion in {marked:?}");
        }

        for (marked, expected) in [
            ("Config(rule: Rate(5, (se|cs: 1, nanos: 0)))", "secs: u64"),
            (
                "Config(pair: (1, (ho|st: \"a\", port: 1)))",
                "Where to connect.",
            ),
        ] {
            backend
                .documents
                .write()
                .await
                .insert(uri.to_string(), Document::new(marked.replacen('|', "", 1)));
            let hover = backend
                .hover(HoverParams {
                    text_document_position_params: position_params(marked),
                    work_done_progress_params: WorkDoneProgressParams::default(),
                })
                .await
                .unwrap()
                .unwrap_or_else(|| panic!("hover in {marked:?} returned nothing"));
            let HoverContents::Markup(markup) = hover.contents else {
                panic!("hover is markdown");
            };
            assert!(
                markup.value.contains(expected),
                "{marked:?}: {}",
                markup.value
            );
        }
    }

    /// Whole-document formatting lays out the tree the document already
    /// carries instead of parsing its text again, so what the editor is handed
    /// has to be exactly what parsing from scratch would have produced — over
    /// the whole document, including the comments and the `#![enable(...)]`
    /// header that only the tree knows the position of.
    #[tokio::test]
    async fn formatting_a_document_matches_formatting_its_text() {
        let service = create_test_backend_with_analyzer(RustAnalyzer::new()).await;
        let backend = service.inner();

        let uri: Uri = "file:///test/format.ron".parse().unwrap();
        let content = "#![enable(implicit_some)]\n// leading\nConfig(port:8080,hosts:[\"a\",\"b\"],\nnested:Inner(x:1),)\n";
        backend
            .documents
            .write()
            .await
            .insert(uri.to_string(), Document::new(content.to_string()));

        let edits = backend
            .formatting(DocumentFormattingParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                options: four_spaces(),
                work_done_progress_params: WorkDoneProgressParams::default(),
            })
            .await
            .unwrap()
            .expect("an unformatted document should produce an edit");

        assert_eq!(edits.len(), 1, "the whole document is replaced at once");
        assert_eq!(
            edits[0].new_text,
            format::format_ron(content),
            "the cached tree and a fresh parse must lay out identically"
        );
        assert_eq!(
            edits[0].range.start,
            Position::new(0, 0),
            "the edit replaces the document from its first character"
        );

        // An already-formatted document is left alone: the handler compares the
        // layout against the content it came from, not against a reparse.
        let formatted = edits[0].new_text.clone();
        backend
            .documents
            .write()
            .await
            .insert(uri.to_string(), Document::new(formatted));
        assert!(
            backend
                .formatting(DocumentFormattingParams {
                    text_document: TextDocumentIdentifier { uri },
                    options: four_spaces(),
                    work_done_progress_params: WorkDoneProgressParams::default(),
                })
                .await
                .unwrap()
                .is_none(),
            "formatting an already-formatted document should produce no edit"
        );
    }

    /// An already-formatted file almost always ends in a line break, which the
    /// layout doesn't write and the edit's range doesn't cover. Such a file is
    /// left alone too, rather than being handed a whole-document edit that
    /// changes nothing on every format-on-save.
    #[tokio::test]
    async fn formatting_a_formatted_document_ending_in_a_newline_is_a_no_op() {
        let service = create_test_backend_with_analyzer(RustAnalyzer::new()).await;
        let backend = service.inner();

        for (name, content) in [
            ("lf", "// leading\nConfig(\n    port: 8080,\n)\n"),
            ("crlf", "// leading\r\nConfig(\r\n    port: 8080,\r\n)\r\n"),
            ("trailing comment", "Config(\n    port: 8080,\n)\n// tail\n"),
        ] {
            let uri: Uri = format!("file:///test/{}.ron", name.replace(' ', "_"))
                .parse()
                .unwrap();
            backend
                .documents
                .write()
                .await
                .insert(uri.to_string(), Document::new(content.to_string()));

            let edits = backend
                .formatting(DocumentFormattingParams {
                    text_document: TextDocumentIdentifier { uri },
                    options: four_spaces(),
                    work_done_progress_params: WorkDoneProgressParams::default(),
                })
                .await
                .unwrap();
            assert_eq!(
                edits, None,
                "{name}: a formatted document should produce no edit"
            );
        }

        // A file that does need laying out still gets its edit, and the line
        // break it ends with stays outside the replaced range.
        let uri: Uri = "file:///test/unformatted.ron".parse().unwrap();
        let content = "Config(port: 8080)\n";
        backend
            .documents
            .write()
            .await
            .insert(uri.to_string(), Document::new(content.to_string()));
        let edits = backend
            .formatting(DocumentFormattingParams {
                text_document: TextDocumentIdentifier { uri },
                options: four_spaces(),
                work_done_progress_params: WorkDoneProgressParams::default(),
            })
            .await
            .unwrap()
            .expect("an unformatted document should produce an edit");
        assert_eq!(edits[0].new_text, "Config(\n    port: 8080,\n)");
        assert_eq!(
            edits[0].range,
            Range::new(Position::new(0, 0), Position::new(0, 18))
        );
    }

    /// A document the layout leaves alone — one that doesn't parse — gets no
    /// edit at all. The handler used to be handed the whole text back and
    /// compare it with the text up to the end of the last line, which never
    /// matched a file ending in a line break, so every format-on-save of a
    /// half-typed document appended another blank line to it.
    #[tokio::test]
    async fn formatting_an_unparseable_document_is_a_no_op() {
        let service = create_test_backend_with_analyzer(RustAnalyzer::new()).await;
        let backend = service.inner();

        for (name, content) in [
            ("syntax error", "Config(\n    name: \"x\" \"y\",\n)\n"),
            ("half typed", "Config(\n    port: 8080,\n    timeout: \n)\n"),
            ("comment only", "// nothing here yet\n"),
            ("crlf", "Config(\r\n    port: 80 80,\r\n)\r\n"),
        ] {
            let uri: Uri = format!("file:///test/{}.ron", name.replace(' ', "_"))
                .parse()
                .unwrap();
            backend
                .documents
                .write()
                .await
                .insert(uri.to_string(), Document::new(content.to_string()));

            let edits = backend
                .formatting(DocumentFormattingParams {
                    text_document: TextDocumentIdentifier { uri },
                    options: four_spaces(),
                    work_done_progress_params: WorkDoneProgressParams::default(),
                })
                .await
                .unwrap();
            assert_eq!(
                edits, None,
                "{name}: an unparseable document should produce no edit"
            );
        }
    }

    /// Both formatting requests indent the way the request's options ask. The
    /// handlers ignored them and always wrote four spaces, so a document kept
    /// in tabs or at two spaces was rewritten line by line on every format.
    #[tokio::test]
    async fn formatting_follows_the_requested_indentation() {
        let service = create_test_backend_with_analyzer(RustAnalyzer::new()).await;
        let backend = service.inner();

        let uri: Uri = "file:///test/indent.ron".parse().unwrap();
        let content = "Config(\n\tport: 1,\n\tinner: Inner(x: 1),\n)\n";
        backend
            .documents
            .write()
            .await
            .insert(uri.to_string(), Document::new(content.to_string()));

        let tabs = FormattingOptions {
            tab_size: 4,
            insert_spaces: false,
            ..Default::default()
        };
        let edits = backend
            .formatting(DocumentFormattingParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                options: tabs.clone(),
                work_done_progress_params: WorkDoneProgressParams::default(),
            })
            .await
            .unwrap()
            .expect("the nested value on one line should be laid out");
        assert_eq!(
            edits[0].new_text,
            "Config(\n\tport: 1,\n\tinner: Inner(\n\t\tx: 1,\n\t),\n)"
        );

        let two_spaces = FormattingOptions {
            tab_size: 2,
            insert_spaces: true,
            ..Default::default()
        };
        let edits = backend
            .range_formatting(DocumentRangeFormattingParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                range: Range::new(Position::new(2, 8), Position::new(2, 19)),
                options: two_spaces,
                work_done_progress_params: WorkDoneProgressParams::default(),
            })
            .await
            .unwrap()
            .expect("the selected value on one line should be laid out");
        assert_eq!(edits[0].new_text, "Inner(\n\t  x: 1,\n\t)");

        // A document already indented the way the client asks is left alone.
        let formatted = "Config(\n\tport: 1,\n)";
        backend
            .documents
            .write()
            .await
            .insert(uri.to_string(), Document::new(formatted.to_string()));
        assert!(
            backend
                .formatting(DocumentFormattingParams {
                    text_document: TextDocumentIdentifier { uri },
                    options: tabs,
                    work_done_progress_params: WorkDoneProgressParams::default(),
                })
                .await
                .unwrap()
                .is_none()
        );
    }

    /// A cursor on the first character of a word — where an editor puts it
    /// after a double-click or a jump to the start of the word — names that
    /// word, not the indentation or separator before it.
    #[test]
    fn test_get_word_at_position_on_first_character() {
        let content = "    length: Some(Detailed),";
        for (column, expected) in [(4, "length"), (12, "Some"), (17, "Detailed")] {
            assert_eq!(
                get_word_at_position(content, Position::new(0, column)),
                Some(expected),
                "column {column}"
            );
        }
        // Between two separators there is no word to find.
        assert_eq!(get_word_at_position(content, Position::new(0, 2)), None);
        // Nor is a number one, or anything past the end of the line.
        assert_eq!(get_word_at_position("port: 80", Position::new(0, 7)), None);
        assert_eq!(get_word_at_position("port", Position::new(0, 5)), None);
    }

    #[test]
    fn test_get_word_at_position_with_multibyte_line() {
        // A multibyte character before the cursor must not cause a mid-codepoint
        // slice. Columns are char offsets: c(0) a(1) f(2) é(3) :(4) ' '(5) x(6).
        // `é` is two UTF-8 bytes, so a cursor just past it (col 4) used to index
        // the byte string at a non-char boundary and panic.
        let content = "café: x";
        let word = get_word_at_position(content, Position::new(0, 4));
        assert_eq!(word, Some("café"));

        // Cursor just after the trailing identifier resolves to it, unaffected
        // by the multibyte char earlier on the line.
        let word = get_word_at_position(content, Position::new(0, 7));
        assert_eq!(word, Some("x"));
    }

    #[test]
    fn test_incremental_change_mid_document() {
        let mut doc = Document::new("User(\n    id: 1,\n    name: \"Bob\",\n)".to_string());

        // Replace "Bob" with "Alice" (inside the quotes on line 2)
        doc.apply_change(TextDocumentContentChangeEvent {
            range: Some(Range::new(Position::new(2, 11), Position::new(2, 14))),
            range_length: None,
            text: "Alice".to_string(),
        });

        assert_eq!(doc.content, "User(\n    id: 1,\n    name: \"Alice\",\n)");

        // The reused tree must still answer queries correctly
        let tree = &doc.tree;
        let field =
            tree_sitter_parser::get_field_at_position(tree, &doc.content, Position::new(2, 6));
        assert_eq!(field, Some("name".to_string()));
        let fields =
            tree_sitter_parser::extract_fields_from_ron(tree, &doc.content, Position::new(0, 0));
        assert!(fields.contains("id"));
        assert!(fields.contains("name"));
    }

    /// Incoming change ranges are columns in UTF-16 code units. Treating them
    /// as characters put the edit one column off for every surrogate pair
    /// earlier on the line, which silently garbles the document the server
    /// holds — and so everything it answers from then on.
    #[test]
    fn test_incremental_change_after_surrogate_pair() {
        let mut doc = Document::new("User(name: \"🚀\", id: 1)".to_string());

        // Replace the `1` with `2`. `🚀` is two UTF-16 code units, so the LSP
        // column of the `1` is two past its character index.
        let column = "User(name: \"🚀\", id: ".encode_utf16().count() as u32;
        doc.apply_change(TextDocumentContentChangeEvent {
            range: Some(Range::new(
                Position::new(0, column),
                Position::new(0, column + 1),
            )),
            range_length: None,
            text: "2".to_string(),
        });

        assert_eq!(doc.content, "User(name: \"🚀\", id: 2)");

        // The reused tree must still agree with the content.
        let tree = &doc.tree;
        let fields =
            tree_sitter_parser::extract_fields_from_ron(tree, &doc.content, Position::new(0, 0));
        assert!(fields.contains("name"), "got {fields:?}");
        assert!(fields.contains("id"), "got {fields:?}");
        assert_eq!(
            tree_sitter_parser::get_field_at_position(tree, &doc.content, Position::new(0, column)),
            Some("id".to_string())
        );
    }

    /// `get_word_at_position` is handed a UTF-16 column too. Enough surrogate
    /// pairs earlier on the line and a column read as characters doesn't just
    /// slip within the word, it lands in the next one.
    #[test]
    fn test_word_at_position_after_surrogate_pair() {
        let content = "Config(name: \"🚀🚀🚀🚀\", host: \"a\", port: 80)";
        let prefix = "Config(name: \"🚀🚀🚀🚀\", ho";
        let column = prefix.encode_utf16().count() as u32;
        assert_eq!(
            get_word_at_position(content, Position::new(0, column)),
            Some("host")
        );
    }

    #[test]
    fn test_incremental_change_insertion_and_full_replace() {
        let mut doc = Document::new("User(id: 1)".to_string());

        // Insert a new field before the closing paren
        doc.apply_change(TextDocumentContentChangeEvent {
            range: Some(Range::new(Position::new(0, 10), Position::new(0, 10))),
            range_length: None,
            text: ", name: \"X\"".to_string(),
        });
        assert_eq!(doc.content, "User(id: 1, name: \"X\")");
        let tree = &doc.tree;
        let fields =
            tree_sitter_parser::extract_fields_from_ron(tree, &doc.content, Position::new(0, 0));
        assert!(fields.contains("name"));

        // A change without a range replaces the whole document
        doc.apply_change(TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: "Post(title: \"hi\")".to_string(),
        });
        assert_eq!(doc.content, "Post(title: \"hi\")");
        let tree = &doc.tree;
        let fields =
            tree_sitter_parser::extract_fields_from_ron(tree, &doc.content, Position::new(0, 0));
        assert_eq!(fields, std::collections::HashSet::from(["title"]));
    }

    /// A change range whose end precedes its start is malformed, but the server
    /// has to survive one: splicing the document with a backwards range panics,
    /// and a panic in a notification handler tears down the whole server
    /// process along with every other document the editor has open.
    #[test]
    fn test_incremental_change_with_reversed_range() {
        let mut doc = Document::new("User(\n    id: 1,\n    name: \"Bob\",\n)".to_string());

        // The same edit as `test_incremental_change_mid_document`, with the two
        // ends of the range handed over the wrong way round.
        doc.apply_change(TextDocumentContentChangeEvent {
            range: Some(Range::new(Position::new(2, 14), Position::new(2, 11))),
            range_length: None,
            text: "Alice".to_string(),
        });

        assert_eq!(doc.content, "User(\n    id: 1,\n    name: \"Alice\",\n)");

        // ...and the reused tree has to agree with it, not just the content.
        let tree = &doc.tree;
        assert_eq!(
            tree.root_node().to_sexp(),
            ts_utils::parse(&doc.content).root_node().to_sexp()
        );
    }

    /// tree-sitter parses raw strings from masked text, and an edit can change
    /// that masking far from where it lands: here, opening a string at the start
    /// turns a later raw string into ordinary string contents. Reusing the old
    /// tree would keep the raw string's node, which no longer exists.
    #[test]
    fn test_incremental_change_around_raw_strings() {
        let mut doc = Document::new("User(a: 1, b: r\"x\")".to_string());
        let edits = [
            // Open a string before the raw string: everything after is in it.
            (Position::new(0, 8), Position::new(0, 9), "\""),
            // Close it again.
            (Position::new(0, 8), Position::new(0, 9), "1"),
            // Drop the `r`: no longer a raw string.
            (Position::new(0, 14), Position::new(0, 15), ""),
            // Put it back.
            (Position::new(0, 14), Position::new(0, 14), "r"),
        ];
        for (start, end, text) in edits {
            doc.apply_change(TextDocumentContentChangeEvent {
                range: Some(Range::new(start, end)),
                range_length: None,
                text: text.to_string(),
            });
            assert_eq!(
                doc.tree.root_node().to_sexp(),
                ts_utils::parse(&doc.content).root_node().to_sexp(),
                "after editing to {:?}",
                doc.content
            );
        }
        assert_eq!(doc.content, "User(a: 1, b: r\"x\")");
    }

    /// Same for a reversed range spanning lines, which is the case that reaches
    /// the multi-line branch of the splice.
    #[test]
    fn test_incremental_change_with_reversed_multiline_range() {
        let mut doc = Document::new("User(\n    id: 1,\n    name: \"Bob\",\n)".to_string());

        doc.apply_change(TextDocumentContentChangeEvent {
            range: Some(Range::new(Position::new(2, 4), Position::new(1, 4))),
            range_length: None,
            text: "age: 3,\n    ".to_string(),
        });

        assert_eq!(doc.content, "User(\n    age: 3,\n    name: \"Bob\",\n)");
        let tree = &doc.tree;
        assert_eq!(
            tree.root_node().to_sexp(),
            ts_utils::parse(&doc.content).root_node().to_sexp()
        );
    }

    /// `textDocument/rangeFormatting` over a reversed selection used to compute
    /// `end_line - start_line`, which underflows and panics. Formatting a
    /// backwards range has to give the same answer as formatting the ordered
    /// one.
    #[tokio::test]
    async fn test_range_formatting_with_reversed_range() {
        let service = create_test_backend_with_analyzer(RustAnalyzer::new()).await;
        let backend = service.inner();
        let url = "file:///test.ron".parse::<Uri>().unwrap();
        let content = "User(\n   id:1,\n   name:\"Bob\",\n)";

        backend
            .did_open(DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: url.clone(),
                    language_id: "ron".to_string(),
                    version: 1,
                    text: content.to_string(),
                },
            })
            .await;

        let format = async |range| {
            backend
                .range_formatting(DocumentRangeFormattingParams {
                    text_document: TextDocumentIdentifier { uri: url.clone() },
                    range,
                    options: four_spaces(),
                    work_done_progress_params: Default::default(),
                })
                .await
                .expect("range formatting must not fail")
        };

        let forwards = format(Range::new(Position::new(0, 0), Position::new(3, 1))).await;
        let backwards = format(Range::new(Position::new(3, 1), Position::new(0, 0))).await;

        assert!(
            forwards.is_some(),
            "the fixture should have something to reformat"
        );
        assert_eq!(forwards, backwards);
    }

    /// Range formatting lays out exactly the selected text: a selection that
    /// starts and ends mid-line, past a multibyte character, is cut at the
    /// UTF-16 columns the editor sent and the edit covers only that span.
    #[tokio::test]
    async fn test_range_formatting_formats_only_the_selection() {
        let service = create_test_backend_with_analyzer(RustAnalyzer::new()).await;
        let backend = service.inner();
        let url = "file:///test.ron".parse::<Uri>().unwrap();
        let content = "Post(\n    title: \"é\", author: User(id:1,\nname:\"Bob\"), likes: 2,\n)";

        backend
            .did_open(DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: url.clone(),
                    language_id: "ron".to_string(),
                    version: 1,
                    text: content.to_string(),
                },
            })
            .await;

        // `User(id:1,\nname:"Bob")`: from column 24 on line 1 to column 11 on line 2.
        let range = Range::new(Position::new(1, 24), Position::new(2, 11));
        let edits = backend
            .range_formatting(DocumentRangeFormattingParams {
                text_document: TextDocumentIdentifier { uri: url },
                range,
                options: four_spaces(),
                work_done_progress_params: Default::default(),
            })
            .await
            .unwrap()
            .expect("the selected value should be reformatted");

        // The selection starts on a line indented by four spaces, so its lines
        // after the first are too: `)` closes under `title`, where the line
        // that opened it starts.
        assert_eq!(
            edits,
            vec![TextEdit {
                range,
                new_text: "User(\n        id: 1,\n        name: \"Bob\",\n    )".to_string(),
            }]
        );
    }

    /// A selection of whole lines ends at column 0 of the line after it, and a
    /// select-all in a file with a trailing newline ends on the empty line
    /// after that newline. Both are formatted, and the whitespace around the
    /// selected value is kept: the line break it ends with, so the next line
    /// isn't pulled up onto the value's last one, and the indentation of the
    /// line it starts on.
    #[tokio::test]
    async fn test_range_formatting_whole_lines_keeps_surrounding_whitespace() {
        let service = create_test_backend_with_analyzer(RustAnalyzer::new()).await;
        let backend = service.inner();
        let url = "file:///test.ron".parse::<Uri>().unwrap();
        let content = "User(\nid:1,\nname:\"Bob\",\n)\n";

        backend
            .did_open(DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: url.clone(),
                    language_id: "ron".to_string(),
                    version: 1,
                    text: content.to_string(),
                },
            })
            .await;

        let format = async |range| {
            backend
                .range_formatting(DocumentRangeFormattingParams {
                    text_document: TextDocumentIdentifier { uri: url.clone() },
                    range,
                    options: four_spaces(),
                    work_done_progress_params: Default::default(),
                })
                .await
                .unwrap()
        };

        // Select-all: from the start to the empty line after the final newline.
        let all = Range::new(Position::new(0, 0), Position::new(4, 0));
        assert_eq!(
            format(all).await,
            Some(vec![TextEdit {
                range: all,
                new_text: "User(\n    id: 1,\n    name: \"Bob\",\n)\n".to_string(),
            }])
        );

        // Nothing exists past that line.
        assert_eq!(
            format(Range::new(Position::new(0, 0), Position::new(5, 0))).await,
            None
        );

        backend
            .did_change(DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier {
                    uri: url.clone(),
                    version: 2,
                },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: "Post(\n    tags:\n    [\"a\",\n\"b\"]\n)\n".to_string(),
                }],
            })
            .await;

        // Lines 2 and 3 whole: the indented list, up to column 0 of line 4.
        let lines = Range::new(Position::new(2, 0), Position::new(4, 0));
        assert_eq!(
            format(lines).await,
            Some(vec![TextEdit {
                range: lines,
                new_text: "    [\n        \"a\",\n        \"b\",\n    ]\n".to_string(),
            }])
        );
    }

    /// A selection that is only part of a value — a few of a struct's field
    /// lines, a single field, a few array elements — doesn't parse on its own,
    /// and used to be left as it was. It is widened to the smallest container
    /// around it, which is laid out at the depth it sits at; a document that
    /// doesn't parse has no such container to widen to and is left alone.
    #[tokio::test]
    async fn test_range_formatting_widens_a_partial_selection() {
        let service = create_test_backend_with_analyzer(RustAnalyzer::new()).await;
        let backend = service.inner();
        let url = "file:///test.ron".parse::<Uri>().unwrap();
        let content = "Post(\n    author: User(\n      id:1,\n            name:\"Bob\",\n    ),\n    tags: [\"a\",   \"b\"],\n)\n";

        let open = async |text: &str| {
            backend
                .did_open(DidOpenTextDocumentParams {
                    text_document: TextDocumentItem {
                        uri: url.clone(),
                        language_id: "ron".to_string(),
                        version: 1,
                        text: text.to_string(),
                    },
                })
                .await
        };
        let format = async |range| {
            backend
                .range_formatting(DocumentRangeFormattingParams {
                    text_document: TextDocumentIdentifier { uri: url.clone() },
                    range,
                    options: four_spaces(),
                    work_done_progress_params: Default::default(),
                })
                .await
                .unwrap()
        };
        open(content).await;

        // `User(...)`, from its name to its closing paren, at one level deep.
        let user = vec![TextEdit {
            range: Range::new(Position::new(1, 12), Position::new(4, 5)),
            new_text: "User(\n        id: 1,\n        name: \"Bob\",\n    )".to_string(),
        }];
        // Its two field lines, whole.
        assert_eq!(
            format(Range::new(Position::new(2, 0), Position::new(4, 0))).await,
            Some(user.clone())
        );
        // One field, from its name to the end of its value.
        assert_eq!(
            format(Range::new(Position::new(3, 12), Position::new(3, 22))).await,
            Some(user)
        );

        // The array's two elements, without its brackets.
        assert_eq!(
            format(Range::new(Position::new(5, 11), Position::new(5, 21))).await,
            Some(vec![TextEdit {
                range: Range::new(Position::new(5, 10), Position::new(5, 22)),
                new_text: "[\n        \"a\",\n        \"b\",\n    ]".to_string(),
            }])
        );

        // An unclosed paren further down leaves nothing to widen to.
        open(&content.replace("tags: [\"a\",   \"b\"],", "extra: (")).await;
        assert_eq!(
            format(Range::new(Position::new(2, 0), Position::new(4, 0))).await,
            None
        );
    }

    /// A field's name, a struct's name and a piece of a word each parse as a
    /// value on their own, which used to be taken to mean the selection was
    /// one: it was laid out as itself and nothing happened. Each is only part
    /// of the value around it, so it is widened like any other partial
    /// selection. A selection that really is one whole value is still laid
    /// out on its own.
    #[tokio::test]
    async fn test_range_formatting_widens_a_name_or_part_of_a_word() {
        let service = create_test_backend_with_analyzer(RustAnalyzer::new()).await;
        let backend = service.inner();
        let url = "file:///test.ron".parse::<Uri>().unwrap();
        let content = "Post(\n    author: User(\n      id:1,\n            name:\"Bob\",\n    ),\n    tags: [\"a\",   \"b\"],\n    level: Warn,\n)\n";
        backend
            .did_open(DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: url.clone(),
                    language_id: "ron".to_string(),
                    version: 1,
                    text: content.to_string(),
                },
            })
            .await;
        let format = async |range| {
            backend
                .range_formatting(DocumentRangeFormattingParams {
                    text_document: TextDocumentIdentifier { uri: url.clone() },
                    range,
                    options: four_spaces(),
                    work_done_progress_params: Default::default(),
                })
                .await
                .unwrap()
        };

        let user = Some(vec![TextEdit {
            range: Range::new(Position::new(1, 12), Position::new(4, 5)),
            new_text: "User(\n        id: 1,\n        name: \"Bob\",\n    )".to_string(),
        }]);
        // The `start..end` columns of `line`.
        let on =
            |line, start, end| Range::new(Position::new(line, start), Position::new(line, end));
        for (what, range) in [
            ("a field name", on(3, 12, 16)),
            ("part of a field name", on(3, 12, 15)),
            ("a struct name", on(1, 12, 16)),
        ] {
            assert_eq!(format(range).await, user, "{what}");
        }

        // A whole value is formatted as it is, and these are formatted already.
        for (what, range) in [
            ("a string element", on(5, 11, 14)),
            ("a bare variant", on(6, 11, 15)),
        ] {
            assert_eq!(format(range).await, None, "{what}");
        }
    }

    #[test]
    fn test_field_name_node_at() {
        let doc = Document::new("User(\n    id: 1,\n    name: \"Bob\",\n)".to_string());
        let tree = &doc.tree;

        // On the field name
        let node = field_name_node_at(tree, &doc.content, Position::new(2, 5)).unwrap();
        assert_eq!(ts_utils::node_text(&node, &doc.content), Some("name"));

        // On the field value — not renameable
        assert!(field_name_node_at(tree, &doc.content, Position::new(2, 12)).is_none());
    }

    #[tokio::test]
    async fn test_rename_scoped_to_owning_type() {
        // Two types both have a field named "name"; renaming the inner one
        // must not touch the outer one
        let mut analyzer = RustAnalyzer::with_root_type("crate::Post");
        analyzer.add_type(TypeInfo {
            name: "crate::Post".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "name".to_string(),
                    type_name: "String".to_string(),
                    ..Default::default()
                },
                FieldInfo {
                    name: "author".to_string(),
                    type_name: "User".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "crate::User".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "name".to_string(),
                type_name: "String".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        });
        let service = create_test_backend_with_analyzer(analyzer).await;
        let backend = service.inner();

        let content =
            "Post(\n    name: \"post\",\n    author: User(\n        name: \"bob\",\n    ),\n)";
        let uri = "file:///test.ron";
        backend
            .documents
            .write()
            .await
            .insert(uri.to_string(), Document::new(content.to_string()));

        // Rename the User.name field (line 3)
        let result = backend
            .rename(RenameParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier {
                        uri: uri.parse::<Uri>().unwrap(),
                    },
                    position: Position::new(3, 9),
                },
                new_name: "username".to_string(),
                work_done_progress_params: Default::default(),
            })
            .await
            .unwrap();

        let edit = result.expect("rename should produce an edit");
        let changes = edit.changes.unwrap();
        let edits = &changes[&uri.parse::<Uri>().unwrap()];
        assert_eq!(
            edits.len(),
            1,
            "Only the User.name occurrence should be renamed: {:?}",
            edits
        );
        assert_eq!(edits[0].range.start.line, 3);
        assert_eq!(edits[0].new_text, "username");
    }

    /// A struct written as a map key is a value of the map's key type. The key
    /// was taken for one of the map's values, so renaming a field of a named
    /// key left the same field of an unnamed key alone, and renaming a field
    /// of an unnamed key renamed the map values' field of that name instead.
    #[tokio::test]
    async fn test_rename_in_a_struct_written_as_a_map_key() {
        let mut analyzer = RustAnalyzer::with_root_type("crate::Config");
        for (name, field, type_name) in [
            ("crate::Config", "by_key", "HashMap<Key, Val>"),
            ("crate::Key", "a", "u8"),
            ("crate::Val", "a", "u8"),
        ] {
            analyzer.add_type(TypeInfo {
                name: name.to_string(),
                kind: TypeKind::Struct(vec![FieldInfo {
                    name: field.to_string(),
                    type_name: type_name.to_string(),
                    ..Default::default()
                }]),
                ..Default::default()
            });
        }
        let service = create_test_backend_with_analyzer(analyzer).await;
        let backend = service.inner();

        // Keys on line 1, values on line 2.
        let content =
            "Config(by_key: {\n    Key(a: 1): (a: 1), (a: 2): Val(a: 2),\n    (a: 3): (a: 3),\n})";
        let uri = "file:///test.ron".parse::<Uri>().unwrap();
        backend
            .documents
            .write()
            .await
            .insert(uri.to_string(), Document::new(content.to_string()));
        let renamed = |line: u32, character: u32| {
            let uri = uri.clone();
            async move {
                let edit = backend
                    .rename(RenameParams {
                        text_document_position: TextDocumentPositionParams {
                            text_document: TextDocumentIdentifier { uri: uri.clone() },
                            position: Position::new(line, character),
                        },
                        new_name: "b".to_string(),
                        work_done_progress_params: Default::default(),
                    })
                    .await
                    .unwrap()
                    .expect("rename should produce an edit");
                let mut at: Vec<_> = edit.changes.unwrap()[&uri]
                    .iter()
                    .map(|edit| (edit.range.start.line, edit.range.start.character))
                    .collect();
                at.sort();
                at
            }
        };

        let keys = vec![(1, 8), (1, 24), (2, 5)];
        let values = vec![(1, 16), (1, 35), (2, 13)];
        // From a named key, from an unnamed one, and from an unnamed value.
        assert_eq!(renamed(1, 8).await, keys);
        assert_eq!(renamed(1, 24).await, keys);
        assert_eq!(renamed(2, 13).await, values);
    }

    /// A tuple held by a `Some(..)` is written straight in its parentheses
    /// (`unwrap_variant_newtypes`), and the `Some(..)` is then no struct value
    /// of its own. Rename's walk took it for one, resolved it to no type, and
    /// with no owner for the fields inside it renamed the `host` of the `Db`
    /// along with the `Server`'s it was asked for.
    #[tokio::test]
    async fn test_rename_in_a_tuple_written_in_some() {
        let mut analyzer = RustAnalyzer::with_root_type("crate::Config");
        for (name, field, type_name) in [
            ("crate::Config", "pair", "Option<(Server, Db)>"),
            ("crate::Server", "host", "String"),
            ("crate::Db", "host", "String"),
        ] {
            analyzer.add_type(TypeInfo {
                name: name.to_string(),
                kind: TypeKind::Struct(vec![FieldInfo {
                    name: field.to_string(),
                    type_name: type_name.to_string(),
                    ..Default::default()
                }]),
                ..Default::default()
            });
        }
        let service = create_test_backend_with_analyzer(analyzer).await;
        let backend = service.inner();

        let content = "Config(pair: Some((host: \"a\"), (host: \"b\")))";
        let uri = "file:///test.ron".parse::<Uri>().unwrap();
        backend
            .documents
            .write()
            .await
            .insert(uri.to_string(), Document::new(content.to_string()));
        let renamed = |character: u32| {
            let uri = uri.clone();
            async move {
                let edit = backend
                    .rename(RenameParams {
                        text_document_position: TextDocumentPositionParams {
                            text_document: TextDocumentIdentifier { uri: uri.clone() },
                            position: Position::new(0, character),
                        },
                        new_name: "addr".to_string(),
                        work_done_progress_params: Default::default(),
                    })
                    .await
                    .unwrap()
                    .expect("rename should produce an edit");
                edit.changes.unwrap()[&uri]
                    .iter()
                    .map(|edit| edit.range.start.character)
                    .collect::<Vec<_>>()
            }
        };

        assert_eq!(renamed(20).await, vec![19]);
        assert_eq!(renamed(33).await, vec![32]);
    }

    /// A root newtype or tuple struct is written as values that belong to no
    /// field, so the struct values among them were each taken for the root
    /// value itself. No field resolved to an owner there, and renaming a
    /// `host` renamed every `host` in the document, whichever struct it
    /// belongs to.
    #[tokio::test]
    async fn test_rename_in_a_root_newtype_or_tuple_struct() {
        let renamed = |root: &'static str, content: &'static str, at: Position| async move {
            let mut analyzer = RustAnalyzer::with_root_type(root);
            let types: [(&str, &[(&str, &str)]); 5] = [
                ("crate::Server", &[("host", "String")]),
                ("crate::Db", &[("host", "String")]),
                ("crate::Entry", &[("server", "Server"), ("db", "Db")]),
                ("crate::Entries", &[("0", "Vec<Entry>")]),
                ("crate::Named", &[("0", "String"), ("1", "Entry")]),
            ];
            for (name, fields) in types {
                analyzer.add_type(TypeInfo {
                    name: name.to_string(),
                    kind: TypeKind::Struct(
                        fields
                            .iter()
                            .map(|(name, type_name)| FieldInfo {
                                name: name.to_string(),
                                type_name: type_name.to_string(),
                                ..Default::default()
                            })
                            .collect(),
                    ),
                    ..Default::default()
                });
            }
            let service = create_test_backend_with_analyzer(analyzer).await;
            let backend = service.inner();
            let uri = "file:///test.ron".parse::<Uri>().unwrap();
            backend
                .documents
                .write()
                .await
                .insert(uri.to_string(), Document::new(content.to_string()));
            let edit = backend
                .rename(RenameParams {
                    text_document_position: TextDocumentPositionParams {
                        text_document: TextDocumentIdentifier { uri: uri.clone() },
                        position: at,
                    },
                    new_name: "addr".to_string(),
                    work_done_progress_params: Default::default(),
                })
                .await
                .unwrap()
                .expect("rename should produce an edit");
            let mut ranges: Vec<_> = edit.changes.unwrap()[&uri]
                .iter()
                .map(|edit| edit.range)
                .collect();
            ranges.sort_by_key(|range| (range.start.line, range.start.character));
            ranges
        };
        let range =
            |line, start, end| Range::new(Position::new(line, start), Position::new(line, end));

        // Every server's `host`, and no db's: the cursor on the first line,
        // where the copy's prefix moves the columns, and on the next.
        let entries = "// servers\n[(server: (host: \"a\"), db: (host: \"b\")),\n (server: (host: \"c\"), db: (host: \"d\"))]";
        let servers = vec![range(1, 11, 15), range(2, 11, 15)];
        assert_eq!(
            renamed("Entries", entries, Position::new(1, 12)).await,
            servers
        );
        assert_eq!(
            renamed("Entries", entries, Position::new(2, 12)).await,
            servers
        );
        // And every db's from a db's.
        assert_eq!(
            renamed("Entries", entries, Position::new(1, 29)).await,
            vec![range(1, 28, 32), range(2, 28, 32)]
        );

        let named = "(\"x\", (server: (host: \"a\"), db: (host: \"b\")))";
        assert_eq!(
            renamed("Named", named, Position::new(0, 17)).await,
            vec![range(0, 16, 20)]
        );
    }

    /// A self-nesting type, for the rename tests that care about how the cost
    /// of a rename grows with the document.
    fn self_nesting_analyzer() -> RustAnalyzer {
        let mut analyzer = RustAnalyzer::with_root_type("crate::Server");
        analyzer.add_type(TypeInfo {
            name: "crate::Server".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "host".to_string(),
                    type_name: "String".to_string(),
                    ..Default::default()
                },
                FieldInfo {
                    name: "inner".to_string(),
                    type_name: "Server".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        });
        analyzer
    }

    /// Renaming has to know which type owns each field spelled the way the one
    /// under the cursor is. Resolving that from each candidate's position
    /// re-walks the nesting path to the root and re-resolves every step of it
    /// once per candidate, so the work grew with the square of the document:
    /// renaming one field in a 19 KB document nested 800 values deep took 79
    /// seconds in a release build, and the editor that asked for it waits that
    /// long for an answer. Resolving each struct value's type once, on a single
    /// walk down the document, is linear.
    ///
    /// The bound below is deliberately loose. What it is testing is the
    /// complexity class, not the constant: the walk answers this in a few
    /// milliseconds, while re-resolving per candidate took 48 seconds at this
    /// depth in the unoptimized build the tests run in.
    #[tokio::test]
    async fn test_rename_cost_does_not_grow_with_the_square_of_the_document() {
        let service = create_test_backend_with_analyzer(self_nesting_analyzer()).await;
        let backend = service.inner();

        let depth = 400;
        let content = format!(
            "{}Server(host: \"innermost\"){}",
            "Server(host: \"x\", inner: ".repeat(depth),
            ")".repeat(depth)
        );
        let uri = "file:///deep.ron";
        backend
            .documents
            .write()
            .await
            .insert(uri.to_string(), Document::new(content));

        let started = std::time::Instant::now();
        let result = backend
            .rename(RenameParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier {
                        uri: uri.parse::<Uri>().unwrap(),
                    },
                    // the outermost `host`
                    position: Position::new(0, 7),
                },
                new_name: "hostname".to_string(),
                work_done_progress_params: Default::default(),
            })
            .await
            .unwrap();
        let elapsed = started.elapsed();

        let changes = result
            .expect("rename should produce edits")
            .changes
            .unwrap();
        let edits = &changes[&uri.parse::<Uri>().unwrap()];
        assert_eq!(
            edits.len(),
            depth + 1,
            "every nested Server owns a 'host', so all of them are renamed"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "renaming in a {depth}-deep document took {elapsed:?}"
        );
    }

    /// Hover, go-to-definition, completion and rename all resolve what type a
    /// value has by collecting the struct values it is nested in, which was a
    /// `Node::parent` walk from the cursor out to the root of the document.
    /// Tree-sitter stores no parent pointers — it answers `parent` by
    /// descending from the root again — so that walk cost the square of the
    /// depth, and so did the walk down the document that rename resolves
    /// owners on, which asked each value's own ancestry what field it belonged
    /// to. In a release build a single hover inside a 15 KB document nested
    /// 1000 values deep took 400 ms, 60 KB and 4000 deep took 5.4 s, and
    /// 120 KB and 8000 deep took 21 s — with the editor blocked on the answer
    /// and nothing bounding the wait.
    ///
    /// The bounds below are deliberately loose. What they test is the
    /// complexity class, not the constant: one descent answers all of these in
    /// well under a tenth of a second, while the walk out took 24 seconds per
    /// request at this depth in the unoptimized build the tests run in.
    #[tokio::test]
    async fn test_position_resolution_does_not_grow_with_the_square_of_the_document() {
        let service = create_test_backend_with_analyzer(self_nesting_analyzer()).await;
        let backend = service.inner();

        let depth = 4000;
        let level = "Server(host: \"x\", inner: ";
        let content = format!(
            "{}Server(host: \"innermost\"){}",
            level.repeat(depth),
            ")".repeat(depth)
        );
        let uri = "file:///deep.ron";
        backend
            .documents
            .write()
            .await
            .insert(uri.to_string(), Document::new(content));

        // Inside the `host` of the innermost value, which is as far from the
        // root as the document goes.
        let position = Position::new(0, (level.len() * depth + "Server(h".len()) as u32);
        let text_document_position = TextDocumentPositionParams {
            text_document: TextDocumentIdentifier {
                uri: uri.parse::<Uri>().unwrap(),
            },
            position,
        };

        let started = std::time::Instant::now();
        let hover = backend
            .hover(HoverParams {
                text_document_position_params: text_document_position.clone(),
                work_done_progress_params: Default::default(),
            })
            .await
            .unwrap();
        let hovered = started.elapsed();
        let Some(Hover {
            contents: HoverContents::Markup(markup),
            ..
        }) = hover
        else {
            panic!("hover on the innermost 'host' returned nothing");
        };
        assert!(
            markup.value.contains("host: String"),
            "hover should describe the field. Got: {}",
            markup.value
        );
        assert!(
            hovered < std::time::Duration::from_secs(5),
            "hovering at depth {depth} took {hovered:?}"
        );

        let started = std::time::Instant::now();
        let completions = backend
            .completion(CompletionParams {
                text_document_position,
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                context: None,
            })
            .await
            .unwrap();
        let completed = started.elapsed();
        assert!(
            completions.is_some(),
            "completion at depth {depth} returned nothing"
        );
        assert!(
            completed < std::time::Duration::from_secs(5),
            "completing at depth {depth} took {completed:?}"
        );
    }

    /// The owner of a field is resolved on a walk down the document, so sibling
    /// values have to be resolved independently of each other: every entry of a
    /// list owns its own copy of the field, and renaming one renames all of
    /// them.
    #[tokio::test]
    async fn test_rename_covers_every_entry_of_a_list() {
        let mut analyzer = RustAnalyzer::with_root_type("crate::Config");
        analyzer.add_type(TypeInfo {
            name: "crate::Config".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "servers".to_string(),
                type_name: "Vec<Server>".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "crate::Server".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "host".to_string(),
                type_name: "String".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        });
        let service = create_test_backend_with_analyzer(analyzer).await;
        let backend = service.inner();

        let content = "Config(\n    servers: [\n        Server(host: \"a\"),\n        Server(host: \"b\"),\n        Server(host: \"c\"),\n    ],\n)";
        let uri = "file:///list.ron";
        backend
            .documents
            .write()
            .await
            .insert(uri.to_string(), Document::new(content.to_string()));

        let result = backend
            .rename(RenameParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier {
                        uri: uri.parse::<Uri>().unwrap(),
                    },
                    // the `host` of the middle entry
                    position: Position::new(3, 16),
                },
                new_name: "hostname".to_string(),
                work_done_progress_params: Default::default(),
            })
            .await
            .unwrap();

        let changes = result
            .expect("rename should produce edits")
            .changes
            .unwrap();
        let edits = &changes[&uri.parse::<Uri>().unwrap()];
        let lines: Vec<u32> = edits.iter().map(|e| e.range.start.line).collect();
        assert_eq!(lines, vec![2, 3, 4], "all three entries: {edits:?}");
    }

    /// Each edit a rename produces is one byte-offset-to-position conversion,
    /// and a document holds as many occurrences of a field as it is long. When
    /// that conversion scans the row the offset sits on, a document written as
    /// one long line pays the length of the whole document per edit: renaming
    /// 16000 occurrences on one line took 1.2 seconds in a release build,
    /// against 102ms for the same occurrences one per line, and the cost
    /// quadrupled every time the document doubled.
    ///
    /// The bound below is deliberately loose. What it tests is the complexity
    /// class, not the constant.
    #[tokio::test]
    async fn test_rename_cost_does_not_grow_with_the_square_of_the_row() {
        let mut analyzer = RustAnalyzer::with_root_type("crate::Config");
        analyzer.add_type(TypeInfo {
            name: "crate::Config".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "servers".to_string(),
                type_name: "Vec<Server>".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "crate::Server".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "host".to_string(),
                type_name: "String".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        });
        let service = create_test_backend_with_analyzer(analyzer).await;
        let backend = service.inner();

        let entries = 4000;
        let content = format!(
            "Config(servers: [{}])",
            "Server(host: \"x\"), ".repeat(entries)
        );
        let uri = "file:///one-line.ron";
        backend
            .documents
            .write()
            .await
            .insert(uri.to_string(), Document::new(content));

        let started = std::time::Instant::now();
        let result = backend
            .rename(RenameParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier {
                        uri: uri.parse::<Uri>().unwrap(),
                    },
                    // the `host` of the first entry
                    position: Position::new(0, 24),
                },
                new_name: "hostname".to_string(),
                work_done_progress_params: Default::default(),
            })
            .await
            .unwrap();
        let elapsed = started.elapsed();

        let changes = result
            .expect("rename should produce edits")
            .changes
            .unwrap();
        let edits = &changes[&uri.parse::<Uri>().unwrap()];
        assert_eq!(
            edits.len(),
            entries,
            "every entry owns a 'host', so all of them are renamed"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "renaming {entries} occurrences on one line took {elapsed:?}"
        );
    }

    /// A workspace with a struct whose field is an enum, both carrying source
    /// positions, so that hover and go-to-definition can be checked against the
    /// same document.
    fn post_analyzer() -> RustAnalyzer {
        let source = std::path::PathBuf::from("/test/src/models.rs");
        let mut analyzer = RustAnalyzer::with_root_type("crate::models::Post");
        analyzer.add_type(TypeInfo {
            name: "crate::models::Post".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    name: "id".to_string(),
                    type_name: "u64".to_string(),
                    docs: Some("The post's identifier".to_string()),
                    line: Some(10),
                    column: Some(4),
                    ..Default::default()
                },
                FieldInfo {
                    name: "post_type".to_string(),
                    type_name: "crate::models::PostType".to_string(),
                    line: Some(12),
                    column: Some(4),
                    ..Default::default()
                },
            ]),
            docs: Some("A post in the system".to_string()),
            source_file: Some(source.clone()),
            line: Some(8),
            column: Some(0),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "crate::models::PostType".to_string(),
            kind: TypeKind::Enum(vec![
                EnumVariant {
                    name: "Short".to_string(),
                    docs: Some("A short post".to_string()),
                    line: Some(20),
                    column: Some(4),
                    ..Default::default()
                },
                EnumVariant {
                    name: "Detailed".to_string(),
                    fields: vec![FieldInfo {
                        name: "length".to_string(),
                        type_name: "usize".to_string(),
                        docs: Some("How long the post is".to_string()),
                        line: Some(24),
                        column: Some(8),
                        ..Default::default()
                    }],
                    docs: Some("A detailed post".to_string()),
                    line: Some(23),
                    column: Some(4),
                    ..Default::default()
                },
            ]),
            docs: Some("How a post is laid out".to_string()),
            source_file: Some(source),
            line: Some(18),
            column: Some(0),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "crate::models::Tag".to_string(),
            docs: Some("A label on a post".to_string()),
            ..Default::default()
        });
        analyzer
    }

    /// Hover and go-to-definition answer the same question — what does the word
    /// under the cursor refer to? — so every kind of word a document can hold
    /// has to resolve the same way for both. These are all five kinds: a
    /// struct's own field, a field of the enum variant being spelled out, the
    /// variant name itself, a variant written as a bare field value, and a type
    /// named nowhere in particular.
    #[tokio::test]
    async fn test_hover_and_definition_resolve_the_same_words() {
        let service = create_test_backend_with_analyzer(post_analyzer()).await;
        let backend = service.inner();
        let uri: Uri = "file:///test/post.ron".parse().unwrap();
        let content = "Post(\n    id: 42,\n    post_type: Detailed(\n        length: 1,\n    ),\n)";
        backend
            .documents
            .write()
            .await
            .insert(uri.to_string(), Document::new(content.to_string()));

        // Line/column pairs below are 0-based; the analyzer's are 1-based lines.
        let cases = [
            // `id` on the root struct: Post::id, declared at 10:4.
            ("struct field", 1, 6, (9, 4), "The post's identifier"),
            // `length` inside the `Detailed(...)` variant: declared at 24:8.
            ("variant field", 3, 10, (23, 8), "How long the post is"),
            // The variant name itself: declared at 23:4.
            ("variant name", 2, 18, (22, 4), "A detailed post"),
            // The root struct's own name: declared at 8:0.
            ("type name", 0, 2, (7, 0), "A post in the system"),
        ];

        for (label, line, character, expected, expected_docs) in cases {
            let position = Position::new(line, character);

            let definition = backend
                .goto_definition(GotoDefinitionParams {
                    text_document_position_params: TextDocumentPositionParams {
                        text_document: TextDocumentIdentifier { uri: uri.clone() },
                        position,
                    },
                    work_done_progress_params: WorkDoneProgressParams::default(),
                    partial_result_params: PartialResultParams::default(),
                })
                .await
                .unwrap();
            if cfg!(debug_assertions) {
                let Some(GotoDefinitionResponse::Scalar(location)) = definition else {
                    panic!("goto_definition on the {label} returned nothing");
                };
                assert_eq!(
                    (location.range.start.line, location.range.start.character),
                    expected,
                    "definition of the {label}"
                );
            } else {
                assert!(definition.is_none(), "release builds serve no definitions");
            }

            let hover = backend
                .hover(HoverParams {
                    text_document_position_params: TextDocumentPositionParams {
                        text_document: TextDocumentIdentifier { uri: uri.clone() },
                        position,
                    },
                    work_done_progress_params: WorkDoneProgressParams::default(),
                })
                .await
                .unwrap();
            let Some(Hover {
                contents: HoverContents::Markup(markup),
                ..
            }) = hover
            else {
                panic!("hover on the {label} returned nothing");
            };
            assert!(
                markup.value.contains(expected_docs),
                "hover on the {label} should document it. Got: {}",
                markup.value
            );
        }
    }

    /// A variant written as a bare field value (`post_type: Short`) is resolved
    /// through the field's declared type, which is a different lookup from the
    /// variant of the type the cursor is already in.
    #[tokio::test]
    async fn test_hover_and_definition_on_a_bare_variant_value() {
        let service = create_test_backend_with_analyzer(post_analyzer()).await;
        let backend = service.inner();
        let uri: Uri = "file:///test/post.ron".parse().unwrap();
        let content = "Post(\n    id: 42,\n    post_type: Short,\n)";
        backend
            .documents
            .write()
            .await
            .insert(uri.to_string(), Document::new(content.to_string()));
        let position = Position::new(2, 17);

        let definition = backend
            .goto_definition(GotoDefinitionParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position,
                },
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: PartialResultParams::default(),
            })
            .await
            .unwrap();
        if cfg!(debug_assertions) {
            let Some(GotoDefinitionResponse::Scalar(location)) = definition else {
                panic!("goto_definition on a bare variant value returned nothing");
            };
            assert_eq!(
                (location.range.start.line, location.range.start.character),
                (19, 4),
                "definition should land on PostType::Short"
            );
        } else {
            assert!(definition.is_none(), "release builds serve no definitions");
        }

        let hover = backend
            .hover(HoverParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position,
                },
                work_done_progress_params: WorkDoneProgressParams::default(),
            })
            .await
            .unwrap();
        let Some(Hover {
            contents: HoverContents::Markup(markup),
            ..
        }) = hover
        else {
            panic!("hover on a bare variant value returned nothing");
        };
        assert!(
            markup.value.contains("A short post"),
            "hover should document PostType::Short. Got: {}",
            markup.value
        );
    }

    /// A bare variant name is resolved through the containers around it the
    /// way completion follows them: a position of a tuple, a map's key, a
    /// position of a tuple struct or a tuple variant. Only an `Option`, a `Vec`
    /// or a map's value used to be seen through, so hover and go-to-definition
    /// on the `Fast` of `route: (1, Fast)` or `by_mode: {Fast: 1}` came back
    /// with nothing — and completion in a tuple struct written without its
    /// name, `pair: (1, |)`, offered the struct's own name instead of a `Mode`.
    #[tokio::test]
    async fn test_bare_variant_resolves_in_tuples_and_map_keys() {
        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };
        let mut analyzer = RustAnalyzer::with_root_type("Config");
        analyzer.add_type(TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![
                field("route", "(u16, Mode)"),
                field("routes", "Vec<(u16, Mode)>"),
                field("by_mode", "HashMap<Mode, u16>"),
                field("pair", "Pair"),
                field("wrapped", "Wrapped"),
                field("mode", "Mode"),
            ]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Pair".to_string(),
            kind: TypeKind::Struct(vec![field("0", "u16"), field("1", "Mode")]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Wrapped".to_string(),
            kind: TypeKind::Enum(vec![EnumVariant {
                name: "Of".to_string(),
                fields: vec![field("0", "u16"), field("1", "Mode")],
                ..Default::default()
            }]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Mode".to_string(),
            kind: TypeKind::Enum(vec![EnumVariant {
                name: "Fast".to_string(),
                docs: Some("Go fast".to_string()),
                ..Default::default()
            }]),
            ..Default::default()
        });
        let service = create_test_backend_with_analyzer(analyzer).await;
        let backend = service.inner();
        let uri: Uri = "file:///test/config.ron".parse().unwrap();

        for marked in [
            "Config(mode: Fa|st)",
            "Config(route: (1, Fa|st))",
            "Config(routes: [(1, Fa|st)])",
            "Config(by_mode: {Fa|st: 1})",
            "Config(pair: Pair(1, Fa|st))",
            "Config(pair: (1, Fa|st))",
            "Config(wrapped: Of(1, Fa|st))",
        ] {
            let offset = marked.find('|').unwrap();
            let content = marked.replacen('|', "", 1);
            backend
                .documents
                .write()
                .await
                .insert(uri.to_string(), Document::new(content));
            let hover = backend
                .hover(HoverParams {
                    text_document_position_params: TextDocumentPositionParams {
                        text_document: TextDocumentIdentifier { uri: uri.clone() },
                        position: Position::new(0, offset as u32),
                    },
                    work_done_progress_params: WorkDoneProgressParams::default(),
                })
                .await
                .unwrap();
            let Some(Hover {
                contents: HoverContents::Markup(markup),
                ..
            }) = hover
            else {
                panic!("hover on the Fast of {marked} returned nothing");
            };
            assert!(
                markup.value.contains("Go fast"),
                "hover on the Fast of {marked} should document Mode::Fast. Got: {}",
                markup.value
            );
        }

        let content = "Config(pair: (1, ))";
        backend
            .documents
            .write()
            .await
            .insert(uri.to_string(), Document::new(content.to_string()));
        let Some(CompletionResponse::Array(items)) = backend
            .completion(CompletionParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: Position::new(0, 17),
                },
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: PartialResultParams::default(),
                context: None,
            })
            .await
            .unwrap()
        else {
            panic!("completion in an unnamed tuple struct returned nothing");
        };
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(labels, vec!["Fast"], "{content}");
    }

    /// The name of a newtype variant holding a struct, `One(port: 1)`, is the
    /// variant's, even though the fields in its parentheses are the held
    /// struct's. The value resolved to that struct, which names no variant,
    /// so hover and go-to-definition on the `One` came back with nothing
    /// anywhere below the root value — and, once that was fixed, still did in
    /// a root newtype struct, which is resolved from a copy of the document.
    #[tokio::test]
    async fn test_hover_on_the_name_of_a_newtype_variant_holding_a_struct() {
        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };
        let mut analyzer = RustAnalyzer::new();
        analyzer.add_type(TypeInfo {
            name: "Config".to_string(),
            kind: TypeKind::Struct(vec![
                field("mode", "Mode"),
                field("modes", "Vec<Mode>"),
                field("maybe", "Option<Mode>"),
                field("by_name", "HashMap<String, Mode>"),
                field("pair", "(u16, Mode)"),
            ]),
            ..Default::default()
        });
        for (name, held) in [("Modes", "Vec<Mode>"), ("WrapMode", "Mode")] {
            analyzer.add_type(TypeInfo {
                name: name.to_string(),
                kind: TypeKind::Struct(vec![field("0", held)]),
                ..Default::default()
            });
        }
        analyzer.add_type(TypeInfo {
            name: "Server".to_string(),
            kind: TypeKind::Struct(vec![field("port", "u16")]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "Mode".to_string(),
            kind: TypeKind::Enum(vec![EnumVariant {
                name: "One".to_string(),
                docs: Some("Serve on one server".to_string()),
                fields: vec![field("0", "Server")],
                ..Default::default()
            }]),
            ..Default::default()
        });
        let uri: Uri = "file:///test/config.ron".parse().unwrap();

        for (root, marked, docs) in [
            (
                "Config",
                "Config(mode: On|e(port: 1))",
                "Serve on one server",
            ),
            (
                "Config",
                "Config(modes: [On|e(port: 1)])",
                "Serve on one server",
            ),
            (
                "Config",
                "Config(maybe: Some(On|e(port: 1)))",
                "Serve on one server",
            ),
            (
                "Config",
                "Config(maybe: On|e(port: 1))",
                "Serve on one server",
            ),
            (
                "Config",
                r#"Config(by_name: {"a": On|e(port: 1)})"#,
                "Serve on one server",
            ),
            (
                "Config",
                "Config(pair: (1, On|e(port: 1)))",
                "Serve on one server",
            ),
            // The fields inside are still the held struct's
            ("Config", "Config(mode: One(po|rt: 1))", "port: u16"),
            // In a root newtype struct, written as the value it holds
            ("Modes", "[On|e(port: 1)]", "Serve on one server"),
            ("Modes", "[One(po|rt: 1)]", "port: u16"),
            ("WrapMode", "On|e(port: 1)", "Serve on one server"),
            ("WrapMode", "One(po|rt: 1)", "port: u16"),
        ] {
            let mut analyzer = analyzer.clone();
            analyzer.root_type = Some(root.to_string());
            let service = create_test_backend_with_analyzer(analyzer).await;
            let backend = service.inner();
            let offset = marked.find('|').unwrap();
            let content = marked.replacen('|', "", 1);
            backend
                .documents
                .write()
                .await
                .insert(uri.to_string(), Document::new(content));
            let hover = backend
                .hover(HoverParams {
                    text_document_position_params: TextDocumentPositionParams {
                        text_document: TextDocumentIdentifier { uri: uri.clone() },
                        position: Position::new(0, offset as u32),
                    },
                    work_done_progress_params: WorkDoneProgressParams::default(),
                })
                .await
                .unwrap();
            let Some(Hover {
                contents: HoverContents::Markup(markup),
                ..
            }) = hover
            else {
                panic!("hover at the | of {marked} returned nothing");
            };
            assert!(
                markup.value.contains(docs),
                "hover at the | of {marked} should show {docs:?}. Got: {}",
                markup.value
            );
        }
    }

    /// A value written inside a wrapper — an element of a `Vec`, the contents
    /// of a `Some(..)` around a `Box`, a map entry's value — belongs to the type
    /// the wrapper holds, and the words in it resolve against that type the
    /// same as they do when the field is declared as the type itself. Only one
    /// generic layer used to be stripped, and a map's `String,Post` named no
    /// type at all, so each of these came back with nothing.
    /// What `unwrap_variant_newtypes` writes straight in the parentheses of a
    /// newtype variant or a `Some` is completed and hovered as what it is: a
    /// struct's fields, a tuple's positions. A newtype struct is completed as
    /// the value it holds (`unwrap_newtypes`), and a variant holding a struct
    /// or a tuple is offered with what it holds laid out in its parentheses.
    #[tokio::test]
    async fn completes_and_hovers_what_a_newtype_holds() {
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
        let mut analyzer = RustAnalyzer::with_root_type("crate::Config");
        analyzer.add_type(TypeInfo {
            name: "crate::Server".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    docs: Some("Where to connect".to_string()),
                    ..field("host", "String")
                },
                field("port", "u16"),
            ]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "crate::Mode".to_string(),
            kind: TypeKind::Enum(vec![
                EnumVariant {
                    name: "Fast".to_string(),
                    ..Default::default()
                },
                EnumVariant {
                    name: "Slow".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "crate::Step".to_string(),
            kind: TypeKind::Enum(vec![
                newtype("Run", "Server"),
                newtype("Pair", "(u8, Mode)"),
            ]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "crate::Port".to_string(),
            kind: TypeKind::Struct(vec![field("0", "u16")]),
            ..Default::default()
        });
        for (name, unit) in [("crate::Marker", true), ("crate::Empty", false)] {
            analyzer.add_type(TypeInfo {
                name: name.to_string(),
                kind: TypeKind::Struct(Vec::new()),
                unit,
                ..Default::default()
            });
        }
        analyzer.add_type(TypeInfo {
            name: "crate::Config".to_string(),
            kind: TypeKind::Struct(vec![
                field("server", "Option<Server>"),
                field("step", "Step"),
                field("port", "Port"),
                field("tup", "Option<(u8, Mode)>"),
                field("marker", "Option<Marker>"),
                field("unit", "Option<()>"),
                field("empty", "Option<Empty>"),
            ]),
            ..Default::default()
        });

        let service = create_test_backend_with_analyzer(analyzer).await;
        let backend = service.inner();
        let uri: Uri = "file:///test/newtype.ron".parse().unwrap();
        // The document with its `|` taken out, and where the `|` was.
        let open = async |marked: &str| {
            let (before, after) = marked.split_once('|').expect("a `|` marks the cursor");
            let content = format!("{before}{after}");
            backend
                .documents
                .write()
                .await
                .insert(uri.to_string(), Document::new(content));
            Position::new(0, before.chars().count() as u32)
        };
        let complete = async |marked: &str| {
            let position = open(marked).await;
            let response = backend
                .completion(CompletionParams {
                    text_document_position: TextDocumentPositionParams {
                        text_document: TextDocumentIdentifier { uri: uri.clone() },
                        position,
                    },
                    work_done_progress_params: WorkDoneProgressParams::default(),
                    partial_result_params: PartialResultParams::default(),
                    context: None,
                })
                .await
                .unwrap();
            let items = match response {
                Some(CompletionResponse::Array(items)) => items,
                Some(CompletionResponse::List(list)) => list.items,
                None => Vec::new(),
            };
            items
                .into_iter()
                .map(|item| (item.label.clone(), item.insert_text.unwrap_or(item.label)))
                .collect::<Vec<_>>()
        };
        let labels = async |marked: &str| {
            complete(marked)
                .await
                .into_iter()
                .map(|(label, _)| label)
                .collect::<Vec<_>>()
        };

        for (document, expected) in [
            ("Config(server: Some(|))", vec!["host", "port"]),
            ("Config(server: Some(host: \"a\", |))", vec!["port"]),
            ("Config(step: Run(|))", vec!["host", "port"]),
            ("Config(step: Run(port: 1, |))", vec!["host"]),
            ("Config(step: Pair(1, |))", vec!["Fast", "Slow"]),
            ("Config(tup: Some(1, |))", vec!["Fast", "Slow"]),
            // A word half typed there, or already written out, is offered
            // what the empty position is, and the `Some` in front of a
            // tuple's values what the `Some` of any other `Option` is.
            ("Config(tup: Some(1, Fa|))", vec!["Fast", "Slow"]),
            ("Config(tup: Some(1, F|ast))", vec!["Fast", "Slow"]),
            ("Config(tup: So|me(1, Fast))", vec!["Some(...)", "None"]),
            ("Config(tup: Some(|))", vec!["0"]),
            // Nothing more can be written in these, which is not to say that
            // nothing is known of what goes there.
            ("Config(tup: Some(1, Fast, |))", vec![]),
            ("Config(tup: (1, Fast, |))", vec![]),
            ("Config(marker: Some(|))", vec![]),
            ("Config(unit: Some(|))", vec![]),
            ("Config(empty: Some(|))", vec![]),
            ("Config(port: |)", vec!["0"]),
        ] {
            assert_eq!(labels(document).await, expected, "{document}");
        }

        let step = complete("Config(step: |)").await;
        assert_eq!(
            step,
            vec![
                (
                    "Run".to_string(),
                    "Run(\n    host: ${1},\n    port: ${2},\n)".to_string()
                ),
                ("Pair".to_string(), "Pair(${1}, ${2})".to_string()),
            ]
        );

        let hover = async |marked: &str| {
            let position = open(marked).await;
            match backend
                .hover(HoverParams {
                    text_document_position_params: TextDocumentPositionParams {
                        text_document: TextDocumentIdentifier { uri: uri.clone() },
                        position,
                    },
                    work_done_progress_params: WorkDoneProgressParams::default(),
                })
                .await
                .unwrap()
            {
                Some(Hover {
                    contents: HoverContents::Markup(markup),
                    ..
                }) => markup.value,
                _ => String::new(),
            }
        };
        for document in [
            "Config(server: Some(h|ost: \"a\"))",
            "Config(step: Run(h|ost: \"a\"))",
        ] {
            let text = hover(document).await;
            assert!(text.contains("Where to connect"), "{document}: {text:?}");
        }
    }

    /// A container is written the same whatever it is declared through: a
    /// newtype struct is the value it holds (`unwrap_newtypes`), so a
    /// `Modes(Vec<Mode>)` is `[Fast]`, and an `Option` takes the bare value
    /// (`implicit_some`), so an `Option<Vec<Mode>>` is `[Fast]` as readily as
    /// `Some([Fast])`. Completion followed the cursor into the brackets and
    /// then asked the newtype, or the `Option`, for its element type: there
    /// is none, so every type in the workspace was offered where a `Mode`
    /// belongs, a tuple's positions were offered the whole field again, and a
    /// bare variant written there had no hover. A struct written as a value
    /// of a map behind a newtype resolved to nothing at all.
    #[tokio::test]
    async fn completes_and_hovers_inside_a_container_behind_a_newtype_or_an_option() {
        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };
        let newtype = |name: &str, held: &str| TypeInfo {
            name: name.to_string(),
            kind: TypeKind::Struct(vec![field("0", held)]),
            ..Default::default()
        };
        let mut analyzer = RustAnalyzer::with_root_type("crate::Config");
        analyzer.add_type(TypeInfo {
            name: "crate::Server".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    docs: Some("Where to connect".to_string()),
                    ..field("host", "String")
                },
                field("port", "u16"),
            ]),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "crate::Mode".to_string(),
            kind: TypeKind::Enum(vec![
                EnumVariant {
                    name: "Fast".to_string(),
                    docs: Some("No checks".to_string()),
                    ..Default::default()
                },
                EnumVariant {
                    name: "Slow".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        });
        analyzer.add_type(newtype("crate::Modes", "Vec<Mode>"));
        analyzer.add_type(newtype("crate::Servers", "HashMap<String, Server>"));
        analyzer.add_type(newtype("crate::ByServer", "BTreeMap<Server, Mode>"));
        analyzer.add_type(newtype("crate::Route", "(u8, Mode)"));
        analyzer.add_type(newtype("crate::Fallback", "Option<Mode>"));
        // A newtype of a newtype.
        analyzer.add_type(newtype("crate::Outer", "Modes"));
        analyzer.add_type(TypeInfo {
            name: "crate::Config".to_string(),
            kind: TypeKind::Struct(vec![
                field("modes", "Modes"),
                field("servers", "Servers"),
                field("by_server", "ByServer"),
                field("route", "Route"),
                field("fallback", "Fallback"),
                field("outer", "Box<Outer>"),
                field("lists", "Vec<Modes>"),
                field("maybe_modes", "Option<Vec<Mode>>"),
                field("maybe_named", "Option<HashMap<String, Mode>>"),
                field("maybe_route", "Option<(u8, Mode)>"),
                field("maybe_wrapped", "Option<Modes>"),
                field("maybe_all", "Option<(u8, Option<Mode>, Vec<Mode>, Server)>"),
                field("twice", "Option<Option<(u8, Option<Mode>)>>"),
            ]),
            ..Default::default()
        });

        let service = create_test_backend_with_analyzer(analyzer).await;
        let backend = service.inner();
        let uri: Uri = "file:///test/behind.ron".parse().unwrap();
        // The document with its `|` taken out, and where the `|` was.
        let open = async |marked: &str| {
            let (before, after) = marked.split_once('|').expect("a `|` marks the cursor");
            let content = format!("{before}{after}");
            backend
                .documents
                .write()
                .await
                .insert(uri.to_string(), Document::new(content));
            TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(0, before.chars().count() as u32),
            }
        };
        let labels = async |marked: &str| {
            let response = backend
                .completion(CompletionParams {
                    text_document_position: open(marked).await,
                    work_done_progress_params: WorkDoneProgressParams::default(),
                    partial_result_params: PartialResultParams::default(),
                    context: None,
                })
                .await
                .unwrap();
            match response {
                Some(CompletionResponse::Array(items)) => items,
                Some(CompletionResponse::List(list)) => list.items,
                None => Vec::new(),
            }
            .into_iter()
            .map(|item| item.label)
            .collect::<Vec<_>>()
        };

        let variants = vec!["Fast", "Slow"];
        for (document, expected) in [
            // Behind a newtype struct.
            ("Config(modes: [|])", &variants),
            ("Config(modes: [Fast, Sl|])", &variants),
            ("Config(outer: [|])", &variants),
            ("Config(lists: [[|]])", &variants),
            ("Config(servers: {|})", &vec!["\"\""]),
            ("Config(servers: {\"a\": |})", &vec!["Server"]),
            ("Config(servers: {\"a\": (|)})", &vec!["host", "port"]),
            ("Config(servers: {\"a\": (port: 1, |)})", &vec!["host"]),
            ("Config(by_server: {|})", &vec!["Server"]),
            ("Config(by_server: {(|): Fast})", &vec!["host", "port"]),
            ("Config(by_server: {(host: \"a\"): |})", &variants),
            ("Config(route: (|))", &vec!["0"]),
            ("Config(route: (1, |))", &variants),
            ("Config(fallback: Some(|))", &variants),
            // Behind an `Option` written without its `Some`.
            ("Config(maybe_modes: [|])", &variants),
            ("Config(maybe_named: {\"a\": |})", &variants),
            ("Config(maybe_route: (1, |))", &variants),
            // Behind both.
            ("Config(maybe_wrapped: [|])", &variants),
            ("Config(maybe_wrapped: Some([|]))", &variants),
            // In a position of a tuple, whose values go straight in the `Some`.
            ("Config(maybe_all: Some(1, Some(|)))", &variants),
            ("Config(maybe_all: Some(1, None, [|]))", &variants),
            (
                "Config(maybe_all: Some(1, None, [], Ser|ver(port: 1)))",
                &vec!["Server"],
            ),
            ("Config(twice: Some(Some(|)))", &vec!["0"]),
            ("Config(twice: Some(Some(1, Some(|))))", &variants),
            // The containers' own spellings are unchanged.
            ("Config(modes: |)", &vec!["[]", "[...]"]),
            ("Config(maybe_modes: Some(|))", &vec!["[]", "[...]"]),
        ] {
            assert_eq!(&labels(document).await, expected, "{document}");
        }

        let hover = async |marked: &str| {
            let params = HoverParams {
                text_document_position_params: open(marked).await,
                work_done_progress_params: WorkDoneProgressParams::default(),
            };
            match backend.hover(params).await.unwrap() {
                Some(Hover {
                    contents: HoverContents::Markup(markup),
                    ..
                }) => markup.value,
                _ => String::new(),
            }
        };
        for (document, expected) in [
            ("Config(modes: [Fa|st])", "No checks"),
            ("Config(route: (1, Fa|st))", "No checks"),
            ("Config(by_server: {(host: \"a\"): Fa|st})", "No checks"),
            ("Config(maybe_modes: [Fa|st])", "No checks"),
            ("Config(maybe_named: {\"a\": Fa|st})", "No checks"),
            ("Config(maybe_route: (1, Fa|st))", "No checks"),
            ("Config(maybe_route: Some(1, Fa|st))", "No checks"),
            ("Config(maybe_all: Some(1, Some(Fa|st)))", "No checks"),
            ("Config(maybe_all: Some(1, None, [Fa|st]))", "No checks"),
            ("Config(twice: Some(Some(1, Fa|st)))", "No checks"),
            (
                "Config(servers: {\"a\": (h|ost: \"a\")})",
                "Where to connect",
            ),
            (
                "Config(by_server: {(h|ost: \"a\"): Fast})",
                "Where to connect",
            ),
        ] {
            let text = hover(document).await;
            assert!(text.contains(expected), "{document}: {text:?}");
        }
    }

    /// An analyzer whose root type is `root`, one of the newtype and tuple
    /// structs it registers around a `Server` struct and a `Mode` enum.
    fn positional_root_analyzer(root: &str) -> RustAnalyzer {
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
        let mut analyzer = RustAnalyzer::with_root_type(root);
        analyzer.add_type(TypeInfo {
            name: "crate::Server".to_string(),
            kind: TypeKind::Struct(vec![
                FieldInfo {
                    line: Some(7),
                    ..field("host", "String")
                },
                field("port", "u16"),
            ]),
            source_file: Some(PathBuf::from("/src/config.rs")),
            ..Default::default()
        });
        analyzer.add_type(TypeInfo {
            name: "crate::Mode".to_string(),
            kind: TypeKind::Enum(vec![
                EnumVariant {
                    name: "Fast".to_string(),
                    ..Default::default()
                },
                EnumVariant {
                    name: "Slow".to_string(),
                    fields: vec![field("level", "u8")],
                    ..Default::default()
                },
            ]),
            ..Default::default()
        });
        analyzer.add_type(tuple_struct("crate::Servers", &["Vec<Server>"]));
        analyzer.add_type(tuple_struct("crate::ByName", &["HashMap<String, Server>"]));
        analyzer.add_type(tuple_struct("crate::Wrap", &["Server"]));
        analyzer.add_type(tuple_struct("crate::WrapMode", &["Mode"]));
        analyzer.add_type(tuple_struct("crate::Modes", &["Vec<Mode>"]));
        analyzer.add_type(tuple_struct("crate::Route", &["String", "Server"]));
        analyzer
    }

    /// A root type whose fields are positional is written as values that
    /// belong to no field: a newtype struct as the value it holds
    /// (`unwrap_newtypes`), a tuple struct as its values in order. Completion
    /// finds its way by the field a value is written for, so nothing was
    /// offered anywhere in such a root value, and before it the newtype's own
    /// name was, `Servers(..)`, which `ron` refuses.
    #[tokio::test]
    async fn completes_a_root_newtype_or_tuple_struct() {
        let labels = async |root: &str, marked: &str| {
            let analyzer = positional_root_analyzer(root);

            let service = create_test_backend_with_analyzer(analyzer).await;
            let backend = service.inner();
            let uri: Uri = "file:///test/root.ron".parse().unwrap();
            let (before, after) = marked.split_once('|').expect("a `|` marks the cursor");
            backend
                .documents
                .write()
                .await
                .insert(uri.to_string(), Document::new(format!("{before}{after}")));
            let line = before.matches('\n').count() as u32;
            let column = before.rsplit('\n').next().unwrap().chars().count() as u32;
            let response = backend
                .completion(CompletionParams {
                    text_document_position: TextDocumentPositionParams {
                        text_document: TextDocumentIdentifier { uri },
                        position: Position::new(line, column),
                    },
                    work_done_progress_params: WorkDoneProgressParams::default(),
                    partial_result_params: PartialResultParams::default(),
                    context: None,
                })
                .await
                .unwrap();
            match response {
                Some(CompletionResponse::Array(items)) => items,
                Some(CompletionResponse::List(list)) => list.items,
                None => Vec::new(),
            }
            .into_iter()
            .map(|item| (item.label, item.insert_text.unwrap_or_default()))
            .collect::<Vec<_>>()
        };
        let names = async |root: &str, marked: &str| -> Vec<String> {
            labels(root, marked)
                .await
                .into_iter()
                .map(|(label, _)| label)
                .collect()
        };

        // Before the root value: the values of what the newtype holds, not
        // the newtype's own name.
        assert_eq!(
            labels("Servers", "|").await,
            [
                ("[]".to_string(), "[]".to_string()),
                ("[...]".to_string(), "[$0]".to_string()),
            ]
        );
        assert_eq!(names("Wrap", "// the servers\n|").await, ["Server"]);
        assert_eq!(
            names("WrapMode", "#![enable(implicit_some)]\n|").await,
            ["Fast", "Slow"]
        );
        assert_eq!(names("Wrap", "Ser|ver(host: \"a\")").await, ["Server"]);
        // A tuple struct is written with its name or without it.
        assert_eq!(names("Route", "|").await, ["Route"]);

        let server = ["host", "port"];
        for (root, document, expected) in [
            ("Servers", "[|]", &["Server"][..]),
            ("Servers", "[(host: \"a\"), |]", &["Server"]),
            ("Servers", "[(|)]", &server),
            (
                "Servers",
                "[\n    (\n        host: \"a\",\n        |",
                &["port"],
            ),
            ("Servers", "/* all */ [(port: 1, |)]", &["host"]),
            ("ByName", "{|}", &["\"\""]),
            ("ByName", "{\"a\": |}", &["Server"]),
            ("ByName", "{\"a\": (|)}", &server),
            ("Wrap", "(|)", &server),
            ("Wrap", "Server(host: \"a\", |)", &["port"]),
            ("WrapMode", "Slow(|)", &["level"]),
            ("Route", "(|)", &["\"\""]),
            ("Route", "(\"a\", |)", &["Server"]),
            ("Route", "Route(\"a\", (|))", &server),
            // Past the root value and in a comment, still nothing.
            ("Servers", "[] |", &[]),
            ("Servers", "// [|\n[]", &[]),
        ] {
            assert_eq!(names(root, document).await, expected, "{root}: {document}");
        }
    }

    /// Hover and go-to-definition find their way by the struct values around
    /// the cursor, the outermost of which they took for the root value. In a
    /// root newtype or tuple struct it is no such thing — the `(host: "a")`
    /// of a `Servers(Vec<Server>)` written `[(host: "a")]` is a `Server` —
    /// so nothing written in one resolved.
    #[tokio::test]
    async fn resolves_symbols_in_a_root_newtype_or_tuple_struct() {
        let at = async |root: &str, marked: &str| {
            let service = create_test_backend_with_analyzer(positional_root_analyzer(root)).await;
            let uri: Uri = "file:///test/root.ron".parse().unwrap();
            let (before, after) = marked.split_once('|').expect("a `|` marks the cursor");
            service
                .inner()
                .documents
                .write()
                .await
                .insert(uri.to_string(), Document::new(format!("{before}{after}")));
            let line = before.matches('\n').count() as u32;
            let column = before.rsplit('\n').next().unwrap().chars().count() as u32;
            let position = TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position: Position::new(line, column),
            };
            (service, position)
        };
        let hover = async |root: &str, marked: &str| -> String {
            let (service, position) = at(root, marked).await;
            let params = HoverParams {
                text_document_position_params: position,
                work_done_progress_params: WorkDoneProgressParams::default(),
            };
            match service.inner().hover(params).await.unwrap() {
                Some(Hover {
                    contents: HoverContents::Markup(markup),
                    ..
                }) => markup.value,
                _ => String::new(),
            }
        };

        for (root, document, expected) in [
            ("Servers", "[(ho|st: \"a\")]", "host: String"),
            (
                "Servers",
                "// all of them\n[\n    (\n        po|rt: 1,\n    ),\n]",
                "port: u16",
            ),
            ("Servers", "[Ser|ver(host: \"a\")]", "struct Server"),
            ("ByName", "{\"a\": (po|rt: 1)}", "port: u16"),
            ("Wrap", "(ho|st: \"a\")", "host: String"),
            ("Wrap", "Server(po|rt: 1)", "port: u16"),
            ("WrapMode", "Slow(le|vel: 1)", "level: u8"),
            ("WrapMode", "Sl|ow(level: 1)", "**Variant:** `Slow`"),
            // A value written for no struct at all.
            ("WrapMode", "Fa|st", "**Variant:** `Fast`"),
            ("Modes", "[Slow(level: 1), Fa|st]", "**Variant:** `Fast`"),
            // A tuple struct, without its name and with it.
            ("Route", "(\"a\", (ho|st: \"a\"))", "host: String"),
            ("Route", "Route(\"a\", (ho|st: \"a\"))", "host: String"),
            ("Route", "Ro|ute(\"a\", (host: \"a\"))", "struct Route"),
            // A type named in a comment is still found by its name alone.
            ("Servers", "// a Ser|ver each\n[]", "struct Server"),
        ] {
            let text = hover(root, document).await;
            assert!(text.contains(expected), "{root}: {document}: {text:?}");
        }
        // A string is no name of anything.
        assert_eq!(hover("Wrap", "(host: \"po|rt\")").await, "");

        let (service, position) = at("Servers", "[(ho|st: \"a\")]").await;
        let definition = service
            .inner()
            .goto_definition(GotoDefinitionParams {
                text_document_position_params: position,
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: PartialResultParams::default(),
            })
            .await
            .unwrap();
        let Some(GotoDefinitionResponse::Scalar(location)) = definition else {
            panic!("no definition for a field of a root newtype's element: {definition:?}");
        };
        assert!(location.uri.as_str().ends_with("/src/config.rs"));
        assert_eq!(location.range.start, Position::new(6, 0));
    }

    #[tokio::test]
    async fn test_hover_and_completion_see_through_wrappers() {
        let mut analyzer = RustAnalyzer::with_root_type("crate::models::Feed");
        for info in post_analyzer().get_all_types() {
            analyzer.add_type(info.clone());
        }
        let field = |name: &str, type_name: &str| FieldInfo {
            name: name.to_string(),
            type_name: type_name.to_string(),
            ..Default::default()
        };
        analyzer.add_type(TypeInfo {
            name: "crate::models::Feed".to_string(),
            kind: TypeKind::Struct(vec![
                field("kinds", "Vec<crate::models::PostType>"),
                field("pinned", "Option<Box<crate::models::Post>>"),
                field("by_tag", "HashMap<String, crate::models::Post>"),
                field("default_kind", "Option<crate::models::PostType>"),
            ]),
            ..Default::default()
        });

        let service = create_test_backend_with_analyzer(analyzer).await;
        let backend = service.inner();
        let uri: Uri = "file:///test/feed.ron".parse().unwrap();
        let content = "Feed(\n    kinds: [Detailed(length: 1), Detailed()],\n    pinned: Some(id: 1, ),\n    by_tag: {\"a\": (id: 2, )},\n    default_kind: Some(Short),\n)";
        backend
            .documents
            .write()
            .await
            .insert(uri.to_string(), Document::new(content.to_string()));

        let hover_at = async |line, character| {
            let hover = backend
                .hover(HoverParams {
                    text_document_position_params: TextDocumentPositionParams {
                        text_document: TextDocumentIdentifier { uri: uri.clone() },
                        position: Position::new(line, character),
                    },
                    work_done_progress_params: WorkDoneProgressParams::default(),
                })
                .await
                .unwrap();
            match hover {
                Some(Hover {
                    contents: HoverContents::Markup(markup),
                    ..
                }) => markup.value,
                _ => String::new(),
            }
        };
        for (label, line, character, expected) in [
            ("variant in a Vec", 1, 14, "A detailed post"),
            ("variant field in a Vec", 1, 24, "How long the post is"),
            ("field in Some(Box)", 2, 17, "The post's identifier"),
            ("field in a map value", 3, 20, "The post's identifier"),
            ("bare variant in Some", 4, 25, "A short post"),
        ] {
            let hover = hover_at(line, character).await;
            assert!(
                hover.contains(expected),
                "hover on the {label} should document it. Got: {hover:?}"
            );
        }

        let complete_at = async |line, character| {
            let response = backend
                .completion(CompletionParams {
                    text_document_position: TextDocumentPositionParams {
                        text_document: TextDocumentIdentifier { uri: uri.clone() },
                        position: Position::new(line, character),
                    },
                    work_done_progress_params: WorkDoneProgressParams::default(),
                    partial_result_params: PartialResultParams::default(),
                    context: None,
                })
                .await
                .unwrap();
            let items = match response {
                Some(CompletionResponse::Array(items)) => items,
                Some(CompletionResponse::List(list)) => list.items,
                None => Vec::new(),
            };
            items.into_iter().map(|item| item.label).collect::<Vec<_>>()
        };
        for (label, line, character, expected) in [
            ("variant in a Vec", 1, 42, "length"),
            ("Some(Box)", 2, 24, "post_type"),
            ("map value", 3, 26, "post_type"),
        ] {
            let labels = complete_at(line, character).await;
            assert!(
                labels.iter().any(|l| l == expected),
                "completion in the {label} should offer {expected}. Got: {labels:?}"
            );
        }
    }

    /// A word that names a registered type but nothing in the document's own
    /// type — here one mentioned in a comment — still resolves to that type.
    #[tokio::test]
    async fn test_hover_and_definition_fall_back_to_a_named_type() {
        let service = create_test_backend_with_analyzer(post_analyzer()).await;
        let backend = service.inner();
        let uri: Uri = "file:///test/post.ron".parse().unwrap();
        let content = "// see Tag\nPost(\n    id: 42,\n)";
        backend
            .documents
            .write()
            .await
            .insert(uri.to_string(), Document::new(content.to_string()));
        let position = Position::new(0, 8);

        let hover = backend
            .hover(HoverParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position,
                },
                work_done_progress_params: WorkDoneProgressParams::default(),
            })
            .await
            .unwrap();
        let Some(Hover {
            contents: HoverContents::Markup(markup),
            ..
        }) = hover
        else {
            panic!("hover on a type named in a comment returned nothing");
        };
        assert!(
            markup.value.contains("A label on a post"),
            "hover should document Tag. Got: {}",
            markup.value
        );

        // Tag carries no source file, so there is no location to jump to — but
        // the word still has to resolve to it rather than to anything else.
        let definition = backend
            .goto_definition(GotoDefinitionParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri },
                    position,
                },
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: PartialResultParams::default(),
            })
            .await
            .unwrap();
        assert!(
            definition.is_none(),
            "a type with no source file has no definition to jump to"
        );
    }

    #[tokio::test]
    async fn test_rename_rejects_invalid_identifier() {
        let analyzer = RustAnalyzer::with_root_type("crate::Post");
        let service = create_test_backend_with_analyzer(analyzer).await;
        let backend = service.inner();

        let result = backend
            .rename(RenameParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier {
                        uri: "file:///test.ron".parse::<Uri>().unwrap(),
                    },
                    position: Position::new(0, 0),
                },
                new_name: "not valid".to_string(),
                work_done_progress_params: Default::default(),
            })
            .await;
        assert!(result.is_err());
    }

    /// A kebab-case name is written as a raw identifier, `r#max-size`, whose
    /// `-` splits it into words none of which is the name serde reads: hover
    /// and go-to-definition answered nothing on either half of it.
    #[test]
    fn test_symbol_on_a_raw_identifier() {
        let mut analyzer = RustAnalyzer::with_root_type("Cfg");
        analyzer.add_type(rust_analyzer::TypeInfo {
            name: "Cfg".to_string(),
            kind: rust_analyzer::TypeKind::Struct(vec![
                rust_analyzer::FieldInfo {
                    name: "max_size".to_string(),
                    type_name: "u32".to_string(),
                    ..Default::default()
                },
                rust_analyzer::FieldInfo {
                    name: "speed".to_string(),
                    type_name: "Speed".to_string(),
                    ..Default::default()
                },
            ]),
            rename_all: Some("kebab-case".to_string()),
            ..Default::default()
        });
        analyzer.add_type(rust_analyzer::TypeInfo {
            name: "Speed".to_string(),
            kind: rust_analyzer::TypeKind::Enum(vec![rust_analyzer::EnumVariant {
                name: "SlowIo".to_string(),
                ..Default::default()
            }]),
            rename_all: Some("kebab-case".to_string()),
            ..Default::default()
        });
        let (service, _) = LspService::new(|client| Backend::new(client, analyzer, true));
        let backend = service.inner();

        let content = "Cfg(r#max-size: 1, speed: r#slow-io)";
        let tree = ts_utils::parse(content);
        let symbol =
            |character| backend.resolve_symbol(&tree, content, Position::new(0, character));

        // On the `r#`, on `max` and on `size` alike.
        for character in [4, 7, 12] {
            assert!(
                matches!(symbol(character), Some(Symbol::Field { field, .. }) if field.name == "max_size"),
                "field at column {character}"
            );
        }
        for character in [27, 31, 34] {
            assert!(
                matches!(symbol(character), Some(Symbol::Variant { variant, .. }) if variant.name == "SlowIo"),
                "variant at column {character}"
            );
        }
    }

    /// A field's rules are listed wherever it is documented: hovering it,
    /// hovering its struct, and completing its name.
    #[tokio::test]
    async fn hover_and_completion_list_the_rules_of_a_field() {
        use crate::rust_analyzer::{Bound, Rule};

        let mut analyzer = RustAnalyzer::with_root_type("crate::Config");
        analyzer.add_type(TypeInfo {
            name: "crate::Config".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "port".to_string(),
                type_name: "u16".to_string(),
                docs: Some("Where to listen".to_string()),
                rules: vec![
                    Rule::Range {
                        min: Some(Bound::Literal("1024".to_string())),
                        max: None,
                    },
                    Rule::Unchecked("custom(is_free)".to_string()),
                ],
                ..Default::default()
            }]),
            ..Default::default()
        });
        let service = create_test_backend_with_analyzer(analyzer).await;
        let backend = service.inner();
        let uri: Uri = "file:///test/rules.ron".parse().unwrap();
        let at = async |content: &str, character: u32| {
            backend
                .documents
                .write()
                .await
                .insert(uri.to_string(), Document::new(content.to_string()));
            TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(0, character),
            }
        };
        let hover = async |content: &str, character: u32| {
            let hover = backend
                .hover(HoverParams {
                    text_document_position_params: at(content, character).await,
                    work_done_progress_params: WorkDoneProgressParams::default(),
                })
                .await
                .unwrap()
                .expect("a hover");
            match hover.contents {
                HoverContents::Markup(markup) => markup.value,
                other => panic!("not markup: {other:?}"),
            }
        };

        let documented = "```rust\nport: u16\n```\n\nWhere to listen\n\n**Rules:**\n\
                          \n- must be at least 1024\
                          \n- must satisfy `custom(is_free)` (checked by the application)";
        assert_eq!(hover("Config(port: 1)", 8).await, documented);
        let on_struct = hover("Config(port: 1)", 2).await;
        assert!(
            on_struct.contains(" - Where to listen\n  - must be at least 1024\n"),
            "{on_struct}"
        );

        let response = backend
            .completion(CompletionParams {
                text_document_position: at("Config()", 7).await,
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: PartialResultParams::default(),
                context: None,
            })
            .await
            .unwrap();
        let items = match response {
            Some(CompletionResponse::Array(items)) => items,
            Some(CompletionResponse::List(list)) => list.items,
            None => Vec::new(),
        };
        let port = items.iter().find(|item| item.label == "port").unwrap();
        let Some(Documentation::MarkupContent(docs)) = &port.documentation else {
            panic!("no documentation");
        };
        assert_eq!(docs.value, documented);
    }
}
