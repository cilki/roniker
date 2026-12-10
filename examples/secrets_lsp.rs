//! An example demonstrating `Secret` fields and the *Encrypt secret* quick-fix.
//!
//! This example parses a configuration type with two `Secret<String>` fields
//! and serves an LSP server that knows the recipient to encrypt them to. Open
//! `examples/data/secrets.ron` with it: one secret is already encrypted, the
//! other is still plaintext and gets a warning with a quick-fix.
//!
//! Run with: `cargo run --example secrets_lsp --features "analyze,lsp"`

use roniker::RustAnalyzer;
use std::path::Path;

/// The public key of the demo identity in `examples/data/secrets.key`.
///
/// An application lists the public keys of whoever has to decrypt its config
/// here. The server only ever encrypts, so it needs no private key.
const RECIPIENT: &str = "age1rylflmgy2znqtlf249dmshuh9kryfzx82m6pj0j0wrz3shavryhs88c9qr";

fn main() {
    // Create a RustAnalyzer with the root configuration type path
    let mut analyzer = RustAnalyzer::with_root_type("SecretsConfig");

    // Parse types from a Rust source file. `Secret` itself needs no
    // registering: the server understands it by name.
    let config_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/data/secret_types.rs");

    analyzer
        .add_file(&config_path)
        .expect("Failed to parse secret_types.rs");

    eprintln!("Starting LSP server on stdin/stdout...");
    eprintln!("Configure your editor to use this as a language server for .ron files.");

    // Start the LSP server. The recipients are what turns the *Encrypt secret*
    // quick-fix on; with an empty list a plaintext secret only gets the warning.
    tokio::runtime::Runtime::new()
        .expect("Failed to create Tokio runtime")
        .block_on(roniker::serve(analyzer, true, vec![RECIPIENT.to_string()]));
}
