# roniker

This is a library that builds custom LSPs for applications configured with
[RON](https://github.com/ron-rs/ron). Good LSP support can make configuring your
application significantly easier.

You point roniker at the Rust structs your application already deserializes its
config into, and it serves a language server that knows them. Opening a config
file in your editor then gets you:

- completions for field names, enum variants, values, and nested struct types
- hover documentation pulled from the doc comments on your structs, and (in
  debug builds) go-to-definition back to the Rust source
- diagnostics for syntax errors, unknown or duplicate fields, missing required
  fields, unknown enum variants, and type mismatches, each with a stable code
  your editor can filter on
- errors for values that break a rule you put on the field, like a minimum port
  (see [Value rules](#value-rules))
- quick-fixes that fill in missing fields, fix misspelled names, and remove
  unknown fields
- document symbols, rename, and a formatter that keeps your comments and blank
  lines

Common standard-library types like `PathBuf`, `SocketAddr`, `Duration` and the
`NonZero` integers work without any extra setup.

## Getting started

### Step 0: Create your configuration structs

Chances are, your application already has these:

```rs
// config.rs

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Configuration {
  /// Run without a database.
  ephemeral: bool,
}
```

### Step 1: add the dependency

You should only include the crate with exactly one of these features:

- `analyze` - read type definitions out of Rust source files. Needed by the
  build script.
- `lsp` - serve the language server. Needed by your application.

```toml
[dependencies]
# This is what serves the LSP
roniker = { version = "0.7", features = ["lsp"] }
serde_json = "1"

[build-dependencies]
# This is what analyzes the config structs
roniker = { version = "0.7", features = ["analyze"] }
serde_json = "1"
```

### Step 2: build script

The build script reads your config structs and turns them into LSP state that
can be embedded into your application:

```rs
let config = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR")?).join("src/config.rs");

let mut analyzer = roniker::RustAnalyzer::with_root_type("Configuration");
analyzer.add_file(&config)?;

let json = serde_json::to_string(&analyzer)?;
let dest = PathBuf::from(std::env::var("OUT_DIR")?).join("rust_analyzer.json");
std::fs::write(&dest, json)?;

println!("cargo:rerun-if-changed=src/config.rs");
```

Give `add_file` an **absolute** path, or go-to-definition won't work.

> Go-to-definition is only available in debug builds. A release build doesn't
> record source paths at all, so your machine's absolute paths never end up in
> the shipped binary.

### Step 3: serve LSP

Now you just need to dedicate a subcommand of your application to running the
LSP:

```rs
#[derive(Subcommand, Debug, Clone)]
pub enum Commands {
  Lsp,
}

pub async fn run_lsp() -> Result<()> {

    let rust_analyzer: RustAnalyzer = serde_json::from_str(include_str!(concat!(
        env!("OUT_DIR"),
        "/rust_analyzer.json"
    )))?;

    roniker::serve(rust_analyzer, true).await;
    Ok(())
}
```

The second argument to `serve` turns on inline type annotations for the root
value's fields. Pass `false` to publish only real problems.

Now you should be able to run `<app> lsp` and it will start reading stdin and
writing LSP messages to stdout.

### Step 4: configure editor

Lastly you need to configure your editor to use the `lsp` subcommand above.
There should be a clear pattern that selects the files you want the custom LSP
to run on.

#### Helix

```toml
[language-server]
custom-lsp = { command = "custom", args = ["lsp"] }

[[language]]
name = "ron"
auto-format = true
scope = "source.ron"
injection-regex = "ron"
file-types = ["ron", { glob = "custom.ron" }]
comment-token = "//"
block-comment-tokens = { start = "/*", end = "*/" }
indent = { tab-width = 4, unit = "    " }
roots = ["Cargo.toml"]
language-servers = ["custom-lsp"]
```

## Reading your config

The language server checks a document the way `roniker::ron_options()` reads
it, so load your config with the same options. Plain `ron::from_str` rejects
files the server says are fine.

```rs
let config: Configuration = roniker::ron_options().from_str(&document)?;
```

Those options always turn three RON extensions on and one off, and this can't
be changed:

- `unwrap_newtypes`: a newtype struct is written as the value it holds:
  `port: 8080` for a `Port(u16)`, never `Port(8080)`
- `implicit_some`: an `Option` can be written as its bare value, so both
  `timeout: 30` and `timeout: Some(30)` work
- `unwrap_variant_newtypes`: a struct or tuple held by a newtype variant or a
  `Some` goes straight in its parentheses: `Some(host: "a")` for an
  `Option<Server>`, never `Some(Server(host: "a"))` or `Some((host: "a"))`
- `explicit_struct_names` is off: struct names are optional

Listing one of the three in an `#![enable(..)]` header doesn't change anything,
and the server shows a hint saying it isn't needed. A header that turns on
`explicit_struct_names` is an error.

## Value rules

If you validate your config with [garde](https://github.com/jprochazk/garde),
the language server checks the same rules while you type:

```rs
#[derive(Deserialize, garde::Validate)]
pub struct ServerConfig {
  #[garde(range(min = 1024))]
  port: u16,
  #[garde(length(min = 1))]
  host: String,
}
```

`port: 80` is then an error in the editor (`port: must be at least 1024, got
80`), and hovering `port` lists its rules. Rules the server can't evaluate, like
`custom(..)`, are listed but not checked.

Your application still has to call `.validate()` after loading the config.
Nothing else is needed: the build script reads the attributes along with the
rest of the struct.

## Secrets

A field declared as `roniker::Secret<T>` (feature `secrets`, which `lsp` turns
on) holds a value that is kept encrypted in the config file. It starts out as
plaintext and ends up encrypted with a passphrase, on one line:

```ron
db_password: Plaintext("hunter2"),
api_token: Encrypted("YWdlLWVuY3J5cHRpb24ub3JnL3YxCi0+IHNjcnlwdCB..."),
```

The plaintext is always written as a string and parsed into `T` with `FromStr`.
The ciphertext is a regular [age](https://age-encryption.org) file in base64,
so `base64 -d | age --decrypt` reads it too. The language server checks both
forms, and never needs the passphrase.

roniker doesn't go looking for a passphrase. Your application asks for it
however suits it (a prompt, a file, a variable of its own) and hands it over.

### Reading the config

`Secret` only deserializes from `Plaintext(..)`, so decrypt the document before
you deserialize it:

```rs
let mut document = std::fs::read_to_string(path)?;
if roniker::secret::has_encrypted(&document) {
    document = roniker::secret::decrypt(&document, &passphrase()?)?.into_document();
}
let config: Configuration = roniker::ron_options().from_str(&document)?;
```

`config.db_password.expose()` is the value. `Secret` prints as
`Secret(<redacted>)` and serializes as a placeholder, so it doesn't leak into
logs or get written back out.

### An `edit` subcommand

By convention, an application with secrets in its config has an `edit`
subcommand next to `lsp`. It is how secrets get encrypted, and how encrypted
ones are changed:

```sh
custom edit custom.ron
```

It opens the config in `$VISUAL` or `$EDITOR` with every secret in plaintext,
and writes it back with every secret encrypted:

```rs
let original = std::fs::read_to_string(path)?;

// Only a file that already holds encrypted secrets has a passphrase
let opened = match secret::has_encrypted(&original) {
    true => Some(secret::decrypt(&original, &ask_passphrase()?)?),
    false => None,
};
let plaintext = opened.as_ref().map_or(original.as_str(), |o| o.document());

// Write `plaintext` to a private temporary file, run the editor on it (see
// below), read it back
let edited = run_editor(plaintext)?;

let saved = match &opened {
    // Secrets that weren't changed keep their ciphertext
    Some(opened) => opened.reencrypt(&edited)?,
    None if secret::has_plaintext(&edited) => {
        secret::encrypt(&edited, &ask_new_passphrase()?)?
    }
    None => edited,
};
std::fs::write(path, saved)?;
```

Run the editor with `roniker::editor` (feature `lsp`), so that it comes up with
your language server already attached:

```rs
use roniker::editor::{Editor, LanguageServer};

// `copy` is the plaintext, in a private temporary directory of its own
let server = LanguageServer::current_exe("custom-lsp", ["lsp"])?;
let status = Editor::from_env().command(&copy, &server)?.status()?;
```

`Editor::from_env()` is `$VISUAL`, else `$EDITOR`, else `vi`. Helix and Neovim
are told to use `custom lsp` for that one session, whether or not the user did
step 4, and their own configuration isn't touched. Any other editor is run on
the file and nothing more. For Helix the session's configuration is a `.helix`
directory written next to the file, which is why the file gets a directory of
its own.

Every secret in a file shares one passphrase: `encrypt` and `reencrypt` fail if
the passphrase doesn't decrypt the secrets already there.

Secrets are found by name, wherever they are in the file, so don't name a tuple
struct or enum variant of your own `Plaintext` or `Encrypted`.

## Runnable examples

Three examples in this repository cover the two ways of getting types into the
analyzer, and `Secret` fields, if you'd rather read working code. Each is a
complete language server
speaking LSP over stdin/stdout, so point an editor at it rather than expecting
it to print anything:

```sh
# Root type AppConfig, parsed out of examples/data/config_types.rs
cargo run --example analyze_lsp --features "analyze,lsp"

# Root type Config, registered by hand without the analyze feature
cargo run --example simple_lsp --features "lsp"

# Root type SecretsConfig, parsed out of examples/data/secret_types.rs
cargo run --example secrets_lsp --features "analyze,lsp"
```

Open `examples/data/example.ron` with `analyze_lsp`,
`examples/data/simple.ron` with `simple_lsp`, or `examples/data/secrets.ron`
with `secrets_lsp`.

`secrets.ron` holds one secret that is already encrypted and one that is still
plaintext. The same example has the `edit` subcommand described under
[Secrets](#secrets), which needs no editor configuration in Helix or Neovim;
the passphrase of `secrets.ron` is `roniker-demo`:

```sh
cargo run --example secrets_lsp --features "analyze,lsp" -- edit examples/data/secrets.ron
```

`shell.nix` provides `age` if you want to decrypt a value by hand.
