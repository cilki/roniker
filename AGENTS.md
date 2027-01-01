`roniker` is a library that builds custom LSPs for applications configured with
[RON](https://github.com/ron-rs/ron). A consumer's build script reads its config
structs into a `RustAnalyzer` (feature `analyze`), serializes it, and embeds it
into the application, which hands it to `roniker::serve` (feature `lsp`) to run
a language server over stdin/stdout.

## Layout

- `src/lib.rs` holds `ron_options()`, the `ron::Options` every document is
  read with, by the application and by the server alike (see
  [RON extensions](#ron-extensions)).
- `src/rust_analyzer.rs` holds the type model shared by both halves:
  `RustAnalyzer`, `TypeInfo`, `TypeKind`, `FieldInfo`, `EnumVariant`, and the
  serde `rename_all` conventions.
- `src/rust_analyzer/rules.rs` holds `Rule`, what a field's `garde` attribute
  asks of its value (see [Value rules](#value-rules)).
- `src/rust_analyzer/analyze.rs` parses Rust source with `syn` and extracts type
  definitions. It is compiled only under the `analyze` feature.
- `src/lsp/` is the server (`lsp` feature). `mod.rs` holds the `serve` entry
  point and the LSP request handlers; the features live in `completion.rs`,
  `diagnostics.rs`, `rules.rs`, `code_actions.rs`, `format.rs`,
  `navigation.rs` and `symbols.rs`, the values of `#[serde(untagged)]` enums in
  `untagged.rs`, with tree-sitter helpers in `tree_sitter_parser.rs`,
  `ts_utils.rs` and `type_utils.rs`.
- `src/secret.rs` (`secrets` feature) is the one piece the application itself
  links against at runtime: `Secret<T>`, a field type written in the document
  as `Plaintext("...")` or, encrypted with a passphrase, as `Encrypted("...")`
  (an age file in base64, on one line), and `encrypt`/`decrypt`, which rewrite
  a whole document from one form to the other. It reads no environment
  variable and asks for nothing: the application supplies the passphrase.
  `Secret` deserializes from the plaintext form only, so the application
  decrypts the document before deserializing it. The plaintext is always a
  string, parsed into `T` with `FromStr`. The LSP never decrypts; it checks
  the value's framing, and that a plaintext parses into `T` (see
  [Secrets](#secrets)).
- `src/editor.rs` (`lsp` feature) runs the user's editor on a document with
  the application's language server set up for that session (see
  [Editor sessions](#editor-sessions)). It uses nothing but `std`.
- `examples/` holds three runnable servers, `analyze_lsp` (types parsed from
  `examples/data/config_types.rs`), `simple_lsp` (types registered by hand) and
  `secrets_lsp` (types with `Secret` fields parsed from
  `examples/data/secret_types.rs`, which also has the `edit` subcommand of
  [Secrets](#secrets), run through `editor`). Each comes with its own document
  to open:
  `examples/data/example.ron` for `analyze_lsp`, `examples/data/simple.ron` for
  `simple_lsp`, `examples/data/secrets.ron` for `secrets_lsp`. Opening one of
  them against another server reports its fields as unknown. `secrets.ron`
  holds one secret encrypted with the passphrase `roniker-demo` and one still
  in plaintext.

## Behavior reference

This is the detailed contract of the server. The README only gives a
high-level overview, so this section is the reference — keep it in sync with
the code.

### RON extensions

Every document is read with `roniker::ron_options()`: `unwrap_newtypes`,
`implicit_some` and `unwrap_variant_newtypes` on, `explicit_struct_names` off.
This is not configurable. The application is expected to load its
configuration with the same options (`roniker::ron_options().from_str(..)`);
one that uses `ron::from_str` refuses documents the server calls clean. Every
check below, and every value the server writes into a document, follows from
these four:

- `unwrap_newtypes`: a newtype struct — one positional field,
  `struct Port(u16)` — is written as the value it holds and nothing else:
  `port: 8080`. `Port(8080)` and `Port(..)` of anything are a `type-mismatch`
  (`Port is written as the value it holds alone, without Port(..)`), and what
  is written is checked against the held field's type. That holds wherever
  the newtype sits, the root value included, and through any number of
  newtypes: a `Wrap(Inner)` is written `(a: 1)` or `Inner(a: 1)`. A newtype
  that holds itself through nothing but newtypes, `Option`s and transparent
  wrappers (`struct Chain(Option<Box<Chain>>)`) has no innermost type to check
  against: `None` and `Some(..)` are read as its `Option`'s and are all that
  completion offers, and nothing is reported for any other value, though `ron`
  refuses it.
- `implicit_some`: an `Option<T>` takes a bare `T` as well as `Some(..)` and
  `None`, the bare value checked against `T`.
- `unwrap_variant_newtypes`: what a newtype variant (one positional field,
  `Run(Inner)`) holds goes into the variant's own parentheses — and `ron`
  treats an explicit `Some(..)` exactly the same way. An `Option` and the
  transparent wrappers (`Box` and the like) are seen through on the way. So
  what is written in `Run(..)` or `Some(..)` depends on the held type:
  - a struct with named fields (the standard-library records included) is
    written as its fields: `Run(a: 1)`, `Some(host: "h")`,
    `Some(secs: 1, nanos: 0)`. Its own name or parentheses (`Run(Inner(a: 1))`,
    `Some((host: "h"))`) are a `type-mismatch` on the value written
    (`Some is written with the fields of Server directly in its parentheses,
    not with a value`), and the fields are checked as any struct's are —
    unknown, duplicate and missing ones included.
  - a tuple, a fixed-size array or a tuple struct of more than one position is
    written as its values: `Some(1, 2)`, `Pr(1, 2)` for a `Pr(Pair)`. Written
    whole (`Some((1, 2))`, `Pr(Pair(1, 2))`) it is a `type-mismatch`; the
    arity and each position are checked as for any tuple.
  - `()` or a unit struct is written as nothing: `Some()`, `Mark()`. Anything
    inside is a `type-mismatch`.
  - anything else — a primitive, an enum, a collection, a map, a newtype
    struct — is the one value written there, checked against the held type:
    `Some(5)`, `Run(Fast)`, `At(8080)` for an `At(Port)`.
  - `None` and `Some(..)` written in a variant holding an `Option` are that
    `Option`'s spelling and are checked as such: `O(None)`, `O(Some(a: 1))`.
  - nothing at all is checked for a held type whose spelling can't be known: one
    the analyzer never registered, one with a `Deserialize` of its own, a
    `ron::Value`, or a variant field read through `with`/`deserialize_with`.
    The function reading it gets the whole of the parentheses.
- `explicit_struct_names` off: a struct's name is optional everywhere.

A document's `#![enable(..)]` header can still list extensions. Listing one of
the three that are always on changes nothing, and each such name gets a
`redundant-extension` *hint*, tagged `Unnecessary` so editors fade it.
Turning on `explicit_struct_names` is an `unsupported-extension` error on that
name: a header can turn an extension on but not off, so `ron` would honor it
and refuse every struct written without its name, which the server doesn't
check for. A name `ron` doesn't know is its syntax error. Header diagnostics
are published whether or not the rest of the document parses yet.

### Analyzer input

`RustAnalyzer` is carried from the build script to the application as JSON, so
both halves need a serializer. Any `serde` format works; the README uses
`serde_json`.

`add_file` needs an **absolute** path. Each path is recorded on the types it
yielded and is what go-to-definition jumps to later; a relative path can't be
turned into a `file://` URL, so `Path::new("src/config.rs")` analyzes the types
perfectly well and then leaves every go-to-definition request unanswered.

That path is recorded only when the analyzer is compiled with
`debug_assertions`, since it is embedded in the application along with the
rest of the analyzer and a release binary must not carry the absolute paths of
the machine it was built on. In a build script that follows the profile being
built — Cargo's `build-override` changes `opt-level`, `debug` and
`codegen-units` but inherits `debug-assertions` — so `cargo build` keeps the
paths and `cargo build --release` drops them; a profile that forces
`debug-assertions = true` on its build dependencies keeps them too. The module
path is inferred from `file_path` either way, so type names don't depend on the
profile.

The type paths come from the file path as well: `add_file` takes the nearest
`src` directory above the file that has a package's `Cargo.toml` next to it as
the crate root and builds the module path out of what follows it, dropping a
trailing `lib.rs`, `main.rs` or `mod.rs` the way Rust itself does.

- `src/config.rs` and `src/config/mod.rs` both register a `Configuration`
  struct as `crate::config::Configuration`.
- `src/lib.rs` and `src/main.rs` register under `crate::`, so a config type that
  lives next to `fn main` is `crate::Configuration`, not
  `crate::main::Configuration`.
- A file of another package, a member of the same workspace say, registers its
  types under that package's crate name, the `[lib]` `name` or else the
  package's: `../shared/src/net.rs` of a `shared-types` package declares
  `shared_types::net::Tls`, and a `crate::` in its source is read as
  `shared_types::`. "Another" is any but the one in `CARGO_MANIFEST_DIR`; where
  that isn't set, every package is `crate`.
- A path with no `src` component at all gets no prefix, and its types are
  registered under their bare names (`Configuration`).

A path with no such `Cargo.toml`, which only one made up for `add_source` tends
to be, has its **first** component named `src` taken for the crate root, so
`/home/you/src/app/src/config.rs` then registers
`crate::app::src::config::Configuration`.

None of which a build script has to work out, which is why the README's build
script asks for `Configuration` and not for a full path: a root type is looked up by any
`::`-delimited tail of a registered path, so the bare type name finds all
of those spellings. Spell out as much of the path as it takes to be unambiguous
— two registered types sharing a final segment resolve to the one whose full
path sorts first, `crate::a::Options` ahead of `crate::b::Options`, whatever
order they were registered in — and no more. Both examples in this repository
name their root type that way. A field's declared type that is looked up by
its tail resolves by the same rule.

A field's declared type is resolved the way Rust resolves it, from the module
the field is declared in: a `self::`, `super::` or `Self` path, a name the
module declares (a struct, enum, type alias or module), and a name one of its
`use` items imports — renamed (`use db::Options as DbOptions`) or grouped
(`use net::{self as network, inner::Deep}`) — are spelled out from the crate
root, so two modules that each declare an `Options` keep their fields apart.
A path that leads through another module's `use` is followed to the type it
names: with `mod server; pub use server::ServerConfig;` in `crate::config`, a
field declared `crate::config::ServerConfig` is read as
`crate::config::server::ServerConfig`. That goes for a renaming `use`, a glob
one, a chain of them and one of a type outside the crate (`pub use
std::time::Duration`), for a root type given by its full path, and whatever
order the files are added in — but the file holding the `use` has to be added
too, even if it declares no type of its own. A path that starts
with a crate's name is read the same way, whether it is a workspace member's
(`shared_types::Options`) or that of the package's own library, which its
`main.rs` names `my_app::config::Server` and which is registered as
`crate::config::Server`; the name a dependency is given in `Cargo.toml` in place
of its own is not known. Only a name none of this accounts
for is left as written and looked up by tail like the root type.

A struct, enum, type alias, inline module, field or variant behind a
`#[cfg(...)]` is read only if the predicate holds for the build the analyzer
is embedded into. `add_file` evaluates it against what Cargo tells the build
script running it: the package's features (`CARGO_FEATURE_<NAME>`, for
`feature = "..."`) and every other `cfg` (`CARGO_CFG_<NAME>`, for `unix`,
`target_os = "linux"`, `debug_assertions` and the like) and the `true` and
`false` literals, combined with `all`, `any` and `not`. So a `#[cfg(feature = "tls")] tls: TlsConfig` field is
required in a build with the `tls` feature and an `unknown-field` in one
without it, and of two `Paths` structs gated on `unix` and `windows`, the one
for the target is the one registered. `test` never holds in a build script, so
a `#[cfg(test)] mod tests` is skipped. Outside a build script — no
`CARGO_CFG_TARGET_OS` in the environment — and for any predicate it doesn't
understand, every item is read. `#[cfg_attr(...)]` is not evaluated: a serde
attribute behind one is ignored whatever the predicate.

A root type that resolves to nothing is not fatal on its own: the server falls
back to the type named at the top of the document, so a file written
`Configuration(...)` still gets everything. It's a file whose root value leaves
its name out — `(ephemeral: true)` — that has nothing left to resolve, and then
every type-directed feature goes quiet: no completions, no hover, no
go-to-definition, no rename, no code actions, and no diagnostics at all, not
even the syntax check. Formatting and document symbols carry on working, which
is what makes it look like the server is healthy.

### Informational diagnostics

The second argument to `serve` decides whether informational diagnostics are
published alongside the errors. These are inline type annotations
(`ephemeral: bool`) attached to the fields of the root value, and to those
alone: a nested struct's fields never get one, and neither do the fields of a
root value that is an enum variant. Within the root value, a field is annotated
only when its value names nothing itself — which excludes a named struct
(`server: ServerConfig(...)`) and a bare name such as an enum variant
(`log_level: Info`).

Only the errors and the one hint (`redundant-extension`, see
[RON extensions](#ron-extensions)) carry a code. The informational type
annotations are published as diagnostics too and carry none, so their
`Information` severity is all that tells them apart. The hint is published
whatever the second argument to `serve` says.

### Hover and go-to-definition

Hover documentation is pulled from the doc comments on the consumer's structs,
and go-to-definition goes back to the Rust source. A field resolves under the
names serde reads it by and no other, exactly as completions and diagnostics
look it up (`RustAnalyzer::field_written_as`): its `rename`d or `rename_all`
spelling, any `alias`, and the fields a `flatten` brings in, while a `skip`ped
field and the Rust name of a renamed one resolve to nothing. A flattened field
is reported against the struct it is flattened into, so go-to-definition on
one opens that struct's source file at the field's line — the wrong place when
the flattened struct is declared in another file. A field written straight in
a `Some(..)` or a newtype variant's parentheses (`Some(host: ..)`,
`Run(host: ..)`, see [RON extensions](#ron-extensions)) is the held struct's,
and one in a value written for a newtype struct is the held type's. A root
type that is a newtype struct or a tuple struct is no exception: what its
value holds resolves as it would in a field declared as the root type, so the
`host` of `[(host: "a")]` is `Server`'s for a root `Servers(Vec<Server>)`.

A field of an enum's variant is looked up in the variant it is written in and in
no other, and a variant's name in the enum declared for the value there. A word
in a comment or a string is only looked up as the name of a registered type.

Go-to-definition is a debug-build feature. A server compiled without
`debug_assertions` doesn't advertise `definitionProvider` and answers every
definition request with nothing, even for a `TypeInfo` registered by hand with
a `source_file` — which is why the analyzer doesn't record one in such a build
in the first place (see [Analyzer input](#analyzer-input)). Hover is
unaffected.

### Diagnostics

Each error is tagged with a stable code so editors can filter them:

- `syntax-error` - the file doesn't parse as RON
- `unknown-field` - the struct has no such field
- `duplicate-field` - the same field is given twice, reported at the second
  occurrence. That counts a field written once under its name and once under
  a `#[serde(alias)]`, or under two of its aliases, which serde refuses just
  the same (`Duplicate field 'host': 'addr' already sets it`)
- `missing-required-field` - a field with no default was left out. One
  diagnostic per struct, listing every field that struct is missing, reported
  on the struct's name — or at the value's first character when the struct is
  written without one
- `unknown-variant` - the value names something the enum the field expects has
  no variant for. Variant names are compared exactly, the way serde compares
  them, so `production` for a `Production` variant is reported, with the
  right spelling as its "did you mean". An enum with a `#[serde(other)]`
  variant has no unknown variants (see [Serde attributes](#serde-attributes))
- `type-mismatch` - the value doesn't fit the type the field is declared as.
  That is a primitive of the wrong shape, e.g. a string where a `u16` is
  expected, or an integer the field's type can't hold (`port: -1` for a
  `u16`), which `ron` refuses to deserialize. So is a bare name written for
  the unit type `()` (`nothing: Unit`): `ron` takes only `()` there. A decimal integer literal in a
  float field is fine — serde widens it — and is not reported, but a
  hexadecimal, octal or binary one (`weight: 0x10`) is: `ron` reads a float's
  digits as a float and stops at the `x`. A number with a type suffix
  (`5u8`, `1.5f64`) fits that type alone, and so does a byte literal
  (`b'a'`), which `ron` reads as a `u8` and refuses for an `i8`, a `u16`, a
  float or a `char` alike. A byte string (`b"..."`,
  `br"..."`) is `got byte string` for every type but a borrowed `&[u8]`,
  `Vec<u8>` and `String` included: `ron` reads one only where serde asks for
  bytes, which a field read through `serde_bytes` does, and such a field is
  not checked at all (see [Serde attributes](#serde-attributes)). A borrowed
  `&str` or `&[u8]` points into the document, so `ron` lends it only what is
  written there byte for byte: a string with an escape in it (`name:
  "a\nb"`, `b"\x00"`) is reported, while a raw string, which has none, is
  fine. It is also every way
  a value can contradict a struct or enum it is written for: naming a
  different type (`expected ServerConfig, got ServerMode`) or naming a type
  nothing in the workspace defines (`unknown type 'Bogus'`) or, for a struct
  that is not behind an `Option`, an `Option`'s own `Some(..)` or `None`
  (`expected ServerConfig, got Some(...)`, `got None`) — each reported
  on the misnamed value and nothing else, wherever it sits in the document,
  since `ron` stops at the name before reading a field and the fields inside
  are the named type's, not the expected type's gone wrong —, a literal, an
  array or a map where a struct or an enum belongs (`expected ServerConfig,
  got integer`, `expected ServerMode, got string`), whichever way the literal
  is spelled (`0x2A`, `r"raw"`) and whichever way the field's declaration
  spells the type — except a map for an enum carrying `#[serde(tag = "...")]`,
  and whatever a variant holds for one carrying `#[serde(untagged)]` (see [Serde
  attributes](#serde-attributes)) —, a value in parentheses that names no
  variant where an enum belongs — `()`, a tuple or an unnamed struct
  (`expected ServerMode, got ()`), since `ron` reads an enum's variant name
  before anything else and a struct is the only one of the two written `(..)`
  — except for an enum carrying `#[serde(tag = "...")]` or
  `#[serde(untagged)]`, which isn't written with its variant's name in front
  —, a unit variant written with parentheses (`storage: Memory()`,
  with or without data inside — `ron` reads a unit variant as its bare name
  and nothing else), or any other variant written as a bare name
  (`storage: S3` for an `S3(String)` variant, which `ron` refuses for want
  of the parentheses) — one declared with an empty `{}` or `()` included,
  which is written `Idle()` and never `Idle`. Structs follow the same rule:
  a unit struct (`struct Marker;`) is written `Marker` or `()` and never
  `Marker()`, while any other struct — one declared with empty braces
  included — is written with its parentheses and never as a bare `Server`,
  even when every field has a default. A type registered by hand rather than
  through `add_file` is a unit struct only when its `TypeInfo` sets
  `unit: true`, and a variant with no fields is a unit variant unless its
  `EnumVariant` sets `parenthesized: true`. A struct with
  named fields, and a variant that declares them, takes them by name only:
  `Limits(1, 2)`, `(1, 2)` and `Basic("u", "p")` are reported as written
  with values in order, which `ron` refuses at the first value. The root value is
  held to the root type the same way: a document that opens `ServerConfig(`
  where the root type is `Configuration` gets
  `expected Configuration, got ServerConfig` on that first line and nothing
  else, since `ron` stops there too and the fields inside are not
  `Configuration`'s fields gone wrong. Mind the code when filtering by it: a
  message reading *unknown type* is still tagged `type-mismatch`, not
  `unknown-type`. Lastly it is the
  four ways a tuple or fixed-size array field can go wrong, for which see
  [Tuples and arrays](#tuples-and-arrays) below: the bracket spelling
  (`[u32; 3] is written as a tuple, not an array`), a name in front of the
  parentheses (`(String, u16) is written as a tuple, without a name, not as
  Pair(..)`), the wrong number of elements (`expected 3 elements for
  [u32; 3], got 2`), and an element that doesn't fit the type its position
  declares, reported on that element. A tuple struct (`struct Route(String,
  u32)`, written `Route("a", 1)` or `("a", 1)`) and a tuple variant's payload
  are held to the same two checks (`expected 2 elements for Route, got 1`,
  `expected 2 elements for variant 'Rect', got 3`); fewer values are accepted
  only where serde has a `#[serde(default)]` to fill the rest in from. A
  newtype struct and a newtype variant, with a single position, are not
  tuples in this sense: see [RON extensions](#ron-extensions) for how each is
  written and what is reported for it.
- `unknown-type` - a field's declared type was never registered with the
  analyzer, which usually means the build script is missing a source file.
  This is about the *declaration*; a value naming a type nobody registered is
  a `type-mismatch`, as above. A standard-library type is never reported here
  — see [Standard-library types](#standard-library-types) below for the ones
  that are understood without being registered — and neither is roniker's own
  `Secret<T>`, nor `ron::Value`, `serde_json::Value` or `ron::Map` (see
  [Free-form values](#free-form-values)).
- `rule-violation` - the value fits its type but breaks a rule declared on the
  field (see [Value rules](#value-rules)).
- `unsupported-extension` - the `#![enable(..)]` header turns on
  `explicit_struct_names` (see [RON extensions](#ron-extensions)).
- `redundant-extension` - a *hint*, not an error, tagged `Unnecessary`: the
  `#![enable(..)]` header lists an extension that is always on.

Where a mismatch inside a `Vec` is reported depends on the element type. A
`Vec` of structs, enums or tuples is walked element by element, so each bad
element is marked where it is written; a `Vec` of primitives is checked as a
whole, and the one message lands on the array (`in Vec: expected u16, got
string`). Either way a non-array written where a `Vec` belongs is reported as
the mismatch it is (`expected Vec<String>, got number`).

A `HashMap` or `BTreeMap` is walked the same way, each key and each value
checked against the type the map declares for it and marked where it is
written. The map itself has to be in braces. The struct spelling,
`env: (PATH: "/bin")`, is the one `ron` refuses at the parenthesis, and it is
reported on the value as `HashMap<String,String> is written as a map, in
braces, not as a struct` — with or without a name in front of the parentheses,
and without a word about what is inside, which `ron` never reads.

### Code actions

- *Add N required fields* and *Add all N missing fields* on the root value,
  for structs and for enum variants alike. An enum root's titles name the
  variant the fields belong to: *Add all 2 missing fields to Prod*. *Add
  all* is only offered when it adds more than *Add required* does: when
  every missing field is required, the two would make the same edit and
  only *Add N required fields* is listed. Each field is filled in with a value
  `ron` will read, which for the types of
  [Standard-library types](#standard-library-types) is the spelling listed
  there: `""` for a `PathBuf`, `1` for a `NonZeroU32`,
  `(secs: 0, nanos: 0)` for a `Duration`. A newtype struct is filled in as
  the value it holds (`0` for a `UserId(u64)`), and an enum with no unit
  variant by its first variant, a newtype variant's parentheses filled the way
  [RON extensions](#ron-extensions) has them: `Pair(0, false)` for one holding
  a `(u8, bool)`, `Run()` for one holding a struct, whose missing fields can
  then be added from there, `Opt(None)` for one holding an `Option`
- *Add N required fields to `path`* for any value nested below it that the
  cursor (or selection) is in — a struct, an enum variant, an element of a
  `Vec`, a key or a value of a `HashMap`/`BTreeMap`, the contents of a
  `Some(...)` (a struct's fields written straight in it, `Some(port: 1)`,
  included), a struct held by a newtype variant (`Run(port: 1)`), or a
  position of a tuple, a fixed-size array, a tuple struct or a tuple variant
  — naming it the way the file spells it (`server.tls`,
  `mode::Prod`, `certs[1]`, `backends["main"]`, and a key as
  `by_key[key Key()]`), and a position by its index the way Rust
  names a tuple's fields (`pair.1`, `op::Move.1`). The fields go into that value's
  own parentheses: for a variant holding an `Option` written with its own
  `Some(..)`, `Maybe(Some())`, into the `Some(..)` (`mode::Maybe.0`), and a
  `Maybe(None)` is missing nothing. A value written in order where named fields
  belong (`Run(Server())`) is offered none, as `ron` reads no field next to one.
  Only the required-field form is offered here; there is no
  *Add all* counterpart below the root. A root newtype struct or tuple struct
  has no named field of its own to add, and what it is written as is walked
  like a field's value: `[(port: 1)]` for a root `Servers(Vec<Server>)` is
  offered *Add 1 required field to [0]*, `("a", ())` for a root
  `Route(String, Server)` *Add 1 required field to .1*, and `(port: 1)` for a
  root `Wrap(Server)` *Add 1 required field*
- *Change to '...'*, offered as the preferred quick-fix on an
  `unknown-field` or `unknown-variant` whose message carries a "did you
  mean", at whatever depth it was reported. It replaces the misspelled name
  with the suggested one, which travels as the diagnostic's `data`; a name
  that isn't a plain identifier, such as a kebab-case rename, is written as
  the raw identifier `ron` requires (`r#max-retries`)
- *Remove field '...'*, offered as a quick-fix on `unknown-field` and
  `duplicate-field`, at whatever depth the diagnostic was reported
- *Make struct name explicit: Configuration* and *Make field type explicit:
  server ServerConfig*, which turn `server: (host: "localhost")` into
  `server: ServerConfig(host: "localhost")`. Each title spells out what it
  will insert, which for a field declared as a newtype struct is the name of
  the struct it holds: `Inner` for a `Wrap(Inner)`, as `ron` refuses
  `Wrap(..)`. So it is for the root value of a root type that is such a
  newtype, whose fields are then `Inner`'s; one that holds no struct, a
  `Servers(Vec<Server>)`, gets neither. A field declared as an enum gets none,
  as an enum's own name is never written. Unlike the missing-field actions these
  two don't descend: they reach the root value and its own fields only, so an
  unnamed struct nested deeper gets neither, and a document whose root value
  is an enum variant gets neither at all

### Standard-library types

A configuration type is mostly made of standard-library types, and the analyzer
only ever reads the consumer's own source: nothing in `std` is defined in the
workspace it is given, so no build script can register a `PathBuf`. These are
understood by name instead, by the RON spelling serde reads each one from:

- written as a string: `PathBuf`, `Path`, `IpAddr`, `Ipv4Addr`, `Ipv6Addr`,
  `SocketAddr`, `SocketAddrV4`, `SocketAddrV6`. An address is also held to its
  type's syntax, the way `ron` parses it:
  `"127.0.0.1"` is an `IpAddr` but not a `SocketAddr`, so it is reported as
  `"127.0.0.1" is not a valid SocketAddr`
- written as an integer: the `NonZero` family, under both the `NonZeroU32` and
  the `NonZero<u32>` spelling. A `0` in an *unsigned* one is reported as out of
  range, which is what `ron` does with it; a `0` in a signed one is refused by
  `ron` too but is not reported
- written as an enum: `OsString` and `OsStr`, which are no strings to serde.
  Each is written `Unix([104, 105])`, the string's bytes, by a server built for
  Unix, and `Windows([104, 105])`, its UTF-16 code units, by one built for
  Windows. Each platform refuses the other's variant, which is reported as an
  `unknown-variant`
- written as a struct of their own: `Duration` as `(secs: 0, nanos: 0)` and
  `SystemTime` as `(secs_since_epoch: 0, nanos_since_epoch: 0)`. Each
  is treated as a struct of the consumer's own with those two required fields
  (a `u64` and a `u32`): diagnostics report the same codes (`(secs: 5)` is a
  `missing-required-field`), the quick-fixes for them apply, completion offers
  the fields not written yet and hover describes them. A value whose fields
  each fit but whose total overflows the type is not reported
- written as an array of their elements: `VecDeque<T>`, `LinkedList<T>`,
  `BinaryHeap<T>`, alongside the `Vec<T>`, `HashSet<T>` and `BTreeSet<T>`
  already handled
- written as the wrapped value and nothing else: `Cow<T>`, `Cell<T>`,
  `RefCell<T>`, `Mutex<T>`, `RwLock<T>`, alongside `Box<T>`, `Rc<T>` and
  `Arc<T>`. So are the newtypes `Wrapping<T>`, `Saturating<T>` and
  `Reverse<T>`, which serde reads from the bare value: a `Wrapping<u8>` is
  written `255`, and `Wrapping(255)` is a `type-mismatch`. A `Saturating<u8>`
  is held to the `u8` range like any `u8`, since `ron` refuses `300` before
  serde could clamp it

Each is accepted wherever a type can appear — on its own, behind an `Option`,
as a `Vec`'s element, in a position of a tuple — and the module path in front
of one is dropped, so `std::path::PathBuf` is the `PathBuf` it names. Lifetime
arguments are dropped too, since a document never writes one: a
`Cow<'static, str>` field takes the same values a `String` field does. That
goes for the consumer's own types as well: a field declared as a borrowing
`Extra<'a>` is the `Extra` the build script registered.

A type of the consumer's **own** that shares a name with one of these keeps its
own meaning: the analyzer is asked first, so a `Duration` the crate defines is
validated against that definition, completed from it, and filled in by the
quick-fix as `Duration()`.

Anything else in `std` is still read as a type the build script should have
registered, and a field declared as one gets `unknown-type`. `Result<T, E>`,
`PhantomData<T>`, the atomics, `Range<T>`, `RangeInclusive<T>` and `Bound<T>`
are the ones most likely to come up.

### Free-form values

A configuration that takes data it doesn't define the shape of — plugin
settings, metadata passed through — declares the field as `ron::Value` or
`serde_json::Value`, from crates the build script can't register. Both are
understood by name, under the path the source spells or a `use` item imports
(`ron::Value`, `ron::value::Value`, `serde_json::Value`,
`serde_json::value::Value`, and a `use ron::Value;` brought in under any
name). Each reads anything a document writes, so nothing written for one is
reported, wherever it sits: a field, an `Option`, a `Vec` element, a map key
or value, a tuple position or a variant's payload. The one exception `ron` has
is a byte string in a `serde_json::Value`, which it refuses and the server
doesn't report. A bare `Value` that only a glob import (`use ron::*`) brings
in is read as a type of the consumer's own.

`ron::Map` takes a map of such values and nothing else, so it is read as the
`BTreeMap<ron::Value, ron::Value>` it holds: `{..}` with any keys and values,
and the struct spelling or any other value reported as for any map, the
message naming it `BTreeMap<ron::Value,ron::Value>`.

*Add N required fields* fills a missing value in as `()`, which a `ron::Value`
reads as its unit and a `serde_json::Value` as `null`, and a `ron::Map` as
`{}`. Completion has no value of its own to offer for one, and falls back to
every registered type, any of which it reads.

### Value rules

The analyzer reads the `#[garde(...)]` attributes of
[garde](https://github.com/jprochazk/garde) on a struct's or a variant's fields
into `FieldInfo::rules`, which a type registered by hand can fill in too.
roniker doesn't depend on garde: it reads the attribute's text, and the
application enforces the rules by calling `.validate()` on what it loaded.

A value that breaks a rule is a `rule-violation` error on that value, naming
the field as the document does: `port: must be at least 1024, got 80`. An
element that breaks an `inner(..)` rule is named by its index (`ports[1]: ..`),
and a value with no field of its own, like the one in `At(80)`, is called
`value`. A value that doesn't fit its type is reported for that alone, since
garde only sees a document that loaded.

- **Checked**, on the types garde itself implements them for: `range` (integers
  and floats), `length` (strings, sequences, sets and maps), `ascii`,
  `alphanumeric`, `prefix`, `suffix` and `contains` (strings), and `inner(..)`
  around any of them. `length` counts a string in bytes unless its mode
  (`chars`, `utf16`) says otherwise. A set or a map is counted without its
  duplicates. As in garde, an `Option` is seen through and `None` breaks no
  rule.
- **Shown but not checked**: every other rule (`custom`, `if`, `matches`,
  `required`, `pattern`, `email`, `url`, ...), `length(graphemes, ..)`, every
  rule of a field with an `adapt`, and a bound or a string that isn't a literal
  (`min = MIN_PORT`), since the analyzer doesn't evaluate Rust. The other bound
  of such a rule is still checked.
- **Not checked at all**: a field read through `with`/`deserialize_with`, whose
  written value isn't the one validated, and one of a type garde has no
  implementation for, `Secret<T>` and the consumer's own types included. Nor
  is anything in the value of an `#[serde(untagged)]` enum.

garde descends into a field's type only under `#[garde(dive)]`. The rules
inside the type of a field that has a `garde` attribute without `dive`, or none
under a container's `#[garde(allow_unvalidated)]`, are not reported there, and
neither are those inside a map's keys. A field of a struct that doesn't use
garde at all says nothing either way, and the rules inside its type are
checked. A container's own `#[garde(custom(..))]` is not read, and neither is
an attribute behind a `cfg_attr`.

Hover and completion list a field's rules under its documentation, and hovering
a struct lists them under each field. *Add N required fields* doesn't consider
them: it fills in a `port` with a `min` of 1024 as `0`.

### Secrets

roniker's own `Secret<T>` (see `src/secret.rs`) is understood without being
registered, like the standard-library types above, under any path the crate
names it by (`Secret`, `roniker::Secret<u16>`). Its value is written
`Plaintext("...")` or `Encrypted("...")`, whatever `T` is: `T` is what the
plaintext is parsed into with `FromStr`, and says nothing about how the
document writes it, so the plaintext of a `Secret<u16>` is `Plaintext("8080")`.

An `Encrypted` holds an age file encrypted to a passphrase (age's scrypt
recipient), in padded base64 on one line, which
`base64 -d | age --decrypt` reads as well.

The server never decrypts and holds no passphrase, so it checks only what
age's reader checks before it needs one:

- `Encrypted("...")` is decoded and read by age's own reader as far as its
  header. A string that isn't base64, isn't an age file, or is one encrypted to
  a key rather than a passphrase is a `type-mismatch` carrying the reason
  (`invalid Secret<String>: not base64 (...)`). A well-formed ciphertext that
  the passphrase at hand doesn't decrypt is not something the server can tell.
- `Plaintext("...")` is what the application reads as it is, the state a
  secret starts out in before it is encrypted, and what every secret is while
  the application's `edit` has the file open. Nothing is reported for it —
  unless `T`'s `FromStr` refuses the string, which the application then fails
  to load: that is a `type-mismatch`
  (`invalid Secret<u16>: the plaintext is not a valid u16`), checked the way
  `FromStr` reads it, not the way `ron` reads a field of `T` (`"+80"` is a
  `u16`, `"0x50"` is not). It is checked for the integer and float
  primitives, `bool`, `char`, the `NonZero` family and the address types of
  [Standard-library types](#standard-library-types); any other `T` is taken
  on trust. Once encrypted, the plaintext can't be checked at all.
- Anything else is a `type-mismatch`: a bare string or number
  (`expected Secret<String>, got string`), an array, a map, `()`, a bare name,
  another name in front of the parentheses, and a `Plaintext` or `Encrypted`
  holding named fields, more or fewer than one value, or a value that isn't a
  string (`Plaintext holds the secret as a string, got integer`). None of
  these messages quotes a string or number written there, which may well be
  the secret.

Completion after the colon offers `Plaintext("")`, and *Add N required fields*
fills a missing secret in the same way — or, for a `T` that refuses an empty
string, with the first of `0`, `1`, `false` and the unspecified addresses
(`0.0.0.0`, `::`, `0.0.0.0:0`, `[::]:0`) that it reads: `Plaintext("0")` for
a `Secret<u16>`. There is no code action that encrypts:
the server has no passphrase to encrypt with.

A `Secret` of the consumer's own keeps its own meaning, as above.

#### Encrypting and decrypting

`secret::encrypt(document, passphrase)` and `secret::decrypt(document,
passphrase)` rewrite a document's text, replacing each `Plaintext("...")` with
an `Encrypted("...")` or the other way around and leaving every other byte
alone. They take the passphrase as an argument; roniker reads no environment
variable and prompts for nothing.

They find secrets by name rather than by the declared type, so they need no
analyzer and work on a document of any shape: one of the two names, followed
by parentheses holding a single string (plain or raw, with an optional
trailing comma and any comments). Comments, strings and chars are skipped the
way RON lexes them, so a secret spelled out inside one is not found. Anything
else under these names (`Plaintext(8080)`, `Plaintext(a: "x")`, `plaintext("x")`)
is left as it is. The cost is that both names are reserved: a tuple struct or
variant of the consumer's own named `Plaintext` or `Encrypted` that holds one
string is taken for a secret.

Every secret in a document is encrypted with the same passphrase. `encrypt`
first decrypts every `Encrypted` the document already holds and fails, having
changed nothing, if the passphrase doesn't decrypt one of them, naming its
line. A document with no encrypted secret takes any passphrase but an empty
one. `decrypt` is all or nothing in the same way.

`decrypt` returns a `Decrypted`, which remembers the passphrase and the
ciphertext each plaintext came from. `Decrypted::reencrypt(edited)` encrypts
an edited copy of the document, writing a secret whose plaintext is unchanged
as the ciphertext it was decrypted from (each one used once), so that only the
secrets that were edited change in the file.

Each encryption or decryption of one secret costs what age's scrypt work
factor costs, about a second on the machine that encrypted it. Under
`cfg(test)` the work factor is 1.

age measures that work factor by timing scrypt, and decrypts nothing more than
four above the factor it measures. An unoptimized scrypt is some 100 times
slower, so a debug build refuses the secrets a release build encrypted:
decrypting across debug and release builds is not supported. Such a secret
gets an error that names its work factor and the most this build accepts and,
in a debug build, says to use a release build (`this secret is encrypted at
scrypt work factor 19, above the most this build accepts (16); it was most
likely encrypted by a release build, ...`), not that the passphrase is wrong.

`Secret` itself deserializes `Plaintext("...")` and refuses `Encrypted("...")`
with an error that says to decrypt the document first. Its errors never quote
the value. It serializes as `Encrypted("<redacted>")`, which doesn't load.

The convention for an application with secrets is an `edit` subcommand, next
to `lsp`: decrypt the file if it `has_encrypted` secrets (asking for the
passphrase), open the plaintext in the user's editor from a private temporary
file (see [Editor sessions](#editor-sessions)), then `reencrypt` what was
saved — or, for a file that had no encrypted secret and now `has_plaintext`
ones, ask for a new passphrase and `encrypt`. The README and the module
documentation describe it, and `examples/secrets_lsp.rs` implements it.

### Editor sessions

`editor::Editor` is the user's editor, a command line that may hold arguments
(`code --wait`): `Editor::from_env()` reads `$VISUAL`, then `$EDITOR`, skipping
a blank one, and falls back to `vi`; `Editor::new(command)` takes it from the
application. `editor::LanguageServer` is the command the application serves its
LSP with, usually `LanguageServer::current_exe(name, ["lsp"])`.

`Editor::command(file, &server)` returns the `std::process::Command` that runs
the editor on `file`, which it makes absolute. On Unix the editor's command
line goes through `sh -c '<editor> "$@"'`; elsewhere it is split on
whitespace. Which editor it is goes by the file stem of the command line's
first word, so `/usr/bin/hx -w .` is Helix and `env TERM=xterm hx` is not:

- `hx`, `helix`: a `.helix/languages.toml` is written next to `file`, and the
  command's working directory is set to that directory, which is where Helix
  looks for its workspace. It defines the server and gives the `ron` language
  `language-servers = [<name>]` and
  `file-types = ["ron", { glob = <file name> }]`, the glob so that a document
  that isn't called `*.ron` is covered too. Helix merges it over the user's
  own `languages.toml` by language name, so for the session the server
  replaces whichever ones the user configured for `ron`, and everything else
  of theirs applies. A `.helix/languages.toml` already there with the same
  content is kept (the application may run the editor again); one with any
  other content is left alone, and the editor is run as any other editor is.
- `nvim`: a `-c 'lua vim.lsp.start({name=.., cmd={..}, root_dir=..})'`
  argument goes in front of the file, which Neovim runs once the file is
  loaded. Every byte of the strings in it but letters, digits and `/._-` is
  written as a Lua decimal escape, so nothing in a path means anything to
  Lua or to the Ex command line. Nothing is written to disk.
- anything else: the editor on the file, nothing more.

So `file` belongs in a directory the application made for the session: the
`.helix` directory is not removed, and Helix's file picker opens there.

The server is started by the editor, so it inherits the environment the
application gives the returned command, which is how an application passes it
what its own command line was given.

This is checked against Helix 25.07.1 and Neovim 0.12. Helix's workspace trust,
not in a release yet, loads a `.helix/languages.toml` only from a workspace
the user has trusted; a session directory that is new each time is not, so
there Helix asks, or runs without the server, until the user trusts the
directories the application uses.

### Tuples and arrays

RON writes a Rust tuple and a fixed-size array **both** as a parenthesized
tuple. Brackets belong to the types whose length the value decides — `Vec`,
slices, `HashSet`, `BTreeSet` — and `ron` refuses them for the other two, so a
`(String, u16)` field is written `("a", 2)` and a `[u32; 3]` field is written
`(1, 2, 3)`, not `[1, 2, 3]`. Nor does either take a name: `Pair("a", 2)` is
a tuple struct, and `ron` refuses it at the name whatever is inside.

The server follows `ron` here. A field declared as either gets its arity and
each of its positions checked against the type that position declares, and a
struct or enum sitting in one of those positions is validated like any other
value. Completion offers the tuple spelling with one tab stop per position, and
the *Add N required fields* quick-fix fills the positions in from their types
(`pair: ("", 0)`, `triple: (0, 0, 0)`). Both write a tuple or an array of one
with a trailing comma, `(0,)`, though `ron` and the server read `(0)` as the
same tuple of one. For any other type one value in parentheses is a mismatch:
a `Port(u16)` written `(8080)` is `expected u16, got tuple`.

Held by a `Some(..)` or a newtype variant, a tuple takes no parentheses of its
own: an `Option<(String, u16)>` is `Some("a", 2)` (or the bare `("a", 2)`),
and `Some(("a", 2))` is a `type-mismatch` — see
[RON extensions](#ron-extensions).

An array's length is read from an integer literal in any form (`4`, `0x10`,
`16usize`) or from a constant declared as one (`const KEY_LEN: usize = 32;`),
in the same module or in any analyzed file, by its path or through a `use`.
Hover and the messages show the number: `[u8; KEY_LEN]` is `[u8; 32]`. The
analyzer does no arithmetic, so any other length (`N * 2`, a constant computed
from another) has no known arity, and an array of more than 256 elements is
treated the same way: it is still written as a tuple and each element
is checked, but not how many there are (and in a `Some(..)` or a newtype
variant nothing is), and *Add N required fields* fills it in as `()`, to be
completed by hand.

A slice `[T]` is no array in this sense. serde reads one only through a
pointer that owns it (`Box<[T]>`), and reads it exactly like a `Vec<T>`, so
`[1, 2]` is the spelling and every element is checked, while `(1, 2)` is
reported as written as a tuple.

### Formatting

Formatting the whole document lays the root value out again from the parse tree:
four spaces per level of nesting, one field, element or entry per line, a
trailing comma after each, `: ` after every field name, and `()`, `[]` and `{}`
kept closed up when they're empty. A tuple struct holding a single value stays
on one line (`max_connections: Some(16)`). Comments keep their place — above the
field they describe, or on the same line as it, or at the top or the end of the
file. One written inside a field or a map entry stays there (`port: /* why */
8080`), with whatever follows a `//` comment moved to the next line, one level
deeper; one in an empty container is laid out on a line of its own between the
delimiters. So do the blank lines that group fields into sections: a blank line
between two items (or between the header comment and the root value) stays, a
run of them becomes one, and one just inside an opening or closing delimiter is
dropped. RON's extension header (`#![enable(implicit_some)]` and friends) is
kept exactly as written, each extension on the line it was on. Every literal,
a raw string (`r#"..."#`) or a byte string (`b"..."`, `br"..."`) included, is
kept exactly as written. Laying out a document that is already in this shape
changes nothing.

A document that doesn't parse — a half-typed `timeout: `, a field name whose
colon isn't typed yet, an unclosed parenthesis, or one that is still only a
comment — is left exactly as it is, so formatting on save never rewrites a file
the user is in the middle of editing.

Range formatting ("format selection") lays out the selected value, indented
from the line it starts on. A selection that isn't one whole value on its own —
a few fields, a few elements of an array, part of a line — is widened to the
smallest struct, array, tuple or map in the document that holds all of it, and
that container is laid out instead; nothing outside it is touched. Widening
needs the document to parse, so in a document that doesn't, only a selection of
one whole value is formatted.

### Serde attributes

Names come from serde's view of the consumer's types rather than from the Rust
identifiers, so completions, diagnostics and code actions use exactly the names
the application will deserialize:

- `#[serde(rename = "...")]` and `#[serde(rename_all = "...")]` decide the name
  completions insert and diagnostics expect. The `rename_all` conventions that
  produce a plain RON identifier are handled: `lowercase`, `UPPERCASE`,
  `PascalCase`, `camelCase`, `snake_case`, and `SCREAMING_SNAKE_CASE`. The
  `rename(deserialize = "...")` form is read too, since that's the direction a
  config file travels. A renamed field written under its Rust name is reported
  as `unknown-field`, suggesting the serde name: serde ignores that key, so the
  value never reaches the application. A renamed enum variant written under its
  Rust name is reported as `unknown-variant` the same way, since `ron` refuses
  it outright.
- An enum's own `rename_all` renames its variants and nothing else. The fields
  of a struct variant are renamed by `#[serde(rename_all_fields = "...")]` on
  the enum, or by `#[serde(rename_all = "...")]` on the variant itself, which
  wins over the enum's for that variant; a field's own `rename` wins over both.
  So with `rename_all_fields = "camelCase"` and a variant
  `Fast { max_retries: u32 }`, the field is written `maxRetries: 3`, and
  `max_retries: 3` is reported as `unknown-field` suggesting `maxRetries`.
- `#[serde(rename = "...")]` on a struct itself names the struct the way `ron`
  checks it: a `Window` renamed `Win` is written `Win(..)`, and `Window(..)` is
  a `type-mismatch` (`expected Win, got Window`) — the root value included.
  Completion offers and inserts `Win`, and the quick-fixes (*Add N required
  fields*, *Make ... explicit*) write `Win` too. Hover still shows the Rust
  declaration, `struct Window`. On an enum the attribute changes nothing, since
  an enum's own name is never written.
- `#[serde(alias = "...")]` names are accepted alongside the primary one, on a
  field and on an enum variant alike: `mode: production` for a `Prod` with that
  alias, and `Disk(path: "a")` for a `File { path: String }` aliased `Disk`, whose
  fields are checked, completed and hovered as they are under `File`. Completion
  offers only the primary name.
- `#[serde(skip)]` and `#[serde(skip_deserializing)]` fields are left out of
  completions and reported as unknown if written. That holds for a struct's
  fields and for a variant's fields; in a tuple struct or a tuple variant a
  skipped field takes no position, so the first value written is the first field
  that isn't skipped. A *variant* carrying either is not registered at all: it
  is an `unknown-variant` when written, or the enum's `#[serde(other)]` variant
  where it has one, and hovering the enum doesn't list it.
- `#[serde(transparent)]` on a struct has it written as the value of its one
  field, named or not: `limit: 10` for a `Limit { value: u32 }`, where
  `(value: 10)` and `Limit(..)` are a `type-mismatch`. That field is the one
  serde doesn't fill in by itself: not `skip`ped, without a default of its own
  and no `PhantomData`. Everything said of a newtype struct here goes for such
  a struct too, the root type included, but for what is written in a
  `Some(..)` or a newtype variant's parentheses. There it is seen through like
  a `Box` (see [RON extensions](#ron-extensions)): a `Main { server: Server }`
  is `Some(host: "h")`, where a newtype struct `Main(Server)` is
  `Some((host: "h"))`.
- `#[serde(other)]` on a unit variant makes it take every name the enum
  doesn't declare, so for an enum ending in `#[serde(other)] Unknown`,
  `level: Medium` is read as `Unknown` and not reported — as a field's value,
  an element or a map key alike. The name is a unit variant all the same:
  `Medium(1)` is a `type-mismatch`, as `ron` refuses it at the parenthesis.
  Completion still offers only the declared variants.
- `#[serde(flatten)]` expands the inner struct's fields into the outer one. When
  the flattened type can't be resolved - a `HashMap`, say - unknown-field
  reporting is switched off for that struct, because serde would accept any
  extra key there. Neither applies inside an enum's struct variant, whose fields
  are never flattened: the inner names serde requires come back as
  `unknown-field`, the flattened field itself as `missing-required-field`, and
  the offered *Add 1 required field* inserts that field name — which serde will
  reject. `flatten` in struct variants stays broken until
  [#90](https://git.cilki.net/cilki/roniker/issues/90) is fixed.
- A field stops counting as required if it is an `Option<T>`, on its own or in
  a `Box` and the like or a `transparent` struct, carries
  `#[serde(default)]` or `#[serde(default = "path")]`, or its container carries a
  container-level `#[serde(default)]`. A bare `#[derive(Default)]` is *not*
  enough: it decides what `Default::default()` builds, not what serde will
  accept, so a field with no default of its own is still required and leaving it
  out is still reported. Nor is `Option<T>` enough on a field read through
  `with` or `deserialize_with` (below): serde fills a missing `Option` in with
  `None` only when it reads the field itself, so that one is required unless it
  carries a default as well.
- `#[serde(with = "...")]` and `#[serde(deserialize_with = "...")]` hand the
  field's value to a function of the consumer's own, and the declared type is
  what that function returns, not what it reads: a `Duration` behind
  `humantime_serde` is written `"30s"`. Nothing is reported for such a value,
  whatever it is, and its declared type need not be registered — a
  `time::OffsetDateTime` read through `time::serde::rfc3339` raises no
  `unknown-type`. That holds for a struct's field, a position of a tuple struct
  and a variant's field alike; the fields next to it, and the number of
  positions, are checked as usual — but for a newtype variant's one field,
  which `unwrap_variant_newtypes` hands the whole of the variant's
  parentheses, so nothing in them is counted (see
  [RON extensions](#ron-extensions)). Completion, hover and the quick-fixes still
  go by the declared type, which is the best guess there is and the wrong one
  wherever the function reads another shape: *Add N required fields* fills that
  `Duration` in as `(secs: 0, nanos: 0)`. On an enum variant the two hand the
  function the variant's whole content, whatever fields it declares: serde
  reads such a variant as a newtype variant, so the analyzer registers it as
  one, holding what the function returns — its one field's type, a tuple of
  its fields' types, or `()`. A `Pair(u8, u8)` read from a string is written
  `Pair("1,2")`, nothing in the parentheses is checked, and a unit variant
  takes them too (`Nothing("x")`; the bare `Nothing` is a `type-mismatch`).
  Hover lists that one held type in place of the declared fields.
- serde_with's `#[serde_as(as = "...")]` and `#[serde_as(deserialize_as =
  "...")]` are read as the `with` they expand to, so a
  `#[serde_as(as = "DisplayFromStr")] port: u16` written `port: "8080"` is
  not reported. Like the `#[serde_as]` macro, an `Option<T>` field read
  `as = "Option<...>"` is given a default and may be left out, unless the
  attribute also says `no_default`.
- A type with a `Deserialize` of its own is written the way that code reads
  it, which its declaration says nothing about: a `Size { bytes: u64 }` whose
  hand-written `impl<'de> Deserialize<'de> for Size` parses a string is
  written `"10k"`. A type is read as one when the module that declares it
  holds such an impl for it, when it carries `#[serde(from = "...")]` or
  `#[serde(try_from = "...")]`, or when it derives serde_repr's
  `Deserialize_repr` (a `#[repr(u8)]` enum written `1`) or serde_with's
  `DeserializeFromStr`. Nothing is reported for a value written for one,
  whatever it is and wherever it sits — a field, an `Option`, a `Vec` element,
  a map key or value, a tuple position or a variant's payload — and the types
  of its own fields need not be registered; what sits next to it is checked
  as usual. Completion, hover and the quick-fixes still go by the declaration,
  as they do for a `with` field: completion offers `Size(bytes: )` and *Add N
  required fields* writes `size: Size()`, neither of which that `Size` reads.
  The type a `from` or `try_from` names is not looked at, so the value is not
  checked against it either
  ([#233](https://git.cilki.net/cilki/roniker/issues/233)).

- `#[serde(untagged)]` enums are written as what one of their variants holds,
  with no variant name: `port: 8080` or `port: "http"` for an
  `enum Port { Number(u16), Name(String) }`, and `()` for a unit variant. serde
  has `ron` read such a value into a buffer, without saying what it is for, and
  tries the variants on the buffer in turn, which makes the rules inside one
  serde's rather than `ron`'s: no struct takes a name in front
  (`Tcp(host: "h")` and a held struct's own `Server(host: "h")` are both
  refused), a bare `http` is the string `"http"`, a tuple, an array and a `Vec`
  are each written `[1, 2]` or `(1, 2)`, and in a `Some(..)` or a newtype
  variant a struct may keep its parentheses. The server buffers the value the
  same way (`src/lsp/untagged.rs`) and reports one that no variant takes as a
  single `type-mismatch` on the whole of it, which lists what each would have
  taken (`expected Port, written as u16 or String`). Which variant was meant is
  not guessed at, so nothing inside is reported on its own, and a field that
  none of them has is not reported at all when one of them takes the rest, as
  serde skips it. A value rule in one is not checked. Completion offers what the
  variants hold, without any struct's name, and between named fields, those of
  every variant that has all of the ones written. Hover and go-to-definition
  take the variant with all of those that misses the fewest required ones.
  *Add N required fields* fills one in as `()` if it has a unit variant, or else
  as what the first variant holds, with all of its required fields, but adds
  none to one already written.

A raw identifier in the document (`r#type: 1`, `mode: r#struct`) is read as
the name `ron` reads, without its `r#`, so it is checked, completed around,
formatted (`r#` kept) and quick-fixed like any other name.

`true` and `false` are names to `ron` wherever it wants one, so an enum with
variants renamed to them (`rename_all = "lowercase"` on `True`, `False` and
`Auto`) is written `color: true`, and a field renamed to one `(true: 1)`. For an
enum that has no unit variant to read it as, a boolean is a `type-mismatch`
(`expected Mode, got bool`).

A name that isn't a plain identifier — `rename_all = "kebab-case"`,
`rename_all = "SCREAMING-KEBAB-CASE"`, or an explicit `rename` to something
like `max-size` or `a.b`, on a field, a variant or a struct — can only be
written as a raw identifier (`r#max-size: 3`), and everything the server
writes into the document spells it that way: completion (the field name, the
names laid out in a struct's or a variant's snippet, a variant value), the
fields *Add N required fields* inserts and the variant it fills an enum in
with, *Make ... explicit*, and *Change to '...'*. The completion's label is
still the serde name, `max-size`. Hover and go-to-definition resolve one from
anywhere in it, the `r#` included.

One more serde attribute changes the shape a config file has to use, and doesn't
reach the LSP beyond the analyzer noting that an enum carries it, so that a
value that names no variant isn't reported as the wrong shape. Tracked in
[#72](https://git.cilki.net/cilki/roniker/issues/72):

- `#[serde(tag = "...")]` and `#[serde(tag = "...", content = "...")]` enums
  carry their variant name as a map key rather than in front of the value, so
  `tag = "kind"` makes `backend: (kind: "Postgres", host: "h")` — or the map
  `{"kind": "Postgres", "host": "h"}` — the correct spelling and
  `backend: Postgres(host: "h")` an error. Nothing is reported as broken here, but
  completion offers the bare variant name serde rejects, and the tagged struct
  or map that serde accepts is not checked at all — neither its tag key nor any
  extra key inside it. A literal or an array is still reported, as `ron`
  refuses both.

### Completions

What gets offered depends on where in the value the cursor sits:

- Before the root value's parentheses — an empty file, one holding only
  comments and the `#![enable(..)]` header, or the root's name half typed: the
  root type, as a snippet with every field laid out, or an enum root's
  variants. If the parentheses are already there, only the name is inserted.
  Past a complete root value nothing is offered, since `ron` accepts nothing
  more there. A root newtype struct (`struct Servers(Vec<Server>)`) or tuple
  struct (`struct Route(String, Server)`) is completed everywhere — before it
  and inside it — as the value of a field declared as it would be: before it,
  the values of what a newtype holds (`[]`, `[...]`), never `Servers(..)`, which
  `ron` refuses; inside it, an element's, an entry's or a position's values and
  a struct's fields, as in any other container.
- In a struct's parentheses: that struct's fields, labeled with the name serde
  expects, inserted as `name: `, and documented with the field's declared type
  and doc comment. Where an enum is expected the variants are offered instead,
  and inside a variant's own parentheses, that variant's fields — or, for a
  newtype variant holding a struct or a tuple, that struct's fields or the
  tuple's positions, which go straight in the variant's parentheses (see
  [RON extensions](#ron-extensions)).
- After a field's colon: values derived from the type the field is declared as.
  `true`/`false` for a `bool`, `""` for a `String`, `''` for a `char`, `0` for
  any integer or float, `[]` and `[...]` for a `Vec`, a slice or a set, `(...)`
  for a tuple or a fixed-size array (see [Tuples and
  arrays](#tuples-and-arrays)), `{}` and `{...}` for a `HashMap` or
  `BTreeMap`, `Some(...)` and `None` for an `Option`, the variants of an enum,
  and for a struct a snippet of the whole value with every field laid out. A
  variant that carries data is laid out the same way: a struct variant with
  every field it takes, a tuple variant with one tab stop per position
  (`Pair(${1}, ${2})`), and a newtype variant holding a struct or a tuple
  with what it holds (`Run(\n    host: ${1},\n)`). An `Option` of a struct, a
  tuple or a unit is offered as a single `Some(..)` laid out the same way
  (`Some(\n    host: ${1},\n)`, `Some(${1}, ${2})`, `Some()`,
  `Some(secs: 0, nanos: 0)`), and an `Option` of anything else as a `Some(..)`
  around each of the inner type's values. A newtype struct is offered the
  values of the type it holds. The
  standard-library types of [Standard-library
  types](#standard-library-types) are offered the value `ron` reads them from,
  with the caret where the value goes: `""` for a `PathBuf`, `"0.0.0.0:0"` for
  a `SocketAddr`, `(secs: 0, nanos: 0)` for a `Duration`.
- Inside a container written as a field's value: what the container holds. An
  element of a `Vec` or a set (`modes: [|]` offers `Mode`'s variants), what a
  `Some(|)` wraps, and a map entry's key or value, nested as deep as the type
  goes (`Option<Vec<Mode>>` is `Some([|])`). The container is found through
  whatever a document doesn't write around it: an `Option` written without
  its `Some` (`[|]` for that `Option<Vec<Mode>>`), a `Box` and the like, and a
  newtype struct (`[|]` for a `Modes(Vec<Mode>)`). What a `Some(|)` wraps follows
  [RON extensions](#ron-extensions): a struct's fields (`host`, `port` for an
  `Option<Server>`), the type of the position the cursor is at for a tuple
  (`Some(1, |)`), and nothing for a unit, a struct without fields or a cursor
  past a tuple's last position.
- On the name of a value whose parentheses are already written
  (`server: Serv|erConfig(..)`, `mode: Cu|stom(level: 1)`): the names that fit
  there — the struct the field is declared as, or the enum's variants — and
  only the name is inserted, so the parentheses and what is in them are kept.
- On a value half typed as a bare word (`mode: Pr|`, `timeout: No|`): exactly
  what the same position is offered before anything is typed. The word is what
  the client filters the list by; it doesn't change the list.
- Every registered type, as a fallback, when the field's declared type yields
  none of the above — anything the build script was not given the source for.
  Each is offered as a value of it, the way a field declared as it would be:
  a struct as the snippet of its whole value, an enum as its variants, since
  an enum's own name is never written.

None of this waits for the closing delimiters: a document typed top to bottom,
`AppConfig(\n    server: ServerConfig(\n        mode: |` with nothing closed
yet, is completed as though its open `(`, `[` and `{` were closed at the end of
the file, so `mode`'s variants are offered there rather than the root's fields.

Nor does it wait for a field's value: around a `mode: ` with nothing after it,
with or without the comma before the next field, everything else is completed as
though `mode` had one.

Nor does it wait for the rest of a tuple. Accepting `(...)` leaves
`version: (|, , )`, the cursor in the first position and the others empty until
they are tabbed to, and each of them is completed from the type its position
declares — in a tuple, a fixed-size array, a tuple struct or a tuple variant.

Nothing is offered inside a comment or a string, so typing `// port: 80` or
`"a, b"` doesn't pop up suggestions, nor inside the `#![enable(..)]` header.

The tab stops above are snippet syntax, which only a client that declares
`snippetSupport` in `initialize` is sent. Any other client gets the same text
as plain text, each tab stop left empty and each placeholder filled in with
its default: `Some(, )` for a tuple, `"0.0.0.0:0"` for a `SocketAddr`.

Fields the value has already written, one still without a value (`mode: ,`)
included, are left out of the field-name completions. That is the value the
cursor is in, at whatever depth: inside a nested `DatabaseConfig(...)` it is
that value's `port` that counts, not the root value's.
