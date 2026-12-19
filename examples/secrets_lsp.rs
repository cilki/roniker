//! An example demonstrating `Secret` fields and the `edit` subcommand an
//! application gives them.
//!
//! This example parses a configuration type with two `Secret<String>` fields.
//! Without arguments it serves an LSP server for it. Open
//! `examples/data/secrets.ron` with it: one secret is already encrypted, the
//! other is still plaintext.
//!
//! Run with: `cargo run --example secrets_lsp --features "analyze,lsp"`
//!
//! With `edit <file>` it opens the file in `$VISUAL` or `$EDITOR` with every
//! secret in plaintext, and writes it back with every secret encrypted. Helix
//! and Neovim get this example as the file's language server for the session.
//! The passphrase of `examples/data/secrets.ron` is `roniker-demo`.
//!
//! Run with: `cargo run --example secrets_lsp --features "analyze,lsp" -- edit examples/data/secrets.ron`

use roniker::editor::{Editor, LanguageServer};
use roniker::{RustAnalyzer, secret};
use std::io::{BufRead, Write};
use std::path::Path;

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => serve(),
        ["edit", path] => edit(Path::new(path))?,
        _ => anyhow::bail!("usage: secrets_lsp [edit <file>]"),
    }
    Ok(())
}

fn serve() {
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

    // Start the LSP server. It needs no passphrase: it never decrypts.
    tokio::runtime::Runtime::new()
        .expect("Failed to create Tokio runtime")
        .block_on(roniker::serve(analyzer, true));
}

/// Open `path` in the user's editor with its secrets decrypted, and encrypt
/// them all when the editor is done.
fn edit(path: &Path) -> anyhow::Result<()> {
    let original = std::fs::read_to_string(path)?;

    // The passphrase is only needed, and can only be checked, when there is
    // something to decrypt.
    let opened = match secret::has_encrypted(&original) {
        true => Some(secret::decrypt(&original, &ask("Passphrase")?)?),
        false => None,
    };
    let plaintext = opened.as_ref().map_or(original.as_str(), |o| o.document());

    let edited = in_editor(path, plaintext)?;

    let saved = match &opened {
        // Secrets that weren't touched keep the ciphertext they had.
        Some(opened) => opened.reencrypt(&edited)?,
        None if secret::has_plaintext(&edited) => {
            let passphrase = ask("New passphrase")?;
            if passphrase != ask("Repeat passphrase")? {
                anyhow::bail!("the passphrases don't match");
            }
            secret::encrypt(&edited, &passphrase)?
        }
        None => edited,
    };
    if saved != original {
        std::fs::write(path, saved)?;
    }
    Ok(())
}

/// Let the user edit `document` in a copy of `path` that only they can read,
/// in a directory of its own, which is where Helix is given its configuration
/// for the session. The copy keeps the file's name, which is what an editor
/// that isn't told picks the language server by.
fn in_editor(path: &Path, document: &str) -> anyhow::Result<String> {
    let name = path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("{} is not a file", path.display()))?;
    let dir = std::env::temp_dir().join(format!("secrets_lsp-{}", std::process::id()));
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&dir)?;

    let copy = dir.join(name);
    let edited = (|| {
        std::fs::write(&copy, document)?;
        // This example serves its LSP when run without arguments. Helix and
        // Neovim are told to use it for the copy; any other editor is just
        // run on it.
        let server = LanguageServer::current_exe("secrets-lsp", [] as [&str; 0])?;
        let editor = Editor::from_env();
        let status = editor.command(&copy, &server)?.status()?;
        if !status.success() {
            anyhow::bail!("{editor} failed: {status}");
        }
        Ok(std::fs::read_to_string(&copy)?)
    })();
    std::fs::remove_dir_all(&dir)?;
    edited
}

/// Read a passphrase from the terminal. An application would do this without
/// echoing it, or take it from wherever else it keeps one.
fn ask(prompt: &str) -> anyhow::Result<String> {
    eprint!("{prompt}: ");
    std::io::stderr().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}
