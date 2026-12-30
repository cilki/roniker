//! # roniker
//!
//! A library for creating custom Language Server Protocol (LSP) servers for applications
//! configured with [RON](https://github.com/ron-rs/ron) (Rusty Object Notation).
//!
//! ## Features
//!
//! - `analyze` - Parse Rust source files to extract type definitions
//! - `lsp` - Serve an LSP server with hover, completions, diagnostics, and more.
//!   Enables `secrets`, which it checks an encrypted `Secret` with. See
//!   [`editor`] for opening a document in the user's editor with that server
//!   already set up
//! - `secrets` - `Secret` fields, encrypted in the document with a passphrase.
//!   See [`secret`] for the `edit` subcommand an application gives them
//!
//! ## Usage
//!
//! ```
//! use roniker::{RustAnalyzer, TypeInfo, TypeKind, FieldInfo};
//!
//! // Create an analyzer with the root configuration type
//! let mut analyzer = RustAnalyzer::with_root_type("crate::config::Config");
//!
//! // Register types directly
//! analyzer.add_type(TypeInfo {
//!     name: "crate::config::Config".to_string(),
//!     kind: TypeKind::Struct(vec![
//!         FieldInfo {
//!             name: "debug".to_string(),
//!             type_name: "bool".to_string(),
//!             docs: Some("Enable debug mode".to_string()),
//!             line: None,
//!             column: None,
//!             has_default: false,
//!             ..Default::default()
//!         },
//!     ]),
//!     docs: Some("Application configuration".to_string()),
//!     source_file: None,
//!     line: None,
//!     column: None,
//!     has_default: false,
//!     ..Default::default()
//! });
//!
//! // Query type information
//! let config = analyzer.root_type_info().unwrap();
//! assert_eq!(config.name, "crate::config::Config");
//! ```

pub mod rust_analyzer;

pub use rust_analyzer::{
    Bound, EnumVariant, FieldInfo, GenericParam, LengthMode, Rule, RustAnalyzer, TypeInfo, TypeKind,
};

/// The [`ron::Options`] an application reads its configuration with, and the
/// ones the language server checks a document against.
///
/// Three RON extensions are always on — `unwrap_newtypes`, `implicit_some`
/// and `unwrap_variant_newtypes` — and `explicit_struct_names` is always off.
/// This is not configurable: the server only knows how to check documents
/// read this way, so an application that loads its configuration with
/// `ron::from_str` instead is told a document is valid that it can't load.
///
/// ```
/// #[derive(serde::Deserialize)]
/// struct Port(u16);
///
/// #[derive(serde::Deserialize)]
/// struct Config {
///     port: Port,
///     timeout: Option<u32>,
/// }
///
/// let config: Config = roniker::ron_options()
///     .from_str("(port: 8080, timeout: 30)")
///     .unwrap();
/// assert_eq!(config.port.0, 8080);
/// assert_eq!(config.timeout, Some(30));
/// ```
///
/// A document may still list the three in an `#![enable(..)]` header, which
/// changes nothing (the server marks it as unnecessary), but it can't turn
/// `explicit_struct_names` on: the server reports that as an error.
pub fn ron_options() -> ron::Options {
    use ron::extensions::Extensions;
    ron::Options::default().with_default_extension(
        Extensions::UNWRAP_NEWTYPES
            | Extensions::IMPLICIT_SOME
            | Extensions::UNWRAP_VARIANT_NEWTYPES,
    )
}

// `lsp` turns `secrets` on, so this covers both.
#[cfg(feature = "secrets")]
mod lex;

#[cfg(feature = "lsp")]
mod lsp;

#[cfg(feature = "lsp")]
pub use lsp::serve;

#[cfg(feature = "lsp")]
pub mod editor;

#[cfg(feature = "secrets")]
pub mod secret;

#[cfg(feature = "secrets")]
pub use secret::Secret;
